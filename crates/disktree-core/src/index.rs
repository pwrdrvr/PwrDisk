//! How a scanned tree is held: compact directories in one vector, packed
//! per-directory leaf blocks in 4 MiB chunks, and repeated names in a
//! Bloom-filtered dictionary.
//!
//! Roughly 85 % of entries on a real disk are leaves. Keeping only directories
//! in the fixed-width `DirSlot` vector (32 bytes each) and packing each
//! directory's direct leaves into variable-width byte streams cuts resting and
//! peak memory by ~5× without dropping any path, exact byte count, timestamp,
//! classification or clone record.
//!
//! Dropping a tree frees a handful of buffers and 4 MiB chunks in under a
//! millisecond without touching node pages. Nothing here needs `unsafe`: every
//! index is bounds-checked and inline leaf names are validated UTF-8 slices.
//!
//! The walk builds on many workers at once. Each worker hashes, sorts and
//! packs a directory's leaves off-lock into a scratch buffer before committing
//! the packed bytes under a brief arena lock. [`Tree::build`] then drops all
//! build-time interning tables and reorders the directory vector once in place
//! so every subtree's directories form one contiguous run, enabling parallel
//! bottom-up and top-down passes via `split_at_mut`.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::fmt;
use std::marker::PhantomData;
use std::num::NonZeroU64;
use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::classify::{Category, Reclaim};
use crate::sharing::{Allocation, Sharing};
use crate::tree::{Draft, Metric, NodeKind, Seen};

mod compact;
mod leaves;
mod names;
mod records;
mod sharings;
pub mod snapshot;
#[cfg(test)]
mod snapshot_tests;
mod spill;
#[cfg(test)]
mod spill_tests;

use compact::{BlockLoc, ChunkedBytes, CompactBytes, CompactTime};
use leaves::{
    BLOCK_HAS_CLASS_OVERRIDE, BLOCK_HAS_EXTRA, BLOCK_HAS_INODES,
    BLOCK_HAS_LEAF_SHARING, BLOCK_HAS_UNREAD, BLOCK_SORTED_BYTES,
    BLOCK_SORTED_FILES, BlockHeader, EncodedName, LeafCursor, LeafRecord,
    ParentClass, SKIP_STRIDE, decode_category, decode_reclaim, decode_unread,
    encode_block, encode_block_iter, encode_category, encode_reclaim,
    encode_unread,
};
use names::{DirNameRef, LeafName, NameDict, hash_name};
use records::Records;
#[cfg(test)]
pub(crate) use records::kept_whole;
use sharings::{
    SharingRef, SharingTable, SparseSharingEntry, all_shared_summary,
    is_all_shared,
};
use spill::{Buf, SpillPod, SpillState, Stage2Targets, write_zero_pad_pod};
pub use spill::{
    DEFAULT_MAX_FREE_DIVISOR, DEFAULT_MAX_WRITE_BYTES, DEFAULT_MIN_FREE_BYTES,
    DEFAULT_MIN_FREE_PERCENT, DEFAULT_MIN_SPILL_BYTES, HostMemory,
    MemoryPressure, SpillBudget, SpillFallback, SpillPolicy, SpillStats,
    auto_stage1_threshold, auto_stage2_threshold, effective_memory_pressure,
    host_memory,
};

/// The longest name a tree holds.
///
/// A local file system allows a few hundred bytes, even decoded lossily;
/// anything read from elsewhere, such as an SSH host's stream, is refused
/// past this before it is built.
pub const MAX_NAME_BYTES: usize = 4096;

/// Opaque, stable identifier for one node within an unchanged [`Tree`].
///
/// Bit 63 == 0 names a directory in `Store::dirs`; bit 63 == 1 names a leaf
/// `(dir_index << 31) | leaf_index`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(u64);

impl NodeId {
    const LEAF_BIT: u64 = 1 << 63;
    const DIR_SHIFT: u32 = 31;
    const LEAF_MASK: u64 = (1 << Self::DIR_SHIFT) - 1;

    pub(crate) const fn dir(index: u32) -> Self {
        Self(index as u64)
    }

    pub(crate) const fn leaf(dir: u32, index: u32) -> Self {
        debug_assert!((index as u64) <= Self::LEAF_MASK);
        Self(
            Self::LEAF_BIT | ((dir as u64) << Self::DIR_SHIFT) | (index as u64),
        )
    }

    pub(crate) const fn is_dir(self) -> bool {
        self.0 & Self::LEAF_BIT == 0
    }

    pub(crate) const fn dir_index(self) -> u32 {
        if self.is_dir() {
            self.0 as u32
        } else {
            ((self.0 & !Self::LEAF_BIT) >> Self::DIR_SHIFT) as u32
        }
    }

    pub(crate) const fn leaf_index(self) -> u32 {
        (self.0 & Self::LEAF_MASK) as u32
    }
}

/// Everything about a node that is plain data, and so free to write.
#[derive(Clone, Copy, Debug)]
pub struct Facts {
    pub kind: NodeKind,
    /// Subtree total: direct contents plus every descendant. A file's own
    /// size, or nothing for a second name of a file already charged.
    pub bytes: u64,
    /// Files at or beneath this node; `1` for a file.
    pub files: u64,
    /// Directories at or beneath this node; `1` for a directory. Four
    /// billion is more than any volume holds.
    pub dirs: u32,
    /// `(device, inode)` for files, used to de-duplicate hardlinks. No file
    /// has inode zero, which lets `None` cost nothing.
    pub inode: Option<(u64, NonZeroU64)>,
    /// What could not be read here or below; see [`Facts::read_error`].
    pub unread: Unread,
    /// Newest write time at or beneath this node, in Unix seconds; `0` when
    /// unknown. Derived for directories by [`crate::tree::aggregate`].
    pub modified: i64,
    /// What kind of data this is, for colour. Set by [`crate::classify`].
    pub category: Category,
    /// Why this space can be had back, if it can. Set by
    /// [`crate::classify`]; inherited by everything beneath.
    pub reclaim: Option<Reclaim>,
}

impl Facts {
    /// A directory with nothing counted yet.
    pub const fn directory() -> Self {
        Self {
            kind: NodeKind::Directory,
            bytes: 0,
            files: 0,
            dirs: 1,
            inode: None,
            unread: Unread::None,
            modified: 0,
            category: Category::Other,
            reclaim: None,
        }
    }

    /// A leaf entry of `bytes`.
    pub fn entry(kind: NodeKind, bytes: u64) -> Self {
        Self {
            kind,
            bytes,
            files: u64::from(kind == NodeKind::File),
            dirs: 0,
            ..Self::directory()
        }
    }

    /// Some entries here or below could not be read; totals are incomplete.
    pub const fn read_error(&self) -> bool {
        !matches!(self.unread, Unread::None)
    }

    /// The value a treemap should weight this node by.
    pub const fn value(&self, metric: Metric) -> u64 {
        match metric {
            Metric::Bytes => self.bytes,
            Metric::Files => self.files,
        }
    }
}

/// Where reading failed for a node, if anywhere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Unread {
    #[default]
    None,
    /// Something beneath failed; this node's own reading did not.
    Below,
    /// This node's own reading failed: its listing, or an entry in it,
    /// and perhaps something beneath too.
    Own,
}

impl Unread {
    /// [`Self::Own`] when `failed`.
    pub const fn own(failed: bool) -> Self {
        if failed { Self::Own } else { Self::None }
    }
}

/// Which side table a node's [`Extra`] points into, in its top three bits.
///
/// Tags `1..=4` name the allocation tables of [`records`]; `5` names a leaf's
/// stored sharing (used only in tests); `6` names a node holding both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Extra(u32);

impl Extra {
    const NONE: Self = Self(0);
    const SHIFT: u32 = 29;
    const SHARING: u32 = 5;
    const BOTH: u32 = 6;

    fn new(tag: u32, index: usize) -> Self {
        let index = u32::try_from(index)
            .ok()
            .filter(|index| *index < 1 << Self::SHIFT)
            .expect("fewer than half a billion side records");
        Self((tag << Self::SHIFT) | index)
    }

    const fn tag(self) -> u32 {
        self.0 >> Self::SHIFT
    }

    const fn index(self) -> usize {
        (self.0 & ((1 << Self::SHIFT) - 1)) as usize
    }
}

/// Packed metadata bits in [`DirSlot::meta`].
const DIR_LEN_BITS: u32 = 10;
const DIR_LEN_MASK: u32 = (1 << DIR_LEN_BITS) - 1;
const DIR_LEN_OVERFLOW: u32 = DIR_LEN_MASK;

const LEAF_LEN_SHIFT: u32 = 10;
const LEAF_LEN_BITS: u32 = 11;
const LEAF_LEN_MASK: u32 = (1 << LEAF_LEN_BITS) - 1;
const LEAF_LEN_OVERFLOW: u32 = LEAF_LEN_MASK;

const UNREAD_SHIFT: u32 = 21;
const UNREAD_MASK: u32 = 0x3;

const CAT_SHIFT: u32 = 23;
const CAT_MASK: u32 = 0xF;

const RECLAIM_SHIFT: u32 = 27;
const RECLAIM_MASK: u32 = 0x7;

const SHARING_SHIFT: u32 = 30;
const SHARING_NONE: u32 = 0;
const SHARING_ALL: u32 = 1;
const SHARING_TABLE: u32 = 2;

/// One directory as stored: 28 bytes.
///
/// Only directories live in this vector (~14 % of a disk's nodes). Direct
/// leaves live in packed byte blocks addressed by `leaf_loc`.
#[derive(Clone, Copy, Debug)]
struct DirSlot {
    name: DirNameRef,
    bytes: CompactBytes,
    /// Low 16 bits: `files` (`u16::MAX` signals `Store::large_files`).
    /// High 16 bits: `dirs` (`u16::MAX` signals `Store::large_dirs`).
    files_dirs: u32,
    /// `CompactTime::OVERFLOW` signals an entry in `Store::large_modified`.
    modified: CompactTime,
    /// Index of the first child directory in `Store::dirs`; 0 when none.
    first_dir: u32,
    /// Packed leaf block in `Store::leaves`; unused when `leaf_len == 0`.
    leaf_loc: BlockLoc,
    /// Bit-packed `dir_len`, `leaf_len`, `unread`, `category`, `reclaim` and
    /// inline `sharing_mode`.
    meta: u32,
}

const _: () = assert!(size_of::<DirSlot>() == 28);

// SAFETY: `DirSlot` consists of seven `u32`-layout fields (28 bytes total,
// alignment 4) with zero padding and all bytes initialized.
#[allow(unsafe_code, reason = "DirSlot is 28 bytes with zero padding")]
unsafe impl SpillPod for DirSlot {
    fn write_all_initialized(
        slice: &[Self],
        file: &mut std::fs::File,
    ) -> std::io::Result<()> {
        // SAFETY: size assertion above guarantees zero padding.
        unsafe { write_zero_pad_pod(slice, file) }
    }
}

const FILES_LO_OVERFLOW: u32 = u16::MAX as u32;
const DIRS_LO_OVERFLOW: u32 = u16::MAX as u32;

impl DirSlot {
    fn new(
        name: DirNameRef,
        facts: &Facts,
        first_dir: u32,
        dir_len: u32,
        leaf_loc: BlockLoc,
        leaf_len: u32,
        large_bytes: &mut Vec<u64>,
    ) -> Self {
        let bytes = CompactBytes::encode(facts.bytes, large_bytes);
        Self::with_bytes(
            name, facts, bytes, first_dir, dir_len, leaf_loc, leaf_len,
        )
    }

    fn with_bytes(
        name: DirNameRef,
        facts: &Facts,
        bytes: CompactBytes,
        first_dir: u32,
        dir_len: u32,
        leaf_loc: BlockLoc,
        leaf_len: u32,
    ) -> Self {
        let files_lo = u16::try_from(facts.files).unwrap_or(u16::MAX);
        let dirs_lo = u16::try_from(facts.dirs).unwrap_or(u16::MAX);
        let files_dirs = u32::from(files_lo) | (u32::from(dirs_lo) << 16);
        let modified = CompactTime::try_inline(facts.modified)
            .unwrap_or(CompactTime::from_raw(CompactTime::OVERFLOW));
        let mut slot = Self {
            name,
            bytes,
            files_dirs,
            modified,
            first_dir,
            leaf_loc,
            meta: 0,
        };
        slot.set_dir_len_raw(dir_len.min(DIR_LEN_OVERFLOW));
        slot.set_leaf_len_raw(leaf_len.min(LEAF_LEN_OVERFLOW));
        slot.set_unread(facts.unread);
        slot.set_category(facts.category);
        slot.set_reclaim(facts.reclaim);
        slot
    }

    #[inline]
    const fn files_raw(self) -> u32 {
        self.files_dirs & 0xFFFF
    }

    #[inline]
    const fn set_files_raw(&mut self, v: u32) {
        self.files_dirs = (self.files_dirs & !0xFFFF) | (v & 0xFFFF);
    }

    #[inline]
    const fn dirs_raw(self) -> u32 {
        self.files_dirs >> 16
    }

    #[inline]
    const fn set_dirs_raw(&mut self, v: u32) {
        self.files_dirs = (self.files_dirs & 0xFFFF) | ((v & 0xFFFF) << 16);
    }

    #[inline]
    const fn dir_len_raw(self) -> u32 {
        self.meta & DIR_LEN_MASK
    }

    #[inline]
    const fn set_dir_len_raw(&mut self, v: u32) {
        self.meta = (self.meta & !DIR_LEN_MASK) | (v & DIR_LEN_MASK);
    }

    #[inline]
    const fn leaf_len_raw(self) -> u32 {
        (self.meta >> LEAF_LEN_SHIFT) & LEAF_LEN_MASK
    }

    #[inline]
    const fn set_leaf_len_raw(&mut self, v: u32) {
        self.meta = (self.meta & !(LEAF_LEN_MASK << LEAF_LEN_SHIFT))
            | ((v & LEAF_LEN_MASK) << LEAF_LEN_SHIFT);
    }

    #[inline]
    const fn unread(self) -> Unread {
        decode_unread(((self.meta >> UNREAD_SHIFT) & UNREAD_MASK) as u8)
    }

    #[inline]
    const fn set_unread(&mut self, unread: Unread) {
        let bits = encode_unread(unread) as u32;
        self.meta = (self.meta & !(UNREAD_MASK << UNREAD_SHIFT))
            | (bits << UNREAD_SHIFT);
    }

    #[inline]
    const fn category(self) -> Category {
        decode_category(((self.meta >> CAT_SHIFT) & CAT_MASK) as u8)
    }

    #[inline]
    const fn set_category(&mut self, category: Category) {
        let bits = encode_category(category) as u32;
        self.meta =
            (self.meta & !(CAT_MASK << CAT_SHIFT)) | (bits << CAT_SHIFT);
    }

    #[inline]
    const fn reclaim(self) -> Option<Reclaim> {
        decode_reclaim(((self.meta >> RECLAIM_SHIFT) & RECLAIM_MASK) as u8)
    }

    #[inline]
    const fn set_reclaim(&mut self, reclaim: Option<Reclaim>) {
        let bits = encode_reclaim(reclaim) as u32;
        self.meta = (self.meta & !(RECLAIM_MASK << RECLAIM_SHIFT))
            | (bits << RECLAIM_SHIFT);
    }

    #[inline]
    const fn sharing_mode(self) -> u32 {
        self.meta >> SHARING_SHIFT
    }

    #[inline]
    const fn set_sharing_mode(&mut self, mode: u32) {
        self.meta = (self.meta & !(0x3 << SHARING_SHIFT))
            | ((mode & 0x3) << SHARING_SHIFT);
    }

    #[inline]
    const fn parent_class(self) -> ParentClass {
        ParentClass {
            category: self.category(),
            reclaim: self.reclaim(),
        }
    }
}

/// Tree-wide ordering for merging a directory's child dirs and packed leaves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ChildOrder {
    /// Leaves first, then subdirectories (produced by `scan` and `mft`).
    #[default]
    LeavesThenDirs,
    /// Two-way merge by `(Metric::Bytes desc, name asc)`.
    ByBytes,
    /// Two-way merge by `(Metric::Files desc, name asc)`.
    ByFiles,
}

impl ChildOrder {
    const fn for_metric(metric: Metric) -> Self {
        match metric {
            Metric::Bytes => Self::ByBytes,
            Metric::Files => Self::ByFiles,
        }
    }

    const fn metric(self) -> Option<Metric> {
        match self {
            Self::ByBytes => Some(Metric::Bytes),
            Self::ByFiles => Some(Metric::Files),
            Self::LeavesThenDirs => None,
        }
    }
}

/// Explicit child position for directories whose dirs and leaves are
/// interleaved outside the tree-wide [`ChildOrder`] (for example `Draft`
/// fixtures before `aggregate`, or after a custom `sort_children_by`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildPos {
    Dir(u32),
    Leaf(u32),
}

/// Adaptive index from directory index to [`SharingRef`] for directories with
/// `SHARING_TABLE` mode (`NONE` and `ALL_SHARED` take zero bytes here).
#[derive(Default)]
enum DirSharings {
    #[default]
    Empty,
    /// Sorted by `dir_idx` when fewer than half of directories use the table.
    Sparse(Buf<SparseSharingEntry>),
    /// Dense parallel vector when at least half of directories use the table.
    Dense(Buf<SharingRef>),
}

impl Clone for DirSharings {
    fn clone(&self) -> Self {
        match self {
            Self::Empty => Self::Empty,
            Self::Sparse(entries) => Self::Sparse(entries.par_clone()),
            Self::Dense(refs) => Self::Dense(refs.par_clone()),
        }
    }
}

#[cfg(test)]
thread_local! {
    static DIR_SHARING_SHIFTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static LEAF_SHARING_DECODES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static LAZY_LEAF_SORTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl DirSharings {
    fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Sparse(v) => v.is_empty(),
            Self::Dense(v) => v.is_empty(),
        }
    }

    fn get(&self, dir_idx: u32) -> SharingRef {
        match self {
            Self::Empty => SharingRef::NONE,
            Self::Sparse(entries) => entries
                .binary_search_by_key(&dir_idx, |entry| entry.dir_idx)
                .map_or(SharingRef::NONE, |pos| entries[pos].sharing),
            Self::Dense(refs) => refs
                .get(dir_idx as usize)
                .copied()
                .unwrap_or(SharingRef::NONE),
        }
    }

    fn set(&mut self, dir_idx: u32, r: SharingRef, dir_count: usize) {
        match self {
            Self::Empty => {
                if !r.is_none() {
                    *self = Self::Sparse(Buf::from(vec![SparseSharingEntry {
                        dir_idx,
                        sharing: r,
                    }]));
                }
            }
            Self::Sparse(entries) => {
                match entries
                    .binary_search_by_key(&dir_idx, |entry| entry.dir_idx)
                {
                    Ok(pos) => {
                        if r.is_none() {
                            entries.make_mut_vec().remove(pos);
                        } else {
                            entries.make_mut_slice()[pos].sharing = r;
                        }
                    }
                    Err(pos) if !r.is_none() => {
                        #[cfg(test)]
                        DIR_SHARING_SHIFTS.set(
                            DIR_SHARING_SHIFTS.get()
                                + (entries.len() - pos) as u64,
                        );
                        let vec = entries.make_mut_vec();
                        vec.insert(
                            pos,
                            SparseSharingEntry {
                                dir_idx,
                                sharing: r,
                            },
                        );
                        if vec.len() * 2 >= dir_count && dir_count >= 1024 {
                            let mut dense =
                                Buf::filled(SharingRef::NONE, dir_count);
                            let dst = dense.make_mut_slice();
                            for &entry in vec.iter() {
                                dst[entry.dir_idx as usize] = entry.sharing;
                            }
                            *self = Self::Dense(dense);
                        }
                    }
                    Err(_) => {}
                }
            }
            Self::Dense(refs) => {
                if refs.len() < dir_count {
                    let missing = dir_count - refs.len();
                    refs.reserve_quarter(missing);
                    for _ in 0..missing {
                        refs.push(SharingRef::NONE);
                    }
                }
                refs.make_mut_slice()[dir_idx as usize] = r;
            }
        }
    }

    fn remap_relayout(&mut self, target: &[u32], reached: u32) {
        match self {
            Self::Empty => {}
            Self::Sparse(entries) => {
                let mut next = Vec::with_capacity(entries.len());
                for &entry in entries.as_slice() {
                    let new_id = target[entry.dir_idx as usize];
                    if new_id < reached && !entry.sharing.is_none() {
                        next.push(SparseSharingEntry {
                            dir_idx: new_id,
                            sharing: entry.sharing,
                        });
                    }
                }
                next.sort_unstable_by_key(|entry| entry.dir_idx);
                *entries = Buf::from(next);
            }
            Self::Dense(refs) => {
                let mut next = Buf::filled(SharingRef::NONE, reached as usize);
                let dst = next.make_mut_slice();
                for (old_id, &r) in refs.as_slice().iter().enumerate() {
                    let new_id = target[old_id];
                    if new_id < reached {
                        dst[new_id as usize] = r;
                    }
                }
                *refs = next;
            }
        }
    }

    fn remap_perms(
        &mut self,
        perms: &[(u32, Vec<usize>)],
        moved: &FxHashMap<u32, u32>,
    ) {
        match self {
            Self::Empty => {}
            Self::Sparse(entries) => {
                let slice = entries.make_mut_slice();
                for entry in slice.iter_mut() {
                    if let Some(&new_id) = moved.get(&entry.dir_idx) {
                        entry.dir_idx = new_id;
                    }
                }
                slice.sort_unstable_by_key(|entry| entry.dir_idx);
            }
            Self::Dense(refs) => {
                let refs = refs.make_mut_slice();
                for (first_dir, order) in perms {
                    let slice = &mut refs[*first_dir as usize
                        ..*first_dir as usize + order.len()];
                    let sorted: Vec<SharingRef> =
                        order.iter().map(|&i| slice[i]).collect();
                    slice.copy_from_slice(&sorted);
                }
            }
        }
    }

    fn bytes(&self) -> (usize, usize) {
        match self {
            Self::Empty => (0, 0),
            Self::Sparse(v) => (
                v.len() * size_of::<SparseSharingEntry>(),
                v.capacity() * size_of::<SparseSharingEntry>(),
            ),
            Self::Dense(v) => (
                v.len() * size_of::<SharingRef>(),
                v.capacity() * size_of::<SharingRef>(),
            ),
        }
    }

    fn spilled_bytes(&self) -> u64 {
        match self {
            Self::Empty => 0,
            Self::Sparse(v) => v.spilled_bytes(),
            Self::Dense(v) => v.spilled_bytes(),
        }
    }

    const fn stage2_parts_mut<'a>(
        &'a mut self,
        empty_sparse: &'a mut Buf<SparseSharingEntry>,
        empty_dense: &'a mut Buf<SharingRef>,
    ) -> (&'a mut Buf<SparseSharingEntry>, &'a mut Buf<SharingRef>) {
        match self {
            Self::Empty => (empty_sparse, empty_dense),
            Self::Sparse(entries) => (entries, empty_dense),
            Self::Dense(refs) => (empty_sparse, refs),
        }
    }
}

/// Everything a tree owns.
#[derive(Default)]
struct Store {
    dirs: Buf<DirSlot>,
    leaves: ChunkedBytes,
    names: NameDict,
    allocations: Records,
    sharings: SharingTable,
    /// Adaptive sparse/dense index from `dir_idx` to [`SharingRef`] when any
    /// directory has a non-inline sharing summary (`SHARING_TABLE`).
    dir_sharings: DirSharings,
    /// Rare directories carrying an allocation (only followed directory
    /// symlinks, or a solo-leaf tree's root).
    dir_allocs: FxHashMap<u32, Extra>,
    /// Rare nodes carrying both an allocation and a stored sharing.
    both: Vec<(Allocation, Sharing)>,
    /// Rare overflow `u64` byte counts for [`CompactBytes`].
    large_bytes: Vec<u64>,
    /// Rare directories with `files >= u16::MAX`.
    large_files: FxHashMap<u32, u64>,
    /// Rare directories with `dirs >= u16::MAX`.
    large_dirs: FxHashMap<u32, u32>,
    /// Rare directories with `modified < 0` or `>= u32::MAX`.
    large_modified: FxHashMap<u32, i64>,
    /// Rare directories with `>= 1023` direct subdirectories.
    wide_dirs: FxHashMap<u32, u32>,
    /// Rare directories with `>= 2047` direct leaves.
    wide_leaves: FxHashMap<u32, u32>,
    /// Explicit interleaved child orders; empty on aggregated trees.
    custom_order: FxHashMap<u32, Vec<ChildPos>>,
    order: ChildOrder,
    /// True only when every directory's `bytes` reflects an up-to-date
    /// `aggregate_compact` pass with no subsequent byte mutations, allowing
    /// `sharing::refresh` to derive plain direct-leaf bytes in O(1).
    totals_fresh: bool,
    root: u32,
    /// Kind of the root node (Directory in all normal trees; File/Symlink/Other
    /// for a 1-node tree whose root is a leaf).
    root_kind: NodeKind,
    /// Inode of a 1-node leaf-root tree, if set.
    root_inode: Option<(u64, NonZeroU64)>,
    spill: SpillState,
    /// Single-directory cache of lazily sorted leaf indices after
    /// `reorder_compact`, avoiding repeated full-block decodes and sorts on
    /// consecutive `Children::get` and file-list page renders.
    lazy_leaf_cache: Mutex<Option<LazyLeafCache>>,
}

struct LazyLeafCache {
    dir_idx: u32,
    metric: Metric,
    order: Arc<[u32]>,
}

impl Clone for Store {
    fn clone(&self) -> Self {
        let ((dirs, leaves), (names, (allocations, sharings))) = rayon::join(
            || rayon::join(|| self.dirs.par_clone(), || self.leaves.clone()),
            || {
                rayon::join(
                    || self.names.clone(),
                    || {
                        rayon::join(
                            || self.allocations.par_copy(),
                            || self.sharings.clone(),
                        )
                    },
                )
            },
        );
        Self {
            dirs,
            leaves,
            names,
            allocations,
            sharings,
            dir_sharings: self.dir_sharings.clone(),
            dir_allocs: self.dir_allocs.clone(),
            both: self.both.clone(),
            large_bytes: self.large_bytes.clone(),
            large_files: self.large_files.clone(),
            large_dirs: self.large_dirs.clone(),
            large_modified: self.large_modified.clone(),
            wide_dirs: self.wide_dirs.clone(),
            wide_leaves: self.wide_leaves.clone(),
            custom_order: self.custom_order.clone(),
            order: self.order,
            totals_fresh: self.totals_fresh,
            root: self.root,
            root_kind: self.root_kind,
            root_inode: self.root_inode,
            spill: self.spill.clone(),
            lazy_leaf_cache: Mutex::new(None),
        }
    }
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("dirs", &self.dirs.len())
            .finish_non_exhaustive()
    }
}

/// A copy of one buffer, written by every worker.
pub(super) fn copied<T: Copy + Send + Sync>(source: &[T]) -> Vec<T> {
    let mut copy = Vec::with_capacity(source.len());
    copy.par_extend(source.par_iter().copied());
    copy
}

/// Move directories to their destinations without another directory buffer.
fn permute(dirs: &mut [DirSlot], target: &mut [u32], base: u32) {
    if dirs.len() <= 16 * 1024 {
        for index in 0..dirs.len() {
            while target[index] as usize != base as usize + index {
                let to = (target[index] - base) as usize;
                dirs.swap(index, to);
                target.swap(index, to);
            }
        }
        return;
    }
    let mid = dirs.len() / 2;
    let boundary = base + Store::index(mid);
    let mut left = 0;
    let mut right = dirs.len();
    loop {
        while left < mid && target[left] < boundary {
            left += 1;
        }
        while right > mid && target[right - 1] >= boundary {
            right -= 1;
        }
        if left == mid {
            break;
        }
        debug_assert!(right > mid);
        right -= 1;
        dirs.swap(left, right);
        target.swap(left, right);
        left += 1;
    }
    let (left_dirs, right_dirs) = dirs.split_at_mut(mid);
    let (left_targets, right_targets) = target.split_at_mut(mid);
    rayon::join(
        || permute(left_dirs, left_targets, base),
        || permute(right_dirs, right_targets, boundary),
    );
}

fn remap_map<V>(map: &mut FxHashMap<u32, V>, target: &[u32], reached: u32) {
    if map.is_empty() {
        return;
    }
    let old = std::mem::take(map);
    for (id, value) in old {
        if let Some(&new_id) = target.get(id as usize)
            && new_id < reached
        {
            map.insert(new_id, value);
        }
    }
}

impl Store {
    fn clear_lazy_leaf_cache(&mut self) {
        *self
            .lazy_leaf_cache
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Commit the parallel pass's sibling permutations before placing leaf
    /// blocks. Workers recorded both repacks and overflows under the old IDs.
    fn apply_child_order(
        &mut self,
        perms: Mutex<Vec<(u32, Vec<usize>)>>,
        updates: Mutex<Vec<(u32, Vec<u8>)>>,
    ) -> FxHashMap<u32, u32> {
        self.clear_lazy_leaf_cache();
        let perms = perms.into_inner().unwrap_or_else(PoisonError::into_inner);
        let moved = build_perm_map(&perms);
        if !moved.is_empty() {
            remap_sparse(&mut self.dir_allocs, &moved);
            remap_sparse(&mut self.large_files, &moved);
            remap_sparse(&mut self.large_dirs, &moved);
            remap_sparse(&mut self.large_modified, &moved);
            remap_sparse(&mut self.wide_dirs, &moved);
            remap_sparse(&mut self.wide_leaves, &moved);
            self.dir_sharings.remap_perms(&perms, &moved);
        }
        let repacked =
            updates.into_inner().unwrap_or_else(PoisonError::into_inner);
        for (dir_idx, bytes) in repacked {
            let dir_idx = moved.get(&dir_idx).copied().unwrap_or(dir_idx);
            self.replace_leaf_block(dir_idx, &bytes);
        }
        moved
    }

    fn replace_leaf_block(&mut self, dir_idx: u32, bytes: &[u8]) {
        self.clear_lazy_leaf_cache();
        let slot = &mut self.dirs.make_mut_slice()[dir_idx as usize];
        slot.leaf_loc = self.leaves.replace(slot.leaf_loc, bytes);
    }

    fn repack_leaves(
        &mut self,
        dir_idx: u32,
        leaves: &[(OwnedName, Facts, Extra)],
        sorted_flags: u8,
    ) {
        let slot = &self.dirs[dir_idx as usize];
        let records = leaves.iter().map(|(name, facts, extra)| LeafRecord {
            name: name.as_encoded(),
            facts: *facts,
            extra: *extra,
        });
        let mut bytes =
            Vec::with_capacity(self.leaves.get(slot.leaf_loc).len());
        encode_block_iter(
            records,
            slot.parent_class(),
            sorted_flags,
            &mut bytes,
        );
        self.replace_leaf_block(dir_idx, &bytes);
    }

    fn index(len: usize) -> u32 {
        u32::try_from(len).expect("fewer than four billion directories")
    }

    #[inline]
    fn dir_len(&self, dir_idx: u32, slot: &DirSlot) -> u32 {
        let raw = slot.dir_len_raw();
        if raw == DIR_LEN_OVERFLOW {
            self.wide_dirs[&dir_idx]
        } else {
            raw
        }
    }

    #[inline]
    fn leaf_len(&self, dir_idx: u32, slot: &DirSlot) -> u32 {
        let raw = slot.leaf_len_raw();
        if raw == LEAF_LEN_OVERFLOW {
            self.wide_leaves[&dir_idx]
        } else {
            raw
        }
    }

    #[inline]
    fn dir_bytes(&self, slot: &DirSlot) -> u64 {
        slot.bytes.decode(&self.large_bytes)
    }

    #[inline]
    fn dir_files(&self, dir_idx: u32, slot: &DirSlot) -> u64 {
        let raw = slot.files_raw();
        if raw == FILES_LO_OVERFLOW {
            self.large_files
                .get(&dir_idx)
                .copied()
                .unwrap_or_else(|| u64::from(u16::MAX))
        } else {
            u64::from(raw)
        }
    }

    #[inline]
    fn dir_dirs(&self, dir_idx: u32, slot: &DirSlot) -> u32 {
        let raw = slot.dirs_raw();
        if raw == DIRS_LO_OVERFLOW {
            self.large_dirs
                .get(&dir_idx)
                .copied()
                .unwrap_or_else(|| u32::from(u16::MAX))
        } else {
            raw
        }
    }

    #[inline]
    fn dir_modified(&self, dir_idx: u32, slot: &DirSlot) -> i64 {
        if slot.modified.is_overflow() {
            self.large_modified[&dir_idx]
        } else {
            i64::from(slot.modified.raw())
        }
    }

    #[inline]
    fn dir_facts(&self, dir_idx: u32) -> Facts {
        let slot = &self.dirs[dir_idx as usize];
        let is_root = dir_idx == self.root;
        Facts {
            kind: if is_root {
                self.root_kind
            } else {
                NodeKind::Directory
            },
            bytes: self.dir_bytes(slot),
            files: self.dir_files(dir_idx, slot),
            dirs: self.dir_dirs(dir_idx, slot),
            inode: if is_root { self.root_inode } else { None },
            unread: slot.unread(),
            modified: self.dir_modified(dir_idx, slot),
            category: slot.category(),
            reclaim: slot.reclaim(),
        }
    }

    fn write_dir_facts(&mut self, dir_idx: u32, facts: Facts) {
        self.totals_fresh = false;
        if dir_idx == self.root {
            self.root_kind = facts.kind;
            self.root_inode = facts.inode;
        }
        let old_parent = self.dirs[dir_idx as usize].parent_class();
        let slot = &mut self.dirs.make_mut_slice()[dir_idx as usize];
        slot.bytes = CompactBytes::replace(
            slot.bytes,
            facts.bytes,
            &mut self.large_bytes,
        );
        if let Ok(files) = u16::try_from(facts.files)
            && files != u16::MAX
        {
            if slot.files_raw() == FILES_LO_OVERFLOW {
                self.large_files.remove(&dir_idx);
            }
            slot.set_files_raw(u32::from(files));
        } else {
            slot.set_files_raw(FILES_LO_OVERFLOW);
            self.large_files.insert(dir_idx, facts.files);
        }
        if let Ok(dirs) = u16::try_from(facts.dirs)
            && dirs != u16::MAX
        {
            if slot.dirs_raw() == DIRS_LO_OVERFLOW {
                self.large_dirs.remove(&dir_idx);
            }
            slot.set_dirs_raw(u32::from(dirs));
        } else {
            slot.set_dirs_raw(DIRS_LO_OVERFLOW);
            self.large_dirs.insert(dir_idx, facts.dirs);
        }
        if let Some(compact) = CompactTime::try_inline(facts.modified) {
            if slot.modified.is_overflow() {
                self.large_modified.remove(&dir_idx);
            }
            slot.modified = compact;
        } else {
            slot.modified = CompactTime::from_raw(CompactTime::OVERFLOW);
            self.large_modified.insert(dir_idx, facts.modified);
        }
        slot.set_unread(facts.unread);
        slot.set_category(facts.category);
        slot.set_reclaim(facts.reclaim);
        let new_parent = slot.parent_class();
        if new_parent != old_parent {
            let slot_copy = *slot;
            let llen = self.leaf_len(dir_idx, &slot_copy);
            if llen > 0 {
                let raw = self.leaves.get(slot_copy.leaf_loc);
                let sorted_flags = BlockHeader::parse(raw).flags
                    & (BLOCK_SORTED_BYTES | BLOCK_SORTED_FILES);
                let mut cursor = LeafCursor::new(raw, llen, old_parent);
                let mut decoded: Vec<(OwnedName, Facts, Extra)> =
                    Vec::with_capacity(llen as usize);
                while let Some((_, rec)) = cursor.next_leaf() {
                    decoded.push((
                        OwnedName::from_encoded(rec.name),
                        rec.facts,
                        rec.extra,
                    ));
                }
                self.repack_leaves(dir_idx, &decoded, sorted_flags);
            }
        }
    }

    #[inline]
    fn dir_name(&self, dir_idx: u32) -> &str {
        self.names.get_dir(self.dirs[dir_idx as usize].name)
    }

    fn dir_node(&self, dir_idx: u32) -> Node<'_> {
        let extra = self
            .dir_allocs
            .get(&dir_idx)
            .copied()
            .unwrap_or(Extra::NONE);
        Node {
            store: self,
            id: NodeId::dir(dir_idx),
            facts: self.dir_facts(dir_idx),
            name: self.dir_name(dir_idx),
            extra,
        }
    }

    fn leaf_node<'t>(
        &'t self,
        dir_idx: u32,
        leaf_idx: u32,
        rec: LeafRecord<'t>,
    ) -> Node<'t> {
        Node {
            store: self,
            id: NodeId::leaf(dir_idx, leaf_idx),
            facts: rec.facts,
            name: rec.name.as_str(&self.names),
            extra: rec.extra,
        }
    }

    fn leaf_cursor(&self, dir_idx: u32) -> LeafCursor<'_> {
        let slot = &self.dirs[dir_idx as usize];
        let leaf_len = self.leaf_len(dir_idx, slot);
        if leaf_len == 0 {
            return LeafCursor::new(&[], 0, slot.parent_class());
        }
        let block = self.leaves.get(slot.leaf_loc);
        LeafCursor::new(block, leaf_len, slot.parent_class())
    }

    fn leaf_at(&self, dir_idx: u32, leaf_idx: u32) -> Option<Node<'_>> {
        let slot = &self.dirs[dir_idx as usize];
        let leaf_len = self.leaf_len(dir_idx, slot);
        if leaf_idx >= leaf_len {
            return None;
        }
        let block = self.leaves.get(slot.leaf_loc);
        let rec =
            LeafCursor::get_at(block, leaf_len, slot.parent_class(), leaf_idx)?;
        Some(self.leaf_node(dir_idx, leaf_idx, rec))
    }

    fn allocation(&self, extra: Extra, facts: &Facts) -> Option<Allocation> {
        match extra.tag() {
            Extra::BOTH => Some(self.both[extra.index()].0),
            tag => self.allocations.get(tag, extra.index(), facts),
        }
    }

    fn dir_sharing(&self, dir_idx: u32, facts: &Facts) -> Option<Sharing> {
        let slot = &self.dirs[dir_idx as usize];
        match slot.sharing_mode() {
            SHARING_ALL => Some(all_shared_summary(facts.files, facts.bytes)),
            SHARING_TABLE => {
                let r = self.dir_sharings.get(dir_idx);
                self.sharings.get(r, facts.bytes)
            }
            _ => None,
        }
    }

    fn leaf_sharing(&self, extra: Extra, _bytes: u64) -> Option<Sharing> {
        match extra.tag() {
            Extra::SHARING | Extra::BOTH => Some(self.both[extra.index()].1),
            _ => None,
        }
    }

    fn set_dir_sharing(&mut self, dir_idx: u32, sharing: Option<Sharing>) {
        let facts = self.dir_facts(dir_idx);
        let mode = self.dirs[dir_idx as usize].sharing_mode();
        let dir_count = self.dirs.len();
        match sharing {
            None => {
                if mode == SHARING_TABLE {
                    self.dir_sharings.set(dir_idx, SharingRef::NONE, dir_count);
                }
                self.dirs.make_mut_slice()[dir_idx as usize]
                    .set_sharing_mode(SHARING_NONE);
            }
            Some(value) => {
                if is_all_shared(&value, facts.files, facts.bytes) {
                    if mode == SHARING_TABLE {
                        self.dir_sharings.set(
                            dir_idx,
                            SharingRef::NONE,
                            dir_count,
                        );
                    }
                    self.dirs.make_mut_slice()[dir_idx as usize]
                        .set_sharing_mode(SHARING_ALL);
                    return;
                }
                let existing = self.dir_sharings.get(dir_idx);
                let r = if existing.is_none() {
                    self.sharings.push(value, facts.bytes)
                } else {
                    self.sharings.replace(existing, value, facts.bytes)
                };
                self.dir_sharings.set(dir_idx, r, dir_count);
                self.dirs.make_mut_slice()[dir_idx as usize]
                    .set_sharing_mode(SHARING_TABLE);
            }
        }
    }

    fn set_leaf_sharing(
        &mut self,
        dir_idx: u32,
        leaf_idx: u32,
        sharing: Option<Sharing>,
    ) {
        let slot = self.dirs[dir_idx as usize];
        let leaf_len = self.leaf_len(dir_idx, &slot);
        let parent = slot.parent_class();
        let old_block = self.leaves.get(slot.leaf_loc);
        let sorted_flags = BlockHeader::parse(old_block).flags
            & (BLOCK_SORTED_BYTES | BLOCK_SORTED_FILES);
        let mut decoded: Vec<(OwnedName, Facts, Extra)> =
            Vec::with_capacity(leaf_len as usize);
        let mut cursor = LeafCursor::new(old_block, leaf_len, parent);
        while let Some((_, rec)) = cursor.next_leaf() {
            #[cfg(test)]
            LEAF_SHARING_DECODES.set(LEAF_SHARING_DECODES.get() + 1);
            decoded.push((
                OwnedName::from_encoded(rec.name),
                rec.facts,
                rec.extra,
            ));
        }
        let (_, facts, extra) = &mut decoded[leaf_idx as usize];
        let current = *extra;
        let index = current.index();
        *extra = match (current.tag(), sharing) {
            (Extra::SHARING | Extra::BOTH, Some(value)) => {
                self.both[index].1 = value;
                current
            }
            (tag, Some(value)) if records::holds(tag) => {
                let alloc = self
                    .allocations
                    .get(tag, index, facts)
                    .expect("allocation record");
                self.both.push((alloc, value));
                Extra::new(Extra::BOTH, self.both.len() - 1)
            }
            (Extra::BOTH, None) => {
                let alloc = self.both[index].0;
                let (tag, idx) = self.allocations.push(alloc, facts);
                Extra::new(tag, idx)
            }
            (Extra::SHARING, None) => Extra::NONE,
            (_, None) => current,
            (_, Some(value)) => {
                let dummy = Allocation {
                    bytes: 0,
                    identity: None,
                    links: 0,
                    followed: false,
                    clone: None,
                };
                self.both.push((dummy, value));
                Extra::new(Extra::SHARING, self.both.len() - 1)
            }
        };
        self.repack_leaves(dir_idx, &decoded, sorted_flags);
    }

    /// Clear stored sharing from multiple leaves in one directory in a single
    /// `O(leaf_len)` decode/encode pass.
    fn clear_leaf_sharings_batch(
        &mut self,
        dir_idx: u32,
        leaf_indices: &[u32],
    ) {
        if leaf_indices.is_empty() {
            return;
        }
        let slot = self.dirs[dir_idx as usize];
        let leaf_len = self.leaf_len(dir_idx, &slot);
        if leaf_len == 0 {
            return;
        }
        let parent = slot.parent_class();
        let old_block = self.leaves.get(slot.leaf_loc);
        let sorted_flags = BlockHeader::parse(old_block).flags
            & (BLOCK_SORTED_BYTES | BLOCK_SORTED_FILES);
        let mut decoded: Vec<(OwnedName, Facts, Extra)> =
            Vec::with_capacity(leaf_len as usize);
        let mut cursor = LeafCursor::new(old_block, leaf_len, parent);
        while let Some((_, rec)) = cursor.next_leaf() {
            #[cfg(test)]
            LEAF_SHARING_DECODES.set(LEAF_SHARING_DECODES.get() + 1);
            decoded.push((
                OwnedName::from_encoded(rec.name),
                rec.facts,
                rec.extra,
            ));
        }
        let mut changed = false;
        for &leaf_idx in leaf_indices {
            let Some((_, facts, extra)) = decoded.get_mut(leaf_idx as usize)
            else {
                continue;
            };
            let current = *extra;
            match current.tag() {
                Extra::BOTH => {
                    let alloc = self.both[current.index()].0;
                    let (tag, idx) = self.allocations.push(alloc, facts);
                    *extra = Extra::new(tag, idx);
                    changed = true;
                }
                Extra::SHARING => {
                    *extra = Extra::NONE;
                    changed = true;
                }
                _ => {}
            }
        }
        if !changed {
            return;
        }
        self.repack_leaves(dir_idx, &decoded, sorted_flags);
    }

    /// Reorder `self.dirs` in place so every subtree's directories are one
    /// contiguous run, with the root at index 0. Unreachable directories are
    /// dropped. Leaf blocks never move.
    fn relayout(&mut self) {
        self.clear_lazy_leaf_cache();
        let len = self.dirs.len();
        let mut target_buf = Buf::filled(u32::MAX, len);
        let target = target_buf.make_mut_slice();
        target[self.root as usize] = 0;
        let mut next: u32 = 1;
        let mut stack: Vec<(u32, u32)> = Vec::new();
        let mut place = |dir_idx: u32,
                         dirs: &[DirSlot],
                         wide_dirs: &FxHashMap<u32, u32>,
                         target: &mut [u32],
                         stack: &mut Vec<(u32, u32)>| {
            let slot = &dirs[dir_idx as usize];
            let dlen = if slot.dir_len_raw() == DIR_LEN_OVERFLOW {
                wide_dirs[&dir_idx]
            } else {
                slot.dir_len_raw()
            };
            if dlen > 0 {
                for offset in 0..dlen {
                    target[(slot.first_dir + offset) as usize] = next + offset;
                }
                next += dlen;
                stack.push((slot.first_dir, slot.first_dir + dlen));
            }
        };
        place(self.root, &self.dirs, &self.wide_dirs, target, &mut stack);
        while let Some((child, end)) = stack.pop() {
            let mut found = None;
            for idx in child..end {
                if self.dirs[idx as usize].dir_len_raw() > 0 {
                    found = Some(idx);
                    break;
                }
            }
            if let Some(idx) = found {
                let after = idx + 1;
                if after < end {
                    stack.push((after, end));
                }
                place(idx, &self.dirs, &self.wide_dirs, target, &mut stack);
            }
        }
        let reached = next;
        for slot in target.iter_mut() {
            if *slot == u32::MAX {
                *slot = next;
                next += 1;
            }
        }
        // Remap sparse directory-keyed maps before mutating `target` in permute.
        remap_map(&mut self.dir_allocs, target, reached);
        remap_map(&mut self.large_files, target, reached);
        remap_map(&mut self.large_dirs, target, reached);
        remap_map(&mut self.large_modified, target, reached);
        remap_map(&mut self.wide_dirs, target, reached);
        remap_map(&mut self.wide_leaves, target, reached);
        remap_map(&mut self.custom_order, target, reached);
        self.dir_sharings.remap_relayout(target, reached);
        for slot in self.dirs.make_mut_slice() {
            if slot.dir_len_raw() > 0 {
                slot.first_dir = target[slot.first_dir as usize];
            }
        }
        permute(self.dirs.make_mut_slice(), target, 0);
        drop(target_buf);
        self.dirs.truncate(reached as usize);
        if self.dirs.capacity() - self.dirs.len() > 64 * 1024 {
            self.dirs.shrink_to_fit();
        }
        self.root = 0;
    }

    fn bytes(&self) -> StorageBytes {
        let (leaves_used, leaves_cap) = self.leaves.bytes();
        let (names_used, names_cap) = self.names.bytes();
        let (alloc_used, alloc_cap) = self.allocations.bytes();
        let (share_used, share_cap) = self.sharings.bytes();
        let (dir_sh_used, dir_sh_cap) = self.dir_sharings.bytes();
        let sparse_used = dir_sh_used
            + self.both.len() * size_of::<(Allocation, Sharing)>()
            + self.large_bytes.len() * size_of::<u64>();
        let sparse_cap = dir_sh_cap
            + self.both.capacity() * size_of::<(Allocation, Sharing)>()
            + self.large_bytes.capacity() * size_of::<u64>()
            + self.dir_allocs.capacity() * 16
            + self.large_files.capacity() * 16
            + self.large_dirs.capacity() * 12
            + self.large_modified.capacity() * 16
            + self.wide_dirs.capacity() * 12
            + self.wide_leaves.capacity() * 12
            + self.custom_order.capacity() * 32;
        StorageBytes {
            used: self.dirs.len() * size_of::<DirSlot>()
                + leaves_used
                + names_used
                + alloc_used
                + share_used
                + sparse_used,
            reserved: self.dirs.capacity() * size_of::<DirSlot>()
                + leaves_cap
                + names_cap
                + alloc_cap
                + share_cap
                + sparse_cap,
        }
    }
}

/// Owned name buffer used only when decoding and repacking a single directory's
/// leaves (mutation, hardlink deduplication, or re-sorting).
enum OwnedName {
    Dict(u32),
    Inline(Box<str>),
}

impl OwnedName {
    fn from_encoded(name: EncodedName<'_>) -> Self {
        match name {
            EncodedName::Dict(id) => Self::Dict(id),
            EncodedName::Inline(text) => Self::Inline(text.into()),
        }
    }

    fn as_encoded(&self) -> EncodedName<'_> {
        match self {
            Self::Dict(id) => EncodedName::Dict(*id),
            Self::Inline(text) => EncodedName::Inline(text),
        }
    }

    fn as_str<'a>(&'a self, dict: &'a NameDict) -> &'a str {
        match self {
            Self::Dict(id) => dict.get_dict(*id),
            Self::Inline(text) => text,
        }
    }
}

/// What a tree's buffers hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageBytes {
    /// Bytes holding directories, packed leaf blocks, names and side records.
    pub used: usize,
    /// Bytes the buffers have room for.
    pub reserved: usize,
}

/// One entry in a scanned tree, read through the tree that holds it.
/// Its facts read through `Deref`.
#[derive(Clone, Copy)]
pub struct Node<'t> {
    store: &'t Store,
    id: NodeId,
    facts: Facts,
    name: &'t str,
    extra: Extra,
}

impl Deref for Node<'_> {
    type Target = Facts;

    fn deref(&self) -> &Facts {
        &self.facts
    }
}

impl<'t> Node<'t> {
    pub const fn facts(&self) -> &Facts {
        &self.facts
    }

    pub const fn name(self) -> &'t str {
        self.name
    }

    /// Children, ordered by [`crate::tree::Metric`] value, descending.
    pub fn children(self) -> Children<'t> {
        if !self.id.is_dir() || !self.facts.kind.is_dir() {
            return Children::empty(self.store);
        }
        let dir_idx = self.id.dir_index();
        let slot = &self.store.dirs[dir_idx as usize];
        let dir_len = self.store.dir_len(dir_idx, slot);
        let leaf_len = self.store.leaf_len(dir_idx, slot);
        Children {
            store: self.store,
            dir_idx,
            first_dir: slot.first_dir,
            dir_len,
            leaf_len,
        }
    }

    /// Direct child subdirectories only, in their stored order.
    pub(crate) fn child_dirs(
        self,
    ) -> impl ExactSizeIterator<Item = Node<'t>> + 't {
        let (first, len) = if self.id.is_dir() && self.facts.kind.is_dir() {
            let dir_idx = self.id.dir_index();
            let slot = &self.store.dirs[dir_idx as usize];
            (slot.first_dir, self.store.dir_len(dir_idx, slot))
        } else {
            (0, 0)
        };
        let store = self.store;
        (first..first + len).map(move |idx| store.dir_node(idx))
    }

    /// Direct leaves of this directory only, decoded sequentially with zero
    /// allocation.
    pub(crate) fn direct_leaves(self) -> DirectLeaves<'t> {
        if !self.id.is_dir() || !self.facts.kind.is_dir() {
            return DirectLeaves {
                store: self.store,
                dir_idx: 0,
                cursor: LeafCursor::new(&[], 0, ParentClass::DEFAULT),
            };
        }
        let dir_idx = self.id.dir_index();
        DirectLeaves {
            store: self.store,
            dir_idx,
            cursor: self.store.leaf_cursor(dir_idx),
        }
    }

    /// Whether this directory's direct leaf block has no allocations and no
    /// leaf-level sharing records, allowing `sharing::refresh` to fold all
    /// direct leaves in O(1) from directory totals when totals are fresh.
    pub(crate) fn leaves_are_plain(self) -> bool {
        if !self.store.totals_fresh
            || !self.id.is_dir()
            || !self.facts.kind.is_dir()
        {
            return false;
        }
        let dir_idx = self.id.dir_index();
        let slot = &self.store.dirs[dir_idx as usize];
        let leaf_len = self.store.leaf_len(dir_idx, slot);
        if leaf_len == 0 {
            return true;
        }
        let header = BlockHeader::parse(self.store.leaves.get(slot.leaf_loc));
        header.flags & (BLOCK_HAS_EXTRA | BLOCK_HAS_LEAF_SHARING) == 0
    }

    /// What sharing reads of this file's blocks, made up from the record its
    /// tree keeps and the node's own facts.
    pub fn allocation(self) -> Option<Allocation> {
        self.store.allocation(self.extra, &self.facts)
    }

    /// Derived clone figures, sparse: see [`Node::sharing`].
    pub fn stored_sharing(self) -> Option<Sharing> {
        if self.id.is_dir() {
            self.store.dir_sharing(self.id.dir_index(), &self.facts)
        } else {
            self.store.leaf_sharing(self.extra, self.facts.bytes)
        }
    }

    /// Unique identifier for this node within its tree, valid until the tree
    /// is mutated.
    pub const fn id(self) -> NodeId {
        self.id
    }

    fn is_root(self) -> bool {
        self.id == NodeId::dir(self.store.root)
    }
}

impl fmt::Debug for Node<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Node")
            .field("name", &self.name())
            .field("facts", self.facts())
            .field("allocation", &self.allocation())
            .field("sharing", &self.stored_sharing())
            .field("children", &self.children())
            .finish()
    }
}

/// Sequential zero-allocation iterator over a directory's direct leaves.
pub(crate) struct DirectLeaves<'t> {
    store: &'t Store,
    dir_idx: u32,
    cursor: LeafCursor<'t>,
}

impl<'t> Iterator for DirectLeaves<'t> {
    type Item = Node<'t>;

    #[inline]
    fn next(&mut self) -> Option<Node<'t>> {
        let (leaf_idx, rec) = self.cursor.next_leaf()?;
        Some(self.store.leaf_node(self.dir_idx, leaf_idx, rec))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.cursor.remaining();
        (rem, Some(rem))
    }
}

impl ExactSizeIterator for DirectLeaves<'_> {}

/// A directory's children: its subdirectories and direct leaves in order.
#[derive(Clone, Copy)]
pub struct Children<'t> {
    store: &'t Store,
    dir_idx: u32,
    first_dir: u32,
    dir_len: u32,
    leaf_len: u32,
}

impl<'t> Children<'t> {
    const fn empty(store: &'t Store) -> Self {
        Self {
            store,
            dir_idx: 0,
            first_dir: 0,
            dir_len: 0,
            leaf_len: 0,
        }
    }

    pub const fn len(self) -> usize {
        self.dir_len as usize + self.leaf_len as usize
    }

    pub const fn is_empty(self) -> bool {
        self.dir_len == 0 && self.leaf_len == 0
    }

    fn leaves_sorted_for(self, metric: Metric) -> bool {
        if self.leaf_len <= 1 {
            return true;
        }
        let needed_flag = leaves::sorted_flag(metric);
        let slot = &self.store.dirs[self.dir_idx as usize];
        BlockHeader::parse(self.store.leaves.get(slot.leaf_loc)).flags
            & needed_flag
            != 0
    }

    fn sorted_leaves(self, metric: Metric) -> Vec<Node<'t>> {
        #[cfg(test)]
        LAZY_LEAF_SORTS.set(LAZY_LEAF_SORTS.get() + 1);
        let mut leaves = Vec::with_capacity(self.leaf_len as usize);
        let mut cursor = self.store.leaf_cursor(self.dir_idx);
        while let Some((idx, rec)) = cursor.next_leaf() {
            leaves.push(self.store.leaf_node(self.dir_idx, idx, rec));
        }
        leaves.sort_unstable_by(|left, right| {
            compare_leaf_order(
                metric,
                left.value(metric),
                left.name(),
                left.bytes,
                right.value(metric),
                right.name(),
                right.bytes,
            )
            .then_with(|| left.id().cmp(&right.id()))
        });
        leaves
    }

    fn cached_leaf_order(self, metric: Metric) -> Option<Arc<[u32]>> {
        let guard = lock_mu(&self.store.lazy_leaf_cache);
        guard.as_ref().and_then(|cache| {
            (cache.dir_idx == self.dir_idx && cache.metric == metric)
                .then(|| Arc::clone(&cache.order))
        })
    }

    fn sorted_leaves_and_cache(self, metric: Metric) -> Vec<Node<'t>> {
        let leaves = self.sorted_leaves(metric);
        let order: Arc<[u32]> = leaves
            .iter()
            .map(|node| node.id().leaf_index())
            .collect::<Vec<_>>()
            .into();
        *lock_mu(&self.store.lazy_leaf_cache) = Some(LazyLeafCache {
            dir_idx: self.dir_idx,
            metric,
            order,
        });
        leaves
    }

    /// Fetch the visible page of children for `range`, optionally filtered and
    /// reordered through `indices`, returning `(child_index, node)` pairs.
    ///
    /// When the directory's leaf block is lazily ordered for the active metric
    /// (after [`crate::tree::reorder`]), this reuses the per-store cached leaf
    /// order or sorts the directory's leaves at most once for the entire page.
    pub fn collect_page(
        self,
        range: std::ops::Range<usize>,
        indices: Option<&[usize]>,
    ) -> Vec<(usize, Node<'t>)> {
        let custom = self.store.custom_order.contains_key(&self.dir_idx);
        let lazy_metric = (!custom && self.leaf_len > 0)
            .then(|| self.store.order.metric())
            .flatten()
            .filter(|&metric| !self.leaves_sorted_for(metric));

        if let Some(entries) = indices {
            let start = range.start.min(entries.len());
            let end = range.end.min(entries.len());
            let page = &entries[start..end];
            if page.is_empty() {
                return Vec::new();
            }
            if let Some(metric) = lazy_metric {
                if let Some(order) = self.cached_leaf_order(metric) {
                    if self.dir_len > 0 && page.len() > 1 {
                        let depth_probes =
                            (u32::BITS - self.dir_len.leading_zeros()).max(1)
                                as usize;
                        let estimated_decodes = page
                            .len()
                            .saturating_mul(depth_probes)
                            .saturating_mul((SKIP_STRIDE / 2) as usize);
                        if estimated_decodes >= self.leaf_len as usize {
                            let mut raw =
                                Vec::with_capacity(self.leaf_len as usize);
                            let mut cursor =
                                self.store.leaf_cursor(self.dir_idx);
                            while let Some((idx, rec)) = cursor.next_leaf() {
                                raw.push(self.store.leaf_node(
                                    self.dir_idx,
                                    idx,
                                    rec,
                                ));
                            }
                            return page
                                .iter()
                                .filter_map(|&index| {
                                    (index < self.len())
                                        .then(|| {
                                            self.merged_get_by(
                                                index,
                                                metric,
                                                order.len(),
                                                |j| raw[order[j] as usize],
                                            )
                                        })
                                        .flatten()
                                        .map(|node| (index, node))
                                })
                                .collect();
                        }
                    }
                    return page
                        .iter()
                        .filter_map(|&index| {
                            self.lazy_get_with_order(index, metric, &order)
                                .map(|node| (index, node))
                        })
                        .collect();
                }
                let sorted = self.sorted_leaves_and_cache(metric);
                return page
                    .iter()
                    .filter_map(|&index| {
                        self.lazy_get_with_slice(index, metric, &sorted)
                            .map(|node| (index, node))
                    })
                    .collect();
            }
            return page
                .iter()
                .filter_map(|&index| self.get(index).map(|node| (index, node)))
                .collect();
        }

        let start = range.start.min(self.len());
        let end = range.end.min(self.len());
        if start >= end {
            return Vec::new();
        }
        if let Some(metric) = lazy_metric {
            if let Some(order) = self.cached_leaf_order(metric) {
                if self.dir_len == 0 {
                    return (start..end)
                        .filter_map(|index| {
                            self.store
                                .leaf_at(self.dir_idx, order[index])
                                .map(|node| (index, node))
                        })
                        .collect();
                }
                return self.merge_range_by(
                    start,
                    end,
                    metric,
                    order.len(),
                    |j| {
                        self.store
                            .leaf_at(self.dir_idx, order[j])
                            .expect("cached leaf index in bounds")
                    },
                );
            }
            let sorted = self.sorted_leaves_and_cache(metric);
            if self.dir_len == 0 {
                return (start..end)
                    .map(|index| (index, sorted[index]))
                    .collect();
            }
            return self.merge_range_by(
                start,
                end,
                metric,
                sorted.len(),
                |j| sorted[j],
            );
        }
        // Sorted mixed directory (`ByBytes` / `ByFiles` with sorted leaf block):
        // stream forward in one pass rather than calling `get(i)` in a loop
        // (which is O(k^2) below `SKIP_STRIDE` and re-seeks per row above it).
        if !custom
            && self.dir_len > 0
            && self.leaf_len > 0
            && let Some(metric) = self.store.order.metric()
        {
            if start < SKIP_STRIDE as usize {
                return self
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(end - start)
                    .collect();
            }
            let dir_len = self.dir_len as usize;
            let leaf_len = self.leaf_len as usize;
            let (mut di, mut li) =
                self.merge_split_by(start, metric, leaf_len, |j| {
                    self.store
                        .leaf_at(self.dir_idx, j as u32)
                        .expect("leaf index in bounds")
                });
            let slot = &self.store.dirs[self.dir_idx as usize];
            let mut cursor = LeafCursor::seek(
                self.store.leaves.get(slot.leaf_loc),
                self.leaf_len,
                slot.parent_class(),
                li as u32,
            );
            let mut cur_dir = (di < dir_len)
                .then(|| self.store.dir_node(self.first_dir + di as u32));
            let mut cur_leaf = cursor
                .next_leaf()
                .map(|(idx, rec)| self.store.leaf_node(self.dir_idx, idx, rec));
            let mut out = Vec::with_capacity(end - start);
            for index in start..end {
                let take_dir = match (cur_dir, cur_leaf) {
                    (Some(d), Some(l)) => {
                        compare_metric(
                            d.value(metric),
                            d.name(),
                            l.value(metric),
                            l.name(),
                        ) != Ordering::Greater
                    }
                    (Some(_), None) => true,
                    (None, Some(_)) => false,
                    (None, None) => break,
                };
                if take_dir {
                    let d = cur_dir.expect("cur_dir present");
                    out.push((index, d));
                    di += 1;
                    cur_dir = (di < dir_len).then(|| {
                        self.store.dir_node(self.first_dir + di as u32)
                    });
                } else {
                    let l = cur_leaf.expect("cur_leaf present");
                    out.push((index, l));
                    li += 1;
                    cur_leaf = (li < leaf_len)
                        .then(|| {
                            cursor.next_leaf().map(|(idx, rec)| {
                                self.store.leaf_node(self.dir_idx, idx, rec)
                            })
                        })
                        .flatten();
                }
            }
            return out;
        }
        (start..end)
            .filter_map(|index| self.get(index).map(|node| (index, node)))
            .collect()
    }

    fn lazy_get_with_order(
        self,
        index: usize,
        metric: Metric,
        order: &[u32],
    ) -> Option<Node<'t>> {
        if index >= self.len() {
            return None;
        }
        if self.dir_len == 0 {
            return self.store.leaf_at(self.dir_idx, order[index]);
        }
        self.merged_get_by(index, metric, order.len(), |j| {
            self.store
                .leaf_at(self.dir_idx, order[j])
                .expect("cached leaf index in bounds")
        })
    }

    fn lazy_get_with_slice(
        self,
        index: usize,
        metric: Metric,
        leaves: &[Node<'t>],
    ) -> Option<Node<'t>> {
        if index >= self.len() {
            return None;
        }
        if self.dir_len == 0 {
            return leaves.get(index).copied();
        }
        self.merged_get_by(index, metric, leaves.len(), |j| leaves[j])
    }

    pub fn get(self, index: usize) -> Option<Node<'t>> {
        if index >= self.len() {
            return None;
        }
        // Fast O(1) path when the directory holds only subdirectories.
        if self.leaf_len == 0 {
            return Some(self.store.dir_node(self.first_dir + index as u32));
        }
        if let Some(custom) = self.store.custom_order.get(&self.dir_idx) {
            return match custom[index] {
                ChildPos::Dir(i) => {
                    Some(self.store.dir_node(self.first_dir + i))
                }
                ChildPos::Leaf(i) => self.store.leaf_at(self.dir_idx, i),
            };
        }
        if self.dir_len == 0 {
            if let Some(metric) = self.store.order.metric()
                && !self.leaves_sorted_for(metric)
            {
                if let Some(order) = self.cached_leaf_order(metric) {
                    return self.store.leaf_at(self.dir_idx, order[index]);
                }
                let sorted = self.sorted_leaves_and_cache(metric);
                return sorted.get(index).copied();
            }
            return self.store.leaf_at(self.dir_idx, index as u32);
        }
        match self.store.order {
            ChildOrder::LeavesThenDirs => {
                if index < self.leaf_len as usize {
                    self.store.leaf_at(self.dir_idx, index as u32)
                } else {
                    Some(self.store.dir_node(
                        self.first_dir + (index as u32 - self.leaf_len),
                    ))
                }
            }
            ChildOrder::ByBytes | ChildOrder::ByFiles => {
                let metric = self
                    .store
                    .order
                    .metric()
                    .expect("ordered merge has metric");
                if !self.leaves_sorted_for(metric) {
                    if let Some(order) = self.cached_leaf_order(metric) {
                        return self.lazy_get_with_order(index, metric, &order);
                    }
                    let sorted = self.sorted_leaves_and_cache(metric);
                    return self.lazy_get_with_slice(index, metric, &sorted);
                }
                if self.leaf_len <= SKIP_STRIDE || index < SKIP_STRIDE as usize
                {
                    return self.iter().nth(index);
                }
                self.merged_get(index, metric)
            }
        }
    }

    /// Binary search for the `(dir_pos, leaf_pos)` split such that the first
    /// `index` children in the two-way merge of sorted subdirectories and
    /// `leaves` consist of `dirs[..dir_pos]` and `leaves[..leaf_pos]`.
    fn merge_split_by(
        self,
        index: usize,
        metric: Metric,
        leaf_len: usize,
        mut leaf_at: impl FnMut(usize) -> Node<'t>,
    ) -> (usize, usize) {
        let dir_len = self.dir_len as usize;
        let mut lo = index.saturating_sub(leaf_len);
        let mut hi = index.min(dir_len);
        let dir_before_leaf = |d: Node<'t>, l: Node<'t>| {
            compare_metric(d.value(metric), d.name(), l.value(metric), l.name())
                != Ordering::Greater
        };
        while lo <= hi {
            let i = lo + (hi - lo) / 2;
            let j = index - i;
            if i < hi && j > 0 {
                let d = self.store.dir_node(self.first_dir + i as u32);
                if dir_before_leaf(d, leaf_at(j - 1)) {
                    lo = i + 1;
                    continue;
                }
            }
            if i > lo && j < leaf_len {
                let d = self.store.dir_node(self.first_dir + (i - 1) as u32);
                if !dir_before_leaf(d, leaf_at(j)) {
                    hi = i - 1;
                    continue;
                }
            }
            return (i, j);
        }
        (lo, index - lo)
    }

    fn merged_get_by(
        self,
        index: usize,
        metric: Metric,
        leaf_len: usize,
        mut leaf_at: impl FnMut(usize) -> Node<'t>,
    ) -> Option<Node<'t>> {
        let dir_len = self.dir_len as usize;
        let (i, j) = self.merge_split_by(index, metric, leaf_len, &mut leaf_at);
        if i == dir_len {
            return (j < leaf_len).then(|| leaf_at(j));
        }
        if j == leaf_len {
            return Some(self.store.dir_node(self.first_dir + i as u32));
        }
        let d = self.store.dir_node(self.first_dir + i as u32);
        let l = leaf_at(j);
        let dir_first = compare_metric(
            d.value(metric),
            d.name(),
            l.value(metric),
            l.name(),
        ) != Ordering::Greater;
        Some(if dir_first { d } else { l })
    }

    fn merge_range_by(
        self,
        start: usize,
        end: usize,
        metric: Metric,
        leaf_len: usize,
        mut leaf_at: impl FnMut(usize) -> Node<'t>,
    ) -> Vec<(usize, Node<'t>)> {
        let dir_len = self.dir_len as usize;
        let (mut di, mut li) =
            self.merge_split_by(start, metric, leaf_len, &mut leaf_at);
        let mut cur_dir = (di < dir_len)
            .then(|| self.store.dir_node(self.first_dir + di as u32));
        let mut cur_leaf = (li < leaf_len).then(|| leaf_at(li));
        let mut out = Vec::with_capacity(end - start);
        for index in start..end {
            let take_dir = match (cur_dir, cur_leaf) {
                (Some(d), Some(l)) => {
                    compare_metric(
                        d.value(metric),
                        d.name(),
                        l.value(metric),
                        l.name(),
                    ) != Ordering::Greater
                }
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            if take_dir {
                let d = cur_dir.expect("cur_dir present");
                out.push((index, d));
                di += 1;
                cur_dir = (di < dir_len)
                    .then(|| self.store.dir_node(self.first_dir + di as u32));
            } else {
                let l = cur_leaf.expect("cur_leaf present");
                out.push((index, l));
                li += 1;
                cur_leaf = (li < leaf_len).then(|| leaf_at(li));
            }
        }
        out
    }

    /// Binary search for the `index`-th child in the two-way merge of sorted
    /// subdirectories and sorted packed leaves, using skip checkpoints for
    /// `O(log(min(dir_len, leaf_len)))` seeks.
    fn merged_get(self, index: usize, metric: Metric) -> Option<Node<'t>> {
        let dir_len = self.dir_len as usize;
        let leaf_len = self.leaf_len as usize;
        let mut lo = index.saturating_sub(leaf_len);
        let mut hi = index.min(dir_len);
        let dir_before_leaf = |d: Node<'t>, l: Node<'t>| {
            compare_metric(d.value(metric), d.name(), l.value(metric), l.name())
                != Ordering::Greater
        };
        while lo <= hi {
            let i = lo + (hi - lo) / 2;
            let j = index - i;
            if i < hi && j > 0 {
                let d = self.store.dir_node(self.first_dir + i as u32);
                let l = self.store.leaf_at(self.dir_idx, (j - 1) as u32)?;
                if dir_before_leaf(d, l) {
                    lo = i + 1;
                    continue;
                }
            }
            if i > lo && j < leaf_len {
                let d = self.store.dir_node(self.first_dir + (i - 1) as u32);
                let l = self.store.leaf_at(self.dir_idx, j as u32)?;
                if !dir_before_leaf(d, l) {
                    hi = i - 1;
                    continue;
                }
            }
            if i == dir_len {
                return self.store.leaf_at(self.dir_idx, j as u32);
            }
            if j == leaf_len {
                return Some(self.store.dir_node(self.first_dir + i as u32));
            }
            let d = self.store.dir_node(self.first_dir + i as u32);
            let l = self.store.leaf_at(self.dir_idx, j as u32)?;
            return Some(if dir_before_leaf(d, l) { d } else { l });
        }
        None
    }

    /// The child at `index`, which must exist.
    pub fn at(self, index: usize) -> Node<'t> {
        self.get(index).expect("child index in bounds")
    }

    pub fn iter(self) -> Iter<'t> {
        if self.is_empty() {
            return Iter {
                store: self.store,
                inner: IterInner::DirsOnly { start: 0, end: 0 },
            };
        }
        if self.leaf_len == 0 {
            return Iter {
                store: self.store,
                inner: IterInner::DirsOnly {
                    start: self.first_dir,
                    end: self.first_dir + self.dir_len,
                },
            };
        }
        if let Some(custom) = self.store.custom_order.get(&self.dir_idx) {
            let mut leaves = Vec::with_capacity(self.leaf_len as usize);
            let mut cursor = self.store.leaf_cursor(self.dir_idx);
            while let Some((idx, rec)) = cursor.next_leaf() {
                leaves.push(self.store.leaf_node(self.dir_idx, idx, rec));
            }
            let items: Vec<Node<'t>> = custom
                .iter()
                .map(|&pos| match pos {
                    ChildPos::Dir(i) => self.store.dir_node(self.first_dir + i),
                    ChildPos::Leaf(i) => leaves[i as usize],
                })
                .collect();
            return Iter {
                store: self.store,
                inner: IterInner::Materialized {
                    items,
                    front: 0,
                    back: custom.len(),
                },
            };
        }
        if self.dir_len == 0 {
            if let Some(metric) = self.store.order.metric()
                && !self.leaves_sorted_for(metric)
            {
                let items = self.sorted_leaves(metric);
                let len = items.len();
                return Iter {
                    store: self.store,
                    inner: IterInner::Materialized {
                        items,
                        front: 0,
                        back: len,
                    },
                };
            }
            return Iter {
                store: self.store,
                inner: IterInner::LeavesOnly {
                    dir_idx: self.dir_idx,
                    cursor: self.store.leaf_cursor(self.dir_idx),
                },
            };
        }
        match self.store.order {
            ChildOrder::LeavesThenDirs => Iter {
                store: self.store,
                inner: IterInner::LeavesThenDirs {
                    dir_idx: self.dir_idx,
                    cursor: self.store.leaf_cursor(self.dir_idx),
                    dir_next: self.first_dir,
                    dir_end: self.first_dir + self.dir_len,
                },
            },
            ChildOrder::ByBytes | ChildOrder::ByFiles => {
                let metric = self
                    .store
                    .order
                    .metric()
                    .expect("ordered merge has metric");
                if !self.leaves_sorted_for(metric) {
                    let leaves = self.sorted_leaves(metric);
                    return Iter {
                        store: self.store,
                        inner: IterInner::MergedSortedLeaves {
                            metric,
                            dir_next: self.first_dir + 1,
                            dir_end: self.first_dir + self.dir_len,
                            next_dir: Some(self.store.dir_node(self.first_dir)),
                            leaves,
                            leaf_next: 0,
                        },
                    };
                }
                let mut cursor = self.store.leaf_cursor(self.dir_idx);
                let next_leaf = cursor.next_leaf().map(|(idx, rec)| {
                    self.store.leaf_node(self.dir_idx, idx, rec)
                });
                let next_dir = Some(self.store.dir_node(self.first_dir));
                Iter {
                    store: self.store,
                    inner: IterInner::Merged {
                        dir_idx: self.dir_idx,
                        metric,
                        dir_next: self.first_dir + 1,
                        dir_end: self.first_dir + self.dir_len,
                        next_dir,
                        cursor,
                        next_leaf,
                    },
                }
            }
        }
    }

    pub fn par_iter(self) -> impl IndexedParallelIterator<Item = Node<'t>> {
        let items: Vec<Node<'t>> = self.iter().collect();
        items.into_par_iter()
    }
}

impl<'t> IntoIterator for Children<'t> {
    type Item = Node<'t>;
    type IntoIter = Iter<'t>;

    fn into_iter(self) -> Iter<'t> {
        self.iter()
    }
}

impl fmt::Debug for Children<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

#[derive(Clone)]
enum IterInner<'t> {
    DirsOnly {
        start: u32,
        end: u32,
    },
    LeavesOnly {
        dir_idx: u32,
        cursor: LeafCursor<'t>,
    },
    LeavesThenDirs {
        dir_idx: u32,
        cursor: LeafCursor<'t>,
        dir_next: u32,
        dir_end: u32,
    },
    Merged {
        dir_idx: u32,
        metric: Metric,
        dir_next: u32,
        dir_end: u32,
        next_dir: Option<Node<'t>>,
        cursor: LeafCursor<'t>,
        next_leaf: Option<Node<'t>>,
    },
    MergedSortedLeaves {
        metric: Metric,
        dir_next: u32,
        dir_end: u32,
        next_dir: Option<Node<'t>>,
        leaves: Vec<Node<'t>>,
        leaf_next: usize,
    },
    Materialized {
        items: Vec<Node<'t>>,
        front: usize,
        back: usize,
    },
}

/// The children of one directory, in order.
#[derive(Clone)]
pub struct Iter<'t> {
    store: &'t Store,
    inner: IterInner<'t>,
}

impl fmt::Debug for Iter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Iter")
            .field("remaining", &self.len())
            .finish()
    }
}

#[inline]
fn compare_metric(
    left_val: u64,
    left_name: &str,
    right_val: u64,
    right_name: &str,
) -> Ordering {
    right_val
        .cmp(&left_val)
        .then_with(|| left_name.cmp(right_name))
}

#[inline]
fn compare_leaf_order(
    metric: Metric,
    left_val: u64,
    left_name: &str,
    left_bytes: u64,
    right_val: u64,
    right_name: &str,
    right_bytes: u64,
) -> Ordering {
    compare_metric(left_val, left_name, right_val, right_name).then_with(|| {
        if metric == Metric::Files {
            right_bytes.cmp(&left_bytes)
        } else {
            Ordering::Equal
        }
    })
}

impl<'t> Iter<'t> {
    fn materialize(&mut self) {
        if matches!(
            self.inner,
            IterInner::DirsOnly { .. } | IterInner::Materialized { .. }
        ) {
            return;
        }
        let items: Vec<Node<'t>> = self.by_ref().collect();
        let len = items.len();
        self.inner = IterInner::Materialized {
            items,
            front: 0,
            back: len,
        };
    }
}

impl<'t> Iterator for Iter<'t> {
    type Item = Node<'t>;

    #[inline]
    fn next(&mut self) -> Option<Node<'t>> {
        match &mut self.inner {
            IterInner::DirsOnly { start, end } => {
                if *start >= *end {
                    return None;
                }
                let id = *start;
                *start += 1;
                Some(self.store.dir_node(id))
            }
            IterInner::LeavesOnly { dir_idx, cursor } => {
                let (idx, rec) = cursor.next_leaf()?;
                Some(self.store.leaf_node(*dir_idx, idx, rec))
            }
            IterInner::LeavesThenDirs {
                dir_idx,
                cursor,
                dir_next,
                dir_end,
            } => {
                if let Some((idx, rec)) = cursor.next_leaf() {
                    return Some(self.store.leaf_node(*dir_idx, idx, rec));
                }
                if *dir_next < *dir_end {
                    let id = *dir_next;
                    *dir_next += 1;
                    return Some(self.store.dir_node(id));
                }
                None
            }
            IterInner::Merged {
                dir_idx,
                metric,
                dir_next,
                dir_end,
                next_dir,
                cursor,
                next_leaf,
            } => {
                let take_dir = match (*next_dir, *next_leaf) {
                    (Some(d), Some(l)) => {
                        compare_metric(
                            d.value(*metric),
                            d.name(),
                            l.value(*metric),
                            l.name(),
                        ) != Ordering::Greater
                    }
                    (Some(_), None) => true,
                    (None, Some(_)) => false,
                    (None, None) => return None,
                };
                if take_dir {
                    let out = next_dir.take();
                    if *dir_next < *dir_end {
                        *next_dir = Some(self.store.dir_node(*dir_next));
                        *dir_next += 1;
                    }
                    out
                } else {
                    let out = next_leaf.take();
                    if let Some((idx, rec)) = cursor.next_leaf() {
                        *next_leaf =
                            Some(self.store.leaf_node(*dir_idx, idx, rec));
                    }
                    out
                }
            }
            IterInner::MergedSortedLeaves {
                metric,
                dir_next,
                dir_end,
                next_dir,
                leaves,
                leaf_next,
            } => {
                let cur_leaf = leaves.get(*leaf_next).copied();
                let take_dir = match (*next_dir, cur_leaf) {
                    (Some(d), Some(l)) => {
                        compare_metric(
                            d.value(*metric),
                            d.name(),
                            l.value(*metric),
                            l.name(),
                        ) != Ordering::Greater
                    }
                    (Some(_), None) => true,
                    (None, Some(_)) => false,
                    (None, None) => return None,
                };
                if take_dir {
                    let out = next_dir.take();
                    if *dir_next < *dir_end {
                        *next_dir = Some(self.store.dir_node(*dir_next));
                        *dir_next += 1;
                    }
                    out
                } else {
                    *leaf_next += 1;
                    cur_leaf
                }
            }
            IterInner::Materialized { items, front, back } => {
                if *front >= *back {
                    return None;
                }
                let item = items[*front];
                *front += 1;
                Some(item)
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = match &self.inner {
            IterInner::DirsOnly { start, end } => (*end - *start) as usize,
            IterInner::LeavesOnly { cursor, .. } => cursor.remaining(),
            IterInner::LeavesThenDirs {
                cursor,
                dir_next,
                dir_end,
                ..
            } => cursor.remaining() + (*dir_end - *dir_next) as usize,
            IterInner::Merged {
                dir_next,
                dir_end,
                next_dir,
                cursor,
                next_leaf,
                ..
            } => {
                (*dir_end - *dir_next) as usize
                    + usize::from(next_dir.is_some())
                    + cursor.remaining()
                    + usize::from(next_leaf.is_some())
            }
            IterInner::MergedSortedLeaves {
                dir_next,
                dir_end,
                next_dir,
                leaves,
                leaf_next,
                ..
            } => {
                (*dir_end - *dir_next) as usize
                    + usize::from(next_dir.is_some())
                    + leaves.len().saturating_sub(*leaf_next)
            }
            IterInner::Materialized { front, back, .. } => *back - *front,
        };
        (len, Some(len))
    }
}

impl DoubleEndedIterator for Iter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            IterInner::DirsOnly { start, end } => {
                if *start >= *end {
                    return None;
                }
                *end -= 1;
                Some(self.store.dir_node(*end))
            }
            IterInner::Materialized { items, front, back } => {
                if *front >= *back {
                    return None;
                }
                *back -= 1;
                Some(items[*back])
            }
            _ => {
                self.materialize();
                self.next_back()
            }
        }
    }
}

impl ExactSizeIterator for Iter<'_> {}

impl std::iter::FusedIterator for Iter<'_> {}

/// What a sort of one directory's children compares.
#[derive(Clone, Copy, Debug)]
pub struct Sibling<'a> {
    facts: &'a Facts,
    pub name: &'a str,
}

impl Deref for Sibling<'_> {
    type Target = Facts;

    fn deref(&self) -> &Facts {
        self.facts
    }
}

/// Owned or reborrowed cached [`Facts`] for [`NodeMut`], so mutations through
/// [`NodeMut::reborrow`] stay synchronized with the outer handle.
#[derive(Debug)]
enum CachedFacts<'t> {
    Owned {
        facts: Facts,
        dirty: bool,
    },
    Borrowed {
        facts: &'t mut Facts,
        dirty: &'t mut bool,
    },
}

impl CachedFacts<'_> {
    const fn facts(&self) -> &Facts {
        match self {
            Self::Owned { facts, .. } => facts,
            Self::Borrowed { facts, .. } => facts,
        }
    }

    const fn facts_mut(&mut self) -> &mut Facts {
        match self {
            Self::Owned { facts, .. } => facts,
            Self::Borrowed { facts, .. } => facts,
        }
    }

    const fn is_dirty(&self) -> bool {
        match self {
            Self::Owned { dirty, .. } => *dirty,
            Self::Borrowed { dirty, .. } => **dirty,
        }
    }

    const fn set_dirty(&mut self, value: bool) {
        match self {
            Self::Owned { dirty, .. } => *dirty = value,
            Self::Borrowed { dirty, .. } => **dirty = value,
        }
    }
}

/// Write access to one node of a tree, and through it to its subtree.
#[derive(Debug)]
pub struct NodeMut<'t> {
    store: &'t mut Store,
    id: NodeId,
    /// Cached facts of this node so `Deref` and `facts_mut` work seamlessly;
    /// flushed back into `store` on drop or before child access.
    cached: CachedFacts<'t>,
}

impl Drop for NodeMut<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

impl Deref for NodeMut<'_> {
    type Target = Facts;

    fn deref(&self) -> &Facts {
        self.cached.facts()
    }
}

impl<'t> NodeMut<'t> {
    fn new(store: &'t mut Store, id: NodeId) -> Self {
        let facts = if id.is_dir() {
            store.dir_facts(id.dir_index())
        } else {
            let dir_idx = id.dir_index();
            let target = id.leaf_index();
            store
                .leaf_at(dir_idx, target)
                .map_or_else(|| Facts::entry(NodeKind::File, 0), |n| n.facts)
        };
        Self {
            store,
            id,
            cached: CachedFacts::Owned {
                facts,
                dirty: false,
            },
        }
    }

    fn flush(&mut self) {
        if !self.cached.is_dirty() {
            return;
        }
        self.cached.set_dirty(false);
        let facts = *self.cached.facts();
        if self.id.is_dir() {
            self.store.write_dir_facts(self.id.dir_index(), facts);
        } else {
            self.store.totals_fresh = false;
            let dir_idx = self.id.dir_index();
            let target = self.id.leaf_index();
            let slot = self.store.dirs[dir_idx as usize];
            let leaf_len = self.store.leaf_len(dir_idx, &slot);
            let parent = slot.parent_class();
            let old_block = self.store.leaves.get(slot.leaf_loc);
            let mut decoded: Vec<(OwnedName, Facts, Extra)> =
                Vec::with_capacity(leaf_len as usize);
            let mut cursor = LeafCursor::new(old_block, leaf_len, parent);
            while let Some((_, rec)) = cursor.next_leaf() {
                decoded.push((
                    OwnedName::from_encoded(rec.name),
                    rec.facts,
                    rec.extra,
                ));
            }
            decoded[target as usize].1 = facts;
            self.store.repack_leaves(dir_idx, &decoded, 0);
        }
    }

    /// This node, to read.
    pub fn node(&mut self) -> Node<'_> {
        self.flush();
        if self.id.is_dir() {
            self.store.dir_node(self.id.dir_index())
        } else {
            let dir_idx = self.id.dir_index();
            let target = self.id.leaf_index();
            self.store
                .leaf_at(dir_idx, target)
                .expect("leaf index in bounds")
        }
    }

    /// Mutable access to this node's facts.
    pub const fn facts_mut(&mut self) -> &mut Facts {
        self.cached.set_dirty(true);
        self.cached.facts_mut()
    }

    /// This node again, for a shorter borrow.
    pub fn reborrow(&mut self) -> NodeMut<'_> {
        self.flush();
        let (facts, dirty) = match &mut self.cached {
            CachedFacts::Owned { facts, dirty } => (facts, dirty),
            CachedFacts::Borrowed { facts, dirty } => {
                (&mut **facts, &mut **dirty)
            }
        };
        NodeMut {
            store: self.store,
            id: self.id,
            cached: CachedFacts::Borrowed { facts, dirty },
        }
    }

    pub fn child_count(&mut self) -> usize {
        self.flush();
        self.node().children().len()
    }

    pub fn child_mut(&mut self, index: usize) -> Option<NodeMut<'_>> {
        self.flush();
        let child_id = self.node().children().get(index)?.id();
        Some(NodeMut::new(self.store, child_id))
    }

    /// Visit each child in order, one at a time.
    pub fn for_each_child_mut(&mut self, mut visit: impl FnMut(NodeMut<'_>)) {
        self.flush();
        let child_ids: Vec<NodeId> =
            self.node().children().iter().map(Node::id).collect();
        for id in child_ids {
            visit(NodeMut::new(self.store, id));
        }
    }

    /// Reorder the children in place with an arbitrary comparator.
    pub fn sort_children_by(
        &mut self,
        mut compare: impl FnMut(Sibling<'_>, Sibling<'_>) -> Ordering,
    ) {
        self.flush();
        if !self.id.is_dir() || !self.cached.facts().kind.is_dir() {
            return;
        }
        let dir_idx = self.id.dir_index();
        let slot = self.store.dirs[dir_idx as usize];
        let dir_len = self.store.dir_len(dir_idx, &slot);
        let leaf_len = self.store.leaf_len(dir_idx, &slot);
        let total = dir_len as usize + leaf_len as usize;
        if total <= 1 {
            return;
        }
        let mut entries: Vec<(ChildPos, Facts, Box<str>)> =
            Vec::with_capacity(total);
        for i in 0..dir_len {
            let child_dir = slot.first_dir + i;
            entries.push((
                ChildPos::Dir(i),
                self.store.dir_facts(child_dir),
                self.store.dir_name(child_dir).into(),
            ));
        }
        if leaf_len > 0 {
            let mut cursor = self.store.leaf_cursor(dir_idx);
            while let Some((idx, rec)) = cursor.next_leaf() {
                entries.push((
                    ChildPos::Leaf(idx),
                    rec.facts,
                    rec.name.as_str(&self.store.names).into(),
                ));
            }
        }
        entries.sort_unstable_by(|left, right| {
            compare(
                Sibling {
                    facts: &left.1,
                    name: &left.2,
                },
                Sibling {
                    facts: &right.1,
                    name: &right.2,
                },
            )
        });
        let order: Vec<ChildPos> =
            entries.into_iter().map(|(pos, _, _)| pos).collect();
        self.store.custom_order.insert(dir_idx, order);
    }

    pub fn set_sharing(&mut self, sharing: Option<Sharing>) {
        self.flush();
        if self.id.is_dir() {
            self.store.set_dir_sharing(self.id.dir_index(), sharing);
        } else {
            self.store.set_leaf_sharing(
                self.id.dir_index(),
                self.id.leaf_index(),
                sharing,
            );
        }
    }
}

/// One directory's children, as a whole-tree pass sees them: their facts and
/// names to read, and their facts and order to change.
#[derive(Debug)]
pub struct Block<'a> {
    items: &'a mut [BlockItem],
    order_changed: &'a mut bool,
}

#[derive(Debug)]
struct BlockItem {
    pos: ChildPos,
    facts: Facts,
    name: Box<str>,
    dirty: bool,
}

impl Block<'_> {
    pub const fn len(&self) -> usize {
        self.items.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The child at `index`, which must exist.
    pub fn at(&self, index: usize) -> Sibling<'_> {
        let item = &self.items[index];
        Sibling {
            facts: &item.facts,
            name: &item.name,
        }
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = Sibling<'_>> {
        self.items.iter().map(|item| Sibling {
            facts: &item.facts,
            name: &item.name,
        })
    }

    /// The facts of the child at `index`, which must exist.
    pub const fn facts_mut(&mut self, index: usize) -> &mut Facts {
        let item = &mut self.items[index];
        item.dirty = true;
        &mut item.facts
    }

    /// Every child's facts, in order.
    pub fn for_each_facts_mut(&mut self, mut visit: impl FnMut(&mut Facts)) {
        for item in self.items.iter_mut() {
            item.dirty = true;
            visit(&mut item.facts);
        }
    }

    /// Reorder the children; see [`NodeMut::sort_children_by`].
    pub fn sort_by(
        &mut self,
        mut compare: impl FnMut(Sibling<'_>, Sibling<'_>) -> Ordering,
    ) {
        self.items.sort_unstable_by(|left, right| {
            compare(
                Sibling {
                    facts: &left.facts,
                    name: &left.name,
                },
                Sibling {
                    facts: &right.facts,
                    name: &right.name,
                },
            )
        });
        *self.order_changed = true;
    }
}

/// A directory's packed direct leaves, committed to the tree's leaf arena.
#[must_use]
#[derive(Clone, Copy)]
pub struct PackedLeaves<'h> {
    loc: BlockLoc,
    len: u32,
    brand: PhantomData<fn(&'h ()) -> &'h ()>,
}

impl fmt::Debug for PackedLeaves<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackedLeaves")
            .field("len", &self.len)
            .finish()
    }
}

/// Scratch buffers reused per worker thread while packing leaves off-lock.
#[derive(Default)]
struct LeafScratch {
    encoded: Vec<u8>,
    hashes: Vec<u64>,
    interned: Vec<LeafName>,
    extras: Vec<Extra>,
    alloc_batch: Records,
}

const SCRATCH_BUDGET: usize = 64 * 1024;

thread_local! {
    static LEAF_SCRATCH: RefCell<Option<LeafScratch>> = const { RefCell::new(None) };
}

fn take_scratch() -> LeafScratch {
    LEAF_SCRATCH
        .with_borrow_mut(Option::take)
        .unwrap_or_default()
}

fn recycle_scratch(mut scratch: LeafScratch) {
    scratch.encoded.clear();
    scratch.hashes.clear();
    scratch.interned.clear();
    scratch.extras.clear();
    scratch.alloc_batch.clear();
    let total = scratch.encoded.capacity()
        + scratch.hashes.capacity() * size_of::<u64>()
        + scratch.interned.capacity() * size_of::<LeafName>()
        + scratch.extras.capacity() * size_of::<Extra>()
        + scratch.alloc_batch.bytes().1
        + scratch.alloc_batch.reuse_room();
    if total <= SCRATCH_BUDGET {
        LEAF_SCRATCH.with_borrow_mut(|slot| *slot = Some(scratch));
    }
}

/// Build-time directory buffers behind their own mutex.
#[derive(Default)]
struct DirBuild {
    dirs: Buf<DirSlot>,
    dir_allocs: FxHashMap<u32, Extra>,
    dir_sharings: FxHashMap<u32, Sharing>,
    large_bytes: Vec<u64>,
    large_files: FxHashMap<u32, u64>,
    large_dirs: FxHashMap<u32, u32>,
    large_modified: FxHashMap<u32, i64>,
    wide_dirs: FxHashMap<u32, u32>,
    wide_leaves: FxHashMap<u32, u32>,
    custom_order: FxHashMap<u32, Vec<ChildPos>>,
}

/// Where a tree is built: independent mutexes for names, allocations, leaf
/// chunks and directories keep worker contention minimal.
#[derive(Default)]
pub struct Builder {
    dirs: Mutex<DirBuild>,
    leaves: Mutex<ChunkedBytes>,
    names: Mutex<NameDict>,
    allocations: Mutex<Records>,
    both: Mutex<Vec<(Allocation, Sharing)>>,
    spill: SpillPolicy,
}

impl Builder {
    fn with_spill(policy: SpillPolicy) -> Self {
        Self {
            leaves: Mutex::new(ChunkedBytes::for_policy(&policy)),
            spill: policy,
            ..Self::default()
        }
    }
}

impl fmt::Debug for Builder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Builder").finish_non_exhaustive()
    }
}

/// A leaf not yet packed into a parent directory's leaf block (used by
/// `Builder::leaf`, `Builder::leaves`, `remote.rs` and `Draft`).
#[derive(Debug)]
struct PendingLeaf {
    name: Box<str>,
    interned: LeafName,
    facts: Facts,
    extra: Extra,
}

/// A directory not yet placed into its parent's child-directory block.
#[derive(Debug)]
struct PendingDirNode {
    slot: DirSlot,
    files_overflow: Option<u64>,
    dirs_overflow: Option<u32>,
    modified_overflow: Option<i64>,
    dir_len_overflow: Option<u32>,
    leaf_len_overflow: Option<u32>,
    alloc: Option<Extra>,
    sharing: Option<Sharing>,
    custom_order: Option<Vec<ChildPos>>,
}

#[derive(Debug)]
enum BuiltKind {
    Dir(PendingDirNode),
    Leaf(Box<PendingLeaf>),
}

/// A node one build has made, not yet placed in its tree.
#[must_use]
pub struct Built<'h> {
    kind: BuiltKind,
    brand: PhantomData<fn(&'h ()) -> &'h ()>,
}

impl fmt::Debug for Built<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(f)
    }
}

impl Built<'_> {
    /// Read a built node's `bytes` (used by `scan::Tally` for `Known` reuse).
    pub(crate) fn summary_facts(
        &self,
        builder: &Builder,
    ) -> (bool, u64, u64, u32) {
        match &self.kind {
            BuiltKind::Leaf(leaf) => {
                (false, leaf.facts.bytes, leaf.facts.files, leaf.facts.dirs)
            }
            BuiltKind::Dir(dir) => {
                let bytes = if dir.slot.bytes.is_overflow() {
                    dir.slot.bytes.decode(&lock_mu(&builder.dirs).large_bytes)
                } else {
                    dir.slot.bytes.decode(&[])
                };
                let files = dir
                    .files_overflow
                    .unwrap_or_else(|| u64::from(dir.slot.files_raw()));
                let dirs =
                    dir.dirs_overflow.unwrap_or_else(|| dir.slot.dirs_raw());
                (true, bytes, files, dirs)
            }
        }
    }
}

fn lock_mu<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Builder {
    const fn built_dir<'h>(dir: PendingDirNode) -> Built<'h> {
        Built {
            kind: BuiltKind::Dir(dir),
            brand: PhantomData,
        }
    }

    fn built_leaf<'h>(leaf: PendingLeaf) -> Built<'h> {
        Built {
            kind: BuiltKind::Leaf(Box::new(leaf)),
            brand: PhantomData,
        }
    }

    fn alloc_extra(
        &self,
        allocation: Option<Allocation>,
        facts: &Facts,
    ) -> Extra {
        let Some(allocation) = allocation else {
            return Extra::NONE;
        };
        let (tag, idx) = lock_mu(&self.allocations).push(allocation, facts);
        Extra::new(tag, idx)
    }

    /// A leaf, or an empty directory.
    pub fn leaf<'h>(
        &'h self,
        name: &str,
        facts: Facts,
        allocation: Option<Allocation>,
    ) -> Built<'h> {
        assert!(name.len() <= MAX_NAME_BYTES, "a name of {}", name.len());
        if facts.kind.is_dir() {
            return self.directory(name, facts, allocation, Vec::new());
        }
        let hash = hash_name(name);
        let interned = lock_mu(&self.names).intern_leaf(name, hash);
        let extra = self.alloc_extra(allocation, &facts);
        Self::built_leaf(PendingLeaf {
            name: if matches!(interned, LeafName::Inline) {
                name.into()
            } else {
                Box::from("")
            },
            interned,
            facts,
            extra,
        })
    }

    /// Several leaves, batching name interning and allocation packing.
    pub fn leaves<'h, 'a>(
        &'h self,
        leaves: impl IntoIterator<Item = (&'a str, Facts, Option<Allocation>)>,
    ) -> Vec<Built<'h>> {
        let mut built = Vec::new();
        self.extend_leaves(leaves, &mut built);
        built
    }

    /// Append leaves to `built`, batching locks across the whole iterator.
    pub fn extend_leaves<'h, 'a>(
        &'h self,
        leaves: impl IntoIterator<Item = (&'a str, Facts, Option<Allocation>)>,
        built: &mut Vec<Built<'h>>,
    ) {
        let raw: Vec<_> = leaves.into_iter().collect();
        if raw.is_empty() {
            return;
        }
        let mut scratch = take_scratch();
        scratch.hashes.extend(raw.iter().map(|(name, _, _)| {
            assert!(name.len() <= MAX_NAME_BYTES, "a name of {}", name.len());
            hash_name(name)
        }));
        {
            let mut names = lock_mu(&self.names);
            scratch.interned.extend(
                raw.iter()
                    .zip(&scratch.hashes)
                    .map(|((name, _, _), &h)| names.intern_leaf(name, h)),
            );
        }
        let any_alloc = raw.iter().any(|(_, _, a)| a.is_some());
        if any_alloc {
            for (_, facts, allocation) in &raw {
                let extra = match allocation {
                    Some(alloc) => {
                        let (tag, idx) =
                            scratch.alloc_batch.push(*alloc, facts);
                        Extra::new(tag, idx)
                    }
                    None => Extra::NONE,
                };
                scratch.extras.push(extra);
            }
            let moves =
                lock_mu(&self.allocations).append_batch(&scratch.alloc_batch);
            for extra in &mut scratch.extras {
                if records::holds(extra.tag()) {
                    *extra = Extra::new(
                        extra.tag(),
                        moves.moved(extra.tag(), extra.index()),
                    );
                }
            }
        }
        built.reserve(raw.len());
        for (i, (name, facts, _)) in raw.into_iter().enumerate() {
            let interned = scratch.interned[i];
            let extra = if any_alloc {
                scratch.extras[i]
            } else {
                Extra::NONE
            };
            if facts.kind.is_dir() {
                let dir_name =
                    lock_mu(&self.names).intern_dir(name, scratch.hashes[i]);
                let mut d = lock_mu(&self.dirs);
                let slot = DirSlot::new(
                    dir_name,
                    &facts,
                    0,
                    0,
                    BlockLoc::EMPTY,
                    0,
                    &mut d.large_bytes,
                );
                drop(d);
                built.push(Self::built_dir(PendingDirNode {
                    slot,
                    files_overflow: (facts.files >= u64::from(u16::MAX))
                        .then_some(facts.files),
                    dirs_overflow: (facts.dirs >= u32::from(u16::MAX))
                        .then_some(facts.dirs),
                    modified_overflow: CompactTime::try_inline(facts.modified)
                        .is_none()
                        .then_some(facts.modified),
                    dir_len_overflow: None,
                    leaf_len_overflow: None,
                    alloc: (extra != Extra::NONE).then_some(extra),
                    sharing: None,
                    custom_order: None,
                }));
            } else {
                built.push(Self::built_leaf(PendingLeaf {
                    name: if matches!(interned, LeafName::Inline) {
                        name.into()
                    } else {
                        Box::from("")
                    },
                    interned,
                    facts,
                    extra,
                }));
            }
        }
        recycle_scratch(scratch);
    }

    /// Pack a directory's direct leaves straight into the tree's leaf chunks.
    ///
    /// Callers provide leaves already sorted by `(Metric::Bytes desc, name asc)`
    /// via a cloneable `ExactSizeIterator` so hashing, interning, allocation
    /// packing and varint encoding all stream through thread-local scratch with
    /// zero per-directory heap allocations.
    pub fn pack_leaves_sorted<'h, 'a, I>(
        &'h self,
        leaves: I,
    ) -> PackedLeaves<'h>
    where
        I: ExactSizeIterator<Item = (&'a str, Facts, Option<&'a Allocation>)>
            + Clone,
    {
        let count = leaves.len();
        if count == 0 {
            return PackedLeaves {
                loc: BlockLoc::EMPTY,
                len: 0,
                brand: PhantomData,
            };
        }

        let mut scratch = take_scratch();
        scratch.hashes.reserve(count);
        let mut any_alloc = false;
        for (name, _, alloc) in leaves.clone() {
            assert!(name.len() <= MAX_NAME_BYTES, "a name of {}", name.len());
            scratch.hashes.push(hash_name(name));
            any_alloc |= alloc.is_some();
        }
        {
            let mut names = lock_mu(&self.names);
            scratch.interned.reserve(count);
            for ((name, _, _), &h) in leaves.clone().zip(&scratch.hashes) {
                scratch.interned.push(names.intern_leaf(name, h));
            }
        }
        if any_alloc {
            scratch.extras.reserve(count);
            for (_, facts, allocation) in leaves.clone() {
                let extra = match allocation {
                    Some(alloc) => {
                        let (tag, idx) =
                            scratch.alloc_batch.push(*alloc, &facts);
                        Extra::new(tag, idx)
                    }
                    None => Extra::NONE,
                };
                scratch.extras.push(extra);
            }
            let moves =
                lock_mu(&self.allocations).append_batch(&scratch.alloc_batch);
            for extra in &mut scratch.extras {
                if records::holds(extra.tag()) {
                    *extra = Extra::new(
                        extra.tag(),
                        moves.moved(extra.tag(), extra.index()),
                    );
                }
            }
        }
        let interned = &scratch.interned;
        let extras = &scratch.extras;
        let rec_iter =
            leaves.enumerate().map(|(i, (name, facts, _))| LeafRecord {
                name: EncodedName::from_interned(interned[i], name),
                facts,
                extra: if any_alloc { extras[i] } else { Extra::NONE },
            });
        encode_block_iter(
            rec_iter,
            ParentClass::DEFAULT,
            BLOCK_SORTED_BYTES,
            &mut scratch.encoded,
        );
        let loc = lock_mu(&self.leaves).push(&scratch.encoded);
        let len = Store::index(count);
        recycle_scratch(scratch);
        PackedLeaves {
            loc,
            len,
            brand: PhantomData,
        }
    }

    /// A directory holding already-packed leaves plus finished subdirectories.
    pub fn directory_packed<'h>(
        &'h self,
        name: &str,
        facts: Facts,
        allocation: Option<Allocation>,
        packed: PackedLeaves<'h>,
        subdirs: Vec<Built<'h>>,
    ) -> Built<'h> {
        assert!(name.len() <= MAX_NAME_BYTES, "a name of {}", name.len());
        // If `packed` was encoded against `ParentClass::DEFAULT` while this
        // directory carries a non-default class, or `subdirs` contains any
        // leaves (e.g. a `Known` solo-file reuse), unpack and delegate to
        // `directory` so every leaf keeps its exact class and ordering.
        let non_default_class =
            facts.category != Category::Other || facts.reclaim.is_some();
        if (packed.len > 0 && non_default_class)
            || subdirs.iter().any(|c| matches!(c.kind, BuiltKind::Leaf(_)))
        {
            let mut all = Vec::new();
            if packed.len > 0 {
                // Unpack into `PendingLeaf`s and delegate.
                let mut leaves_guard = lock_mu(&self.leaves);
                let block = leaves_guard.get_maybe_staged(packed.loc);
                let mut cursor =
                    LeafCursor::new(&block, packed.len, ParentClass::DEFAULT);
                while let Some((_, rec)) = cursor.next_leaf() {
                    let (interned, owned) = match rec.name {
                        EncodedName::Dict(id) => {
                            (LeafName::Dict(id), Box::from(""))
                        }
                        EncodedName::Inline(s) => {
                            (LeafName::Inline, Box::from(s))
                        }
                    };
                    all.push(Self::built_leaf(PendingLeaf {
                        name: owned,
                        interned,
                        facts: rec.facts,
                        extra: rec.extra,
                    }));
                }
                drop(leaves_guard);
            }
            all.extend(subdirs);
            return self.directory(name, facts, allocation, all);
        }
        let dir_name = lock_mu(&self.names).intern_dir(name, hash_name(name));
        let extra = self.alloc_extra(allocation, &facts);
        let dir_len = Store::index(subdirs.len());
        // Leaf directories with inline `bytes` (always 0 during `walk`) need
        // zero `self.dirs` locks; directories with subdirectories take it once.
        let slot = if subdirs.is_empty() {
            if let Some(bytes) = CompactBytes::try_inline(facts.bytes) {
                DirSlot::with_bytes(
                    dir_name, &facts, bytes, 0, 0, packed.loc, packed.len,
                )
            } else {
                let mut d = lock_mu(&self.dirs);
                DirSlot::new(
                    dir_name,
                    &facts,
                    0,
                    0,
                    packed.loc,
                    packed.len,
                    &mut d.large_bytes,
                )
            }
        } else {
            let mut d = lock_mu(&self.dirs);
            let first_dir = Store::index(d.dirs.len());
            d.dirs.reserve_quarter(subdirs.len());
            for (offset, child) in subdirs.into_iter().enumerate() {
                let BuiltKind::Dir(child) = child.kind else {
                    unreachable!()
                };
                let child_id = first_dir + offset as u32;
                Self::commit_dir_metadata(&mut d, child_id, &child);
                d.dirs.push(child.slot);
            }
            DirSlot::new(
                dir_name,
                &facts,
                first_dir,
                dir_len,
                packed.loc,
                packed.len,
                &mut d.large_bytes,
            )
        };
        Self::built_dir(PendingDirNode {
            slot,
            files_overflow: (facts.files >= u64::from(u16::MAX))
                .then_some(facts.files),
            dirs_overflow: (facts.dirs >= u32::from(u16::MAX))
                .then_some(facts.dirs),
            modified_overflow: CompactTime::try_inline(facts.modified)
                .is_none()
                .then_some(facts.modified),
            dir_len_overflow: (dir_len >= DIR_LEN_OVERFLOW).then_some(dir_len),
            leaf_len_overflow: (packed.len >= LEAF_LEN_OVERFLOW)
                .then_some(packed.len),
            alloc: (extra != Extra::NONE).then_some(extra),
            sharing: None,
            custom_order: None,
        })
    }

    fn commit_dir_metadata(
        d: &mut DirBuild,
        child_id: u32,
        child: &PendingDirNode,
    ) {
        if let Some(files) = child.files_overflow {
            d.large_files.insert(child_id, files);
        }
        if let Some(dirs) = child.dirs_overflow {
            d.large_dirs.insert(child_id, dirs);
        }
        if let Some(modified) = child.modified_overflow {
            d.large_modified.insert(child_id, modified);
        }
        if let Some(dlen) = child.dir_len_overflow {
            d.wide_dirs.insert(child_id, dlen);
        }
        if let Some(llen) = child.leaf_len_overflow {
            d.wide_leaves.insert(child_id, llen);
        }
        if let Some(alloc) = child.alloc {
            d.dir_allocs.insert(child_id, alloc);
        }
        if let Some(sharing) = child.sharing {
            d.dir_sharings.insert(child_id, sharing);
        }
        if let Some(order) = &child.custom_order {
            d.custom_order.insert(child_id, order.clone());
        }
    }

    /// A directory holding `children`, preserving their exact order.
    pub fn directory<'h>(
        &'h self,
        name: &str,
        facts: Facts,
        allocation: Option<Allocation>,
        children: Vec<Built<'h>>,
    ) -> Built<'h> {
        assert!(name.len() <= MAX_NAME_BYTES, "a name of {}", name.len());
        if !facts.kind.is_dir() && children.is_empty() {
            return self.leaf(name, facts, allocation);
        }
        let mut child_dirs: Vec<PendingDirNode> = Vec::new();
        let mut child_leaves: Vec<PendingLeaf> = Vec::new();
        let mut seen_dir = false;
        let mut needs_custom = false;
        let mut positions: Vec<ChildPos> = Vec::new();

        // Check whether children already follow `LeavesThenDirs` (leaves first,
        // then dirs). Only genuinely interleaved blocks record `custom_order`.
        for child in &children {
            match &child.kind {
                BuiltKind::Dir(_) => seen_dir = true,
                BuiltKind::Leaf(_) if seen_dir => {
                    needs_custom = true;
                    break;
                }
                BuiltKind::Leaf(_) => {}
            }
        }
        if needs_custom {
            positions.reserve(children.len());
        }
        for child in children {
            match child.kind {
                BuiltKind::Dir(dir) => {
                    let idx = Store::index(child_dirs.len());
                    child_dirs.push(dir);
                    if needs_custom {
                        positions.push(ChildPos::Dir(idx));
                    }
                }
                BuiltKind::Leaf(leaf) => {
                    let idx = Store::index(child_leaves.len());
                    child_leaves.push(*leaf);
                    if needs_custom {
                        positions.push(ChildPos::Leaf(idx));
                    }
                }
            }
        }

        let leaf_len = Store::index(child_leaves.len());
        let leaf_loc = if child_leaves.is_empty() {
            BlockLoc::EMPTY
        } else {
            let parent = ParentClass {
                category: facts.category,
                reclaim: facts.reclaim,
            };
            let recs: Vec<LeafRecord<'_>> = child_leaves
                .iter()
                .map(|leaf| LeafRecord {
                    name: EncodedName::from_interned(leaf.interned, &leaf.name),
                    facts: leaf.facts,
                    extra: leaf.extra,
                })
                .collect();
            let mut scratch = take_scratch();
            encode_block(&recs, parent, 0, &mut scratch.encoded);
            let loc = lock_mu(&self.leaves).push(&scratch.encoded);
            recycle_scratch(scratch);
            loc
        };

        let dir_name = lock_mu(&self.names).intern_dir(name, hash_name(name));
        let extra = self.alloc_extra(allocation, &facts);
        let dir_len = Store::index(child_dirs.len());
        let slot = if child_dirs.is_empty() {
            if let Some(bytes) = CompactBytes::try_inline(facts.bytes) {
                DirSlot::with_bytes(
                    dir_name, &facts, bytes, 0, 0, leaf_loc, leaf_len,
                )
            } else {
                let mut d = lock_mu(&self.dirs);
                DirSlot::new(
                    dir_name,
                    &facts,
                    0,
                    0,
                    leaf_loc,
                    leaf_len,
                    &mut d.large_bytes,
                )
            }
        } else {
            let mut d = lock_mu(&self.dirs);
            let first = Store::index(d.dirs.len());
            d.dirs.reserve_quarter(child_dirs.len());
            for (offset, child) in child_dirs.into_iter().enumerate() {
                let child_id = first + offset as u32;
                Self::commit_dir_metadata(&mut d, child_id, &child);
                d.dirs.push(child.slot);
            }
            DirSlot::new(
                dir_name,
                &facts,
                first,
                dir_len,
                leaf_loc,
                leaf_len,
                &mut d.large_bytes,
            )
        };
        Self::built_dir(PendingDirNode {
            slot,
            files_overflow: (facts.files >= u64::from(u16::MAX))
                .then_some(facts.files),
            dirs_overflow: (facts.dirs >= u32::from(u16::MAX))
                .then_some(facts.dirs),
            modified_overflow: CompactTime::try_inline(facts.modified)
                .is_none()
                .then_some(facts.modified),
            dir_len_overflow: (dir_len >= DIR_LEN_OVERFLOW).then_some(dir_len),
            leaf_len_overflow: (leaf_len >= LEAF_LEN_OVERFLOW)
                .then_some(leaf_len),
            alloc: (extra != Extra::NONE).then_some(extra),
            sharing: None,
            custom_order: needs_custom.then_some(positions),
        })
    }

    /// A deep copy of `node`, from any tree, into this build.
    pub fn copy<'h>(&'h self, node: Node<'_>) -> Built<'h> {
        self.copy_named(node, node.name())
    }

    /// [`Self::copy`], under another name.
    pub fn copy_named<'h>(&'h self, node: Node<'_>, name: &str) -> Built<'h> {
        if !node.is_dir() {
            let sharing = node.stored_sharing();
            let alloc = node.allocation();
            let mut built = self.leaf(
                name,
                *node.facts(),
                if sharing.is_some() { None } else { alloc },
            );
            if let Some(sharing) = sharing
                && let BuiltKind::Leaf(leaf) = &mut built.kind
            {
                let mut both = lock_mu(&self.both);
                let extra = if let Some(alloc) = alloc {
                    both.push((alloc, sharing));
                    Extra::new(Extra::BOTH, both.len() - 1)
                } else {
                    both.push((
                        Allocation {
                            bytes: 0,
                            identity: None,
                            links: 0,
                            followed: false,
                            clone: None,
                        },
                        sharing,
                    ));
                    Extra::new(Extra::SHARING, both.len() - 1)
                };
                leaf.extra = extra;
            }
            return built;
        }
        let children: Vec<Built<'h>> = node
            .children()
            .iter()
            .map(|child| self.copy_named(child, child.name()))
            .collect();
        let mut built =
            self.directory(name, *node.facts(), node.allocation(), children);
        if let Some(sharing) = node.stored_sharing()
            && let BuiltKind::Dir(dir) = &mut built.kind
        {
            dir.sharing = Some(sharing);
        }
        built
    }

    /// `draft`, with everything beneath it.
    pub fn draft<'h>(&'h self, draft: &Draft) -> Built<'h> {
        if !draft.facts.kind.is_dir() && draft.children.is_empty() {
            let sharing = draft.sharing.as_deref().copied();
            let alloc = draft.allocation.as_deref().copied();
            let mut built = self.leaf(
                &draft.name,
                draft.facts,
                if sharing.is_some() { None } else { alloc },
            );
            if let Some(sharing) = sharing
                && let BuiltKind::Leaf(leaf) = &mut built.kind
            {
                let mut both = lock_mu(&self.both);
                let extra = if let Some(alloc) = alloc {
                    both.push((alloc, sharing));
                    Extra::new(Extra::BOTH, both.len() - 1)
                } else {
                    both.push((
                        Allocation {
                            bytes: 0,
                            identity: None,
                            links: 0,
                            followed: false,
                            clone: None,
                        },
                        sharing,
                    ));
                    Extra::new(Extra::SHARING, both.len() - 1)
                };
                leaf.extra = extra;
            }
            return built;
        }
        let children: Vec<Built<'h>> = draft
            .children
            .iter()
            .map(|child| self.draft(child))
            .collect();
        let mut built = self.directory(
            &draft.name,
            draft.facts,
            draft.allocation.as_deref().copied(),
            children,
        );
        if let Some(sharing) = draft.sharing.as_deref().copied()
            && let BuiltKind::Dir(dir) = &mut built.kind
        {
            dir.sharing = Some(sharing);
        }
        built
    }
}

/// A scanned tree and the compact buffers its nodes live in.
#[derive(Clone)]
pub struct Tree {
    store: Store,
}

impl fmt::Debug for Tree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tree")
            .field("root", &self.root())
            .finish_non_exhaustive()
    }
}

impl From<Draft> for Tree {
    fn from(draft: Draft) -> Self {
        Self::from(&draft)
    }
}

impl From<&Draft> for Tree {
    fn from(draft: &Draft) -> Self {
        Self::build(|builder| builder.draft(draft))
    }
}

impl Tree {
    /// Build a tree: `build` makes nodes with the builder it is given and
    /// returns the root. The brand keeps every node it makes in this tree.
    ///
    /// A node of one build cannot become part of another tree, where its
    /// indices would name other nodes:
    ///
    /// ```compile_fail
    /// use disktree_core::tree::{Facts, NodeKind, Tree};
    /// let mut smuggled = None;
    /// let _first = Tree::build(|builder| {
    ///     smuggled =
    ///         Some(builder.leaf("x", Facts::entry(NodeKind::File, 1), None));
    ///     builder.leaf("root", Facts::directory(), None)
    /// });
    /// let _second = Tree::build(|_| smuggled.take().unwrap());
    /// ```
    pub fn build(build: impl for<'h> FnOnce(&'h Builder) -> Built<'h>) -> Self {
        Self::build_with_spill(SpillPolicy::Off, build)
    }

    /// [`Self::build`] with an explicit [`SpillPolicy`].
    pub fn build_with_spill(
        policy: SpillPolicy,
        build: impl for<'h> FnOnce(&'h Builder) -> Built<'h>,
    ) -> Self {
        let builder = Builder::with_spill(policy);
        let root = build(&builder).kind;
        Self::finish(builder, root)
    }

    /// [`Self::build`], for a build that can fail.
    pub fn try_build<E>(
        build: impl for<'h> FnOnce(&'h Builder) -> Result<Built<'h>, E>,
    ) -> Result<Self, E> {
        Self::try_build_with_spill(SpillPolicy::Off, build)
    }

    /// [`Self::try_build`] with an explicit [`SpillPolicy`].
    pub fn try_build_with_spill<E>(
        policy: SpillPolicy,
        build: impl for<'h> FnOnce(&'h Builder) -> Result<Built<'h>, E>,
    ) -> Result<Self, E> {
        let builder = Builder::with_spill(policy);
        let root = build(&builder)?.kind;
        Ok(Self::finish(builder, root))
    }

    fn finish(builder: Builder, root: BuiltKind) -> Self {
        let mut spill = SpillState::new(builder.spill);
        let mut dir_build = builder
            .dirs
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let mut leaves = builder
            .leaves
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let mut names = builder
            .names
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let mut allocations = builder
            .allocations
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let both = builder
            .both
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);

        let (root_id, root_kind, root_inode) = match root {
            BuiltKind::Dir(dir) => {
                let id = Store::index(dir_build.dirs.len());
                Builder::commit_dir_metadata(&mut dir_build, id, &dir);
                dir_build.dirs.push(dir.slot);
                (id, NodeKind::Directory, None)
            }
            BuiltKind::Leaf(leaf) => {
                let name_ref = match leaf.interned {
                    LeafName::Dict(id) => DirNameRef(id),
                    LeafName::Inline => {
                        names.intern_dir(&leaf.name, hash_name(&leaf.name))
                    }
                };
                let slot = DirSlot::new(
                    name_ref,
                    &leaf.facts,
                    0,
                    0,
                    BlockLoc::EMPTY,
                    0,
                    &mut dir_build.large_bytes,
                );
                let id = Store::index(dir_build.dirs.len());
                if leaf.facts.files >= u64::from(u16::MAX) {
                    dir_build.large_files.insert(id, leaf.facts.files);
                }
                if leaf.facts.dirs >= u32::from(u16::MAX) {
                    dir_build.large_dirs.insert(id, leaf.facts.dirs);
                }
                if CompactTime::try_inline(leaf.facts.modified).is_none() {
                    dir_build.large_modified.insert(id, leaf.facts.modified);
                }
                match leaf.extra.tag() {
                    Extra::SHARING => {
                        dir_build
                            .dir_sharings
                            .insert(id, both[leaf.extra.index()].1);
                    }
                    Extra::BOTH => {
                        let (alloc, sharing) = both[leaf.extra.index()];
                        let (tag, idx) = allocations.push(alloc, &leaf.facts);
                        dir_build.dir_allocs.insert(id, Extra::new(tag, idx));
                        dir_build.dir_sharings.insert(id, sharing);
                    }
                    _ if leaf.extra != Extra::NONE => {
                        dir_build.dir_allocs.insert(id, leaf.extra);
                    }
                    _ => {}
                }
                dir_build.dirs.push(slot);
                (id, leaf.facts.kind, leaf.facts.inode)
            }
        };

        // Drop build-only interning tables BEFORE `relayout()` so their peak
        // memory never overlaps with `relayout`'s target vector.
        names.seal();
        allocations.seal();
        leaves.finish_stage1(&mut spill);
        leaves.seal();
        #[cfg(target_os = "macos")]
        crate::macos::release_unused_memory();

        let pending_sharings = std::mem::take(&mut dir_build.dir_sharings);
        let mut store = Store {
            dirs: dir_build.dirs,
            leaves,
            names,
            allocations,
            sharings: SharingTable::default(),
            dir_sharings: DirSharings::Empty,
            dir_allocs: dir_build.dir_allocs,
            both,
            large_bytes: dir_build.large_bytes,
            large_files: dir_build.large_files,
            large_dirs: dir_build.large_dirs,
            large_modified: dir_build.large_modified,
            wide_dirs: dir_build.wide_dirs,
            wide_leaves: dir_build.wide_leaves,
            custom_order: dir_build.custom_order,
            order: ChildOrder::LeavesThenDirs,
            totals_fresh: false,
            root: root_id,
            root_kind,
            root_inode,
            spill,
            lazy_leaf_cache: Mutex::new(None),
        };
        if !pending_sharings.is_empty() {
            let dir_count = store.dirs.len();
            let mut entries: Vec<SparseSharingEntry> =
                Vec::with_capacity(pending_sharings.len());
            for (dir_id, sharing) in pending_sharings {
                let facts = store.dir_facts(dir_id);
                if is_all_shared(&sharing, facts.files, facts.bytes) {
                    store.dirs.make_mut_slice()[dir_id as usize]
                        .set_sharing_mode(SHARING_ALL);
                } else {
                    let r = store.sharings.push(sharing, facts.bytes);
                    store.dirs.make_mut_slice()[dir_id as usize]
                        .set_sharing_mode(SHARING_TABLE);
                    entries.push(SparseSharingEntry {
                        dir_idx: dir_id,
                        sharing: r,
                    });
                }
            }
            store.dir_sharings = if entries.is_empty() {
                DirSharings::Empty
            } else if entries.len() * 2 >= dir_count && dir_count >= 1024 {
                let mut dense = Buf::filled(SharingRef::NONE, dir_count);
                let dst = dense.make_mut_slice();
                for entry in entries {
                    dst[entry.dir_idx as usize] = entry.sharing;
                }
                DirSharings::Dense(dense)
            } else {
                entries.sort_unstable_by_key(|entry| entry.dir_idx);
                DirSharings::Sparse(Buf::from(entries))
            };
        }
        store.relayout();
        #[cfg(target_os = "macos")]
        crate::macos::release_unused_memory();
        Self { store }
    }

    /// A tree of its own holding a copy of `node` and everything beneath.
    pub fn copy_of(node: Node<'_>) -> Self {
        if node.is_root() {
            return Self {
                store: node.store.clone(),
            };
        }
        Self::build(|builder| builder.copy(node))
    }

    pub fn root(&self) -> Node<'_> {
        self.store.dir_node(self.store.root)
    }

    pub fn root_mut(&mut self) -> NodeMut<'_> {
        let root = self.store.root;
        NodeMut::new(&mut self.store, NodeId::dir(root))
    }

    pub fn storage_bytes(&self) -> StorageBytes {
        self.store.bytes()
    }

    /// Stage 2 spill: write sealed cold buffers (`dirs`, remaining `leaves`
    /// tail chunks, `names` chunks + `ids`, clone/hardlink allocation tables,
    /// and directory sharing tables) once sequentially to one unlinked scratch
    /// file and map them read-only if they fit inside the remaining write
    /// budget and free-space floor.
    pub fn seal_cold_buffers(&mut self) {
        let total_used = self.store.bytes().used as u64;
        let Store {
            dirs,
            leaves,
            names,
            allocations,
            sharings,
            dir_sharings,
            spill,
            ..
        } = &mut self.store;
        let (dict_strings, dir_inline_strings, dict_ids) =
            names.stage2_parts_mut();
        let (shared, clones, links) = allocations.stage2_parts_mut();
        let (sharing_simple, sharing_compact) = sharings.stage2_parts_mut();
        let mut empty_sparse = Buf::default();
        let mut empty_dense = Buf::default();
        let (dir_sharing_sparse, dir_sharing_dense) =
            dir_sharings.stage2_parts_mut(&mut empty_sparse, &mut empty_dense);
        spill::seal_stage2(
            spill,
            total_used,
            &mut Stage2Targets {
                dirs,
                leaves: leaves.chunks_mut(),
                dict_strings,
                dir_inline_strings,
                dict_ids,
                shared,
                clones,
                links,
                sharing_simple,
                sharing_compact,
                dir_sharing_sparse,
                dir_sharing_dense,
            },
        );
    }

    /// Spill policy this tree was built with.
    pub const fn spill_policy(&self) -> &SpillPolicy {
        &self.store.spill.policy
    }

    /// Accounting for ephemeral disk spilling performed on this tree.
    pub fn spill_stats(&self) -> SpillStats {
        SpillStats {
            bytes_written: self.store.spill.bytes_written,
            names_spilled_bytes: self.store.names.spilled_bytes(),
            nodes_spilled_bytes: self.store.dirs.spilled_bytes()
                + self.store.leaves.spilled_bytes(),
            allocations_spilled_bytes: self.store.allocations.spilled_bytes(),
            sharings_spilled_bytes: self.store.sharings.spilled_bytes()
                + self.store.dir_sharings.spilled_bytes(),
            fallback: self.store.spill.fallback,
        }
    }

    /// Save this tree atomically to `path` in the unified compact snapshot
    /// format. See [`snapshot::save_snapshot`].
    pub fn save_snapshot(
        &self,
        meta: &snapshot::SnapshotMeta,
        path: &std::path::Path,
        budget: Option<&SpillBudget>,
    ) -> std::io::Result<u64> {
        snapshot::save_snapshot(self, meta, path, budget)
    }

    /// Load and validate a snapshot from `path` via read-only memory mapping.
    /// See [`snapshot::load_snapshot`].
    pub fn load_snapshot(
        path: &std::path::Path,
    ) -> std::io::Result<snapshot::LoadedSnapshot> {
        snapshot::load_snapshot(path)
    }

    /// Stable address of this tree's primary directory buffer, for tests that
    /// assert in-place reordering did not clone the tree.
    pub fn storage_ptr(&self) -> usize {
        self.store.dirs.as_ptr().addr()
    }

    /// Whether no node in the tree carries an allocation or stored sharing.
    /// When true, `sharing::refresh` is a no-op.
    pub(crate) fn has_no_allocations_or_sharing(&self) -> bool {
        self.store.allocations.is_empty()
            && self.store.dir_allocs.is_empty()
            && self.store.sharings.is_empty()
            && self.store.both.is_empty()
            && self.store.dir_sharings.is_empty()
            && !self
                .store
                .dirs
                .iter()
                .any(|d| d.sharing_mode() != SHARING_NONE)
    }

    /// Whether any directory or leaf in the tree has `Unread != None`.
    pub(crate) fn any_read_error(&self) -> bool {
        let store = &self.store;
        store.dirs.par_iter().enumerate().any(|(idx, slot)| {
            if slot.unread() != Unread::None {
                return true;
            }
            let leaf_len = store.leaf_len(idx as u32, slot);
            if leaf_len == 0 {
                return false;
            }
            BlockHeader::parse(store.leaves.get(slot.leaf_loc)).flags
                & BLOCK_HAS_UNREAD
                != 0
        })
    }

    /// Create a compact collector for [`crate::sharing::refresh`] that encodes
    /// directory sharing summaries directly into a tiered table instead of
    /// buffering full 88-byte updates per directory.
    pub(crate) fn begin_sharing(&self) -> SharingCollector {
        SharingCollector::new(self.store.dirs.len())
    }

    /// Commit a finished [`SharingCollector`] onto this tree.
    pub(crate) fn apply_sharing(&mut self, collector: SharingCollector) {
        let (mut table, mut entries) = collector
            .table
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        table.shrink();
        let leaf_clears = collector
            .leaf_clears
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let dir_count = self.store.dirs.len();
        for (idx, slot) in
            self.store.dirs.make_mut_slice().iter_mut().enumerate()
        {
            let word =
                collector.all_shared[idx >> 6].load(AtomicOrdering::Relaxed);
            let mode = if (word & (1_u64 << (idx & 63))) != 0 {
                SHARING_ALL
            } else {
                SHARING_NONE
            };
            slot.set_sharing_mode(mode);
        }
        drop(collector.all_shared);
        let dir_sharings = if entries.is_empty() {
            DirSharings::Empty
        } else if entries.len() * 2 >= dir_count && dir_count >= 1024 {
            let mut dense = Buf::filled(SharingRef::NONE, dir_count);
            let dst = dense.make_mut_slice();
            let dirs = self.store.dirs.make_mut_slice();
            for entry in entries {
                dirs[entry.dir_idx as usize].set_sharing_mode(SHARING_TABLE);
                dst[entry.dir_idx as usize] = entry.sharing;
            }
            DirSharings::Dense(dense)
        } else {
            entries.sort_unstable_by_key(|entry| entry.dir_idx);
            entries.shrink_to_fit();
            let dirs = self.store.dirs.make_mut_slice();
            for entry in &entries {
                dirs[entry.dir_idx as usize].set_sharing_mode(SHARING_TABLE);
            }
            DirSharings::Sparse(Buf::from(entries))
        };
        self.store.dir_sharings = dir_sharings;
        self.store.sharings = table;
        let mut leaf_batches: Vec<(u32, u32)> = Vec::new();
        for id in leaf_clears {
            if id.is_dir() {
                self.store.set_dir_sharing(id.dir_index(), None);
            } else {
                leaf_batches.push((id.dir_index(), id.leaf_index()));
            }
        }
        if !leaf_batches.is_empty() {
            leaf_batches.sort_unstable();
            leaf_batches.dedup();
            let mut i = 0;
            while i < leaf_batches.len() {
                let dir_idx = leaf_batches[i].0;
                let mut j = i + 1;
                while j < leaf_batches.len() && leaf_batches[j].0 == dir_idx {
                    j += 1;
                }
                let indices: Vec<u32> =
                    leaf_batches[i..j].iter().map(|&(_, li)| li).collect();
                self.store.clear_leaf_sharings_batch(dir_idx, &indices);
                i = j;
            }
        }
    }

    /// Fast compact aggregation pass: deduplicates hardlinked leaves (when
    /// `seen` is given), sums totals bottom-up directly over packed leaf
    /// streams without unpacking plain blocks, and orders every directory by
    /// `metric`.
    pub(crate) fn aggregate_compact(
        &mut self,
        metric: Metric,
        seen: Option<&Seen>,
    ) {
        // Solo-leaf root tree.
        if !self.store.root_kind.is_dir() {
            let mut facts = self.store.dir_facts(self.store.root);
            if facts.bytes > 0
                && let Some(seen) = seen
                && let Some((dev, ino)) = facts.inode
                && !seen.insert((dev, ino.get()))
            {
                facts.bytes = 0;
                self.store.write_dir_facts(self.store.root, facts);
            }
            self.store.order = ChildOrder::for_metric(metric);
            self.store.totals_fresh = true;
            self.store.custom_order.clear();
            return;
        }

        let sorted_flag = leaves::sorted_flag(metric);
        let updates: Mutex<Vec<(u32, Vec<u8>)>> = Mutex::default();
        let overflows: Mutex<DirOverflows> = Mutex::default();
        let perms: Mutex<Vec<(u32, Vec<usize>)>> = Mutex::default();

        {
            let Store {
                dirs,
                leaves,
                names,
                dir_sharings,
                dir_allocs,
                large_bytes,
                large_files,
                large_modified,
                wide_dirs,
                wide_leaves,
                ..
            } = &mut self.store;
            let ctx = AggCtx {
                leaves,
                names,
                has_dir_allocs: !dir_allocs.is_empty(),
                has_dir_sharings: !dir_sharings.is_empty(),
                old_large_bytes: large_bytes,
                old_large_files: large_files,
                old_large_modified: large_modified,
                wide_dirs,
                wide_leaves,
                metric,
                sorted_flag,
                seen,
                updates: &updates,
                overflows: &overflows,
                perms: &perms,
            };
            let (root, region) = dirs
                .make_mut_slice()
                .split_first_mut()
                .expect("a tree has a root");
            agg_dir(root, 0, region, 1, 0, &ctx);
        }

        // Apply any repacked leaf blocks, sibling permutations, and overflows.
        let moved = self.store.apply_child_order(perms, updates);
        let ov = overflows
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        for (dir_idx, bytes) in ov.bytes {
            let dir_idx = moved.get(&dir_idx).copied().unwrap_or(dir_idx);
            let slot = &mut self.store.dirs.make_mut_slice()[dir_idx as usize];
            slot.bytes = CompactBytes::replace(
                slot.bytes,
                bytes,
                &mut self.store.large_bytes,
            );
        }
        for (dir_idx, files) in ov.files {
            let dir_idx = moved.get(&dir_idx).copied().unwrap_or(dir_idx);
            self.store.dirs.make_mut_slice()[dir_idx as usize]
                .set_files_raw(FILES_LO_OVERFLOW);
            self.store.large_files.insert(dir_idx, files);
        }
        for (dir_idx, dirs) in ov.dirs {
            let dir_idx = moved.get(&dir_idx).copied().unwrap_or(dir_idx);
            self.store.dirs.make_mut_slice()[dir_idx as usize]
                .set_dirs_raw(DIRS_LO_OVERFLOW);
            self.store.large_dirs.insert(dir_idx, dirs);
        }
        for (dir_idx, modified) in ov.modified {
            let dir_idx = moved.get(&dir_idx).copied().unwrap_or(dir_idx);
            self.store.dirs.make_mut_slice()[dir_idx as usize].modified =
                CompactTime::from_raw(CompactTime::OVERFLOW);
            self.store.large_modified.insert(dir_idx, modified);
        }
        self.store.order = ChildOrder::for_metric(metric);
        self.store.totals_fresh = true;
        self.store.custom_order.clear();
    }

    /// Fast compact reorder pass: re-ranks every directory's subdirectories in
    /// place without touching or repacking leaf blocks (`Children` lazily sorts
    /// an opened directory's leaves on demand when its packed block lacks
    /// `sorted_flag(metric)`).
    pub(crate) fn reorder_compact(&mut self, metric: Metric) {
        self.store.clear_lazy_leaf_cache();
        if !self.store.root_kind.is_dir() {
            self.store.order = ChildOrder::for_metric(metric);
            self.store.custom_order.clear();
            return;
        }
        let updates: Mutex<Vec<(u32, Vec<u8>)>> = Mutex::default();
        let perms: Mutex<Vec<(u32, Vec<usize>)>> = Mutex::default();
        {
            let Store {
                dirs,
                names,
                dir_sharings,
                dir_allocs,
                large_bytes,
                large_files,
                wide_dirs,
                ..
            } = &mut self.store;
            let ctx = ReorderCtx {
                names,
                has_dir_allocs: !dir_allocs.is_empty(),
                has_dir_sharings: !dir_sharings.is_empty(),
                large_bytes,
                large_files,
                wide_dirs,
                metric,
                perms: &perms,
            };
            let (root, region) = dirs
                .make_mut_slice()
                .split_first_mut()
                .expect("a tree has a root");
            reorder_dir(root, 0, region, 1, 0, &ctx);
        }
        self.store.apply_child_order(perms, updates);
        self.store.order = ChildOrder::for_metric(metric);
        self.store.custom_order.clear();
    }

    /// Parallel iterator over all directories in the tree, in `dirs` order.
    pub(crate) fn par_dirs(
        &self,
    ) -> impl IndexedParallelIterator<Item = Node<'_>> {
        let store = &self.store;
        (0..store.dirs.len())
            .into_par_iter()
            .map(move |idx| store.dir_node(idx as u32))
    }

    /// Fast compact classification pass used by [`crate::classify::classify_at`].
    ///
    /// Sets `(category, reclaim)` directly on `DirSlot`s, skipping the 99.995 %
    /// of leaves that inherit their parent directory's classification. Only
    /// directories whose leaves receive a distinct override (root's direct
    /// files or detected artifact files) repack their leaf block.
    pub(crate) fn classify_compact<F, G>(
        &mut self,
        root_decide: F,
        dir_decide: G,
    ) where
        F: FnOnce(
            &mut Facts,
            &[DirChildView<'_>],
            &[LeafChildView<'_>],
            &mut Vec<(Category, Option<Reclaim>)>,
            &mut Vec<(Category, Option<Reclaim>)>,
        ),
        G: Fn(
                Category,
                Option<Reclaim>,
                &[DirChildView<'_>],
                &[LeafChildView<'_>],
                &mut Vec<(Category, Option<Reclaim>)>,
                &mut Vec<(Category, Option<Reclaim>)>,
            ) + Sync,
    {
        if !self.store.root_kind.is_dir() {
            let mut root_facts = self.store.dir_facts(self.store.root);
            let mut dir_out = Vec::new();
            let mut leaf_out = Vec::new();
            root_decide(&mut root_facts, &[], &[], &mut dir_out, &mut leaf_out);
            self.store.write_dir_facts(self.store.root, root_facts);
            return;
        }
        let leaf_repacks: Mutex<Vec<(u32, Vec<u8>)>> = Mutex::default();
        {
            let mut root_facts = self.store.dir_facts(0);
            let Store {
                dirs,
                leaves,
                names,
                wide_dirs,
                wide_leaves,
                ..
            } = &mut self.store;
            let (root, region) =
                dirs.make_mut_slice().split_first_mut().expect("root");
            let dlen = dir_len_of(0, root, wide_dirs) as usize;
            let llen = leaf_len_of(0, root, wide_leaves);
            let (block, rest) = region.split_at_mut(dlen);
            let dir_views: Vec<DirChildView<'_>> = (0..dlen)
                .map(|i| DirChildView {
                    id: NodeId::dir(1 + i as u32),
                    name: names.get_dir(block[i].name),
                })
                .collect();
            let leaf_views: Vec<LeafChildView<'_>> = if llen > 0 {
                let mut v = Vec::with_capacity(llen as usize);
                let mut cursor = LeafCursor::new(
                    leaves.get(root.leaf_loc),
                    llen,
                    root.parent_class(),
                );
                while let Some((idx, rec)) = cursor.next_leaf() {
                    v.push(LeafChildView {
                        id: NodeId::leaf(0, idx),
                        name: rec.name.as_str(names),
                    });
                }
                v
            } else {
                Vec::new()
            };
            let mut dir_out = Vec::with_capacity(dlen);
            let mut leaf_out = Vec::with_capacity(llen as usize);
            root_decide(
                &mut root_facts,
                &dir_views,
                &leaf_views,
                &mut dir_out,
                &mut leaf_out,
            );
            root.set_category(root_facts.category);
            root.set_reclaim(root_facts.reclaim);
            for (slot, (cat, rec)) in block.iter_mut().zip(dir_out) {
                slot.set_category(cat);
                slot.set_reclaim(rec);
            }
            if llen > 0 {
                maybe_repack_leaf_classes(
                    0,
                    root,
                    llen,
                    leaves,
                    &leaf_out,
                    &leaf_repacks,
                );
            }
            let base = 1 + dlen;
            classify_top_down_dirs(
                block,
                1,
                rest,
                base,
                leaves,
                names,
                wide_dirs,
                wide_leaves,
                0,
                &dir_decide,
                &leaf_repacks,
            );
        }
        let repacked = leaf_repacks
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        for (dir_idx, bytes) in repacked {
            self.store.replace_leaf_block(dir_idx, &bytes);
        }

        // Bottom-up reclaim guard: clear a directory's reclaim when any child
        // directory or overridden leaf cleared its own reclaim. Any direct
        // leaves that had inherited the directory's prior reclaim keep it.
        let clear_repacks: Mutex<Vec<(u32, Vec<u8>)>> = Mutex::default();
        {
            let Store {
                dirs,
                leaves,
                wide_dirs,
                wide_leaves,
                ..
            } = &mut self.store;
            let (root, region) =
                dirs.make_mut_slice().split_first_mut().expect("root");
            clear_protected_reclaim(
                root,
                0,
                region,
                1,
                leaves,
                wide_dirs,
                wide_leaves,
                0,
                &clear_repacks,
            );
        }
        let clear_repacks = clear_repacks
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        for (dir_idx, bytes) in clear_repacks {
            self.store.replace_leaf_block(dir_idx, &bytes);
        }
    }

    /// Every leaf with `leaf`, then each directory with `directory` once its
    /// children are done.
    pub fn par_bottom_up(
        &mut self,
        leaf: impl Fn(&mut Facts) + Sync,
        directory: impl Fn(&mut Facts, Block<'_>) + Sync,
    ) {
        self.visit_bottom_up(self.store.root, &leaf, &directory);
    }

    fn visit_bottom_up<L, D>(&mut self, dir_idx: u32, leaf: &L, directory: &D)
    where
        L: Fn(&mut Facts) + Sync,
        D: Fn(&mut Facts, Block<'_>) + Sync,
    {
        if dir_idx == self.store.root && !self.store.root_kind.is_dir() {
            let mut facts = self.store.dir_facts(dir_idx);
            leaf(&mut facts);
            self.store.write_dir_facts(dir_idx, facts);
            return;
        }
        let slot = self.store.dirs[dir_idx as usize];
        let dlen = self.store.dir_len(dir_idx, &slot);
        let llen = self.store.leaf_len(dir_idx, &slot);
        for i in 0..dlen {
            self.visit_bottom_up(slot.first_dir + i, leaf, directory);
        }
        // Visit direct leaves.
        let mut decoded_leaves: Vec<(OwnedName, Facts, Extra)> =
            Vec::with_capacity(llen as usize);
        if llen > 0 {
            let parent = self.store.dirs[dir_idx as usize].parent_class();
            let block = self.store.leaves.get(slot.leaf_loc);
            let mut cursor = LeafCursor::new(block, llen, parent);
            while let Some((_, mut rec)) = cursor.next_leaf() {
                debug_assert!(
                    rec.facts.inode.is_none()
                        || !records::reads_size(rec.extra.tag()),
                    "a clone record whose size could be de-duplicated away"
                );
                leaf(&mut rec.facts);
                decoded_leaves.push((
                    OwnedName::from_encoded(rec.name),
                    rec.facts,
                    rec.extra,
                ));
            }
        }
        let mut dir_facts = self.store.dir_facts(dir_idx);
        self.visit_child_block(dir_idx, dlen, &mut decoded_leaves, |block| {
            directory(&mut dir_facts, block);
        });
        self.store.write_dir_facts(dir_idx, dir_facts);
        if llen > 0 {
            self.store.repack_leaves(dir_idx, &decoded_leaves, 0);
        }
    }

    fn current_child_positions(
        &self,
        dir_idx: u32,
        dlen: u32,
        llen: u32,
        decoded_leaves: &[(OwnedName, Facts, Extra)],
    ) -> Vec<ChildPos> {
        if let Some(custom) = self.store.custom_order.get(&dir_idx) {
            return custom.clone();
        }
        if llen == 0 {
            return (0..dlen).map(ChildPos::Dir).collect();
        }
        if dlen == 0 {
            if let Some(metric) = self.store.order.metric()
                && llen > 1
            {
                let slot = &self.store.dirs[dir_idx as usize];
                let flags =
                    BlockHeader::parse(self.store.leaves.get(slot.leaf_loc))
                        .flags;
                if flags & leaves::sorted_flag(metric) == 0 {
                    let mut order: Vec<u32> = (0..llen).collect();
                    let names = &self.store.names;
                    order.sort_unstable_by(|&li, &ri| {
                        let (ref l_name, l_facts, _) =
                            decoded_leaves[li as usize];
                        let (ref r_name, r_facts, _) =
                            decoded_leaves[ri as usize];
                        compare_leaf_order(
                            metric,
                            l_facts.value(metric),
                            l_name.as_str(names),
                            l_facts.bytes,
                            r_facts.value(metric),
                            r_name.as_str(names),
                            r_facts.bytes,
                        )
                        .then_with(|| li.cmp(&ri))
                    });
                    return order.into_iter().map(ChildPos::Leaf).collect();
                }
            }
            return (0..llen).map(ChildPos::Leaf).collect();
        }
        match self.store.order {
            ChildOrder::LeavesThenDirs => (0..llen)
                .map(ChildPos::Leaf)
                .chain((0..dlen).map(ChildPos::Dir))
                .collect(),
            ChildOrder::ByBytes | ChildOrder::ByFiles => {
                let metric = self.store.order.metric().expect("metric");
                let slot = &self.store.dirs[dir_idx as usize];
                let first_dir = slot.first_dir;
                let leaf_order: Option<Vec<u32>> = if llen > 1
                    && BlockHeader::parse(self.store.leaves.get(slot.leaf_loc))
                        .flags
                        & leaves::sorted_flag(metric)
                        == 0
                {
                    let mut order: Vec<u32> = (0..llen).collect();
                    let names = &self.store.names;
                    order.sort_unstable_by(|&li, &ri| {
                        let (ref l_name, l_facts, _) =
                            decoded_leaves[li as usize];
                        let (ref r_name, r_facts, _) =
                            decoded_leaves[ri as usize];
                        compare_leaf_order(
                            metric,
                            l_facts.value(metric),
                            l_name.as_str(names),
                            l_facts.bytes,
                            r_facts.value(metric),
                            r_name.as_str(names),
                            r_facts.bytes,
                        )
                        .then_with(|| li.cmp(&ri))
                    });
                    Some(order)
                } else {
                    None
                };
                let leaf_at = |pos: u32| {
                    leaf_order.as_ref().map_or(pos, |order| order[pos as usize])
                };
                let mut out = Vec::with_capacity((dlen + llen) as usize);
                let (mut di, mut li) = (0_u32, 0_u32);
                while di < dlen && li < llen {
                    let d_facts = self.store.dir_facts(first_dir + di);
                    let d_name = self.store.dir_name(first_dir + di);
                    let leaf_idx = leaf_at(li);
                    let (ref l_name, l_facts, _) =
                        decoded_leaves[leaf_idx as usize];
                    if compare_metric(
                        d_facts.value(metric),
                        d_name,
                        l_facts.value(metric),
                        l_name.as_str(&self.store.names),
                    ) == Ordering::Greater
                    {
                        out.push(ChildPos::Leaf(leaf_idx));
                        li += 1;
                    } else {
                        out.push(ChildPos::Dir(di));
                        di += 1;
                    }
                }
                while di < dlen {
                    out.push(ChildPos::Dir(di));
                    di += 1;
                }
                while li < llen {
                    out.push(ChildPos::Leaf(leaf_at(li)));
                    li += 1;
                }
                out
            }
        }
    }

    /// The root's children with `root`, then each directory's children with
    /// `directory` once its own facts are written.
    pub fn par_top_down(
        &mut self,
        root: impl FnOnce(&mut Facts, Block<'_>),
        directory: impl Fn(&Facts, Block<'_>) + Sync,
    ) {
        let root_idx = self.store.root;
        let mut root_facts = self.store.dir_facts(root_idx);
        let slot = self.store.dirs[root_idx as usize];
        let dlen = if self.store.root_kind.is_dir() {
            self.store.dir_len(root_idx, &slot)
        } else {
            0
        };
        let llen = if self.store.root_kind.is_dir() {
            self.store.leaf_len(root_idx, &slot)
        } else {
            0
        };
        self.apply_top_down_block(root_idx, dlen, llen, |block| {
            root(&mut root_facts, block);
        });
        self.store.write_dir_facts(root_idx, root_facts);
        for i in 0..dlen {
            let cid = slot.first_dir + i;
            self.visit_top_down(cid, &directory);
        }
    }

    fn visit_top_down<D>(&mut self, dir_idx: u32, directory: &D)
    where
        D: Fn(&Facts, Block<'_>) + Sync,
    {
        let slot = self.store.dirs[dir_idx as usize];
        let dlen = self.store.dir_len(dir_idx, &slot);
        let llen = self.store.leaf_len(dir_idx, &slot);
        if dlen == 0 && llen == 0 {
            return;
        }
        let parent_facts = self.store.dir_facts(dir_idx);
        self.apply_top_down_block(dir_idx, dlen, llen, |block| {
            directory(&parent_facts, block);
        });
        for i in 0..dlen {
            self.visit_top_down(slot.first_dir + i, directory);
        }
    }

    fn apply_top_down_block(
        &mut self,
        dir_idx: u32,
        dlen: u32,
        llen: u32,
        visit: impl FnOnce(Block<'_>),
    ) {
        let slot = self.store.dirs[dir_idx as usize];
        let mut decoded_leaves: Vec<(OwnedName, Facts, Extra)> =
            Vec::with_capacity(llen as usize);
        if llen > 0 {
            let parent = slot.parent_class();
            let mut cursor = LeafCursor::new(
                self.store.leaves.get(slot.leaf_loc),
                llen,
                parent,
            );
            while let Some((_, rec)) = cursor.next_leaf() {
                decoded_leaves.push((
                    OwnedName::from_encoded(rec.name),
                    rec.facts,
                    rec.extra,
                ));
            }
        }
        if self.visit_child_block(dir_idx, dlen, &mut decoded_leaves, visit) {
            self.store.repack_leaves(dir_idx, &decoded_leaves, 0);
        }
    }

    /// Visit children in visible order, then write edits to their original
    /// positions. Returns whether the caller needs to repack edited leaves.
    fn visit_child_block(
        &mut self,
        dir_idx: u32,
        dlen: u32,
        decoded_leaves: &mut [(OwnedName, Facts, Extra)],
        visit: impl FnOnce(Block<'_>),
    ) -> bool {
        let slot = self.store.dirs[dir_idx as usize];
        let order_positions = self.current_child_positions(
            dir_idx,
            dlen,
            decoded_leaves.len() as u32,
            decoded_leaves,
        );
        let mut items: Vec<BlockItem> = order_positions
            .into_iter()
            .map(|pos| match pos {
                ChildPos::Dir(i) => {
                    let cid = slot.first_dir + i;
                    BlockItem {
                        pos,
                        facts: self.store.dir_facts(cid),
                        name: self.store.dir_name(cid).into(),
                        dirty: false,
                    }
                }
                ChildPos::Leaf(i) => {
                    let (ref name, facts, _) = decoded_leaves[i as usize];
                    BlockItem {
                        pos,
                        facts,
                        name: name.as_str(&self.store.names).into(),
                        dirty: false,
                    }
                }
            })
            .collect();
        let mut order_changed = false;
        visit(Block {
            items: &mut items,
            order_changed: &mut order_changed,
        });
        if order_changed {
            self.store
                .custom_order
                .insert(dir_idx, items.iter().map(|item| item.pos).collect());
        }
        let mut leaf_dirty = false;
        for item in items.into_iter().filter(|item| item.dirty) {
            match item.pos {
                ChildPos::Dir(i) => {
                    self.store.write_dir_facts(slot.first_dir + i, item.facts);
                }
                ChildPos::Leaf(i) => {
                    decoded_leaves[i as usize].1 = item.facts;
                    leaf_dirty = true;
                }
            }
        }
        leaf_dirty
    }

    /// Records in each side table, for measuring what they cost.
    pub fn side_records(&self) -> (usize, usize, usize) {
        (
            self.store.allocations.len(),
            self.store.sharings.len(),
            self.store.both.len(),
        )
    }
}

/// Child directory view passed to [`Tree::classify_compact`].
pub(crate) struct DirChildView<'a> {
    pub(crate) id: NodeId,
    pub(crate) name: &'a str,
}

/// Child leaf view passed to [`Tree::classify_compact`].
pub(crate) struct LeafChildView<'a> {
    pub(crate) id: NodeId,
    pub(crate) name: &'a str,
}

#[inline]
fn dir_len_of(dir_idx: u32, slot: &DirSlot, wide: &FxHashMap<u32, u32>) -> u32 {
    let raw = slot.dir_len_raw();
    if raw == DIR_LEN_OVERFLOW {
        wide[&dir_idx]
    } else {
        raw
    }
}

#[inline]
fn leaf_len_of(
    dir_idx: u32,
    slot: &DirSlot,
    wide: &FxHashMap<u32, u32>,
) -> u32 {
    let raw = slot.leaf_len_raw();
    if raw == LEAF_LEN_OVERFLOW {
        wide[&dir_idx]
    } else {
        raw
    }
}

/// Split `rest` into disjoint mutable slices for each child directory's
/// subtree run, mirroring the original `runs()` helper.
fn dir_runs<'r>(
    block: &[DirSlot],
    block_base: usize,
    rest: &'r mut [DirSlot],
    rest_base: usize,
    wide_dirs: &FxHashMap<u32, u32>,
) -> Vec<(&'r mut [DirSlot], usize)> {
    let len = block.len();
    let mut active: Vec<usize> = (0..len)
        .filter(|&i| {
            dir_len_of((block_base + i) as u32, &block[i], wide_dirs) > 0
        })
        .collect();
    active.sort_unstable_by_key(|&i| block[i].first_dir);
    let mut parts: Vec<(&mut [DirSlot], usize)> =
        (0..len).map(|_| (&mut [][..], rest_base)).collect();
    let mut rest = rest;
    let mut at = rest_base;
    for (order, &idx) in active.iter().enumerate() {
        let begin = block[idx].first_dir as usize;
        let end = active
            .get(order + 1)
            .map_or(at + rest.len(), |&next| block[next].first_dir as usize);
        let (_, tail) = std::mem::take(&mut rest).split_at_mut(begin - at);
        let (run, tail) = tail.split_at_mut(end - begin);
        parts[idx] = (run, begin);
        rest = tail;
        at = end;
    }
    parts
}

fn build_perm_map(perms: &[(u32, Vec<usize>)]) -> FxHashMap<u32, u32> {
    let mut moved = FxHashMap::default();
    for (first_dir, order) in perms {
        for (new_off, &old_off) in order.iter().enumerate() {
            if new_off != old_off {
                moved.insert(
                    first_dir + old_off as u32,
                    first_dir + new_off as u32,
                );
            }
        }
    }
    moved
}

fn remap_sparse<V>(map: &mut FxHashMap<u32, V>, moved: &FxHashMap<u32, u32>) {
    if map.is_empty() {
        return;
    }
    let old = std::mem::take(map);
    for (id, value) in old {
        let new_id = moved.get(&id).copied().unwrap_or(id);
        map.insert(new_id, value);
    }
}

#[derive(Default)]
struct DirOverflows {
    bytes: Vec<(u32, u64)>,
    files: Vec<(u32, u64)>,
    dirs: Vec<(u32, u32)>,
    modified: Vec<(u32, i64)>,
}

struct AggCtx<'a> {
    leaves: &'a ChunkedBytes,
    names: &'a NameDict,
    has_dir_allocs: bool,
    has_dir_sharings: bool,
    old_large_bytes: &'a [u64],
    old_large_files: &'a FxHashMap<u32, u64>,
    old_large_modified: &'a FxHashMap<u32, i64>,
    wide_dirs: &'a FxHashMap<u32, u32>,
    wide_leaves: &'a FxHashMap<u32, u32>,
    metric: Metric,
    sorted_flag: u8,
    seen: Option<&'a Seen>,
    updates: &'a Mutex<Vec<(u32, Vec<u8>)>>,
    overflows: &'a Mutex<DirOverflows>,
    perms: &'a Mutex<Vec<(u32, Vec<usize>)>>,
}

/// Totals returned up the recursion so parent directories do not need to
/// re-read overflow maps that have not yet been committed.
struct DirTotals {
    bytes: u64,
    files: u64,
    dirs: u32,
    modified: i64,
    read_error: bool,
    repacked_leaves: bool,
    needs_bytes_overflow: bool,
}

fn agg_dir(
    node: &mut DirSlot,
    dir_idx: u32,
    region: &mut [DirSlot],
    base: usize,
    depth: usize,
    ctx: &AggCtx<'_>,
) -> DirTotals {
    let dlen = dir_len_of(dir_idx, node, ctx.wide_dirs) as usize;
    let mut bytes = 0_u64;
    let mut files = 0_u64;
    let mut dirs = 1_u32;
    let mut modified = 0_i64;
    let mut below = false;

    if dlen > 0 {
        let start = node.first_dir as usize - base;
        let (block, rest) = region[start..].split_at_mut(dlen);
        let first_dir = node.first_dir as usize;
        let rest_base = base + start + dlen;
        let child_totals: Vec<DirTotals> =
            if depth < crate::tree::PARALLEL_LEVELS && dlen > 1 {
                let parts =
                    dir_runs(block, first_dir, rest, rest_base, ctx.wide_dirs);
                block
                    .par_iter_mut()
                    .enumerate()
                    .zip(parts)
                    .map(|((i, child), (run, rbase))| {
                        agg_dir(
                            child,
                            (first_dir + i) as u32,
                            run,
                            rbase,
                            depth + 1,
                            ctx,
                        )
                    })
                    .collect()
            } else {
                block
                    .iter_mut()
                    .enumerate()
                    .map(|(i, child)| {
                        agg_dir(
                            child,
                            (first_dir + i) as u32,
                            rest,
                            rest_base,
                            depth + 1,
                            ctx,
                        )
                    })
                    .collect()
            };
        for ct in &child_totals {
            below |= ct.read_error;
            modified = modified.max(ct.modified);
            bytes = ct.bytes.saturating_add(bytes);
            files += ct.files;
            dirs += ct.dirs;
        }
        // Sort child directories in place by `(metric desc, name asc)`.
        if dlen > 1 {
            // Pair each slot with its exact sort key from `child_totals` so
            // overflow byte/file totals compare accurately without waiting for
            // the post-pass overflow map commit.
            let mut order: Vec<(usize, u64)> = child_totals
                .iter()
                .enumerate()
                .map(|(i, ct)| {
                    let val = match ctx.metric {
                        Metric::Bytes => ct.bytes,
                        Metric::Files => ct.files,
                    };
                    (i, val)
                })
                .collect();
            let names = ctx.names;
            order.sort_unstable_by(|&(li, lv), &(ri, rv)| {
                compare_metric(
                    lv,
                    names.get_dir(block[li].name),
                    rv,
                    names.get_dir(block[ri].name),
                )
            });
            // Apply permutation in place via a small temporary copy of `block`
            // (only direct child directories, typically 1..20 entries).
            let changed_order =
                order.iter().enumerate().any(|(i, &(src, _))| i != src);
            if changed_order {
                let perm: Vec<usize> = order.iter().map(|&(i, _)| i).collect();
                let needs_remap = ctx.has_dir_allocs
                    || ctx.has_dir_sharings
                    || block.iter().zip(&child_totals).any(|(s, ct)| {
                        s.dir_len_raw() == DIR_LEN_OVERFLOW
                            || s.leaf_len_raw() == LEAF_LEN_OVERFLOW
                            || s.files_raw() == FILES_LO_OVERFLOW
                            || s.dirs_raw() == DIRS_LO_OVERFLOW
                            || s.modified.is_overflow()
                            || ct.repacked_leaves
                            || ct.needs_bytes_overflow
                    });
                let sorted: Vec<DirSlot> =
                    perm.iter().map(|&i| block[i]).collect();
                block.copy_from_slice(&sorted);
                if needs_remap {
                    lock_mu(ctx.perms).push((first_dir as u32, perm));
                }
            }
        }
    }

    // Fold direct leaves.
    let llen = leaf_len_of(dir_idx, node, ctx.wide_leaves);
    let mut repacked_leaves = false;
    if llen > 0 {
        let raw_block = ctx.leaves.get(node.leaf_loc);
        let header = BlockHeader::parse(raw_block);
        let needs_dedup =
            ctx.seen.is_some() && (header.flags & BLOCK_HAS_INODES != 0);
        let needs_sort = llen > 1 && (header.flags & ctx.sorted_flag == 0);
        if !needs_dedup && !needs_sort {
            // Fast path (~99 % of directories): sum directly over packed bytes
            // with zero allocation, zero name lookup, and zero repacking.
            let (lb, lf, ld, lm, lu) = LeafCursor::sum_totals(raw_block, llen);
            bytes = lb.saturating_add(bytes);
            files += lf;
            dirs += ld;
            modified = modified.max(lm);
            below |= lu;
        } else {
            let parent = node.parent_class();
            let mut cursor = LeafCursor::new(raw_block, llen, parent);
            let mut decoded: Vec<LeafRecord<'_>> =
                Vec::with_capacity(llen as usize);
            let mut changed = false;
            while let Some((_, mut rec)) = cursor.next_leaf() {
                debug_assert!(
                    rec.facts.inode.is_none()
                        || !records::reads_size(rec.extra.tag()),
                    "a clone record whose size could be de-duplicated away"
                );
                if rec.facts.bytes > 0
                    && let Some(seen) = ctx.seen
                    && let Some((dev, ino)) = rec.facts.inode
                    && !seen.insert((dev, ino.get()))
                {
                    rec.facts.bytes = 0;
                    changed = true;
                }
                bytes = rec.facts.bytes.saturating_add(bytes);
                files += rec.facts.files;
                dirs += rec.facts.dirs;
                modified = modified.max(rec.facts.modified);
                below |= rec.facts.read_error();
                decoded.push(rec);
            }
            if changed || needs_sort {
                let names = ctx.names;
                let metric = ctx.metric;
                decoded.sort_unstable_by(|left, right| {
                    compare_leaf_order(
                        metric,
                        left.facts.value(metric),
                        left.name.as_str(names),
                        left.facts.bytes,
                        right.facts.value(metric),
                        right.name.as_str(names),
                        right.facts.bytes,
                    )
                });
                let mut buf = Vec::with_capacity(raw_block.len());
                encode_block(&decoded, parent, ctx.sorted_flag, &mut buf);
                lock_mu(ctx.updates).push((dir_idx, buf));
                repacked_leaves = true;
            }
        }
    }

    if node.unread() != Unread::Own {
        node.set_unread(if below { Unread::Below } else { Unread::None });
    }
    let mut needs_bytes_overflow = false;
    if let Some(inline) = CompactBytes::try_inline(bytes) {
        node.bytes = inline;
    } else {
        needs_bytes_overflow = true;
        lock_mu(ctx.overflows).bytes.push((dir_idx, bytes));
    }
    if let Ok(f16) = u16::try_from(files)
        && f16 != u16::MAX
    {
        node.set_files_raw(u32::from(f16));
    } else {
        node.set_files_raw(FILES_LO_OVERFLOW);
        lock_mu(ctx.overflows).files.push((dir_idx, files));
    }
    if let Ok(d16) = u16::try_from(dirs)
        && d16 != u16::MAX
    {
        node.set_dirs_raw(u32::from(d16));
    } else {
        node.set_dirs_raw(DIRS_LO_OVERFLOW);
        lock_mu(ctx.overflows).dirs.push((dir_idx, dirs));
    }
    if let Some(compact) = CompactTime::try_inline(modified) {
        node.modified = compact;
    } else {
        node.modified = CompactTime::from_raw(CompactTime::OVERFLOW);
        lock_mu(ctx.overflows).modified.push((dir_idx, modified));
    }
    let _ = (
        ctx.old_large_bytes,
        ctx.old_large_files,
        ctx.old_large_modified,
    );
    DirTotals {
        bytes,
        files,
        dirs,
        modified,
        read_error: node.unread() != Unread::None,
        repacked_leaves,
        needs_bytes_overflow,
    }
}

struct ReorderCtx<'a> {
    names: &'a NameDict,
    has_dir_allocs: bool,
    has_dir_sharings: bool,
    large_bytes: &'a [u64],
    large_files: &'a FxHashMap<u32, u64>,
    wide_dirs: &'a FxHashMap<u32, u32>,
    metric: Metric,
    perms: &'a Mutex<Vec<(u32, Vec<usize>)>>,
}

fn reorder_dir(
    node: &DirSlot,
    dir_idx: u32,
    region: &mut [DirSlot],
    base: usize,
    depth: usize,
    ctx: &ReorderCtx<'_>,
) {
    let dlen = dir_len_of(dir_idx, node, ctx.wide_dirs) as usize;
    if dlen > 0 {
        let start = node.first_dir as usize - base;
        let (block, rest) = region[start..].split_at_mut(dlen);
        let first_dir = node.first_dir as usize;
        let rest_base = base + start + dlen;
        if depth < crate::tree::PARALLEL_LEVELS && dlen > 1 {
            let parts =
                dir_runs(block, first_dir, rest, rest_base, ctx.wide_dirs);
            block.par_iter_mut().enumerate().zip(parts).for_each(
                |((i, child), (run, rbase))| {
                    reorder_dir(
                        child,
                        (first_dir + i) as u32,
                        run,
                        rbase,
                        depth + 1,
                        ctx,
                    );
                },
            );
        } else {
            for (i, child) in block.iter_mut().enumerate() {
                reorder_dir(
                    child,
                    (first_dir + i) as u32,
                    rest,
                    rest_base,
                    depth + 1,
                    ctx,
                );
            }
        }
        if dlen > 1 {
            let names = ctx.names;
            let large_bytes = ctx.large_bytes;
            let large_files = ctx.large_files;
            let metric = ctx.metric;
            let mut order: Vec<(usize, u64)> = block
                .iter()
                .enumerate()
                .map(|(i, slot)| {
                    let val = match metric {
                        Metric::Bytes => slot.bytes.decode(large_bytes),
                        Metric::Files => {
                            let raw = slot.files_raw();
                            if raw == FILES_LO_OVERFLOW {
                                large_files
                                    .get(&((first_dir + i) as u32))
                                    .copied()
                                    .unwrap_or_else(|| u64::from(u16::MAX))
                            } else {
                                u64::from(raw)
                            }
                        }
                    };
                    (i, val)
                })
                .collect();
            order.sort_unstable_by(|&(li, lv), &(ri, rv)| {
                compare_metric(
                    lv,
                    names.get_dir(block[li].name),
                    rv,
                    names.get_dir(block[ri].name),
                )
            });
            let changed_order =
                order.iter().enumerate().any(|(i, &(src, _))| i != src);
            if changed_order {
                let perm: Vec<usize> = order.iter().map(|&(i, _)| i).collect();
                let needs_remap = ctx.has_dir_allocs
                    || ctx.has_dir_sharings
                    || block.iter().any(|s| {
                        s.dir_len_raw() == DIR_LEN_OVERFLOW
                            || s.leaf_len_raw() == LEAF_LEN_OVERFLOW
                            || s.files_raw() == FILES_LO_OVERFLOW
                            || s.dirs_raw() == DIRS_LO_OVERFLOW
                            || s.modified.is_overflow()
                    });
                let sorted: Vec<DirSlot> =
                    perm.iter().map(|&i| block[i]).collect();
                block.copy_from_slice(&sorted);
                if needs_remap {
                    lock_mu(ctx.perms).push((first_dir as u32, perm));
                }
            }
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "parallel top-down recursion state"
)]
fn classify_top_down_dirs<G>(
    block: &[DirSlot],
    block_base: usize,
    rest: &mut [DirSlot],
    rest_base: usize,
    leaves: &ChunkedBytes,
    names: &NameDict,
    wide_dirs: &FxHashMap<u32, u32>,
    wide_leaves: &FxHashMap<u32, u32>,
    depth: usize,
    decide: &G,
    leaf_repacks: &Mutex<Vec<(u32, Vec<u8>)>>,
) where
    G: Fn(
            Category,
            Option<Reclaim>,
            &[DirChildView<'_>],
            &[LeafChildView<'_>],
            &mut Vec<(Category, Option<Reclaim>)>,
            &mut Vec<(Category, Option<Reclaim>)>,
        ) + Sync,
{
    let visit_one = |child: &DirSlot,
                     child_idx: u32,
                     region: &mut [DirSlot],
                     rbase: usize| {
        let dlen = dir_len_of(child_idx, child, wide_dirs) as usize;
        let llen = leaf_len_of(child_idx, child, wide_leaves);
        if dlen == 0 && llen == 0 {
            return;
        }
        let parent_cat = child.category();
        let parent_rec = child.reclaim();
        // Fast path: when a directory has only leaves and the caller writes
        // empty `leaf_out` (indicating every leaf inherits parent), we avoid
        // even allocating `leaf_views` unless needed. Here we pass leaf views
        // only when `llen > 0`; `decide` skips per-leaf work when no artifact
        // hits inside the directory.
        let (sub_block, sub_rest, next_base) = if dlen > 0 {
            let start = child.first_dir as usize - rbase;
            let (sb, sr) = region[start..].split_at_mut(dlen);
            (sb, sr, rbase + start + dlen)
        } else {
            (&mut [][..], &mut [][..], rbase)
        };
        let mut dir_views = Vec::with_capacity(dlen);
        for (i, slot) in sub_block.iter().enumerate() {
            dir_views.push(DirChildView {
                id: NodeId::dir(child.first_dir + i as u32),
                name: names.get_dir(slot.name),
            });
        }
        let mut leaf_views = Vec::new();
        if llen > 0 {
            let raw = leaves.get(child.leaf_loc);
            // If `sub_block` is empty and no leaf needs inspection, `decide`
            // still needs leaf IDs to check `stores.artifacts`; decode light
            // views only when `llen > 0`.
            leaf_views.reserve(llen as usize);
            let mut cursor = LeafCursor::new(raw, llen, child.parent_class());
            while let Some((idx, rec)) = cursor.next_leaf() {
                leaf_views.push(LeafChildView {
                    id: NodeId::leaf(child_idx, idx),
                    name: rec.name.as_str(names),
                });
            }
        }
        let mut dir_out = Vec::with_capacity(dlen);
        let mut leaf_out = Vec::new();
        decide(
            parent_cat,
            parent_rec,
            &dir_views,
            &leaf_views,
            &mut dir_out,
            &mut leaf_out,
        );
        for (slot, (cat, rec)) in sub_block.iter_mut().zip(dir_out) {
            slot.set_category(cat);
            slot.set_reclaim(rec);
        }
        if llen > 0 {
            maybe_repack_leaf_classes(
                child_idx,
                child,
                llen,
                leaves,
                &leaf_out,
                leaf_repacks,
            );
        }
        if dlen > 0 {
            classify_top_down_dirs(
                sub_block,
                child.first_dir as usize,
                sub_rest,
                next_base,
                leaves,
                names,
                wide_dirs,
                wide_leaves,
                depth + 1,
                decide,
                leaf_repacks,
            );
        }
    };
    if depth < crate::tree::PARALLEL_LEVELS && block.len() > 1 {
        let parts = dir_runs(block, block_base, rest, rest_base, wide_dirs);
        block.par_iter().enumerate().zip(parts).for_each(
            |((i, child), (run, rbase))| {
                visit_one(child, (block_base + i) as u32, run, rbase);
            },
        );
    } else {
        for (i, child) in block.iter().enumerate() {
            visit_one(child, (block_base + i) as u32, rest, rest_base);
        }
    }
}

/// Repack a directory's leaf block only when at least one leaf's assigned
/// `(category, reclaim)` differs from its parent directory (or when the block
/// previously held stale overrides that must be cleared).
fn maybe_repack_leaf_classes(
    dir_idx: u32,
    dir: &DirSlot,
    llen: u32,
    leaves: &ChunkedBytes,
    leaf_out: &[(Category, Option<Reclaim>)],
    leaf_repacks: &Mutex<Vec<(u32, Vec<u8>)>>,
) {
    let parent = dir.parent_class();
    let raw = leaves.get(dir.leaf_loc);
    let header = BlockHeader::parse(raw);
    let had_override = header.flags & BLOCK_HAS_CLASS_OVERRIDE != 0;
    let any_diff = if leaf_out.is_empty() {
        false
    } else {
        leaf_out
            .iter()
            .any(|&(c, r)| c != parent.category || r != parent.reclaim)
    };
    if !had_override && !any_diff {
        return;
    }
    let sorted_flags = header.flags & (BLOCK_SORTED_BYTES | BLOCK_SORTED_FILES);
    let mut cursor = LeafCursor::new(raw, llen, parent);
    let mut decoded: Vec<LeafRecord<'_>> = Vec::with_capacity(llen as usize);
    while let Some((idx, mut rec)) = cursor.next_leaf() {
        if let Some(&(c, r)) = leaf_out.get(idx as usize) {
            rec.facts.category = c;
            rec.facts.reclaim = r;
        } else {
            rec.facts.category = parent.category;
            rec.facts.reclaim = parent.reclaim;
        }
        decoded.push(rec);
    }
    let mut buf = Vec::with_capacity(raw.len());
    encode_block(&decoded, parent, sorted_flags, &mut buf);
    lock_mu(leaf_repacks).push((dir_idx, buf));
}

#[allow(
    clippy::too_many_arguments,
    reason = "parallel bottom-up recursion state"
)]
fn clear_protected_reclaim(
    node: &mut DirSlot,
    dir_idx: u32,
    region: &mut [DirSlot],
    base: usize,
    leaves: &ChunkedBytes,
    wide_dirs: &FxHashMap<u32, u32>,
    wide_leaves: &FxHashMap<u32, u32>,
    depth: usize,
    repacks: &Mutex<Vec<(u32, Vec<u8>)>>,
) {
    let dlen = dir_len_of(dir_idx, node, wide_dirs) as usize;
    let mut any_child_none = if dlen > 0 {
        let start = node.first_dir as usize - base;
        let (block, rest) = region[start..].split_at_mut(dlen);
        let first_dir = node.first_dir as usize;
        let rest_base = base + start + dlen;
        if depth < crate::tree::PARALLEL_LEVELS && dlen > 1 {
            let parts = dir_runs(block, first_dir, rest, rest_base, wide_dirs);
            block.par_iter_mut().enumerate().zip(parts).for_each(
                |((i, child), (run, rbase))| {
                    clear_protected_reclaim(
                        child,
                        (first_dir + i) as u32,
                        run,
                        rbase,
                        leaves,
                        wide_dirs,
                        wide_leaves,
                        depth + 1,
                        repacks,
                    );
                },
            );
        } else {
            for (i, child) in block.iter_mut().enumerate() {
                clear_protected_reclaim(
                    child,
                    (first_dir + i) as u32,
                    rest,
                    rest_base,
                    leaves,
                    wide_dirs,
                    wide_leaves,
                    depth + 1,
                    repacks,
                );
            }
        }
        block.iter().any(|child| child.reclaim().is_none())
    } else {
        false
    };
    let llen = leaf_len_of(dir_idx, node, wide_leaves);
    if node.reclaim().is_some() && !any_child_none && llen > 0 {
        let raw = leaves.get(node.leaf_loc);
        if BlockHeader::parse(raw).flags & BLOCK_HAS_CLASS_OVERRIDE != 0 {
            let mut cursor = LeafCursor::new(raw, llen, node.parent_class());
            while let Some((_, rec)) = cursor.next_leaf() {
                if rec.facts.reclaim.is_none() {
                    any_child_none = true;
                    break;
                }
            }
        }
    }
    if node.reclaim().is_some() && any_child_none {
        let old_parent = node.parent_class();
        node.set_reclaim(None);
        if llen > 0 {
            let new_parent = node.parent_class();
            let raw = leaves.get(node.leaf_loc);
            let sorted_flags = BlockHeader::parse(raw).flags
                & (BLOCK_SORTED_BYTES | BLOCK_SORTED_FILES);
            let mut cursor = LeafCursor::new(raw, llen, old_parent);
            let mut decoded: Vec<LeafRecord<'_>> =
                Vec::with_capacity(llen as usize);
            while let Some((_, rec)) = cursor.next_leaf() {
                decoded.push(rec);
            }
            let mut buf = Vec::with_capacity(raw.len());
            encode_block(&decoded, new_parent, sorted_flags, &mut buf);
            lock_mu(repacks).push((dir_idx, buf));
        }
    }
}

/// Lock-free / batched collector for [`crate::sharing::refresh`].
///
/// Wholly shared directories (`ALL_SHARED`, ~85 % of directories with sharing)
/// set one bit in a 1-bit-per-directory bitmap (~0.95 MiB on a whole disk)
/// with zero heap allocation; only directories needing a tiered table record
/// flush in small batches into [`SharingTable`] and a sparse `(dir_idx, ref)`
/// list.
pub(crate) struct SharingCollector {
    all_shared: Vec<AtomicU64>,
    table: Mutex<(SharingTable, Vec<SparseSharingEntry>)>,
    leaf_clears: Mutex<Vec<NodeId>>,
}

impl SharingCollector {
    fn new(dir_count: usize) -> Self {
        let words = dir_count.div_ceil(64);
        let mut all_shared = Vec::with_capacity(words);
        all_shared.resize_with(words, || AtomicU64::new(0));
        Self {
            all_shared,
            table: Mutex::default(),
            leaf_clears: Mutex::default(),
        }
    }

    pub(crate) fn clear_leaf(&self, id: NodeId) {
        lock_mu(&self.leaf_clears).push(id);
    }

    pub(crate) fn record_dir(
        &self,
        id: NodeId,
        dir_bytes: u64,
        dir_files: u64,
        sharing: Option<Sharing>,
        batch: &mut Vec<(u32, u64, Sharing)>,
    ) {
        let dir_idx = id.dir_index();
        match sharing {
            None => {}
            Some(summary) if is_all_shared(&summary, dir_files, dir_bytes) => {
                let idx = dir_idx as usize;
                self.all_shared[idx >> 6]
                    .fetch_or(1_u64 << (idx & 63), AtomicOrdering::Relaxed);
            }
            Some(summary) => {
                batch.push((dir_idx, dir_bytes, summary));
                if batch.len() >= 128 {
                    self.flush_batch(batch);
                }
            }
        }
    }

    pub(crate) fn flush_batch(&self, batch: &mut Vec<(u32, u64, Sharing)>) {
        if batch.is_empty() {
            return;
        }
        let mut guard = lock_mu(&self.table);
        let (table, entries) = &mut *guard;
        for (dir_idx, dir_bytes, summary) in batch.drain(..) {
            let r = table.push(summary, dir_bytes);
            entries.push(SparseSharingEntry {
                dir_idx,
                sharing: r,
            });
        }
        drop(guard);
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn file(bytes: u64) -> Facts {
        Facts::entry(NodeKind::File, bytes)
    }

    fn names(node: Node<'_>) -> Vec<&str> {
        node.children().iter().map(Node::name).collect()
    }

    fn sample() -> Tree {
        Tree::build(|builder| {
            let deep = builder.leaf("deep", file(7), None);
            let nested = builder.directory(
                "child",
                Facts::directory(),
                None,
                vec![deep],
            );
            let direct = builder.leaf(
                "direct",
                file(5),
                Some(Allocation {
                    bytes: 5,
                    identity: None,
                    links: 1,
                    followed: false,
                    clone: None,
                }),
            );
            let empty = builder.leaf("", file(0), None);
            builder.directory(
                "root",
                Facts::directory(),
                None,
                vec![nested, direct, empty],
            )
        })
    }

    /// Directories live in a 28-byte slot; leaves live in variable-width byte
    /// blocks.
    #[test]
    fn a_node_stays_small() {
        assert_eq!(size_of::<Facts>(), 48);
        assert_eq!(size_of::<DirSlot>(), 28);
    }

    #[test]
    fn permutations_keep_every_record_at_its_requested_destination() {
        use crate::test_rng::Rng;

        for seed in 0..256 {
            let mut rng = Rng::new(seed);
            let len = match seed {
                0 => 0,
                1 => 1,
                2 => 16 * 1024 - 1,
                3 => 16 * 1024,
                4 => 16 * 1024 + 1,
                _ => usize::try_from(rng.below(100_000)).expect("small"),
            };
            let base = u32::try_from(rng.below(100)).expect("small");
            let mut dirs: Vec<_> = (0..len)
                .map(|index| DirSlot {
                    name: DirNameRef(Store::index(index)),
                    bytes: CompactBytes::try_inline(index as u64).unwrap(),
                    files_dirs: (Store::index(index) & 0xFFFF) | (1 << 16),
                    modified: CompactTime::ZERO,
                    first_dir: Store::index(index),
                    leaf_loc: BlockLoc::EMPTY,
                    meta: 0,
                })
                .collect();
            let mut target: Vec<_> = (base..base + Store::index(len)).collect();
            match seed % 4 {
                0 => {}
                1 => target.reverse(),
                2 if len > 0 => target.rotate_left(1),
                _ => rng.shuffle(&mut target),
            }
            let mut expected = vec![0; len];
            for (index, &destination) in target.iter().enumerate() {
                expected[(destination - base) as usize] = index;
            }
            permute(&mut dirs, &mut target, base);
            for (index, dir) in dirs.iter().enumerate() {
                let source = expected[index];
                assert_eq!(dir.bytes.decode(&[]), source as u64, "{seed}");
                assert_eq!(dir.name.0, Store::index(source), "{seed}");
                assert_eq!(dir.first_dir, Store::index(source), "{seed}");
                assert_eq!(target[index], base + Store::index(index), "{seed}");
            }
        }
    }

    #[test]
    fn a_built_tree_reads_back() {
        let tree = sample();
        let root = tree.root();
        assert_eq!(root.name(), "root");
        assert_eq!(names(root), ["child", "direct", ""]);
        let deep = root.children().at(0).children().at(0);
        assert_eq!(deep.name(), "deep");
        assert_eq!(deep.bytes, 7);
        assert_eq!(
            root.children().at(1).allocation().map(|a| a.bytes),
            Some(5)
        );
        assert!(root.children().at(2).children().is_empty());
    }

    #[test]
    fn a_long_name_and_many_children_survive() {
        let long = "é".repeat(300);
        let tree = Tree::build(|builder| {
            let children = (0..1000)
                .map(|index| {
                    builder.leaf(&format!("{index}"), file(index), None)
                })
                .chain(std::iter::once(builder.leaf(&long, file(1), None)))
                .collect();
            builder.directory("root", Facts::directory(), None, children)
        });
        let children = tree.root().children();
        assert_eq!(children.len(), 1001);
        assert_eq!(children.at(999).name(), "999");
        assert_eq!(children.at(999).bytes, 999);
        assert_eq!(children.at(1000).name(), long);
    }

    #[test]
    fn writes_reach_the_tree_and_children_reorder_in_place() {
        let mut tree = sample();
        {
            let mut root = tree.root_mut();
            root.facts_mut().bytes = 12;
            root.for_each_child_mut(|mut child| {
                child.facts_mut().unread = Unread::Own;
            });
            root.sort_children_by(|left, right| left.name.cmp(right.name));
            root.child_mut(0).expect("a child").facts_mut().modified = 9;
        }
        let root = tree.root();
        assert_eq!(root.bytes, 12);
        assert_eq!(names(root), ["", "child", "direct"]);
        assert_eq!(root.children().at(0).modified, 9);
        assert!(root.children().iter().all(|child| child.read_error()));
        assert_eq!(root.children().at(1).children().at(0).name(), "deep");
    }

    #[test]
    fn sharing_is_rewritten_in_place() {
        let mut tree = sample();
        {
            let mut root = tree.root_mut();
            root.set_sharing(Some(Sharing::default()));
        }
        let used = tree.storage_bytes().used;
        {
            let mut root = tree.root_mut();
            root.set_sharing(Some(Sharing {
                files: 3,
                ..Sharing::default()
            }));
        }
        assert_eq!(tree.storage_bytes().used, used);
        assert_eq!(tree.root().stored_sharing().map(|s| s.files), Some(3));
        tree.root_mut().set_sharing(None);
        assert!(tree.root().stored_sharing().is_none());
    }

    #[test]
    fn a_node_can_hold_an_allocation_and_sharing() {
        let mut tree = sample();
        let mut root = tree.root_mut();
        let mut direct = root.child_mut(1).expect("direct");
        direct.set_sharing(None);
        assert_eq!(direct.node().allocation().map(|a| a.bytes), Some(5));
        direct.set_sharing(Some(Sharing {
            files: 2,
            ..Sharing::default()
        }));
        let node = direct.node();
        assert_eq!(node.allocation().map(|a| a.bytes), Some(5));
        assert_eq!(node.stored_sharing().map(|s| s.files), Some(2));
        direct.set_sharing(None);
        assert_eq!(direct.node().allocation().map(|a| a.bytes), Some(5));
        assert!(direct.node().stored_sharing().is_none());
    }

    #[test]
    fn a_copy_outlives_its_source() {
        let source = sample();
        let copy = source.clone();
        drop(source);
        assert_eq!(copy.root().children().len(), 3);
        assert_eq!(
            copy.root().children().at(0).children().at(0).name(),
            "deep"
        );
        let subtree = {
            let source = sample();
            Tree::copy_of(source.root().children().at(0))
        };
        assert_eq!(subtree.root().name(), "child");
        assert_eq!(subtree.root().children().len(), 1);
    }

    /// Everything below two nodes reads the same, names included.
    fn assert_same(left: Node<'_>, right: Node<'_>) {
        assert_eq!(left.bytes, right.bytes, "{}", left.name());
        assert_eq!(left.kind, right.kind, "{}", left.name());
        assert_eq!(left.allocation(), right.allocation(), "{}", left.name());
        assert_eq!(
            left.stored_sharing().map(|s| s.files),
            right.stored_sharing().map(|s| s.files),
            "{}",
            left.name()
        );
        assert_eq!(names(left), names(right));
        for (left, right) in left.children().iter().zip(right.children()) {
            assert_same(left, right);
        }
    }

    #[test]
    fn a_whole_tree_copied_into_a_build_keeps_its_records() {
        let mut source = sample();
        let shared = |files| {
            Some(Sharing {
                files,
                ..Sharing::default()
            })
        };
        {
            let mut root = source.root_mut();
            root.set_sharing(shared(1));
            root.child_mut(1).expect("direct").set_sharing(shared(2));
            root.child_mut(0).expect("child").set_sharing(shared(3));
        }
        let allocation = Allocation {
            bytes: 9,
            identity: None,
            links: 1,
            followed: false,
            clone: None,
        };
        let mut before_draft = Draft::entry("before", NodeKind::File, 9);
        before_draft.allocation = Some(Box::new(allocation));
        before_draft.sharing = shared(4).map(Box::new);
        let tree = Tree::build(|builder| {
            let before = builder.draft(&before_draft);
            let other = builder.leaf("other", file(1), None);
            let other = builder.directory(
                "other-dir",
                Facts::directory(),
                None,
                vec![other],
            );
            let reused = builder.copy_named(source.root(), "reused");
            builder.directory(
                "top",
                Facts::directory(),
                None,
                vec![before, other, reused],
            )
        });
        let reused = tree.root().children().at(2);
        assert_eq!(reused.name(), "reused");
        assert_same(reused, source.root());
        let before = tree.root().children().at(0);
        assert_eq!(before.allocation().map(|a| a.bytes), Some(9));
        assert_eq!(before.stored_sharing().map(|s| s.files), Some(4));
    }

    fn every_record(builder: &Builder, salt: u64) -> Vec<Built<'_>> {
        use crate::sharing::CloneInfo;
        let info = |private| CloneInfo {
            device: 4,
            id: salt,
            references: 2,
            private_bytes: private,
            data_bytes: 10,
        };
        let clone = |private| Allocation {
            bytes: 10,
            identity: None,
            links: 1,
            followed: false,
            clone: Some(info(private)),
        };
        let mut tracked = file(10);
        tracked.inode = Some((4, NonZeroU64::new(salt).expect("inode")));
        let link = Allocation {
            identity: Some((4, salt)),
            links: 2,
            clone: None,
            ..clone(None)
        };
        [
            (file(10), clone(Some(0)), records::SHARED),
            (file(10), clone(Some(salt)), records::CLONE),
            (tracked, link, records::LINK),
            (tracked, clone(Some(0)), records::FULL),
        ]
        .into_iter()
        .map(|(facts, allocation, tag)| {
            builder.leaf(&format!("{tag}"), facts, Some(allocation))
        })
        .collect()
    }

    #[test]
    fn a_whole_tree_copied_into_a_build_keeps_every_allocation_table() {
        let source = Tree::build(|builder| {
            let files = every_record(builder, 7);
            builder.directory("source", Facts::directory(), None, files)
        });
        let tree = Tree::build(|builder| {
            let before = every_record(builder, 3);
            let before =
                builder.directory("before", Facts::directory(), None, before);
            let reused = builder.copy_named(source.root(), "reused");
            builder.directory(
                "top",
                Facts::directory(),
                None,
                vec![before, reused],
            )
        });
        assert_same(tree.root().children().at(1), source.root());
        let again = Tree::build(|builder| {
            let files = every_record(builder, 3);
            builder.directory("before", Facts::directory(), None, files)
        });
        assert_same(tree.root().children().at(0), again.root());
        assert_same(tree.clone().root(), tree.root());
        assert_eq!(tree.side_records().0, 8);
    }

    #[test]
    fn leaf_batches_rebase_names_and_every_allocation_table() {
        let source = Tree::build(|builder| {
            let files = every_record(builder, 7);
            builder.directory("source", Facts::directory(), None, files)
        });
        let tree = Tree::build(|builder| {
            let mut children = Vec::new();
            for _ in 0..3 {
                let mut files = builder.leaves(
                    source.root().children().iter().take(2).map(|node| {
                        (node.name(), *node.facts(), node.allocation())
                    }),
                );
                builder.extend_leaves(
                    source.root().children().iter().skip(2).map(|node| {
                        (node.name(), *node.facts(), node.allocation())
                    }),
                    &mut files,
                );
                children.push(builder.directory(
                    "batch",
                    Facts::directory(),
                    None,
                    files,
                ));
            }
            builder.directory("root", Facts::directory(), None, children)
        });
        assert_eq!(tree.side_records().0, 10);
        for batch in tree.root().children() {
            assert_same(batch, source.root());
        }
    }

    #[test]
    fn random_batches_read_as_individually_placed_files() {
        use crate::test_rng::Rng;

        for seed in 0..200 {
            let mut rng = Rng::new(seed);
            let source = Tree::build(|builder| {
                let mut files = Vec::new();
                for _ in 0..=rng.below(16) {
                    files.extend(every_record(builder, rng.below(5) + 1));
                    let name =
                        "é🦀".repeat(if seed % 5 == 0 { 512 } else { 3 });
                    files.push(builder.leaf(
                        &name,
                        file(rng.below(100_000)),
                        None,
                    ));
                }
                builder.directory("root", Facts::directory(), None, files)
            });
            let tree = Tree::build(|builder| {
                let mut files = Vec::new();
                let mut remaining = source.root().children().iter();
                while remaining.len() > 0 {
                    let count = usize::try_from(rng.below(8)).expect("small");
                    builder.extend_leaves(
                        remaining.by_ref().take(count).map(|node| {
                            (node.name(), *node.facts(), node.allocation())
                        }),
                        &mut files,
                    );
                }
                builder.directory("root", Facts::directory(), None, files)
            });
            assert_same(tree.root(), source.root());
            assert_eq!(tree.side_records(), source.side_records(), "{seed}");
            for (actual, expected) in
                tree.root().children().iter().zip(source.root().children())
            {
                assert_eq!(
                    format!("{:?}", actual.facts()),
                    format!("{:?}", expected.facts()),
                    "seed {seed}"
                );
            }
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "could be de-duplicated away")]
    fn an_inode_on_a_clone_that_reads_its_size_is_caught() {
        let mut tree = Tree::build(|builder| {
            let files = every_record(builder, 5);
            builder.directory("root", Facts::directory(), None, files)
        });
        {
            let mut root = tree.root_mut();
            let mut shared = root.child_mut(0).expect("the shared clone");
            shared.facts_mut().inode =
                NonZeroU64::new(5).map(|inode| (4, inode));
        }
        crate::tree::aggregate(&mut tree, Metric::Bytes);
    }

    #[test]
    fn a_tree_moves_to_another_thread() {
        let tree = sample();
        let count = std::thread::spawn(move || tree.root().children().len())
            .join()
            .expect("joined");
        assert_eq!(count, 3);
    }

    #[test]
    fn sorting_a_visitor_block_keeps_edits_with_the_named_children() {
        let mut root = Draft::directory("root");
        root.children = vec![
            Draft::entry("c", NodeKind::File, 30),
            Draft::directory("b"),
            Draft::entry("a", NodeKind::File, 10),
        ];
        let edit = |mut block: Block<'_>| {
            if !block.is_empty() {
                block.sort_by(|left, right| left.name.cmp(right.name));
                block.facts_mut(0).modified = 11;
                block.facts_mut(1).modified = 22;
            }
        };
        for bottom_up in [true, false] {
            let mut tree = Tree::from(&root);
            if bottom_up {
                tree.par_bottom_up(|_| {}, |_, block| edit(block));
            } else {
                tree.par_top_down(|_, block| edit(block), |_, _| {});
            }
            let children: Vec<_> = tree
                .root()
                .children()
                .iter()
                .map(|node| (node.name(), node.modified))
                .collect();
            assert_eq!(children, [("a", 11), ("b", 22), ("c", 0)]);
        }
    }

    #[test]
    fn top_down_writes_every_node_once_from_its_parent() {
        fn draft(name: &str, depth: usize) -> Draft {
            let mut node = Draft::directory(name);
            if depth < crate::tree::PARALLEL_LEVELS + 3 {
                node.children = (0..3)
                    .map(|index| draft(&format!("{name}/{index}"), depth + 1))
                    .collect();
            }
            node.children.push(Draft::entry(
                format!("{name}/file").as_str(),
                NodeKind::File,
                0,
            ));
            node.children
                .push(Draft::directory(format!("{name}/empty").as_str()));
            node
        }
        fn check(node: Node<'_>, depth: i64, nodes: &mut usize) {
            *nodes += 1;
            assert_eq!(node.bytes, 1, "{} written once", node.name());
            assert_eq!(node.modified, depth, "{} at its depth", node.name());
            for child in node.children() {
                check(child, depth + 1, nodes);
            }
        }
        let mut tree = Tree::from(draft("root", 0));
        tree.par_bottom_up(
            |_| {},
            |_, mut block| {
                block.sort_by(|left, right| right.name.cmp(left.name));
            },
        );
        tree.par_top_down(
            |root, mut block| {
                root.bytes += 1;
                root.modified = 0;
                block.for_each_facts_mut(|child| {
                    child.bytes += 1;
                    child.modified = 1;
                });
            },
            |parent, mut block| {
                block.for_each_facts_mut(|child| {
                    child.bytes += 1;
                    child.modified = parent.modified + 1;
                });
            },
        );
        let mut nodes = 0;
        check(tree.root(), 0, &mut nodes);
        let expected_nodes =
            tree.root().files as usize + tree.root().dirs as usize;
        assert!(nodes > 0 && expected_nodes > 0);
    }

    #[test]
    fn a_tree_built_on_every_worker_holds_every_node() {
        let tree = Tree::build(|builder| {
            let children = (0..64)
                .into_par_iter()
                .map(|dir| {
                    let names: Vec<String> = (0..100)
                        .map(|index| format!("{dir}-{index}"))
                        .collect();
                    let files = builder.leaves(
                        names.iter().map(|name| (name.as_str(), file(1), None)),
                    );
                    builder.directory(
                        &format!("{dir}"),
                        Facts::directory(),
                        None,
                        files,
                    )
                })
                .collect();
            builder.directory("root", Facts::directory(), None, children)
        });
        let root = tree.root();
        assert_eq!(root.children().len(), 64);
        assert!(root.children().iter().enumerate().all(|(dir, child)| {
            child.children().len() == 100
                && child.children().at(99).name() == format!("{dir}-99")
        }));
        let bytes = tree.storage_bytes();
        assert!(bytes.used > 0 && bytes.used <= bytes.reserved);
    }

    /// Recursive Draft oracle: aggregates and orders a plain heap Draft tree so
    /// we can differentially verify our compact Tree representation across
    /// random trees, metrics, and edge-case values.
    fn oracle_aggregate(draft: &mut Draft, metric: Metric) {
        if !draft.kind.is_dir() {
            return;
        }
        let mut bytes = 0_u64;
        let mut files = 0_u64;
        let mut dirs = 1_u32;
        let mut modified = 0_i64;
        let mut below = false;
        for child in &mut draft.children {
            oracle_aggregate(child, metric);
            below |= child.read_error();
            modified = modified.max(child.modified);
            bytes = child.bytes.saturating_add(bytes);
            files += child.files;
            dirs += child.dirs;
        }
        if draft.unread != Unread::Own {
            draft.unread = if below { Unread::Below } else { Unread::None };
        }
        draft.bytes = bytes;
        draft.files = files;
        draft.dirs = dirs;
        draft.modified = modified;
        draft.children.sort_by(|l, r| {
            r.value(metric)
                .cmp(&l.value(metric))
                .then_with(|| l.name.cmp(&r.name))
        });
    }

    fn assert_matches_draft(node: Node<'_>, draft: &Draft) {
        assert_eq!(node.name(), &*draft.name);
        assert_eq!(node.kind, draft.kind);
        assert_eq!(node.bytes, draft.bytes);
        assert_eq!(node.files, draft.files);
        assert_eq!(node.dirs, draft.dirs);
        assert_eq!(node.modified, draft.modified);
        assert_eq!(node.unread, draft.unread);
        assert_eq!(node.category, draft.category);
        assert_eq!(node.reclaim, draft.reclaim);
        assert_eq!(node.inode, draft.inode);
        assert_eq!(node.allocation(), draft.allocation.as_deref().copied());
        assert_eq!(node.children().len(), draft.children.len());
        // Verify both forward and reverse iteration match the oracle.
        let forward: Vec<_> = node.children().iter().collect();
        let mut reverse: Vec<_> = node.children().iter().rev().collect();
        reverse.reverse();
        assert_eq!(forward.len(), reverse.len());
        for (idx, (child, exp)) in
            forward.iter().zip(&draft.children).enumerate()
        {
            assert_eq!(child.name(), reverse[idx].name());
            assert_eq!(node.children().at(idx).name(), &*exp.name);
            assert_matches_draft(*child, exp);
        }
    }

    fn arb_draft(depth: u32) -> impl Strategy<Value = Draft> {
        let name = prop_oneof![
            Just("index.js".to_owned()),
            Just("mod.rs".to_owned()),
            Just("README.md".to_owned()),
            Just("a".to_owned()),
            "[a-z0-9._-]{1,12}",
        ];
        let leaf = (
            name.clone(),
            prop_oneof![
                Just(NodeKind::File),
                Just(NodeKind::Symlink),
                Just(NodeKind::Other),
            ],
            prop_oneof![
                Just(0_u64),
                (1_u64..10).prop_map(|n| n * 4096),
                Just(1_u64 << 35),
                any::<u64>(),
            ],
            prop_oneof![
                Just(0_i64),
                Just(1_700_000_000_i64),
                1_699_999_950_i64..1_700_000_050,
                Just(-500_i64),
                Just(5_000_000_000_i64),
            ],
        )
            .prop_map(|(n, k, b, m)| {
                let mut d = Draft::entry(n, k, b);
                d.modified = m;
                d
            });
        if depth == 0 {
            leaf.boxed()
        } else {
            prop_oneof![
                leaf,
                (
                    name,
                    any::<bool>(),
                    any::<Option<u32>>(),
                    prop::collection::vec(arb_draft(depth - 1), 0..6),
                )
                    .prop_map(
                        |(n, err, identity, children)| {
                            let mut d = Draft::directory(n);
                            d.allocation = identity.map(|id| {
                                Box::new(Allocation {
                                    bytes: 4096,
                                    identity: Some((1, u64::from(id))),
                                    links: 2,
                                    followed: false,
                                    clone: None,
                                })
                            });
                            d.unread = Unread::own(err);
                            let mut seen = rustc_hash::FxHashSet::default();
                            d.children = children
                                .into_iter()
                                .filter(|c| seen.insert(c.name.clone()))
                                .collect();
                            d
                        }
                    )
            ]
            .boxed()
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// Differential oracle: building from `Draft`, aggregating by Bytes,
        /// reordering to Files, and back to Bytes must match the recursive
        /// Draft oracle on every node and child order.
        #[test]
        fn compact_tree_matches_draft_oracle(mut draft in arb_draft(3)) {
            let mut tree = Tree::from(&draft);
            // Unaggregated insertion order must match verbatim.
            assert_matches_draft(tree.root(), &draft);

            for metric in [Metric::Bytes, Metric::Files, Metric::Bytes] {
                oracle_aggregate(&mut draft, metric);
                crate::tree::aggregate(&mut tree, metric);
                assert_matches_draft(tree.root(), &draft);

                let other = metric.toggled();
                oracle_aggregate(&mut draft, other);
                crate::tree::reorder(&mut tree, other);
                assert_matches_draft(tree.root(), &draft);
            }
        }

        /// Oracle for checkpointed random access (`Children::get`, including
        /// `merged_get` binary search) across directories with more than
        /// `SKIP_STRIDE` leaves mixed with subdirectories and value/name ties.
        #[test]
        fn large_directory_random_access_matches_iteration(
            leaf_count in 260_usize..600,
            dir_count in 0_usize..40,
            seed in any::<u64>(),
        ) {
            let mut state = seed.wrapping_add(1);
            let mut next_u64 = || {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                state
            };

            let mut root = Draft::directory("root");
            for i in 0..dir_count {
                let mut d = Draft::directory(format!("item-{i:04}"));
                let sub_files = (next_u64() % 4) as usize + 1;
                for j in 0..sub_files {
                    let bytes = (next_u64() % 12) * 4096;
                    d.children.push(Draft::entry(
                        format!("f{j}"),
                        NodeKind::File,
                        bytes,
                    ));
                }
                root.children.push(d);
            }
            for i in 0..leaf_count {
                // Intentionally allow names that collide with dir names and
                // repeat byte sizes to exercise tie-breaking in `merged_get`.
                let name = if i < dir_count && i % 5 == 0 {
                    format!("item-{i:04}")
                } else {
                    format!("leaf-{i:04}")
                };
                let bytes = (next_u64() % 16) * 4096;
                root.children
                    .push(Draft::entry(name, NodeKind::File, bytes));
            }

            let mut tree = Tree::from(&root);
            let check_all = |tree: &Tree| {
                let children = tree.root().children();
                let all: Vec<Node<'_>> = children.iter().collect();
                assert_eq!(all.len(), children.len());
                for (k, want) in all.iter().enumerate() {
                    let got = children.get(k).expect("in-bounds child");
                    assert_eq!(got.id(), want.id());
                    assert_eq!(got.name(), want.name());
                    assert_eq!(got.bytes, want.bytes);
                    assert_eq!(got.files, want.files);
                }
                assert!(children.get(all.len()).is_none());
            };

            // 1. LeavesThenDirs
            check_all(&tree);

            // 2. ByBytes
            crate::tree::aggregate(&mut tree, Metric::Bytes);
            check_all(&tree);

            // 3. ByFiles
            crate::tree::reorder(&mut tree, Metric::Files);
            check_all(&tree);

            // 4. Custom order
            tree.root_mut()
                .sort_children_by(|a, b| a.name.cmp(b.name));
            check_all(&tree);
        }
    }

    #[test]
    fn wholly_shared_directory_uses_zero_side_table_records_after_refresh() {
        let mut root = Draft::directory("root");
        for (idx, name) in ["a.bin", "b.bin"].into_iter().enumerate() {
            let mut f = Draft::entry(name, NodeKind::File, 4096);
            f.allocation = Some(Box::new(Allocation {
                bytes: 4096,
                identity: Some((1, idx as u64 + 1)),
                links: 1,
                followed: false,
                clone: Some(crate::sharing::CloneInfo {
                    device: 1,
                    id: idx as u64 + 100,
                    references: 2,
                    private_bytes: Some(0),
                    data_bytes: 4096,
                }),
            }));
            root.children.push(f);
        }
        let mut tree = Tree::from(&root);
        crate::tree::aggregate(&mut tree, Metric::Bytes);
        let summary = tree.root().stored_sharing().expect("shared summary");
        assert_eq!(summary.files, 2);
        assert_eq!(summary.bytes, 8192);
        assert_eq!(summary.private_bytes, 0);
        // Both files are wholly shared clones with external siblings, so the
        // directory must land in the 0-byte `SHARING_ALL` mode instead of
        // allocating a side-table entry.
        assert_eq!(tree.side_records().1, 0);
    }

    #[test]
    fn clearing_sharing_on_leaf_root_removes_stale_sharing() {
        let sample_sharing = Sharing {
            files: 1,
            bytes: 4096,
            private_bytes: 0,
            duplicate_bytes: 0,
            unknown_files: 0,
            groups_truncated: false,
            estimate: None,
        };
        let sample_alloc = Allocation {
            bytes: 4096,
            identity: Some((1, 7)),
            links: 2,
            followed: false,
            clone: None,
        };

        for with_alloc in [false, true] {
            let mut draft = Draft::entry("solo.bin", NodeKind::File, 4096);
            if with_alloc {
                draft.inode = Some((1, NonZeroU64::new(7).unwrap()));
                draft.allocation = Some(Box::new(sample_alloc));
            }
            draft.sharing = Some(Box::new(sample_sharing));
            let mut tree = Tree::from(&draft);
            assert_eq!(tree.root().stored_sharing(), Some(sample_sharing));
            assert_eq!(
                tree.root().allocation(),
                with_alloc.then_some(sample_alloc)
            );

            // `sharing::refresh` clears stale sharing on an unshared leaf root.
            crate::sharing::refresh(&mut tree);
            assert_eq!(tree.root().stored_sharing(), None);
            assert_eq!(
                tree.root().allocation(),
                with_alloc.then_some(sample_alloc)
            );

            // Setting and clearing again via `NodeMut` must never resurrect
            // the original sharing.
            tree.root_mut().set_sharing(Some(sample_sharing));
            assert_eq!(tree.root().stored_sharing(), Some(sample_sharing));
            tree.root_mut().set_sharing(None);
            assert_eq!(tree.root().stored_sharing(), None);
        }
    }

    #[test]
    fn nodemut_reborrow_syncs_mutations_back_to_outer_handle() {
        let mut draft = Draft::directory("root");
        draft
            .children
            .push(Draft::entry("a.bin", NodeKind::File, 4096));
        let mut tree = Tree::from(&draft);

        {
            let mut outer = tree.root_mut();
            {
                let mut inner = outer.reborrow();
                inner.facts_mut().bytes = 12_288;
                {
                    let mut deeper = inner.reborrow();
                    deeper.facts_mut().modified = 1_700_000_042;
                }
                assert_eq!(inner.modified, 1_700_000_042);
            }
            // Outer handle must immediately see mutations from `reborrow`, and
            // mutating another field on `outer` must preserve them.
            assert_eq!(outer.bytes, 12_288);
            assert_eq!(outer.modified, 1_700_000_042);
            outer.facts_mut().unread = Unread::Below;
        }

        assert_eq!(tree.root().bytes, 12_288);
        assert_eq!(tree.root().modified, 1_700_000_042);
        assert_eq!(tree.root().unread, Unread::Below);
    }

    #[test]
    fn directory_packed_preserves_leaf_classes_when_parent_has_non_default_class()
     {
        let tree = Tree::build(|builder| {
            let mut explicit = Facts::entry(NodeKind::File, 8192);
            explicit.category = Category::Code;
            let leaves = [
                ("plain.bin", Facts::entry(NodeKind::File, 4096), None),
                ("code.rs", explicit, None),
            ];
            let packed = builder.pack_leaves_sorted(leaves.into_iter());
            let mut dir_facts = Facts::directory();
            dir_facts.category = Category::Cache;
            dir_facts.reclaim = Some(Reclaim::Regenerable);
            builder.directory_packed("cache", dir_facts, None, packed, vec![])
        });

        assert_eq!(tree.root().category, Category::Cache);
        assert_eq!(tree.root().reclaim, Some(Reclaim::Regenerable));
        let children: Vec<Node<'_>> = tree.root().children().iter().collect();
        assert_eq!(children.len(), 2);
        let plain = children.iter().find(|n| n.name() == "plain.bin").unwrap();
        assert_eq!(plain.category, Category::Other);
        assert_eq!(plain.reclaim, None);
        let code = children.iter().find(|n| n.name() == "code.rs").unwrap();
        assert_eq!(code.category, Category::Code);
        assert_eq!(code.reclaim, None);
    }

    #[test]
    fn sharing_refresh_on_unaggregated_tree_counts_plain_direct_leaves() {
        let mut root = Draft::directory("root");
        root.children
            .push(Draft::entry("plain.bin", NodeKind::File, 4096));
        let mut sub = Draft::directory("sub");
        let mut cloned = Draft::entry("cloned.bin", NodeKind::File, 4096);
        cloned.allocation = Some(Box::new(Allocation {
            bytes: 4096,
            identity: Some((1, 1)),
            links: 1,
            followed: false,
            clone: Some(crate::sharing::CloneInfo {
                device: 1,
                id: 99,
                references: 2,
                private_bytes: Some(0),
                data_bytes: 4096,
            }),
        }));
        sub.children.push(cloned);
        root.children.push(sub);

        // Unaggregated tree: `root.bytes == 0`, but direct plain leaf has
        // 4096 bytes. `sharing::refresh` must still count those 4096 plain
        // bytes in `root`'s reclaim estimate instead of subtracting 0 - 0.
        let mut tree = Tree::from(&root);
        crate::sharing::refresh(&mut tree);
        let summary = tree.root().stored_sharing().expect("root sharing");
        assert_eq!(
            summary.estimate,
            Some(crate::sharing::Estimate {
                lower: 4096,
                upper: 4096,
                partial: false,
            })
        );
    }

    #[test]
    fn draft_and_copy_do_not_leak_allocations_for_leaves_with_both() {
        let alloc = Allocation {
            bytes: 4096,
            identity: Some((1, 7)),
            links: 2,
            followed: false,
            clone: None,
        };
        let sharing = Sharing {
            files: 1,
            bytes: 4096,
            private_bytes: 0,
            duplicate_bytes: 0,
            unknown_files: 0,
            groups_truncated: false,
            estimate: None,
        };
        let mut root = Draft::directory("root");
        let mut leaf = Draft::entry("both.bin", NodeKind::File, 4096);
        leaf.inode = Some((1, NonZeroU64::new(7).unwrap()));
        leaf.allocation = Some(Box::new(alloc));
        leaf.sharing = Some(Box::new(sharing));
        root.children.push(leaf);

        let tree = Tree::from(&root);
        let child = tree.root().children().at(0);
        assert_eq!(child.allocation(), Some(alloc));
        assert_eq!(child.stored_sharing(), Some(sharing));
        assert_eq!(
            tree.side_records(),
            (0, 0, 1),
            "leaf with both must live only in `both`, not leak into `allocations`"
        );

        let copy = Tree::copy_of(tree.root());
        let cchild = copy.root().children().at(0);
        assert_eq!(cchild.allocation(), Some(alloc));
        assert_eq!(cchild.stored_sharing(), Some(sharing));
        assert_eq!(
            copy.side_records(),
            (0, 0, 1),
            "copy_named must not leak orphan allocation records"
        );
    }

    #[test]
    fn tree_finish_dir_sharings_stays_linear_in_shared_dirs() {
        let partial_sharing = Sharing {
            files: 1,
            bytes: 4096,
            private_bytes: 0,
            duplicate_bytes: 0,
            unknown_files: 0,
            groups_truncated: false,
            estimate: Some(crate::sharing::Estimate {
                lower: 4096,
                upper: 4096,
                partial: false,
            }),
        };
        for n in [256_usize, 512, 1024] {
            let mut root = Draft::directory("root");
            let shared_count = n / 3;
            for i in 0..n {
                let mut d = Draft::directory(format!("d-{i:04}"));
                d.bytes = 8192;
                d.files = 2;
                if i < shared_count {
                    d.sharing = Some(Box::new(partial_sharing));
                }
                root.children.push(d);
            }
            DIR_SHARING_SHIFTS.set(0);
            let tree = Tree::from(&root);
            let shifts = DIR_SHARING_SHIFTS.get();
            // Verify every directory's sharing survived verbatim.
            for (i, child) in tree.root().children().iter().enumerate() {
                let expected = (i < shared_count).then_some(partial_sharing);
                assert_eq!(child.stored_sharing(), expected);
            }
            assert!(
                shifts <= (n as u64) * 2,
                "n={n}: expected linear DirSharings build, got {shifts} element shifts"
            );
        }
    }

    #[test]
    fn apply_sharing_clears_leaf_sharings_in_one_pass_per_dir() {
        let stale = Sharing {
            files: 1,
            bytes: 4096,
            private_bytes: 0,
            duplicate_bytes: 0,
            unknown_files: 0,
            groups_truncated: false,
            estimate: None,
        };
        for count in [128_usize, 256, 512] {
            let mut root = Draft::directory("root");
            for i in 0..count {
                let mut f =
                    Draft::entry(format!("f-{i:04}.bin"), NodeKind::File, 4096);
                f.sharing = Some(Box::new(stale));
                root.children.push(f);
            }
            let mut tree = Tree::from(&root);
            LEAF_SHARING_DECODES.set(0);
            crate::sharing::refresh(&mut tree);
            let decodes = LEAF_SHARING_DECODES.get();
            for child in tree.root().children() {
                assert_eq!(child.stored_sharing(), None);
            }
            assert!(
                decodes <= (count as u64) * 2,
                "count={count}: clearing leaf sharings should decode O(count), got {decodes}"
            );
        }
    }

    #[test]
    fn repeated_reorder_toggles_bound_leaf_arena_growth() {
        let mut root = Draft::directory("root");
        for i in 0..200_u64 {
            // Alternate large/small sizes with timestamps that delta-compress
            // differently in Bytes vs Files (name) order so block lengths
            // shift by a few bytes across sort orders.
            let mut f = Draft::entry(
                format!("item-{i:03}.bin"),
                NodeKind::File,
                if i.is_multiple_of(2) {
                    (200 - i) * 4096
                } else {
                    (i + 1) * 4096
                },
            );
            f.modified = if i.is_multiple_of(2) {
                1_700_000_000 + i.cast_signed() * 200
            } else {
                1_700_050_000 - i.cast_signed() * 200
            };
            root.children.push(f);
        }
        let mut tree = Tree::from(&root);
        crate::tree::aggregate(&mut tree, Metric::Bytes);
        // After one full Bytes -> Files -> Bytes cycle, every block has seen
        // its max encoded size across both orders.
        crate::tree::reorder(&mut tree, Metric::Files);
        crate::tree::reorder(&mut tree, Metric::Bytes);
        let steady_used = tree.storage_bytes().used;

        for _ in 0..16 {
            crate::tree::reorder(&mut tree, Metric::Files);
            crate::tree::reorder(&mut tree, Metric::Bytes);
        }
        let after_used = tree.storage_bytes().used;
        assert_eq!(
            after_used, steady_used,
            "toggling Bytes <-> Files leaked leaf arena bytes: steady={steady_used}, after 16 cycles={after_used}"
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum ModelOp {
        AggregateBytes,
        AggregateFiles,
        ReorderBytes,
        ReorderFiles,
        RefreshSharing,
        CopyOf,
        MutateFirstLeafBytes(u64),
        Classify,
    }

    fn arb_model_op() -> impl Strategy<Value = ModelOp> {
        prop_oneof![
            Just(ModelOp::AggregateBytes),
            Just(ModelOp::AggregateFiles),
            Just(ModelOp::ReorderBytes),
            Just(ModelOp::ReorderFiles),
            Just(ModelOp::RefreshSharing),
            Just(ModelOp::CopyOf),
            prop_oneof![Just(0_u64), Just(4096_u64), Just(12_288_u64)]
                .prop_map(ModelOp::MutateFirstLeafBytes),
            Just(ModelOp::Classify),
        ]
    }

    fn snapshot_node(node: Node<'_>) -> Draft {
        let mut d = Draft::entry(node.name(), node.kind, node.bytes);
        d.facts = *node.facts();
        d.allocation = node.allocation().map(Box::new);
        d.sharing = node.stored_sharing().map(Box::new);
        d.children = node.children().iter().map(snapshot_node).collect();
        d
    }

    fn assert_nodes_equal(left: Node<'_>, right: Node<'_>) {
        assert_eq!(left.name(), right.name());
        assert_eq!(left.kind, right.kind);
        assert_eq!(left.bytes, right.bytes);
        assert_eq!(left.files, right.files);
        assert_eq!(left.dirs, right.dirs);
        assert_eq!(left.inode, right.inode);
        assert_eq!(left.unread, right.unread);
        assert_eq!(left.modified, right.modified);
        assert_eq!(left.category, right.category);
        assert_eq!(left.reclaim, right.reclaim);
        assert_eq!(left.allocation(), right.allocation());
        assert_eq!(left.stored_sharing(), right.stored_sharing());
        let lch: Vec<Node<'_>> = left.children().iter().collect();
        let rch: Vec<Node<'_>> = right.children().iter().collect();
        assert_eq!(lch.len(), rch.len());
        for (i, (&lc, &rc)) in lch.iter().zip(&rch).enumerate() {
            assert_eq!(left.children().get(i).unwrap().id(), lc.id());
            assert_nodes_equal(lc, rc);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 128,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// Stateful model test: apply random sequences of aggregate, reorder,
        /// sharing refresh, deep copy, leaf mutation, and classify to a compact
        /// tree and verify every step matches an independent fresh-from-Draft
        /// tree and preserves `Children::get(i) == Children::iter().nth(i)`.
        #[test]
        fn compact_tree_stateful_model_matches_oracle(
            mut draft in arb_draft(3),
            ops in prop::collection::vec(arb_model_op(), 1..12),
        ) {
            // Attach realistic APFS clone metadata to alternating leaves so
            // sharing refresh exercises both cloned and plain branches.
            fn attach_clones(d: &mut Draft, next_id: &mut u64) {
                if !d.facts.kind.is_dir()
                    && d.bytes > 0
                    && (*next_id).is_multiple_of(3)
                {
                    d.allocation = Some(Box::new(Allocation {
                        bytes: d.bytes,
                        identity: Some((1, *next_id)),
                        links: 1,
                        followed: false,
                        clone: Some(crate::sharing::CloneInfo {
                            device: 1,
                            id: 1000 + (*next_id % 3),
                            references: 3,
                            private_bytes: Some(0),
                            data_bytes: d.bytes,
                        }),
                    }));
                }
                *next_id += 1;
                for c in &mut d.children {
                    attach_clones(c, next_id);
                }
            }
            let mut next_id = 1_u64;
            attach_clones(&mut draft, &mut next_id);

            let mut tree = Tree::from(&draft);
            for op in ops {
                match op {
                    ModelOp::AggregateBytes => {
                        crate::tree::aggregate(&mut tree, Metric::Bytes);
                    }
                    ModelOp::AggregateFiles => {
                        crate::tree::aggregate(&mut tree, Metric::Files);
                    }
                    ModelOp::ReorderBytes => {
                        crate::tree::reorder(&mut tree, Metric::Bytes);
                    }
                    ModelOp::ReorderFiles => {
                        crate::tree::reorder(&mut tree, Metric::Files);
                    }
                    ModelOp::RefreshSharing => {
                        // Differential oracle: a fresh Tree::from(&snapshot)
                        // starts with `totals_fresh == false` and forces the
                        // leaf-by-leaf sharing walk. Both must agree verbatim.
                        let snap = snapshot_node(tree.root());
                        let mut oracle = Tree::from(&snap);
                        crate::sharing::refresh(&mut tree);
                        crate::sharing::refresh(&mut oracle);
                        assert_nodes_equal(tree.root(), oracle.root());
                    }
                    ModelOp::CopyOf => {
                        let copied = Tree::copy_of(tree.root());
                        assert_nodes_equal(tree.root(), copied.root());
                        tree = copied;
                    }
                    ModelOp::MutateFirstLeafBytes(bytes) => {
                        let count = tree.root().children().len();
                        for i in 0..count {
                            if !tree.root().children().at(i).is_dir() {
                                let mut root_mut = tree.root_mut();
                                let mut child = root_mut.child_mut(i).unwrap();
                                child.reborrow().facts_mut().bytes = bytes;
                                assert_eq!(child.bytes, bytes);
                                break;
                            }
                        }
                    }
                    ModelOp::Classify => {
                        crate::classify::classify(&mut tree);
                    }
                }
                // After every transition, round-tripping through Draft must
                // match every node and indexed child lookup.
                let roundtrip = Tree::from(&snapshot_node(tree.root()));
                assert_nodes_equal(tree.root(), roundtrip.root());
            }
        }
    }
}
