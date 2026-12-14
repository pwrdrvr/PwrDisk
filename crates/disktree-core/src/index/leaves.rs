//! Variable-width packed encoding for a directory's direct leaves.
//!
//! Roughly 85 % of nodes on a real disk are leaves, and 94 % of those are
//! ordinary files whose size is a small multiple of 4 KiB, whose timestamp
//! matches their directory or preceding sibling, and whose category/reclaim
//! inherit from their parent directory. Packing each directory's leaves into a
//! contiguous byte block shrinks a typical leaf from 84 bytes (64-byte `Slot` +
//! 20-byte name) to 4–7 bytes while remaining 100 % lossless for every possible
//! `Facts`, `Allocation`, and UTF-8 name.

use std::num::NonZeroU64;

use super::compact::{
    get_varint_u32, get_varint_u64, put_varint_u32, put_varint_u64,
    try_get_varint_u32, try_get_varint_u64,
};
use super::names::{LeafName, NameDict};
use super::records;
use super::{Extra, Facts, MAX_NAME_BYTES, Unread};
use crate::classify::{Category, Reclaim};
use crate::tree::{Metric, NodeKind};

/// Block header flag bits (byte 0 of every non-empty leaf block).
pub(super) const BLOCK_HAS_INODES: u8 = 1 << 0;
pub(super) const BLOCK_HAS_CLASS_OVERRIDE: u8 = 1 << 1;
pub(super) const BLOCK_HAS_BASE_MOD: u8 = 1 << 2;
pub(super) const BLOCK_SORTED_BYTES: u8 = 1 << 3;
pub(super) const BLOCK_SORTED_FILES: u8 = 1 << 4;
pub(super) const BLOCK_HAS_EXTRA: u8 = 1 << 5;
pub(super) const BLOCK_HAS_UNREAD: u8 = 1 << 6;
pub(super) const BLOCK_HAS_LEAF_SHARING: u8 = 1 << 7;

pub(super) const fn sorted_flag(metric: Metric) -> u8 {
    match metric {
        Metric::Bytes => BLOCK_SORTED_BYTES,
        Metric::Files => BLOCK_SORTED_FILES,
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static LEAF_DECODES: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

/// Stride of the trailing skip-offset table appended to blocks with more than
/// `SKIP_STRIDE` leaves. Keeping checkpoints out of smaller blocks adds zero
/// bytes to ~99.8 % of directories while bounding random leaf lookup to at
/// most `SKIP_STRIDE` sequential decodes even in million-file directories.
pub(super) const SKIP_STRIDE: u32 = 256;

// Per-leaf tag bit layout.
const SIZE_MASK: u8 = 0x03;
const SIZE_ZERO: u8 = 0;
/// Single 4 KiB block (`bytes == 4096`): ~65 % of files on APFS, 0 payload
/// bytes.
const SIZE_4K_ONE: u8 = 1;
const SIZE_4K_U8: u8 = 2;
const SIZE_VARINT: u8 = 3;

const MOD_SHIFT: u32 = 2;
const MOD_MASK: u8 = 0x03 << MOD_SHIFT;
const MOD_SAME: u8 = 0 << MOD_SHIFT;
const MOD_I8: u8 = 1 << MOD_SHIFT;
const MOD_I16: u8 = 2 << MOD_SHIFT;
const MOD_FULL: u8 = 3 << MOD_SHIFT;

const NAME_SHIFT: u32 = 4;
const NAME_MASK: u8 = 0x03 << NAME_SHIFT;
const NAME_DICT_U16: u8 = 0 << NAME_SHIFT;
const NAME_DICT_U24: u8 = 1 << NAME_SHIFT;
const NAME_INLINE: u8 = 2 << NAME_SHIFT;
const NAME_DICT_U32: u8 = 3 << NAME_SHIFT;

const RARE_BIT: u8 = 1 << 6;
const EXTRA_BIT: u8 = 1 << 7;

// Extended flags byte (present only when `RARE_BIT` is set).
const EXT_KIND_MASK: u8 = 0x03;
const EXT_UNREAD_SHIFT: u32 = 2;
const EXT_UNREAD_MASK: u8 = 0x03 << EXT_UNREAD_SHIFT;
const EXT_CLASS_OVERRIDE: u8 = 1 << 4;
const EXT_INODE: u8 = 1 << 5;
const EXT_FILES: u8 = 1 << 6;
const EXT_DIRS: u8 = 1 << 7;

/// Inline name encoding: raw bytes or interned dictionary ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EncodedName<'a> {
    Dict(u32),
    Inline(&'a str),
}

impl<'a> EncodedName<'a> {
    pub(super) fn as_str(self, dict: &'a NameDict) -> &'a str {
        match self {
            Self::Dict(id) => dict.get_dict(id),
            Self::Inline(text) => text,
        }
    }

    pub(super) const fn from_interned(
        interned: LeafName,
        raw: &'a str,
    ) -> Self {
        match interned {
            LeafName::Dict(id) => Self::Dict(id),
            LeafName::Inline => Self::Inline(raw),
        }
    }
}

/// One leaf ready to be encoded into a block, or decoded back out of one.
#[derive(Clone, Copy, Debug)]
pub(super) struct LeafRecord<'a> {
    pub(super) name: EncodedName<'a>,
    pub(super) facts: Facts,
    pub(super) extra: Extra,
}

/// Parent directory's inherited classification, used to omit per-leaf
/// `(category, reclaim)` on the 99.995 % of leaves that inherit it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ParentClass {
    pub(super) category: Category,
    pub(super) reclaim: Option<Reclaim>,
}

impl ParentClass {
    pub(super) const DEFAULT: Self = Self {
        category: Category::Other,
        reclaim: None,
    };
}

/// What a directory's leaf block header summarizes in O(1) without decoding.
#[derive(Clone, Copy, Debug)]
pub(super) struct BlockHeader {
    pub(super) flags: u8,
    pub(super) base_mod: u32,
    pub(super) data_start: usize,
}

impl BlockHeader {
    #[inline]
    pub(super) fn parse(block: &[u8]) -> Self {
        let flags = block[0];
        if flags & BLOCK_HAS_BASE_MOD != 0 {
            let base_mod = u32::from_le_bytes(
                block[1..5].try_into().expect("base_mod bytes"),
            );
            Self {
                flags,
                base_mod,
                data_start: 5,
            }
        } else {
            Self {
                flags,
                base_mod: 0,
                data_start: 1,
            }
        }
    }
}

/// Encode `leaves` into `out` (appended after clearing `out`).
///
/// `sorted_flags` may set `BLOCK_SORTED_BYTES` and/or `BLOCK_SORTED_FILES`
/// when the caller has already placed `leaves` in that order.
pub(super) fn encode_block(
    leaves: &[LeafRecord<'_>],
    parent: ParentClass,
    sorted_flags: u8,
    out: &mut Vec<u8>,
) {
    encode_block_iter(leaves.iter().copied(), parent, sorted_flags, out);
}

/// Streaming variant of [`encode_block`] that avoids materializing an
/// intermediate `Vec<LeafRecord>` on hot scan paths.
pub(super) fn encode_block_iter<'a, I>(
    leaves: I,
    parent: ParentClass,
    sorted_flags: u8,
    out: &mut Vec<u8>,
) where
    I: ExactSizeIterator<Item = LeafRecord<'a>> + Clone,
{
    out.clear();
    if leaves.len() == 0 {
        return;
    }

    // Pick the first non-zero 32-bit timestamp as the block's delta base.
    // On real directories, ~60% of leaves share this exact second, and another
    // ~22% match their immediate predecessor.
    let base_mod = leaves
        .clone()
        .find_map(|leaf| {
            let m = leaf.facts.modified;
            (m > 0 && m < i64::from(u32::MAX)).then_some(m as u32)
        })
        .unwrap_or(0);

    let mut flags = sorted_flags & (BLOCK_SORTED_BYTES | BLOCK_SORTED_FILES);
    if base_mod != 0 {
        flags |= BLOCK_HAS_BASE_MOD;
    }
    // Reserve header byte (patched after encoding).
    out.push(0);
    if base_mod != 0 {
        out.extend_from_slice(&base_mod.to_le_bytes());
    }

    let count = leaves.len();
    let with_skip = count > SKIP_STRIDE as usize;
    let mut checkpoints: Vec<u32> = if with_skip {
        Vec::with_capacity((count - 1) / SKIP_STRIDE as usize)
    } else {
        Vec::new()
    };

    let mut prev_mod = i64::from(base_mod);
    let mut prev_extra_idx = 0_u32;

    for (leaf_i, leaf) in leaves.enumerate() {
        if with_skip && leaf_i > 0 && (leaf_i & (SKIP_STRIDE as usize - 1)) == 0
        {
            checkpoints.push(
                u32::try_from(out.len()).expect("leaf block fits in u32"),
            );
            prev_mod = i64::from(base_mod);
            prev_extra_idx = 0;
        }
        let facts = &leaf.facts;
        let mut tag = 0_u8;

        // 1. Size mode.
        let bytes = facts.bytes;
        if bytes == 0 {
            tag |= SIZE_ZERO;
        } else if bytes == 4096 {
            tag |= SIZE_4K_ONE;
        } else if bytes.trailing_zeros() >= 12
            && u8::try_from(bytes >> 12).is_ok()
        {
            tag |= SIZE_4K_U8;
        } else {
            tag |= SIZE_VARINT;
        }

        // 2. Modified mode.
        let modified = facts.modified;
        let mod_mode =
            if modified == prev_mod && (modified != 0 || base_mod == 0) {
                MOD_SAME
            } else if modified != 0 {
                let delta = modified.saturating_sub(prev_mod);
                if modified.checked_sub(prev_mod) == Some(delta)
                    && i8::try_from(delta).is_ok()
                {
                    MOD_I8
                } else if modified.checked_sub(prev_mod) == Some(delta)
                    && i16::try_from(delta).is_ok()
                {
                    MOD_I16
                } else {
                    MOD_FULL
                }
            } else {
                MOD_FULL
            };
        tag |= mod_mode;

        // 3. Name mode.
        match leaf.name {
            EncodedName::Dict(id) if u16::try_from(id).is_ok() => {
                tag |= NAME_DICT_U16;
            }
            EncodedName::Dict(id) if id < (1 << 24) => {
                tag |= NAME_DICT_U24;
            }
            EncodedName::Dict(_) => {
                tag |= NAME_DICT_U32;
            }
            EncodedName::Inline(text) => {
                assert!(
                    text.len() <= MAX_NAME_BYTES,
                    "a name of {}",
                    text.len()
                );
                tag |= NAME_INLINE;
            }
        }

        // 4. Rare flags.
        let default_files = u64::from(facts.kind == NodeKind::File);
        let class_override = facts.category != parent.category
            || facts.reclaim != parent.reclaim;
        let has_inode = facts.inode.is_some();
        let has_unread = facts.unread != Unread::None;
        let has_explicit_files = facts.files != default_files;
        let has_explicit_dirs = facts.dirs != 0;
        let rare = facts.kind != NodeKind::File
            || has_unread
            || class_override
            || has_inode
            || has_explicit_files
            || has_explicit_dirs;
        if rare {
            tag |= RARE_BIT;
        }
        if has_inode {
            flags |= BLOCK_HAS_INODES;
        }
        if class_override {
            flags |= BLOCK_HAS_CLASS_OVERRIDE;
        }
        if has_unread {
            flags |= BLOCK_HAS_UNREAD;
        }

        // 5. Extra (allocation / sharing).
        if leaf.extra != Extra::NONE {
            tag |= EXTRA_BIT;
            flags |= BLOCK_HAS_EXTRA;
            if matches!(leaf.extra.tag(), Extra::SHARING | Extra::BOTH) {
                flags |= BLOCK_HAS_LEAF_SHARING;
            }
        }

        out.push(tag);

        // Emit size payload.
        match tag & SIZE_MASK {
            SIZE_ZERO | SIZE_4K_ONE => {}
            SIZE_4K_U8 => out.push((bytes >> 12) as u8),
            _ => put_varint_u64(bytes, out),
        }

        // Emit modified payload.
        match mod_mode {
            MOD_SAME => {}
            MOD_I8 => out.push(((modified - prev_mod) as i8) as u8),
            MOD_I16 => {
                out.extend_from_slice(
                    &((modified - prev_mod) as i16).to_le_bytes(),
                );
            }
            _ => {
                if modified == 0 {
                    out.extend_from_slice(&0_u32.to_le_bytes());
                } else if modified > 0 && modified < i64::from(u32::MAX) {
                    out.extend_from_slice(&(modified as u32).to_le_bytes());
                } else {
                    out.extend_from_slice(&u32::MAX.to_le_bytes());
                    out.extend_from_slice(&modified.to_le_bytes());
                }
            }
        }
        if modified != 0 {
            prev_mod = modified;
        }

        // Emit name payload.
        match leaf.name {
            EncodedName::Dict(id) if u16::try_from(id).is_ok() => {
                out.extend_from_slice(&(id as u16).to_le_bytes());
            }
            EncodedName::Dict(id) if id < (1 << 24) => {
                let b = id.to_le_bytes();
                out.extend_from_slice(&b[..3]);
            }
            EncodedName::Dict(id) => {
                out.extend_from_slice(&id.to_le_bytes());
            }
            EncodedName::Inline(text) => {
                let len = text.len();
                if len < 255 {
                    out.push(len as u8);
                } else {
                    out.push(255);
                    out.extend_from_slice(&(len as u16).to_le_bytes());
                }
                out.extend_from_slice(text.as_bytes());
            }
        }

        // Emit rare payload.
        if rare {
            let mut ext = encode_kind(facts.kind);
            ext |= encode_unread(facts.unread) << EXT_UNREAD_SHIFT;
            if class_override {
                ext |= EXT_CLASS_OVERRIDE;
            }
            if has_inode {
                ext |= EXT_INODE;
            }
            if has_explicit_files {
                ext |= EXT_FILES;
            }
            if has_explicit_dirs {
                ext |= EXT_DIRS;
            }
            out.push(ext);
            if class_override {
                out.push(pack_class(facts.category, facts.reclaim));
            }
            if let Some((dev, ino)) = facts.inode {
                put_varint_u64(dev, out);
                put_varint_u64(ino.get(), out);
            }
            if has_explicit_files {
                put_varint_u64(facts.files, out);
            }
            if has_explicit_dirs {
                put_varint_u32(facts.dirs, out);
            }
        }

        // Emit extra payload (delta-coded index + 3-bit tag).
        // Cloned files within a directory typically hold sequential or nearby
        // record indices, so zigzag delta coding shrinks 3-4 byte varints to
        // 1-2 bytes (~60-75 MiB saved on a whole APFS disk).
        if leaf.extra != Extra::NONE {
            let idx = leaf.extra.index() as u32;
            let delta = idx.cast_signed() - prev_extra_idx.cast_signed();
            let zz = ((delta << 1) ^ (delta >> 31)).cast_unsigned();
            let packed =
                (u64::from(zz) << 3) | u64::from(leaf.extra.tag() & 0x7);
            put_varint_u64(packed, out);
            prev_extra_idx = idx;
        }
    }

    if with_skip {
        for offset in checkpoints {
            out.extend_from_slice(&offset.to_le_bytes());
        }
    }

    out[0] = flags;
}

/// Sequential zero-allocation decoder over one directory's packed leaf block.
#[derive(Clone)]
pub(super) struct LeafCursor<'t> {
    block: &'t [u8],
    pos: usize,
    remaining: u32,
    index: u32,
    leaf_len: u32,
    base_mod: i64,
    prev_mod: i64,
    prev_extra_idx: u32,
    parent: ParentClass,
}

impl<'t> LeafCursor<'t> {
    #[inline]
    pub(super) fn new(
        block: &'t [u8],
        leaf_len: u32,
        parent: ParentClass,
    ) -> Self {
        if leaf_len == 0 || block.is_empty() {
            return Self {
                block: &[],
                pos: 0,
                remaining: 0,
                index: 0,
                leaf_len: 0,
                base_mod: 0,
                prev_mod: 0,
                prev_extra_idx: 0,
                parent,
            };
        }
        let header = BlockHeader::parse(block);
        let base_mod = i64::from(header.base_mod);
        Self {
            block,
            pos: header.data_start,
            remaining: leaf_len,
            index: 0,
            leaf_len,
            base_mod,
            prev_mod: base_mod,
            prev_extra_idx: 0,
            parent,
        }
    }

    /// Position a cursor at `start_target` (0-based) using the trailing skip
    /// table when present, so subsequent leaves stream at one decode per leaf.
    pub(super) fn seek(
        block: &'t [u8],
        leaf_len: u32,
        parent: ParentClass,
        start_target: u32,
    ) -> Self {
        if start_target >= leaf_len || block.is_empty() {
            return Self {
                block,
                pos: block.len(),
                remaining: 0,
                index: leaf_len,
                leaf_len,
                base_mod: 0,
                prev_mod: 0,
                prev_extra_idx: 0,
                parent,
            };
        }
        let header = BlockHeader::parse(block);
        let base_mod = i64::from(header.base_mod);
        let (start_idx, start_pos) =
            if leaf_len > SKIP_STRIDE && start_target >= SKIP_STRIDE {
                let num_checkpoints = ((leaf_len - 1) / SKIP_STRIDE) as usize;
                let cp_idx = (start_target / SKIP_STRIDE - 1) as usize;
                let table_start = block.len() - num_checkpoints * 4;
                let off = table_start + cp_idx * 4;
                let pos = u32::from_le_bytes(
                    block[off..off + 4].try_into().expect("checkpoint offset"),
                ) as usize;
                ((start_target / SKIP_STRIDE) * SKIP_STRIDE, pos)
            } else {
                (0, header.data_start)
            };
        let mut cursor = Self {
            block,
            pos: start_pos,
            remaining: leaf_len - start_idx,
            index: start_idx,
            leaf_len,
            base_mod,
            prev_mod: base_mod,
            prev_extra_idx: 0,
            parent,
        };
        while cursor.index < start_target {
            if cursor.next_leaf().is_none() {
                break;
            }
        }
        cursor
    }

    /// Decode the single leaf at `target` in `O(1)` checkpoint jump + at most
    /// `SKIP_STRIDE` sequential decodes.
    pub(super) fn get_at(
        block: &'t [u8],
        leaf_len: u32,
        parent: ParentClass,
        target: u32,
    ) -> Option<LeafRecord<'t>> {
        let mut cursor = Self::seek(block, leaf_len, parent, target);
        cursor.next_leaf().map(|(_, rec)| rec)
    }

    #[inline]
    pub(super) const fn remaining(&self) -> usize {
        self.remaining as usize
    }

    /// Decode the next leaf record and its 0-based index in this block.
    #[inline]
    pub(super) fn next_leaf(&mut self) -> Option<(u32, LeafRecord<'t>)> {
        if self.remaining == 0 {
            return None;
        }
        #[cfg(test)]
        LEAF_DECODES.set(LEAF_DECODES.get() + 1);
        let idx = self.index;
        if self.leaf_len > SKIP_STRIDE
            && idx > 0
            && (idx & (SKIP_STRIDE - 1)) == 0
        {
            self.prev_mod = self.base_mod;
            self.prev_extra_idx = 0;
        }
        self.index += 1;
        self.remaining -= 1;

        let b = self.block;
        let mut pos = self.pos;
        let tag = b[pos];
        pos += 1;

        // 1. Size.
        let bytes = match tag & SIZE_MASK {
            SIZE_ZERO => 0,
            SIZE_4K_ONE => 4096,
            SIZE_4K_U8 => {
                let v = u64::from(b[pos]) << 12;
                pos += 1;
                v
            }
            _ => get_varint_u64(b, &mut pos),
        };

        // 2. Modified.
        let modified = match tag & MOD_MASK {
            MOD_SAME => self.prev_mod,
            MOD_I8 => {
                let d = i64::from(b[pos].cast_signed());
                pos += 1;
                self.prev_mod + d
            }
            MOD_I16 => {
                let d = i64::from(i16::from_le_bytes([b[pos], b[pos + 1]]));
                pos += 2;
                self.prev_mod + d
            }
            _ => {
                let raw = u32::from_le_bytes([
                    b[pos],
                    b[pos + 1],
                    b[pos + 2],
                    b[pos + 3],
                ]);
                pos += 4;
                if raw == u32::MAX {
                    let full = i64::from_le_bytes(
                        b[pos..pos + 8].try_into().expect("i64 timestamp"),
                    );
                    pos += 8;
                    full
                } else {
                    i64::from(raw)
                }
            }
        };
        if modified != 0 {
            self.prev_mod = modified;
        }

        // 3. Name.
        let name = match tag & NAME_MASK {
            NAME_DICT_U16 => {
                let id = u32::from(u16::from_le_bytes([b[pos], b[pos + 1]]));
                pos += 2;
                EncodedName::Dict(id)
            }
            NAME_DICT_U24 => {
                let id =
                    u32::from_le_bytes([b[pos], b[pos + 1], b[pos + 2], 0]);
                pos += 3;
                EncodedName::Dict(id)
            }
            NAME_INLINE => {
                let first = b[pos];
                pos += 1;
                let len = if first < 255 {
                    first as usize
                } else {
                    let v = u16::from_le_bytes([b[pos], b[pos + 1]]) as usize;
                    pos += 2;
                    v
                };
                // Validated UTF-8 on write; safe slice with zero allocation.
                let text = std::str::from_utf8(&b[pos..pos + len])
                    .expect("valid UTF-8 inline name");
                pos += len;
                EncodedName::Inline(text)
            }
            _ => {
                let id = u32::from_le_bytes([
                    b[pos],
                    b[pos + 1],
                    b[pos + 2],
                    b[pos + 3],
                ]);
                pos += 4;
                EncodedName::Dict(id)
            }
        };

        // 4. Rare flags.
        let mut kind = NodeKind::File;
        let mut unread = Unread::None;
        let mut category = self.parent.category;
        let mut reclaim = self.parent.reclaim;
        let mut inode = None;
        let mut files = 1_u64;
        let mut dirs = 0_u32;

        if tag & RARE_BIT != 0 {
            let ext = b[pos];
            pos += 1;
            kind = decode_kind(ext & EXT_KIND_MASK);
            files = u64::from(kind == NodeKind::File);
            unread = decode_unread((ext & EXT_UNREAD_MASK) >> EXT_UNREAD_SHIFT);
            if ext & EXT_CLASS_OVERRIDE != 0 {
                let (c, r) = unpack_class(b[pos]);
                pos += 1;
                category = c;
                reclaim = r;
            }
            if ext & EXT_INODE != 0 {
                let dev = get_varint_u64(b, &mut pos);
                let ino = get_varint_u64(b, &mut pos);
                inode = NonZeroU64::new(ino).map(|nz| (dev, nz));
            }
            if ext & EXT_FILES != 0 {
                files = get_varint_u64(b, &mut pos);
            }
            if ext & EXT_DIRS != 0 {
                dirs = get_varint_u32(b, &mut pos);
            }
        }

        // 5. Extra (zigzag delta-coded index + 3-bit tag).
        let extra = if tag & EXTRA_BIT != 0 {
            let packed = get_varint_u64(b, &mut pos);
            let etag = (packed & 0x7) as u32;
            let zz = (packed >> 3) as u32;
            let delta = (zz >> 1).cast_signed() ^ -((zz & 1).cast_signed());
            let idx =
                (self.prev_extra_idx.cast_signed() + delta).cast_unsigned();
            self.prev_extra_idx = idx;
            Extra::new(etag, idx as usize)
        } else {
            Extra::NONE
        };

        self.pos = pos;
        Some((
            idx,
            LeafRecord {
                name,
                facts: Facts {
                    kind,
                    bytes,
                    files,
                    dirs,
                    inode,
                    unread,
                    modified,
                    category,
                    reclaim,
                },
                extra,
            },
        ))
    }

    /// Fast aggregation scan over a block without resolving dictionary names
    /// or building `Facts` structs (used when no hardlinks need deduplication).
    pub(super) fn sum_totals(
        block: &[u8],
        leaf_len: u32,
    ) -> (u64, u64, u32, i64, bool) {
        if leaf_len == 0 || block.is_empty() {
            return (0, 0, 0, 0, false);
        }
        let header = BlockHeader::parse(block);
        let mut pos = header.data_start;
        let mut prev_mod = i64::from(header.base_mod);
        let mut total_bytes = 0_u64;
        let mut total_files = 0_u64;
        let mut total_dirs = 0_u32;
        let mut max_mod = 0_i64;
        let mut any_unread = false;

        for leaf_i in 0..leaf_len {
            if leaf_len > SKIP_STRIDE
                && leaf_i > 0
                && (leaf_i & (SKIP_STRIDE - 1)) == 0
            {
                prev_mod = i64::from(header.base_mod);
            }
            let tag = block[pos];
            pos += 1;

            let bytes = match tag & SIZE_MASK {
                SIZE_ZERO => 0,
                SIZE_4K_ONE => 4096,
                SIZE_4K_U8 => {
                    let v = u64::from(block[pos]) << 12;
                    pos += 1;
                    v
                }
                _ => get_varint_u64(block, &mut pos),
            };
            total_bytes = bytes.saturating_add(total_bytes);

            let modified = match tag & MOD_MASK {
                MOD_SAME => prev_mod,
                MOD_I8 => {
                    let d = i64::from(block[pos].cast_signed());
                    pos += 1;
                    prev_mod + d
                }
                MOD_I16 => {
                    let d = i64::from(i16::from_le_bytes([
                        block[pos],
                        block[pos + 1],
                    ]));
                    pos += 2;
                    prev_mod + d
                }
                _ => {
                    let raw = u32::from_le_bytes([
                        block[pos],
                        block[pos + 1],
                        block[pos + 2],
                        block[pos + 3],
                    ]);
                    pos += 4;
                    if raw == u32::MAX {
                        let full = i64::from_le_bytes(
                            block[pos..pos + 8]
                                .try_into()
                                .expect("i64 timestamp"),
                        );
                        pos += 8;
                        full
                    } else {
                        i64::from(raw)
                    }
                }
            };
            if modified != 0 {
                prev_mod = modified;
            }
            max_mod = max_mod.max(modified);

            // Skip name bytes without touching UTF-8 validation or dict.
            match tag & NAME_MASK {
                NAME_DICT_U16 => pos += 2,
                NAME_DICT_U24 => pos += 3,
                NAME_INLINE => {
                    let first = block[pos];
                    pos += 1;
                    let len = if first < 255 {
                        first as usize
                    } else {
                        let v = u16::from_le_bytes([block[pos], block[pos + 1]])
                            as usize;
                        pos += 2;
                        v
                    };
                    pos += len;
                }
                _ => pos += 4,
            }

            if tag & RARE_BIT == 0 {
                total_files = total_files.saturating_add(1);
            } else {
                let ext = block[pos];
                pos += 1;
                let kind = decode_kind(ext & EXT_KIND_MASK);
                let mut files = u64::from(kind == NodeKind::File);
                let unread =
                    decode_unread((ext & EXT_UNREAD_MASK) >> EXT_UNREAD_SHIFT);
                any_unread |= unread != Unread::None;
                if ext & EXT_CLASS_OVERRIDE != 0 {
                    pos += 1;
                }
                if ext & EXT_INODE != 0 {
                    let _ = get_varint_u64(block, &mut pos);
                    let _ = get_varint_u64(block, &mut pos);
                }
                if ext & EXT_FILES != 0 {
                    files = get_varint_u64(block, &mut pos);
                }
                if ext & EXT_DIRS != 0 {
                    total_dirs = total_dirs
                        .saturating_add(get_varint_u32(block, &mut pos));
                }
                total_files = total_files.saturating_add(files);
            }

            if tag & EXTRA_BIT != 0 {
                let _ = get_varint_u64(block, &mut pos);
            }
        }

        (total_bytes, total_files, total_dirs, max_mod, any_unread)
    }
}

pub(super) const fn encode_kind(kind: NodeKind) -> u8 {
    match kind {
        NodeKind::File => 0,
        NodeKind::Symlink => 1,
        NodeKind::Other => 2,
        NodeKind::Directory => 3,
    }
}

pub(super) const fn decode_kind(code: u8) -> NodeKind {
    match code {
        0 => NodeKind::File,
        1 => NodeKind::Symlink,
        2 => NodeKind::Other,
        _ => NodeKind::Directory,
    }
}

pub(super) const fn encode_unread(unread: Unread) -> u8 {
    match unread {
        Unread::None => 0,
        Unread::Below => 1,
        Unread::Own => 2,
    }
}

pub(super) const fn decode_unread(code: u8) -> Unread {
    match code {
        1 => Unread::Below,
        2 => Unread::Own,
        _ => Unread::None,
    }
}

pub(super) const fn encode_category(category: Category) -> u8 {
    match category {
        Category::Code => 0,
        Category::AgentScratch => 1,
        Category::Toolchain => 2,
        Category::Synced => 3,
        Category::Git => 4,
        Category::Media => 5,
        Category::Documents => 6,
        Category::Cache => 7,
        Category::FilesystemEvents => 8,
        Category::Spotlight => 9,
        Category::VirtualMachine => 10,
        Category::Temporary => 11,
        Category::DiagnosticLogs => 12,
        Category::Trash => 13,
        Category::Other => 14,
    }
}

pub(super) const fn decode_category(code: u8) -> Category {
    match code {
        0 => Category::Code,
        1 => Category::AgentScratch,
        2 => Category::Toolchain,
        3 => Category::Synced,
        4 => Category::Git,
        5 => Category::Media,
        6 => Category::Documents,
        7 => Category::Cache,
        8 => Category::FilesystemEvents,
        9 => Category::Spotlight,
        10 => Category::VirtualMachine,
        11 => Category::Temporary,
        12 => Category::DiagnosticLogs,
        13 => Category::Trash,
        _ => Category::Other,
    }
}

pub(super) const fn encode_reclaim(reclaim: Option<Reclaim>) -> u8 {
    match reclaim {
        None => 0,
        Some(Reclaim::Regenerable) => 1,
        Some(Reclaim::SyncHistory) => 2,
        Some(Reclaim::PackageStore) => 3,
        Some(Reclaim::BuildOutput) => 4,
        Some(Reclaim::Reinstallable) => 5,
        Some(Reclaim::Trash) => 6,
        Some(Reclaim::Temporary) => 7,
    }
}

pub(super) const fn decode_reclaim(code: u8) -> Option<Reclaim> {
    match code {
        1 => Some(Reclaim::Regenerable),
        2 => Some(Reclaim::SyncHistory),
        3 => Some(Reclaim::PackageStore),
        4 => Some(Reclaim::BuildOutput),
        5 => Some(Reclaim::Reinstallable),
        6 => Some(Reclaim::Trash),
        7 => Some(Reclaim::Temporary),
        _ => None,
    }
}

const fn pack_class(category: Category, reclaim: Option<Reclaim>) -> u8 {
    encode_category(category) | (encode_reclaim(reclaim) << 4)
}

const fn unpack_class(byte: u8) -> (Category, Option<Reclaim>) {
    (decode_category(byte & 0x0F), decode_reclaim(byte >> 4))
}

/// Table lengths used to validate `Extra` references during snapshot load.
#[derive(Clone, Copy, Debug)]
pub(super) struct ExtraBounds {
    pub(super) shared: usize,
    pub(super) clones: usize,
    pub(super) links: usize,
    pub(super) full: usize,
    pub(super) both: usize,
}

impl ExtraBounds {
    pub(super) const fn validate_raw(
        self,
        raw: u32,
    ) -> Result<(), &'static str> {
        if raw == 0 {
            return Ok(());
        }
        let tag = raw >> Extra::SHIFT;
        let idx = (raw & ((1 << Extra::SHIFT) - 1)) as usize;
        self.validate_tag_index(tag, idx)
    }

    pub(super) const fn validate_tag_index(
        self,
        tag: u32,
        idx: usize,
    ) -> Result<(), &'static str> {
        if idx >= (1 << Extra::SHIFT) {
            return Err("extra index exceeds 29-bit limit");
        }
        let limit = match tag {
            records::SHARED => self.shared,
            records::CLONE => self.clones,
            records::LINK => self.links,
            records::FULL => self.full,
            Extra::SHARING | Extra::BOTH => self.both,
            _ => return Err("invalid extra tag"),
        };
        if idx < limit {
            Ok(())
        } else {
            Err("extra index out of bounds")
        }
    }
}

/// Fully validate one packed leaf block from an untrusted snapshot file so
/// subsequent `LeafCursor` / `sum_totals` / `get_at` calls can never panic or
/// expose invalid UTF-8.
pub(super) fn validate_block(
    block: &[u8],
    leaf_len: u32,
    dict_len: usize,
    extra_bounds: ExtraBounds,
) -> Result<(), &'static str> {
    if leaf_len == 0 {
        return Ok(());
    }
    if block.is_empty() {
        return Err("non-empty leaf directory has empty block");
    }
    let flags = block[0];
    let (base_mod, data_start) = if flags & BLOCK_HAS_BASE_MOD != 0 {
        if block.len() < 5 {
            return Err("truncated leaf block header");
        }
        let base = u32::from_le_bytes(
            block[1..5].try_into().map_err(|_| "truncated base_mod")?,
        );
        (i64::from(base), 5usize)
    } else {
        (0_i64, 1usize)
    };

    let with_skip = leaf_len > SKIP_STRIDE;
    let num_checkpoints = if with_skip {
        ((leaf_len - 1) / SKIP_STRIDE) as usize
    } else {
        0
    };
    let skip_bytes = num_checkpoints
        .checked_mul(4)
        .ok_or("skip table size overflow")?;
    if data_start
        .checked_add(skip_bytes)
        .is_none_or(|min_len| min_len > block.len())
    {
        return Err("leaf block too short for skip table");
    }
    let data_end = block.len() - skip_bytes;

    let mut pos = data_start;
    let mut prev_mod = base_mod;
    let mut prev_extra_idx = 0_u32;
    let mut required_flags = 0_u8;

    for leaf_i in 0..leaf_len {
        if with_skip && leaf_i > 0 && (leaf_i & (SKIP_STRIDE - 1)) == 0 {
            let cp_idx = (leaf_i / SKIP_STRIDE - 1) as usize;
            let cp_off = data_end + cp_idx * 4;
            let expected_pos = u32::from_le_bytes(
                block[cp_off..cp_off + 4]
                    .try_into()
                    .map_err(|_| "truncated skip checkpoint")?,
            ) as usize;
            if expected_pos != pos {
                return Err("leaf block skip checkpoint mismatch");
            }
            prev_mod = base_mod;
            prev_extra_idx = 0;
        }
        let &tag = block[..data_end].get(pos).ok_or("truncated leaf tag")?;
        pos += 1;

        // 1. Size.
        match tag & SIZE_MASK {
            SIZE_ZERO | SIZE_4K_ONE => {}
            SIZE_4K_U8 => {
                if pos >= data_end {
                    return Err("truncated 4k leaf size");
                }
                pos += 1;
            }
            _ => {
                let _ = try_get_varint_u64(&block[..data_end], &mut pos)?;
            }
        }

        // 2. Modified.
        let modified = match tag & MOD_MASK {
            MOD_SAME => prev_mod,
            MOD_I8 => {
                let &b = block[..data_end]
                    .get(pos)
                    .ok_or("truncated i8 modified delta")?;
                pos += 1;
                prev_mod
                    .checked_add(i64::from(b.cast_signed()))
                    .ok_or("modified i8 delta overflow")?
            }
            MOD_I16 => {
                let slice = block[..data_end]
                    .get(pos..pos + 2)
                    .ok_or("truncated i16 modified delta")?;
                pos += 2;
                let d = i16::from_le_bytes([slice[0], slice[1]]);
                prev_mod
                    .checked_add(i64::from(d))
                    .ok_or("modified i16 delta overflow")?
            }
            _ => {
                let slice = block[..data_end]
                    .get(pos..pos + 4)
                    .ok_or("truncated u32 modified timestamp")?;
                pos += 4;
                let raw = u32::from_le_bytes([
                    slice[0], slice[1], slice[2], slice[3],
                ]);
                if raw == u32::MAX {
                    let full = block[..data_end]
                        .get(pos..pos + 8)
                        .ok_or("truncated i64 modified timestamp")?;
                    pos += 8;
                    i64::from_le_bytes(
                        full.try_into().map_err(|_| "truncated i64")?,
                    )
                } else {
                    i64::from(raw)
                }
            }
        };
        if modified != 0 {
            prev_mod = modified;
        }

        // 3. Name.
        match tag & NAME_MASK {
            NAME_DICT_U16 => {
                let slice = block[..data_end]
                    .get(pos..pos + 2)
                    .ok_or("truncated u16 dict id")?;
                pos += 2;
                let id = usize::from(u16::from_le_bytes([slice[0], slice[1]]));
                if id >= dict_len {
                    return Err("leaf u16 dict id out of bounds");
                }
            }
            NAME_DICT_U24 => {
                let slice = block[..data_end]
                    .get(pos..pos + 3)
                    .ok_or("truncated u24 dict id")?;
                pos += 3;
                let id = u32::from_le_bytes([slice[0], slice[1], slice[2], 0])
                    as usize;
                if id >= dict_len {
                    return Err("leaf u24 dict id out of bounds");
                }
            }
            NAME_INLINE => {
                let &first = block[..data_end]
                    .get(pos)
                    .ok_or("truncated inline leaf name length")?;
                pos += 1;
                let len = if first < 255 {
                    first as usize
                } else {
                    let slice = block[..data_end]
                        .get(pos..pos + 2)
                        .ok_or("truncated extended inline leaf name length")?;
                    pos += 2;
                    usize::from(u16::from_le_bytes([slice[0], slice[1]]))
                };
                if len > MAX_NAME_BYTES {
                    return Err("inline leaf name exceeds MAX_NAME_BYTES");
                }
                let text_bytes = block[..data_end]
                    .get(pos..pos + len)
                    .ok_or("truncated inline leaf name bytes")?;
                if std::str::from_utf8(text_bytes).is_err() {
                    return Err("invalid UTF-8 in inline leaf name");
                }
                pos += len;
            }
            _ => {
                let slice = block[..data_end]
                    .get(pos..pos + 4)
                    .ok_or("truncated u32 dict id")?;
                pos += 4;
                let id = u32::from_le_bytes([
                    slice[0], slice[1], slice[2], slice[3],
                ]) as usize;
                if id >= dict_len {
                    return Err("leaf u32 dict id out of bounds");
                }
            }
        }

        // 4. Rare flags.
        if tag & RARE_BIT != 0 {
            let &ext = block[..data_end]
                .get(pos)
                .ok_or("truncated leaf rare flags")?;
            pos += 1;
            let unread_tag = (ext & EXT_UNREAD_MASK) >> EXT_UNREAD_SHIFT;
            if unread_tag > 2 {
                return Err("invalid leaf unread tag");
            }
            if unread_tag != 0 {
                required_flags |= BLOCK_HAS_UNREAD;
            }
            if ext & EXT_CLASS_OVERRIDE != 0 {
                required_flags |= BLOCK_HAS_CLASS_OVERRIDE;
                let &cls = block[..data_end]
                    .get(pos)
                    .ok_or("truncated leaf class override")?;
                pos += 1;
                if (cls & 0x0F) > 14 {
                    return Err("invalid leaf category tag");
                }
                if (cls >> 4) > 7 {
                    return Err("invalid leaf reclaim tag");
                }
            }
            if ext & EXT_INODE != 0 {
                required_flags |= BLOCK_HAS_INODES;
                let _dev = try_get_varint_u64(&block[..data_end], &mut pos)?;
                let _ino = try_get_varint_u64(&block[..data_end], &mut pos)?;
            }
            if ext & EXT_FILES != 0 {
                let _files = try_get_varint_u64(&block[..data_end], &mut pos)?;
            }
            if ext & EXT_DIRS != 0 {
                let _dirs = try_get_varint_u32(&block[..data_end], &mut pos)?;
            }
        }

        // 5. Extra (zigzag delta-coded index + 3-bit tag).
        if tag & EXTRA_BIT != 0 {
            required_flags |= BLOCK_HAS_EXTRA;
            let packed = try_get_varint_u64(&block[..data_end], &mut pos)?;
            if packed >> 35 != 0 {
                return Err("leaf extra varint exceeds 35 bits");
            }
            let etag = (packed & 0x7) as u32;
            if etag == Extra::SHARING || etag == Extra::BOTH {
                required_flags |= BLOCK_HAS_LEAF_SHARING;
            }
            let zz = (packed >> 3) as u32;
            let delta = (zz >> 1).cast_signed() ^ -((zz & 1).cast_signed());
            let idx = prev_extra_idx
                .cast_signed()
                .checked_add(delta)
                .ok_or("leaf extra delta overflow")?
                .cast_unsigned();
            extra_bounds.validate_tag_index(etag, idx as usize)?;
            prev_extra_idx = idx;
        }
    }

    if (flags & required_flags) != required_flags {
        return Err("leaf block header missing required summary flag");
    }
    if pos != data_end {
        return Err("trailing bytes in packed leaf block");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn arb_kind() -> impl Strategy<Value = NodeKind> {
        prop_oneof![
            Just(NodeKind::File),
            Just(NodeKind::Symlink),
            Just(NodeKind::Other),
        ]
    }

    fn arb_unread() -> impl Strategy<Value = Unread> {
        prop_oneof![Just(Unread::None), Just(Unread::Below), Just(Unread::Own),]
    }

    fn arb_category() -> impl Strategy<Value = Category> {
        (0_u8..15).prop_map(decode_category)
    }

    fn arb_reclaim() -> impl Strategy<Value = Option<Reclaim>> {
        (0_u8..8).prop_map(decode_reclaim)
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn packed_leaf_blocks_round_trip_every_field(
            parent_cat in arb_category(),
            parent_rec in arb_reclaim(),
            entries in prop::collection::vec(
                (
                    "[a-zA-Z0-9._é🦀]{0,40}",
                    arb_kind(),
                    prop_oneof![
                        Just(0_u64),
                        (1_u64..256).prop_map(|n| n * 4096),
                        (256_u64..70_000).prop_map(|n| n * 4096),
                        any::<u64>(),
                    ],
                    prop_oneof![
                        Just(0_i64),
                        Just(1_700_000_000_i64),
                        1_699_999_900_i64..1_700_000_200,
                        1_699_970_000_i64..1_700_030_000,
                        any::<i64>(),
                    ],
                    arb_unread(),
                    arb_category(),
                    arb_reclaim(),
                    prop::option::of((any::<u64>(), 1_u64..u64::MAX)),
                    prop::option::of((1_u32..=6, 0_usize..1_000_000)),
                ),
                0..48,
            )
        ) {
            let parent = ParentClass {
                category: parent_cat,
                reclaim: parent_rec,
            };
            let mut dict = NameDict::default();
            let records: Vec<LeafRecord<'_>> = entries
                .iter()
                .map(|(name, kind, bytes, modified, unread, cat, rec, ino, extra)| {
                    let h = super::super::names::hash_name(name);
                    let interned = dict.intern_leaf(name, h);
                    let mut facts = Facts::entry(*kind, *bytes);
                    facts.modified = *modified;
                    facts.unread = *unread;
                    facts.category = *cat;
                    facts.reclaim = *rec;
                    facts.inode = ino.and_then(|(d, i)| Some((d, NonZeroU64::new(i)?)));
                    let extra = extra.map_or(Extra::NONE, |(t, i)| Extra::new(t, i));
                    LeafRecord {
                        name: EncodedName::from_interned(interned, name),
                        facts,
                        extra,
                    }
                })
                .collect();

            let mut buf = Vec::new();
            encode_block(&records, parent, 0, &mut buf);

            let mut cursor = LeafCursor::new(&buf, records.len() as u32, parent);
            let mut decoded = Vec::new();
            while let Some((idx, rec)) = cursor.next_leaf() {
                prop_assert_eq!(idx as usize, decoded.len());
                decoded.push(rec);
            }
            prop_assert_eq!(decoded.len(), records.len());

            let mut exp_bytes = 0_u64;
            let mut exp_files = 0_u64;
            let mut exp_dirs = 0_u32;
            let mut exp_mod = 0_i64;
            let mut exp_unread = false;
            for (got, want) in decoded.iter().zip(&records) {
                prop_assert_eq!(got.name.as_str(&dict), want.name.as_str(&dict));
                prop_assert_eq!(got.facts.kind, want.facts.kind);
                prop_assert_eq!(got.facts.bytes, want.facts.bytes);
                prop_assert_eq!(got.facts.files, want.facts.files);
                prop_assert_eq!(got.facts.dirs, want.facts.dirs);
                prop_assert_eq!(got.facts.inode, want.facts.inode);
                prop_assert_eq!(got.facts.unread, want.facts.unread);
                prop_assert_eq!(got.facts.modified, want.facts.modified);
                prop_assert_eq!(got.facts.category, want.facts.category);
                prop_assert_eq!(got.facts.reclaim, want.facts.reclaim);
                prop_assert_eq!(got.extra, want.extra);
                exp_bytes = exp_bytes.saturating_add(want.facts.bytes);
                exp_files += want.facts.files;
                exp_dirs += want.facts.dirs;
                exp_mod = exp_mod.max(want.facts.modified);
                exp_unread |= want.facts.unread != Unread::None;
            }
            let (sb, sf, sd, sm, su) =
                LeafCursor::sum_totals(&buf, records.len() as u32);
            prop_assert_eq!((sb, sf, sd, sm, su), (exp_bytes, exp_files, exp_dirs, exp_mod, exp_unread));
        }
    }

    #[test]
    fn skip_checkpoints_match_sequential_decode_across_boundaries() {
        let parent = ParentClass::DEFAULT;
        for &count in &[255_usize, 256, 257, 511, 512, 513, 800] {
            let mut dict = NameDict::default();
            let owned_names: Vec<String> = (0..count)
                .map(|i| {
                    if i % 3 == 0 {
                        "shared.rs".to_string()
                    } else {
                        format!("unique-{i:04}.bin")
                    }
                })
                .collect();
            let records: Vec<LeafRecord<'_>> = owned_names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let h = super::super::names::hash_name(name);
                    let interned = dict.intern_leaf(name, h);
                    let bytes = match i % 5 {
                        0 => 0,
                        1 => 4096,
                        2 => ((i % 200) as u64 + 1) * 4096,
                        _ => (i as u64) * 137 + 19,
                    };
                    let mut facts = Facts::entry(NodeKind::File, bytes);
                    let n = i64::from(i as u32);
                    facts.modified = match i % 7 {
                        0 => 0,
                        1 => 1_700_000_000 + n * 3,
                        2 => 1_700_000_000 - n * 500,
                        _ => 1_700_000_000 + n,
                    };
                    let extra = if i % 2 == 0 {
                        Extra::new(1 + (i as u32 % 4), i * 17 + 3)
                    } else {
                        Extra::NONE
                    };
                    LeafRecord {
                        name: EncodedName::from_interned(interned, name),
                        facts,
                        extra,
                    }
                })
                .collect();

            let mut buf = Vec::new();
            encode_block(&records, parent, BLOCK_SORTED_BYTES, &mut buf);

            let mut cursor = LeafCursor::new(&buf, count as u32, parent);
            let mut seq = Vec::with_capacity(count);
            while let Some((idx, rec)) = cursor.next_leaf() {
                assert_eq!(idx as usize, seq.len());
                seq.push(rec);
            }
            assert_eq!(seq.len(), count);

            for (i, want) in seq.iter().enumerate() {
                let got =
                    LeafCursor::get_at(&buf, count as u32, parent, i as u32)
                        .expect("in-bounds leaf");
                assert_eq!(got.name.as_str(&dict), want.name.as_str(&dict));
                assert_eq!(got.facts.bytes, want.facts.bytes);
                assert_eq!(got.facts.modified, want.facts.modified);
                assert_eq!(got.extra, want.extra);
            }
            assert!(
                LeafCursor::get_at(&buf, count as u32, parent, count as u32)
                    .is_none()
            );

            let (sb, sf, sd, sm, su) =
                LeafCursor::sum_totals(&buf, count as u32);
            let exp_bytes: u64 = records.iter().map(|r| r.facts.bytes).sum();
            let exp_mod: i64 =
                records.iter().map(|r| r.facts.modified).max().unwrap_or(0);
            assert_eq!(
                (sb, sf, sd, sm, su),
                (exp_bytes, count as u64, 0, exp_mod, false)
            );
        }
    }
}
