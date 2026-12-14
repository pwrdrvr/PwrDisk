//! Persistent compact scan snapshots built on the unified spill container.
//!
//! A snapshot writes the exact compact `Store` bulk buffers (`dirs`, `leaves`,
//! `names`, `allocations.shared`, `allocations.clones`) sequentially at 64 KiB
//! alignment with 1.0× write amplification, followed by a compact binary trailer
//! for the remaining ~3–6% side/overflow tables (`SharingTable`, `DirSharings`,
//! `leaves.overflow`, `names.*.overflow`, sparse overflow maps, and root
//! metadata) and a fast CRC32 integrity checksum.
//!
//! Loading maps the snapshot read-only (`PROT_READ | MAP_SHARED` on Unix;
//! `PAGE_READONLY` / `FILE_MAP_READ` on Windows) so the treemap and file list
//! page in only the directories navigated to, while validating header magic,
//! format version, endianness, checksums, UTF-8 name chunks, `DirSlot` fields,
//! leaf block structure, `SharingRef`, `Extra`, `CompactBytes` overflow
//! indices, and tree acyclicity so truncated, corrupted, or tampered files
//! return a clean `io::Error`.

use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::compact::{
    BlockLoc, CHUNK_SHIFT, CHUNK_SIZE, ChunkedBytes, ChunkedStrings,
    CompactBytes, OVERFLOW_BIT,
};
use super::leaves::{ExtraBounds, validate_block};
use super::names::NameDict;
use super::records::{Linked, PartialClone, Records, SharedClone};
use super::sharings::{
    COMPACT as SHARING_COMPACT, CompactSharing, FULL as SHARING_FULL,
    SIMPLE as SHARING_SIMPLE, SharingRef, SharingTable, SimpleSharing,
    SparseSharingEntry,
};
use super::spill::{
    Buf, ByteChunk, CONTAINER_FLAG_PERSISTENT, CONTAINER_VERSION, ChunkBytes,
    ChunkSpan, ChunkStr, ContainerHeader, FIXED_HEADER_LEN, HashingWriter,
    MappedSlice, MappedStrSlice, REGION_ALIGN, ReadMapping, SectionSpan,
    SectionTable, SpillBudget, SpillState, StrChunk,
    check_snapshot_write_budget, native_endian_tag,
};
use super::{
    CAT_MASK, CAT_SHIFT, ChildOrder, ChildPos, DIR_LEN_OVERFLOW, DirSharings,
    DirSlot, Extra, LEAF_LEN_OVERFLOW, MAX_NAME_BYTES, SHARING_TABLE, Store,
    Tree, UNREAD_MASK, UNREAD_SHIFT,
};
use crate::path_style::PathStyle;
use crate::scan::ScanOptions;
use crate::sharing::{Allocation, CloneInfo, Estimate, Sharing};
use crate::tree::{Metric, NodeKind};

/// File extension for PwrDisk compact scan snapshots.
pub const SNAPSHOT_EXTENSION: &str = "pwrdisk";

/// Default maximum total bytes retained in the opt-in scan snapshot cache
/// (2 GiB, matching `DEFAULT_MAX_WRITE_BYTES`).
pub const DEFAULT_CACHE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Default maximum number of cached snapshots kept across roots.
pub const DEFAULT_CACHE_MAX_SNAPSHOTS: usize = 8;

/// Default maximum age for a cached snapshot before pruning (7 days).
pub const DEFAULT_CACHE_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;

/// Cap on the serialized JSON metadata section (1 MiB).
const MAX_META_LEN: u64 = 1024 * 1024;

/// Cap on the binary section table section (1 MiB).
const MAX_SECTIONS_LEN: u64 = 1024 * 1024;

/// Scan options preserved inside a snapshot header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotOptions {
    pub apparent_size: bool,
    pub apfs_clone_metadata: bool,
    pub follow_links: bool,
    pub include_hidden: bool,
    pub one_filesystem: bool,
    pub max_depth: Option<usize>,
    pub dedup_hardlinks: bool,
    pub metric: Metric,
}

impl From<&ScanOptions> for SnapshotOptions {
    fn from(options: &ScanOptions) -> Self {
        Self {
            apparent_size: options.apparent_size,
            apfs_clone_metadata: options.apfs_clone_metadata,
            follow_links: options.follow_links,
            include_hidden: options.include_hidden,
            one_filesystem: options.one_filesystem,
            max_depth: options.max_depth,
            dedup_hardlinks: options.dedup_hardlinks,
            metric: options.metric,
        }
    }
}

impl SnapshotOptions {
    /// Convert back into [`ScanOptions`], keeping `threads` and `spill` at
    /// their defaults (runtime-only settings are not persisted in snapshots).
    #[must_use]
    pub fn to_scan_options(&self) -> ScanOptions {
        ScanOptions {
            apparent_size: self.apparent_size,
            apfs_clone_metadata: self.apfs_clone_metadata,
            follow_links: self.follow_links,
            include_hidden: self.include_hidden,
            one_filesystem: self.one_filesystem,
            max_depth: self.max_depth,
            dedup_hardlinks: self.dedup_hardlinks,
            metric: self.metric,
            ..ScanOptions::default()
        }
    }
}

/// Caller-supplied metadata recorded when saving a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotMeta {
    pub root: PathBuf,
    pub path_style: PathStyle,
    pub options: SnapshotOptions,
    /// Unix seconds when the scan completed.
    pub scanned_at: i64,
    pub scan_elapsed_ms: Option<u64>,
    pub unreadable: u64,
}

/// Versioned snapshot header readable in O(1) without mapping the tree body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotHeader {
    pub format_version: u32,
    pub root: PathBuf,
    pub path_style: PathStyle,
    pub options: SnapshotOptions,
    /// Unix seconds when the scan completed.
    pub scanned_at: i64,
    pub scan_elapsed_ms: Option<u64>,
    pub unreadable: u64,
    pub total_bytes: u64,
    pub total_files: u64,
    pub total_dirs: u64,
}

/// A validated, read-only memory-mapped snapshot ready for instant UI browsing.
#[derive(Debug)]
pub struct LoadedSnapshot {
    pub header: SnapshotHeader,
    pub tree: Tree,
}

/// Conservative upper bound on the on-disk byte size of saving `tree` with
/// `meta` before writing.
#[must_use]
pub fn estimate_snapshot_bytes(tree: &Tree, meta: &SnapshotMeta) -> u64 {
    let store = &tree.store;
    let bulk_bytes = (store.dirs.len() * size_of::<DirSlot>()) as u64
        + store
            .leaves
            .chunks()
            .iter()
            .map(|c| c.len() as u64)
            .sum::<u64>()
        + store
            .names
            .strings()
            .chunks()
            .iter()
            .map(|c| c.len() as u64)
            .sum::<u64>()
        + store
            .names
            .dir_inline()
            .chunks()
            .iter()
            .map(|c| c.len() as u64)
            .sum::<u64>()
        + (store.names.ids().len() * size_of::<u32>()) as u64
        + (store.allocations.shared().len() * size_of::<SharedClone>()) as u64
        + (store.allocations.clones().len() * size_of::<PartialClone>()) as u64;
    let sharings_est = store.sharings.simple().len() * 8
        + store.sharings.compact().len() * 28
        + store.sharings.full().len() * 64;
    let dir_sharings_est = match &store.dir_sharings {
        DirSharings::Empty => 0,
        DirSharings::Sparse(entries) => entries.len() * 8,
        DirSharings::Dense(refs) => refs.len() * 4,
    };
    let trailer_est = (128
        + sharings_est
        + dir_sharings_est
        + store.allocations.links().len() * 13
        + store.allocations.full().len() * 72
        + store
            .leaves
            .overflow()
            .iter()
            .map(|b| b.len() + 4)
            .sum::<usize>()
        + store.leaves.slot_cap().len() * 8
        + store
            .names
            .strings()
            .overflow()
            .iter()
            .map(|s| s.len() + 4)
            .sum::<usize>()
        + store
            .names
            .dir_inline()
            .overflow()
            .iter()
            .map(|s| s.len() + 4)
            .sum::<usize>()
        + store.dir_allocs.len() * 8
        + store.both.len() * 136
        + store.large_bytes.len() * 8
        + store.large_files.len() * 12
        + store.large_dirs.len() * 8
        + store.large_modified.len() * 12
        + store.wide_dirs.len() * 8
        + store.wide_leaves.len() * 8
        + store
            .custom_order
            .values()
            .map(|v| v.len() * 5 + 8)
            .sum::<usize>()) as u64;
    // Count 64 KiB alignment padding only for non-empty POD sections, and allow
    // up to 6x expansion for JSON-escaped root characters.
    let aligned_sections = usize::from(!store.dirs.is_empty())
        + usize::from(!store.names.ids().is_empty())
        + usize::from(!store.allocations.clones().is_empty())
        + usize::from(!store.allocations.shared().is_empty());
    let overhead = FIXED_HEADER_LEN as u64
        + meta.root.as_os_str().len().saturating_mul(6) as u64
        + 1024
        + (aligned_sections * REGION_ALIGN) as u64
        + ((store.leaves.chunks().len()
            + store.names.strings().chunks().len()
            + store.names.dir_inline().chunks().len())
            * 16) as u64
        + 128;
    bulk_bytes
        .saturating_add(trailer_est)
        .saturating_add(overhead)
}

/// Save `tree` and `meta` atomically to `path` in the unified compact snapshot
/// format, returning the exact file byte length written.
///
/// When `budget` is `Some`, enforces live free-space guardrails (including
/// macOS Finder purgeable-aware available capacity) before creating any file.
/// Writes to a `0600` sibling temporary file and atomically renames into place.
pub fn save_snapshot(
    tree: &Tree,
    meta: &SnapshotMeta,
    path: &Path,
    budget: Option<&SpillBudget>,
) -> io::Result<u64> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot path has no parent directory",
            )
        })?;
    let estimated = estimate_snapshot_bytes(tree, meta);
    if let Some(budget) = budget {
        // Check free space on the nearest existing ancestor before creating
        // any directory or file so a full disk receives zero writes.
        let probe_dir = existing_ancestor(dir).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "snapshot target parent does not exist",
            )
        })?;
        check_snapshot_write_budget(probe_dir, budget, estimated)?;
    }

    fs::create_dir_all(dir)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".writing-")
        .suffix(".tmp")
        .tempfile_in(dir)?;
    set_private_file_permissions(temp.path())?;

    let total_len =
        write_snapshot_to_file(&tree.store, meta, temp.as_file_mut())?;
    temp.as_file().flush()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(total_len)
}

/// Read and validate only the header + metadata of a snapshot file in O(1)
/// without mapping or scanning the bulk tree sections.
pub fn read_snapshot_header(path: &Path) -> io::Result<SnapshotHeader> {
    let mut file = File::open(path)?;
    let actual_len = file.metadata()?.len();
    let mut raw = [0_u8; FIXED_HEADER_LEN];
    file.read_exact(&mut raw).map_err(|err| {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated snapshot container header",
            )
        } else {
            err
        }
    })?;
    let container = validate_persistent_container_header(&raw, actual_len)?;
    file.seek(SeekFrom::Start(container.meta_offset))?;
    let mut meta_bytes = vec![0_u8; container.meta_len as usize];
    file.read_exact(&mut meta_bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated snapshot metadata section",
        )
    })?;
    decode_and_verify_meta(&meta_bytes, container.meta_crc32)
}

/// Map `path` read-only, verify integrity checksums and validate every section
/// and index, returning a ready-to-browse `LoadedSnapshot`.
pub fn load_snapshot(path: &Path) -> io::Result<LoadedSnapshot> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot path is not a regular file",
        ));
    }
    let file_len_u64 = metadata.len();
    let file_len = usize::try_from(file_len_u64).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot file exceeds address space",
        )
    })?;
    if file_len < FIXED_HEADER_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated snapshot file",
        ));
    }

    let mapping = Arc::new(ReadMapping::map_file(file, file_len)?);
    let bytes = mapping.as_slice();
    let container = validate_persistent_container_header(
        &bytes[..FIXED_HEADER_LEN],
        file_len_u64,
    )?;

    // Whole-payload CRC32 integrity verification.
    let actual_payload_crc = crc32fast::hash(&bytes[FIXED_HEADER_LEN..]);
    if actual_payload_crc != container.payload_crc32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "corrupted snapshot payload checksum",
        ));
    }

    // Metadata section.
    let meta_slice = checked_slice(
        bytes,
        container.meta_offset,
        container.meta_len,
        "snapshot metadata",
    )?;
    let header = decode_and_verify_meta(meta_slice, container.meta_crc32)?;

    // Section table.
    let sections_slice = checked_slice(
        bytes,
        container.sections_offset,
        container.sections_len,
        "section table",
    )?;
    let sections = SectionTable::decode(sections_slice)?;

    // Build zero-copy mapped bulk buffers with bounds, alignment, and UTF-8 checks.
    let dirs = map_pod_section::<DirSlot>(&mapping, sections.dirs, "dirs")?;
    if dirs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot contains zero directories",
        ));
    }
    let dir_count = dirs.len();
    if dir_count > u32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot directory count exceeds u32::MAX",
        ));
    }

    let dict_ids =
        map_pod_section::<u32>(&mapping, sections.dict_ids, "dict_ids")?;
    let shared = map_pod_section::<SharedClone>(
        &mapping,
        sections.shared,
        "allocations.shared",
    )?;
    let clones = map_pod_section::<PartialClone>(
        &mapping,
        sections.clones,
        "allocations.clones",
    )?;

    let leaves_chunks =
        map_byte_chunks(&mapping, &sections.leaves_chunks, "leaves")?;
    let dict_str_chunks =
        map_str_chunks(&mapping, &sections.dict_str_chunks, "dict_strings")?;
    let inline_str_chunks = map_str_chunks(
        &mapping,
        &sections.inline_str_chunks,
        "dir_inline_strings",
    )?;

    // Decode compact trailer.
    let trailer_slice = checked_slice(
        bytes,
        container.trailer_offset,
        container.trailer_len,
        "store trailer",
    )?;
    let trailer = decode_trailer(trailer_slice)?;

    // Assemble Store and run full structural/index validation before exposing it.
    let leaves = ChunkedBytes::from_parts(
        leaves_chunks,
        trailer.leaves_overflow,
        trailer.leaves_slot_cap,
    );
    let names = NameDict::from_parts(
        ChunkedStrings::from_parts(dict_str_chunks, trailer.dict_str_overflow),
        dict_ids,
        ChunkedStrings::from_parts(
            inline_str_chunks,
            trailer.inline_str_overflow,
        ),
    );
    let allocations =
        Records::from_parts(shared, clones, trailer.links, trailer.full_allocs);
    let store = Store {
        dirs,
        leaves,
        names,
        allocations,
        sharings: trailer.sharings,
        dir_sharings: trailer.dir_sharings,
        dir_allocs: trailer.dir_allocs,
        both: trailer.both,
        large_bytes: trailer.large_bytes,
        large_files: trailer.large_files,
        large_dirs: trailer.large_dirs,
        large_modified: trailer.large_modified,
        wide_dirs: trailer.wide_dirs,
        wide_leaves: trailer.wide_leaves,
        custom_order: trailer.custom_order,
        order: trailer.order,
        totals_fresh: trailer.totals_fresh,
        root: trailer.root,
        root_kind: trailer.root_kind,
        root_inode: trailer.root_inode,
        spill: SpillState::default(),
        lazy_leaf_cache: Mutex::new(None),
    };

    validate_store(&store)?;

    Ok(LoadedSnapshot {
        header,
        tree: Tree { store },
    })
}

fn validate_persistent_container_header(
    raw: &[u8],
    actual_len: u64,
) -> io::Result<ContainerHeader> {
    let header = ContainerHeader::decode(raw)?;
    if header.flags & CONTAINER_FLAG_PERSISTENT == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file is an ephemeral spill container, not a persistent snapshot",
        ));
    }
    if usize::from(header.dir_slot_size) != size_of::<DirSlot>()
        || u32::from(header.chunk_shift) != CHUNK_SHIFT
        || usize::from(header.shared_clone_size) != size_of::<SharedClone>()
        || usize::from(header.partial_clone_size) != size_of::<PartialClone>()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot layout sizes do not match this PwrDisk build",
        ));
    }
    if header.file_len != actual_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "snapshot length mismatch (header says {}, file is {})",
                header.file_len, actual_len
            ),
        ));
    }
    if header.meta_len == 0 || header.meta_len > MAX_META_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid snapshot metadata length",
        ));
    }
    if header.sections_len == 0 || header.sections_len > MAX_SECTIONS_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid snapshot section table length",
        ));
    }
    if header.trailer_len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing snapshot store trailer",
        ));
    }
    for (name, off, len) in [
        ("metadata", header.meta_offset, header.meta_len),
        ("section table", header.sections_offset, header.sections_len),
        ("trailer", header.trailer_offset, header.trailer_len),
    ] {
        if off < FIXED_HEADER_LEN as u64
            || off.checked_add(len).is_none_or(|end| end > actual_len)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("snapshot {name} span out of bounds"),
            ));
        }
    }
    Ok(header)
}

fn decode_and_verify_meta(
    meta_bytes: &[u8],
    expected_crc: u32,
) -> io::Result<SnapshotHeader> {
    if crc32fast::hash(meta_bytes) != expected_crc {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "corrupted snapshot metadata checksum",
        ));
    }
    let header: SnapshotHeader =
        serde_json::from_slice(meta_bytes).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid snapshot metadata JSON: {err}"),
            )
        })?;
    if header.format_version != CONTAINER_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "snapshot metadata version {} does not match container version {}",
                header.format_version, CONTAINER_VERSION
            ),
        ));
    }
    Ok(header)
}

fn checked_slice<'a>(
    bytes: &'a [u8],
    offset: u64,
    len: u64,
    label: &str,
) -> io::Result<&'a [u8]> {
    let start = usize::try_from(offset).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} offset exceeds usize"),
        )
    })?;
    let count = usize::try_from(len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} length exceeds usize"),
        )
    })?;
    let end = start.checked_add(count).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} end overflow"),
        )
    })?;
    bytes.get(start..end).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} out of file bounds"),
        )
    })
}

fn map_pod_section<T: super::spill::SpillPod>(
    mapping: &Arc<ReadMapping>,
    span: SectionSpan,
    label: &str,
) -> io::Result<Buf<T>> {
    if span.elem_len == 0 {
        if span.byte_len != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{label} has zero elements but non-zero byte length"),
            ));
        }
        return Ok(Buf::Ram(Vec::new()));
    }
    let offset = usize::try_from(span.offset).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} offset exceeds usize"),
        )
    })?;
    let elem_len = usize::try_from(span.elem_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} element count exceeds usize"),
        )
    })?;
    let expected_bytes =
        elem_len.checked_mul(size_of::<T>()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{label} byte length overflow"),
            )
        })?;
    if span.byte_len != expected_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} byte length does not match element count"),
        ));
    }
    let slice = MappedSlice::try_new(Arc::clone(mapping), offset, elem_len)?;
    Ok(Buf::Spilled(Arc::new(slice)))
}

fn map_byte_chunks(
    mapping: &Arc<ReadMapping>,
    spans: &[ChunkSpan],
    label: &str,
) -> io::Result<Vec<ByteChunk>> {
    let mut out = Vec::with_capacity(spans.len());
    for span in spans {
        if span.len == 0 {
            out.push(ByteChunk::Ram(ChunkBytes::from_vec(Vec::new())));
            continue;
        }
        let offset = usize::try_from(span.offset).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{label} chunk offset exceeds usize"),
            )
        })?;
        let len = usize::try_from(span.len).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{label} chunk length exceeds usize"),
            )
        })?;
        if len > CHUNK_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{label} chunk exceeds CHUNK_SIZE"),
            ));
        }
        let slice = MappedSlice::try_new(Arc::clone(mapping), offset, len)?;
        out.push(ByteChunk::Spilled(Arc::new(slice)));
    }
    Ok(out)
}

fn map_str_chunks(
    mapping: &Arc<ReadMapping>,
    spans: &[ChunkSpan],
    label: &str,
) -> io::Result<Vec<StrChunk>> {
    let mut out = Vec::with_capacity(spans.len());
    for span in spans {
        if span.len == 0 {
            out.push(StrChunk::Ram(ChunkStr::from_string(String::new())));
            continue;
        }
        let offset = usize::try_from(span.offset).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{label} string chunk offset exceeds usize"),
            )
        })?;
        let len = usize::try_from(span.len).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{label} string chunk length exceeds usize"),
            )
        })?;
        if len > CHUNK_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{label} string chunk exceeds CHUNK_SIZE"),
            ));
        }
        let slice =
            MappedStrSlice::try_new_utf8(Arc::clone(mapping), offset, len)?;
        out.push(StrChunk::Spilled(Arc::new(slice)));
    }
    Ok(out)
}

fn write_snapshot_to_file(
    store: &Store,
    meta: &SnapshotMeta,
    file: &mut File,
) -> io::Result<u64> {
    let root_facts = store.dir_facts(store.root);
    let header_meta = SnapshotHeader {
        format_version: CONTAINER_VERSION,
        root: meta.root.clone(),
        path_style: meta.path_style,
        options: meta.options.clone(),
        scanned_at: meta.scanned_at,
        scan_elapsed_ms: meta.scan_elapsed_ms,
        unreadable: meta.unreadable,
        total_bytes: root_facts.bytes,
        total_files: root_facts.files,
        total_dirs: u64::from(root_facts.dirs),
    };
    let meta_bytes = serde_json::to_vec(&header_meta).map_err(|err| {
        io::Error::other(format!("failed to serialize snapshot header: {err}"))
    })?;
    if meta_bytes.len() as u64 > MAX_META_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot metadata exceeds size limit",
        ));
    }
    let meta_crc32 = crc32fast::hash(&meta_bytes);

    let mut writer = HashingWriter::new(file);
    // Reserve the 96-byte fixed header at offset 0 (written at the end).
    writer.write_unhashed(&[0_u8; FIXED_HEADER_LEN])?;

    // Write metadata immediately after the fixed header so `read_snapshot_header`
    // only reads the start of the file.
    let meta_offset = writer.position();
    writer.write_all(&meta_bytes)?;
    let meta_len = meta_bytes.len() as u64;

    // Bulk zero-copy sections.
    let dirs_span = if store.dirs.is_empty() {
        SectionSpan::default()
    } else {
        let offset = writer.pad_to_align(REGION_ALIGN)?;
        let byte_len = writer.write_pod(store.dirs.as_slice())?;
        SectionSpan {
            offset,
            byte_len,
            elem_len: store.dirs.len() as u64,
        }
    };

    let mut leaves_chunks = Vec::with_capacity(store.leaves.chunks().len());
    for chunk in store.leaves.chunks() {
        let bytes = chunk.as_slice();
        if bytes.is_empty() {
            leaves_chunks.push(ChunkSpan { offset: 0, len: 0 });
        } else {
            let offset = writer.position();
            writer.write_all(bytes)?;
            leaves_chunks.push(ChunkSpan {
                offset,
                len: bytes.len() as u64,
            });
        }
    }

    let mut dict_str_chunks =
        Vec::with_capacity(store.names.strings().chunks().len());
    for chunk in store.names.strings().chunks() {
        let bytes = chunk.as_str().as_bytes();
        if bytes.is_empty() {
            dict_str_chunks.push(ChunkSpan { offset: 0, len: 0 });
        } else {
            let offset = writer.position();
            writer.write_all(bytes)?;
            dict_str_chunks.push(ChunkSpan {
                offset,
                len: bytes.len() as u64,
            });
        }
    }

    let mut inline_str_chunks =
        Vec::with_capacity(store.names.dir_inline().chunks().len());
    for chunk in store.names.dir_inline().chunks() {
        let bytes = chunk.as_str().as_bytes();
        if bytes.is_empty() {
            inline_str_chunks.push(ChunkSpan { offset: 0, len: 0 });
        } else {
            let offset = writer.position();
            writer.write_all(bytes)?;
            inline_str_chunks.push(ChunkSpan {
                offset,
                len: bytes.len() as u64,
            });
        }
    }

    let dict_ids_span = if store.names.ids().is_empty() {
        SectionSpan::default()
    } else {
        let offset = writer.pad_to_align(REGION_ALIGN)?;
        let byte_len = writer.write_pod(store.names.ids().as_slice())?;
        SectionSpan {
            offset,
            byte_len,
            elem_len: store.names.ids().len() as u64,
        }
    };

    let clones_span = if store.allocations.clones().is_empty() {
        SectionSpan::default()
    } else {
        let offset = writer.pad_to_align(REGION_ALIGN)?;
        let byte_len =
            writer.write_pod(store.allocations.clones().as_slice())?;
        SectionSpan {
            offset,
            byte_len,
            elem_len: store.allocations.clones().len() as u64,
        }
    };

    let shared_span = if store.allocations.shared().is_empty() {
        SectionSpan::default()
    } else {
        let offset = writer.pad_to_align(REGION_ALIGN)?;
        let byte_len =
            writer.write_pod(store.allocations.shared().as_slice())?;
        SectionSpan {
            offset,
            byte_len,
            elem_len: store.allocations.shared().len() as u64,
        }
    };

    // Compact Store trailer (remaining ~3-6% side/overflow tables).
    let trailer_bytes = encode_trailer(store)?;
    let trailer_offset = writer.position();
    writer.write_all(&trailer_bytes)?;
    let trailer_len = trailer_bytes.len() as u64;

    // Section table.
    let section_table = SectionTable {
        dirs: dirs_span,
        dict_ids: dict_ids_span,
        shared: shared_span,
        clones: clones_span,
        leaves_chunks,
        dict_str_chunks,
        inline_str_chunks,
    };
    let sections_bytes = section_table.encode();
    let sections_offset = writer.position();
    writer.write_all(&sections_bytes)?;
    let sections_len = sections_bytes.len() as u64;

    let file_len = writer.position();
    let payload_crc32 = writer.finish_crc32();

    let container = ContainerHeader {
        version: CONTAINER_VERSION,
        endianness: native_endian_tag(),
        flags: CONTAINER_FLAG_PERSISTENT,
        dir_slot_size: size_of::<DirSlot>() as u8,
        chunk_shift: CHUNK_SHIFT as u8,
        shared_clone_size: size_of::<SharedClone>() as u8,
        partial_clone_size: size_of::<PartialClone>() as u8,
        file_len,
        meta_offset,
        meta_len,
        sections_offset,
        sections_len,
        trailer_offset,
        trailer_len,
        payload_crc32,
        meta_crc32,
    };
    let fixed_header = container.encode();
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&fixed_header)?;
    Ok(file_len)
}

// ── Compact Store trailer encoding / decoding ──────────────────────────────

struct DecodedTrailer {
    root: u32,
    root_kind: NodeKind,
    root_inode: Option<(u64, NonZeroU64)>,
    order: ChildOrder,
    totals_fresh: bool,
    links: Vec<Linked>,
    full_allocs: Vec<Allocation>,
    sharings: SharingTable,
    dir_sharings: DirSharings,
    leaves_overflow: Vec<Box<[u8]>>,
    leaves_slot_cap: FxHashMap<BlockLoc, u32>,
    dict_str_overflow: Vec<Box<str>>,
    inline_str_overflow: Vec<Box<str>>,
    dir_allocs: FxHashMap<u32, Extra>,
    both: Vec<(Allocation, Sharing)>,
    large_bytes: Vec<u64>,
    large_files: FxHashMap<u32, u64>,
    large_dirs: FxHashMap<u32, u32>,
    large_modified: FxHashMap<u32, i64>,
    wide_dirs: FxHashMap<u32, u32>,
    wide_leaves: FxHashMap<u32, u32>,
    custom_order: FxHashMap<u32, Vec<ChildPos>>,
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_i64(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_len(out: &mut Vec<u8>, len: usize) -> io::Result<()> {
    let count = u32::try_from(len).map_err(|_| {
        io::Error::other("snapshot trailer table length exceeds u32::MAX")
    })?;
    push_u32(out, count);
    Ok(())
}

fn push_allocation(out: &mut Vec<u8>, alloc: &Allocation) {
    push_u64(out, alloc.bytes);
    match alloc.identity {
        Some((dev, ino)) => {
            out.push(1);
            push_u64(out, dev);
            push_u64(out, ino);
        }
        None => out.push(0),
    }
    push_u64(out, alloc.links);
    out.push(u8::from(alloc.followed));
    match alloc.clone {
        Some(info) => {
            out.push(1);
            push_u64(out, info.device);
            push_u64(out, info.id);
            push_u32(out, info.references);
            match info.private_bytes {
                Some(p) => {
                    out.push(1);
                    push_u64(out, p);
                }
                None => out.push(0),
            }
            push_u64(out, info.data_bytes);
        }
        None => out.push(0),
    }
}

fn push_sharing(out: &mut Vec<u8>, sharing: &Sharing) {
    push_u64(out, sharing.files);
    push_u64(out, sharing.bytes);
    push_u64(out, sharing.private_bytes);
    push_u64(out, sharing.duplicate_bytes);
    push_u64(out, sharing.unknown_files);
    out.push(u8::from(sharing.groups_truncated));
    match sharing.estimate {
        Some(est) => {
            out.push(1);
            push_u64(out, est.lower);
            push_u64(out, est.upper);
            out.push(u8::from(est.partial));
        }
        None => out.push(0),
    }
}

fn encode_trailer(store: &Store) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    // Root & tree flags.
    push_u32(&mut out, store.root);
    out.push(match store.root_kind {
        NodeKind::Directory => 0,
        NodeKind::File => 1,
        NodeKind::Symlink => 2,
        NodeKind::Other => 3,
    });
    match store.root_inode {
        Some((dev, ino)) => {
            out.push(1);
            push_u64(&mut out, dev);
            push_u64(&mut out, ino.get());
        }
        None => out.push(0),
    }
    out.push(match store.order {
        ChildOrder::LeavesThenDirs => 0,
        ChildOrder::ByBytes => 1,
        ChildOrder::ByFiles => 2,
    });
    out.push(u8::from(store.totals_fresh));

    // allocations.links & allocations.full
    push_len(&mut out, store.allocations.links().len())?;
    for link in store.allocations.links() {
        push_u64(&mut out, link.bytes);
        push_u32(&mut out, link.links);
        out.push(u8::from(link.followed()));
    }
    push_len(&mut out, store.allocations.full().len())?;
    for alloc in store.allocations.full() {
        push_allocation(&mut out, alloc);
    }

    // sharings (Simple, Compact, Full)
    push_len(&mut out, store.sharings.simple().len())?;
    for s in store.sharings.simple() {
        push_u32(&mut out, s.files);
        push_u32(&mut out, s.bytes.raw());
    }
    push_len(&mut out, store.sharings.compact().len())?;
    for c in store.sharings.compact() {
        push_u32(&mut out, c.files);
        push_u32(&mut out, c.bytes.raw());
        push_u32(&mut out, c.private_bytes.raw());
        push_u32(&mut out, c.duplicate_bytes.raw());
        push_u32(&mut out, c.lower.raw());
        push_u32(&mut out, c.upper.raw());
        push_u32(&mut out, c.flags_and_unknown);
    }
    push_len(&mut out, store.sharings.full().len())?;
    for f in store.sharings.full() {
        push_sharing(&mut out, f);
    }

    // dir_sharings
    match &store.dir_sharings {
        DirSharings::Empty => out.push(0),
        DirSharings::Sparse(entries) => {
            out.push(1);
            push_len(&mut out, entries.len())?;
            for entry in entries.as_slice() {
                push_u32(&mut out, entry.dir_idx);
                push_u32(&mut out, entry.sharing.raw());
            }
        }
        DirSharings::Dense(refs) => {
            out.push(2);
            push_len(&mut out, refs.len())?;
            for &r in refs.as_slice() {
                push_u32(&mut out, r.raw());
            }
        }
    }

    // leaves.overflow & leaves.slot_cap
    push_len(&mut out, store.leaves.overflow().len())?;
    for block in store.leaves.overflow() {
        push_len(&mut out, block.len())?;
        out.extend_from_slice(block);
    }
    let mut slot_caps: Vec<(BlockLoc, u32)> = store
        .leaves
        .slot_cap()
        .iter()
        .map(|(&k, &v)| (k, v))
        .collect();
    slot_caps.sort_unstable_by_key(|&(k, _)| k.0);
    push_len(&mut out, slot_caps.len())?;
    for (loc, cap) in slot_caps {
        push_u32(&mut out, loc.0);
        push_u32(&mut out, cap);
    }

    // names.strings.overflow & names.dir_inline.overflow
    push_len(&mut out, store.names.strings().overflow().len())?;
    for s in store.names.strings().overflow() {
        push_len(&mut out, s.len())?;
        out.extend_from_slice(s.as_bytes());
    }
    push_len(&mut out, store.names.dir_inline().overflow().len())?;
    for s in store.names.dir_inline().overflow() {
        push_len(&mut out, s.len())?;
        out.extend_from_slice(s.as_bytes());
    }

    // dir_allocs
    let mut dir_allocs: Vec<(u32, Extra)> =
        store.dir_allocs.iter().map(|(&k, &v)| (k, v)).collect();
    dir_allocs.sort_unstable_by_key(|&(k, _)| k);
    push_len(&mut out, dir_allocs.len())?;
    for (dir_idx, extra) in dir_allocs {
        push_u32(&mut out, dir_idx);
        push_u32(&mut out, extra.0);
    }

    // both
    push_len(&mut out, store.both.len())?;
    for (alloc, sharing) in &store.both {
        push_allocation(&mut out, alloc);
        push_sharing(&mut out, sharing);
    }

    // large_bytes
    push_len(&mut out, store.large_bytes.len())?;
    for &b in &store.large_bytes {
        push_u64(&mut out, b);
    }

    // Sparse overflow maps (sorted by dir_idx for determinism).
    let mut large_files: Vec<(u32, u64)> =
        store.large_files.iter().map(|(&k, &v)| (k, v)).collect();
    large_files.sort_unstable_by_key(|&(k, _)| k);
    push_len(&mut out, large_files.len())?;
    for (k, v) in large_files {
        push_u32(&mut out, k);
        push_u64(&mut out, v);
    }

    let mut large_dirs: Vec<(u32, u32)> =
        store.large_dirs.iter().map(|(&k, &v)| (k, v)).collect();
    large_dirs.sort_unstable_by_key(|&(k, _)| k);
    push_len(&mut out, large_dirs.len())?;
    for (k, v) in large_dirs {
        push_u32(&mut out, k);
        push_u32(&mut out, v);
    }

    let mut large_modified: Vec<(u32, i64)> =
        store.large_modified.iter().map(|(&k, &v)| (k, v)).collect();
    large_modified.sort_unstable_by_key(|&(k, _)| k);
    push_len(&mut out, large_modified.len())?;
    for (k, v) in large_modified {
        push_u32(&mut out, k);
        push_i64(&mut out, v);
    }

    let mut wide_dirs: Vec<(u32, u32)> =
        store.wide_dirs.iter().map(|(&k, &v)| (k, v)).collect();
    wide_dirs.sort_unstable_by_key(|&(k, _)| k);
    push_len(&mut out, wide_dirs.len())?;
    for (k, v) in wide_dirs {
        push_u32(&mut out, k);
        push_u32(&mut out, v);
    }

    let mut wide_leaves: Vec<(u32, u32)> =
        store.wide_leaves.iter().map(|(&k, &v)| (k, v)).collect();
    wide_leaves.sort_unstable_by_key(|&(k, _)| k);
    push_len(&mut out, wide_leaves.len())?;
    for (k, v) in wide_leaves {
        push_u32(&mut out, k);
        push_u32(&mut out, v);
    }

    // custom_order
    let mut custom_order: Vec<(u32, &[ChildPos])> = store
        .custom_order
        .iter()
        .map(|(&k, v)| (k, v.as_slice()))
        .collect();
    custom_order.sort_unstable_by_key(|&(k, _)| k);
    push_len(&mut out, custom_order.len())?;
    for (dir_idx, entries) in custom_order {
        push_u32(&mut out, dir_idx);
        push_len(&mut out, entries.len())?;
        for &pos in entries {
            match pos {
                ChildPos::Dir(i) => {
                    out.push(0);
                    push_u32(&mut out, i);
                }
                ChildPos::Leaf(i) => {
                    out.push(1);
                    push_u32(&mut out, i);
                }
            }
        }
    }

    Ok(out)
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    const fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "trailer read length overflow",
            )
        })?;
        let slice = self.bytes.get(self.pos..end).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated snapshot store trailer",
            )
        })?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn read_bool(&mut self) -> io::Result<bool> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid boolean byte in snapshot trailer",
            )),
        }
    }

    fn read_u32(&mut self) -> io::Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> io::Result<u64> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes(b.try_into().expect("8 bytes verified")))
    }

    fn read_i64(&mut self) -> io::Result<i64> {
        let b = self.take(8)?;
        Ok(i64::from_le_bytes(b.try_into().expect("8 bytes verified")))
    }

    /// Read a count and verify at least `count * min_elem_bytes` remain so a
    /// tampered count cannot trigger an OOM allocation before hitting EOF.
    fn read_count(&mut self, min_elem_bytes: usize) -> io::Result<usize> {
        let count = self.read_u32()? as usize;
        let min_bytes = count.checked_mul(min_elem_bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "trailer table size overflow",
            )
        })?;
        if min_bytes > self.remaining() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "trailer table count exceeds remaining bytes",
            ));
        }
        Ok(count)
    }

    fn read_allocation(&mut self) -> io::Result<Allocation> {
        let bytes = self.read_u64()?;
        let identity = if self.read_bool()? {
            Some((self.read_u64()?, self.read_u64()?))
        } else {
            None
        };
        let links = self.read_u64()?;
        let followed = self.read_bool()?;
        let clone = if self.read_bool()? {
            let device = self.read_u64()?;
            let id = self.read_u64()?;
            let references = self.read_u32()?;
            let private_bytes = if self.read_bool()? {
                Some(self.read_u64()?)
            } else {
                None
            };
            let data_bytes = self.read_u64()?;
            Some(CloneInfo {
                device,
                id,
                references,
                private_bytes,
                data_bytes,
            })
        } else {
            None
        };
        Ok(Allocation {
            bytes,
            identity,
            links,
            followed,
            clone,
        })
    }

    fn read_sharing(&mut self) -> io::Result<Sharing> {
        let files = self.read_u64()?;
        let bytes = self.read_u64()?;
        let private_bytes = self.read_u64()?;
        let duplicate_bytes = self.read_u64()?;
        let unknown_files = self.read_u64()?;
        let groups_truncated = self.read_bool()?;
        let estimate = if self.read_bool()? {
            Some(Estimate {
                lower: self.read_u64()?,
                upper: self.read_u64()?,
                partial: self.read_bool()?,
            })
        } else {
            None
        };
        Ok(Sharing {
            files,
            bytes,
            private_bytes,
            duplicate_bytes,
            unknown_files,
            groups_truncated,
            estimate,
        })
    }
}

fn decode_trailer(bytes: &[u8]) -> io::Result<DecodedTrailer> {
    let mut cur = Cursor::new(bytes);

    let root = cur.read_u32()?;
    let root_kind = match cur.read_u8()? {
        0 => NodeKind::Directory,
        1 => NodeKind::File,
        2 => NodeKind::Symlink,
        3 => NodeKind::Other,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid root_kind tag in snapshot trailer",
            ));
        }
    };
    let root_inode = if cur.read_bool()? {
        let dev = cur.read_u64()?;
        let ino = cur.read_u64()?;
        let nz = NonZeroU64::new(ino).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "zero inode in snapshot root_inode",
            )
        })?;
        Some((dev, nz))
    } else {
        None
    };
    let order = match cur.read_u8()? {
        0 => ChildOrder::LeavesThenDirs,
        1 => ChildOrder::ByBytes,
        2 => ChildOrder::ByFiles,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid child order tag in snapshot trailer",
            ));
        }
    };
    let totals_fresh = cur.read_bool()?;

    // allocations.links & allocations.full
    let link_count = cur.read_count(13)?;
    let mut links = Vec::with_capacity(link_count);
    for _ in 0..link_count {
        links.push(Linked::new(
            cur.read_u64()?,
            cur.read_u32()?,
            cur.read_bool()?,
        ));
    }
    let full_alloc_count = cur.read_count(19)?;
    let mut full_allocs = Vec::with_capacity(full_alloc_count);
    for _ in 0..full_alloc_count {
        full_allocs.push(cur.read_allocation()?);
    }

    // sharings
    let simple_count = cur.read_count(8)?;
    let mut simple = Vec::with_capacity(simple_count);
    for _ in 0..simple_count {
        let files = cur.read_u32()?;
        let bytes = CompactBytes::from_raw(cur.read_u32()?);
        if bytes.is_overflow() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SimpleSharing bytes cannot use overflow tag",
            ));
        }
        simple.push(SimpleSharing { files, bytes });
    }
    let compact_count = cur.read_count(28)?;
    let mut compact = Vec::with_capacity(compact_count);
    for _ in 0..compact_count {
        let files = cur.read_u32()?;
        let bytes = CompactBytes::from_raw(cur.read_u32()?);
        let private_bytes = CompactBytes::from_raw(cur.read_u32()?);
        let duplicate_bytes = CompactBytes::from_raw(cur.read_u32()?);
        let lower = CompactBytes::from_raw(cur.read_u32()?);
        let upper = CompactBytes::from_raw(cur.read_u32()?);
        let flags_and_unknown = cur.read_u32()?;
        if bytes.is_overflow()
            || private_bytes.is_overflow()
            || duplicate_bytes.is_overflow()
            || lower.is_overflow()
            || upper.is_overflow()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "CompactSharing field cannot use overflow tag",
            ));
        }
        compact.push(CompactSharing {
            files,
            bytes,
            private_bytes,
            duplicate_bytes,
            lower,
            upper,
            flags_and_unknown,
        });
    }
    let full_sharing_count = cur.read_count(42)?;
    let mut full_sharings = Vec::with_capacity(full_sharing_count);
    for _ in 0..full_sharing_count {
        full_sharings.push(cur.read_sharing()?);
    }
    let sharings = SharingTable::from_parts(simple, compact, full_sharings);

    // dir_sharings
    let dir_sharings = match cur.read_u8()? {
        0 => DirSharings::Empty,
        1 => {
            let count = cur.read_count(8)?;
            let mut entries = Vec::with_capacity(count);
            for _ in 0..count {
                let dir_idx = cur.read_u32()?;
                let r = SharingRef::from_raw(cur.read_u32()?);
                entries.push(SparseSharingEntry {
                    dir_idx,
                    sharing: r,
                });
            }
            DirSharings::Sparse(Buf::from(entries))
        }
        2 => {
            let count = cur.read_count(4)?;
            let mut refs = Vec::with_capacity(count);
            for _ in 0..count {
                refs.push(SharingRef::from_raw(cur.read_u32()?));
            }
            DirSharings::Dense(Buf::from(refs))
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid dir_sharings tag in snapshot trailer",
            ));
        }
    };

    // leaves.overflow & leaves.slot_cap
    let leaves_over_count = cur.read_count(4)?;
    if leaves_over_count >= OVERFLOW_BIT as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "leaves overflow count exceeds locator space",
        ));
    }
    let mut leaves_overflow = Vec::with_capacity(leaves_over_count);
    for _ in 0..leaves_over_count {
        let len = cur.read_u32()? as usize;
        let block = cur.take(len)?;
        leaves_overflow.push(block.to_vec().into_boxed_slice());
    }
    let slot_cap_count = cur.read_count(8)?;
    let mut leaves_slot_cap =
        FxHashMap::with_capacity_and_hasher(slot_cap_count, FxBuildHasher);
    for _ in 0..slot_cap_count {
        let loc = BlockLoc(cur.read_u32()?);
        let cap = cur.read_u32()?;
        leaves_slot_cap.insert(loc, cap);
    }

    // names.strings.overflow & names.dir_inline.overflow
    let dict_over_count = cur.read_count(4)?;
    if dict_over_count >= OVERFLOW_BIT as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dict string overflow count exceeds locator space",
        ));
    }
    let mut dict_str_overflow = Vec::with_capacity(dict_over_count);
    for _ in 0..dict_over_count {
        let len = cur.read_u32()? as usize;
        if len > MAX_NAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "overflow dictionary string exceeds MAX_NAME_BYTES",
            ));
        }
        let s = std::str::from_utf8(cur.take(len)?).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid UTF-8 in overflow dictionary string",
            )
        })?;
        dict_str_overflow.push(s.into());
    }
    let inline_over_count = cur.read_count(4)?;
    if inline_over_count >= OVERFLOW_BIT as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "inline string overflow count exceeds locator space",
        ));
    }
    let mut inline_str_overflow = Vec::with_capacity(inline_over_count);
    for _ in 0..inline_over_count {
        let len = cur.read_u32()? as usize;
        if len > MAX_NAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "overflow inline directory string exceeds MAX_NAME_BYTES",
            ));
        }
        let s = std::str::from_utf8(cur.take(len)?).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid UTF-8 in overflow inline directory string",
            )
        })?;
        inline_str_overflow.push(s.into());
    }

    // dir_allocs
    let dir_alloc_count = cur.read_count(8)?;
    let mut dir_allocs =
        FxHashMap::with_capacity_and_hasher(dir_alloc_count, FxBuildHasher);
    for _ in 0..dir_alloc_count {
        let dir_idx = cur.read_u32()?;
        let extra = Extra(cur.read_u32()?);
        dir_allocs.insert(dir_idx, extra);
    }

    // both
    let both_count = cur.read_count(61)?;
    let mut both = Vec::with_capacity(both_count);
    for _ in 0..both_count {
        both.push((cur.read_allocation()?, cur.read_sharing()?));
    }

    // large_bytes
    let large_bytes_count = cur.read_count(8)?;
    let mut large_bytes = Vec::with_capacity(large_bytes_count);
    for _ in 0..large_bytes_count {
        large_bytes.push(cur.read_u64()?);
    }

    // Sparse overflow maps.
    let lf_count = cur.read_count(12)?;
    let mut large_files =
        FxHashMap::with_capacity_and_hasher(lf_count, FxBuildHasher);
    for _ in 0..lf_count {
        large_files.insert(cur.read_u32()?, cur.read_u64()?);
    }

    let ld_count = cur.read_count(8)?;
    let mut large_dirs =
        FxHashMap::with_capacity_and_hasher(ld_count, FxBuildHasher);
    for _ in 0..ld_count {
        large_dirs.insert(cur.read_u32()?, cur.read_u32()?);
    }

    let lm_count = cur.read_count(12)?;
    let mut large_modified =
        FxHashMap::with_capacity_and_hasher(lm_count, FxBuildHasher);
    for _ in 0..lm_count {
        large_modified.insert(cur.read_u32()?, cur.read_i64()?);
    }

    let wd_count = cur.read_count(8)?;
    let mut wide_dirs =
        FxHashMap::with_capacity_and_hasher(wd_count, FxBuildHasher);
    for _ in 0..wd_count {
        wide_dirs.insert(cur.read_u32()?, cur.read_u32()?);
    }

    let wl_count = cur.read_count(8)?;
    let mut wide_leaves =
        FxHashMap::with_capacity_and_hasher(wl_count, FxBuildHasher);
    for _ in 0..wl_count {
        wide_leaves.insert(cur.read_u32()?, cur.read_u32()?);
    }

    // custom_order
    let co_count = cur.read_count(8)?;
    let mut custom_order =
        FxHashMap::with_capacity_and_hasher(co_count, FxBuildHasher);
    for _ in 0..co_count {
        let dir_idx = cur.read_u32()?;
        let len = cur.read_count(5)?;
        let mut entries = Vec::with_capacity(len);
        for _ in 0..len {
            let tag = cur.read_u8()?;
            let idx = cur.read_u32()?;
            let pos = match tag {
                0 => ChildPos::Dir(idx),
                1 => ChildPos::Leaf(idx),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid ChildPos tag in snapshot trailer",
                    ));
                }
            };
            entries.push(pos);
        }
        custom_order.insert(dir_idx, entries);
    }

    if cur.remaining() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing bytes in snapshot store trailer",
        ));
    }

    Ok(DecodedTrailer {
        root,
        root_kind,
        root_inode,
        order,
        totals_fresh,
        links,
        full_allocs,
        sharings,
        dir_sharings,
        leaves_overflow,
        leaves_slot_cap,
        dict_str_overflow,
        inline_str_overflow,
        dir_allocs,
        both,
        large_bytes,
        large_files,
        large_dirs,
        large_modified,
        wide_dirs,
        wide_leaves,
        custom_order,
    })
}

// ── Full load-time Store validation ────────────────────────────────────────

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn validate_sharing_ref(
    r: SharingRef,
    sharings: &SharingTable,
) -> Result<(), &'static str> {
    if r.is_none() {
        return Ok(());
    }
    let idx = r.index();
    let limit = match r.tag() {
        SHARING_SIMPLE => sharings.simple().len(),
        SHARING_COMPACT => sharings.compact().len(),
        SHARING_FULL => sharings.full().len(),
        _ => return Err("invalid SharingRef tag"),
    };
    if idx < limit {
        Ok(())
    } else {
        Err("SharingRef index out of bounds")
    }
}

fn validate_store(store: &Store) -> io::Result<()> {
    let dir_count = store.dirs.len();
    if dir_count == 0 || store.root != 0 {
        return Err(invalid("snapshot root directory index must be 0"));
    }

    // 1. Validate every dictionary ID locator in `names.ids`.
    store
        .names
        .ids()
        .as_slice()
        .par_iter()
        .try_for_each(|&loc| {
            store.names.strings().validate_get(loc).map(|_| ())
        })
        .map_err(invalid)?;

    let dict_len = store.names.ids().len();
    let extra_bounds = ExtraBounds {
        shared: store.allocations.shared().len(),
        clones: store.allocations.clones().len(),
        links: store.allocations.links().len(),
        full: store.allocations.full().len(),
        both: store.both.len(),
    };

    // 2. Validate `dir_sharings`.
    match &store.dir_sharings {
        DirSharings::Empty => {}
        DirSharings::Sparse(entries) => {
            let mut prev: Option<u32> = None;
            for entry in entries.as_slice() {
                if (entry.dir_idx as usize) >= dir_count {
                    return Err(invalid(
                        "sparse dir_sharings index out of bounds",
                    ));
                }
                if prev.is_some_and(|p| entry.dir_idx <= p) {
                    return Err(invalid(
                        "sparse dir_sharings not strictly sorted",
                    ));
                }
                prev = Some(entry.dir_idx);
                validate_sharing_ref(entry.sharing, &store.sharings)
                    .map_err(invalid)?;
            }
        }
        DirSharings::Dense(refs) => {
            if refs.len() > dir_count {
                return Err(invalid(
                    "dense dir_sharings exceeds directory count",
                ));
            }
            refs.as_slice()
                .par_iter()
                .try_for_each(|&r| validate_sharing_ref(r, &store.sharings))
                .map_err(invalid)?;
        }
    }

    // 3. Validate `dir_allocs` and sparse map keys.
    for (&dir_idx, &extra) in &store.dir_allocs {
        if (dir_idx as usize) >= dir_count {
            return Err(invalid("dir_allocs index out of bounds"));
        }
        extra_bounds.validate_raw(extra.0).map_err(invalid)?;
    }
    for &k in store
        .large_files
        .keys()
        .chain(store.large_dirs.keys())
        .chain(store.large_modified.keys())
        .chain(store.wide_dirs.keys())
        .chain(store.wide_leaves.keys())
    {
        if (k as usize) >= dir_count {
            return Err(invalid("overflow map directory index out of bounds"));
        }
    }

    // 4. Validate `leaves.slot_cap` locators.
    for (&loc, &cap) in store.leaves.slot_cap() {
        if loc.is_overflow() {
            return Err(invalid(
                "slot_cap entry cannot reference overflow block",
            ));
        }
        let chunk = store
            .leaves
            .chunks()
            .get(loc.chunk())
            .ok_or_else(|| invalid("slot_cap chunk index out of bounds"))?
            .as_slice();
        if loc
            .offset()
            .checked_add(cap as usize)
            .is_none_or(|end| end > chunk.len())
        {
            return Err(invalid("slot_cap span out of chunk bounds"));
        }
    }

    // 5. Parallel validation of every `DirSlot` and its packed leaf block.
    let dirs_slice = store.dirs.as_slice();
    dirs_slice
        .par_iter()
        .enumerate()
        .try_for_each(|(idx, slot)| -> Result<(), &'static str> {
            let dir_idx = idx as u32;

            // Directory name reference.
            if slot.name.is_inline() {
                store.names.dir_inline().validate_get(slot.name.payload())?;
            } else if (slot.name.payload() as usize) >= dict_len {
                return Err("directory dict name id out of bounds");
            }

            // CompactBytes overflow index.
            if slot.bytes.is_overflow()
                && (slot.bytes.payload() as usize) >= store.large_bytes.len()
            {
                return Err(
                    "directory CompactBytes overflow index out of bounds",
                );
            }

            // CompactTime overflow entry.
            if slot.modified.is_overflow()
                && !store.large_modified.contains_key(&dir_idx)
            {
                return Err(
                    "missing large_modified entry for overflow timestamp",
                );
            }

            // Packed meta tags.
            if ((slot.meta >> UNREAD_SHIFT) & UNREAD_MASK) > 2 {
                return Err("invalid directory unread tag");
            }
            if ((slot.meta >> CAT_SHIFT) & CAT_MASK) > 14 {
                return Err("invalid directory category tag");
            }
            let sharing_mode = slot.sharing_mode();
            if sharing_mode > SHARING_TABLE {
                return Err("invalid directory sharing_mode tag");
            }

            // Child directory range.
            let dir_len = if slot.dir_len_raw() == DIR_LEN_OVERFLOW {
                *store
                    .wide_dirs
                    .get(&dir_idx)
                    .ok_or("missing wide_dirs entry")?
            } else {
                slot.dir_len_raw()
            };
            if dir_len > 0 {
                let end = (slot.first_dir as usize)
                    .checked_add(dir_len as usize)
                    .ok_or("child directory range overflow")?;
                if end > dir_count {
                    return Err("child directory range out of bounds");
                }
            }

            // Direct leaf block.
            let leaf_len = if slot.leaf_len_raw() == LEAF_LEN_OVERFLOW {
                *store
                    .wide_leaves
                    .get(&dir_idx)
                    .ok_or("missing wide_leaves entry")?
            } else {
                slot.leaf_len_raw()
            };
            if leaf_len > 0 {
                let block = store.leaves.validate_get(slot.leaf_loc)?;
                validate_block(block, leaf_len, dict_len, extra_bounds)?;
            }

            Ok(())
        })
        .map_err(invalid)?;

    // 6. Validate `custom_order` entries are a true permutation of `(dir_len, leaf_len)`.
    for (&dir_idx, entries) in &store.custom_order {
        if (dir_idx as usize) >= dir_count {
            return Err(invalid("custom_order directory index out of bounds"));
        }
        let slot = &dirs_slice[dir_idx as usize];
        let dir_len = store.dir_len(dir_idx, slot);
        let leaf_len = store.leaf_len(dir_idx, slot);
        let expected_len = (dir_len as usize)
            .checked_add(leaf_len as usize)
            .ok_or_else(|| invalid("custom_order length overflow"))?;
        if entries.len() != expected_len {
            return Err(invalid("custom_order entry count mismatch"));
        }
        let mut seen = vec![0_u64; expected_len.div_ceil(64)];
        for &pos in entries {
            let bit_idx = match pos {
                ChildPos::Dir(i) if i < dir_len => i as usize,
                ChildPos::Leaf(i) if i < leaf_len => {
                    dir_len as usize + i as usize
                }
                _ => {
                    return Err(invalid(
                        "custom_order child index out of bounds",
                    ));
                }
            };
            let word = bit_idx >> 6;
            let mask = 1_u64 << (bit_idx & 63);
            if seen[word] & mask != 0 {
                return Err(invalid("duplicate entry in custom_order"));
            }
            seen[word] |= mask;
        }
    }

    // 7. Verify preorder contiguous-run layout, acyclicity, and disjoint parent
    //    ownership from `root = 0` iteratively so parallel passes (`reorder`,
    //    `aggregate`, `classify`) and traversal can never panic or loop.
    let mut stack: Vec<(u32, usize, usize)> = vec![(0, 1, dir_count)];
    let mut active: Vec<(u32, usize)> = Vec::new();
    while let Some((dir_idx, run_start, run_end)) = stack.pop() {
        let slot = &dirs_slice[dir_idx as usize];
        let dlen = store.dir_len(dir_idx, slot) as usize;
        if dlen == 0 {
            continue;
        }
        let first_dir = slot.first_dir as usize;
        let children_end = first_dir
            .checked_add(dlen)
            .ok_or_else(|| invalid("child directory range overflow"))?;
        if first_dir < run_start || children_end > run_end {
            return Err(invalid(
                "snapshot directory children violate preorder run layout",
            ));
        }
        active.clear();
        for offset in 0..dlen {
            let child_idx = slot.first_dir + offset as u32;
            let child_slot = &dirs_slice[child_idx as usize];
            if store.dir_len(child_idx, child_slot) > 0 {
                active.push((child_idx, child_slot.first_dir as usize));
            }
        }
        if active.len() > 1 && !active.is_sorted_by_key(|&(_, f)| f) {
            active.sort_unstable_by_key(|&(_, f)| f);
        }
        for (i, &(child_idx, child_first)) in active.iter().enumerate() {
            let child_run_end =
                active.get(i + 1).map_or(run_end, |&(_, next_f)| next_f);
            if child_first < children_end || child_first >= child_run_end {
                return Err(invalid(
                    "snapshot directory subtrees overlap or are out of order",
                ));
            }
            stack.push((child_idx, child_first, child_run_end));
        }
    }

    Ok(())
}

// ── Opt-in OS user cache directory and retention store ─────────────────────

/// Retention and free-space policy for the opt-in scan snapshot cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachePolicy {
    /// Maximum total bytes kept across all cached snapshots.
    pub max_total_bytes: u64,
    /// Maximum number of cached snapshots kept across roots.
    pub max_snapshots: usize,
    /// Maximum age (seconds) before a cached snapshot is expired/pruned.
    pub max_age_secs: u64,
    /// Free-space and write-cap guardrails shared with the spill engine.
    pub budget: SpillBudget,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            max_total_bytes: DEFAULT_CACHE_MAX_BYTES,
            max_snapshots: DEFAULT_CACHE_MAX_SNAPSHOTS,
            max_age_secs: DEFAULT_CACHE_MAX_AGE_SECS,
            budget: SpillBudget::default(),
        }
    }
}

/// One valid cached snapshot discovered inside [`SnapshotCache`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedSnapshot {
    pub path: PathBuf,
    pub bytes: u64,
    pub header: SnapshotHeader,
}

/// Outcome of clearing the snapshot cache directory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClearReport {
    pub removed_files: usize,
    pub removed_bytes: u64,
}

/// Default OS user cache directory for opt-in scan snapshots:
/// - macOS: `~/Library/Caches/com.pwrdrvr.pwrdisk/snapshots` (excluded from
///   Time Machine and APFS local snapshots)
/// - Linux: `$XDG_CACHE_HOME/pwrdisk/snapshots` or `~/.cache/pwrdisk/snapshots`
/// - Windows: `%LOCALAPPDATA%\PwrDisk\Cache\snapshots`
#[must_use]
pub fn default_cache_dir() -> Option<PathBuf> {
    cache_dir_from(
        std::env::home_dir(),
        std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from),
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
    )
}

/// Pure helper behind [`default_cache_dir`] so every platform path rule is
/// unit-testable.
#[must_use]
pub fn cache_dir_from(
    home: Option<PathBuf>,
    xdg_cache_home: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
) -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        home.map(|h| h.join("Library/Caches/com.pwrdrvr.pwrdisk/snapshots"))
    } else if cfg!(windows) {
        local_app_data
            .map(|d| d.join("PwrDisk").join("Cache").join("snapshots"))
    } else {
        xdg_cache_home
            .filter(|p| p.is_absolute())
            .or_else(|| home.map(|h| h.join(".cache")))
            .map(|base| base.join("pwrdisk/snapshots"))
    }
}

/// Deterministic filename for one `(path_style, root)` inside the cache
/// directory so newer scans of the same root replace the previous cache entry.
///
/// For [`PathStyle::Native`], hashing follows `root.components()` so equivalent
/// spellings accepted by [`PathStyle::same`] (such as trailing slashes or
/// redundant separators) map to the exact same cache key.
#[must_use]
pub fn cache_file_name(root: &Path, path_style: PathStyle) -> String {
    use std::fmt::Write as _;
    let mut hasher = Sha256::new();
    let slug = match path_style {
        PathStyle::Native => {
            hasher.update(b"native\0".as_slice());
            let mut slug_source = String::new();
            for comp in root.components() {
                let raw = comp.as_os_str();
                hasher.update(raw.as_encoded_bytes());
                hasher.update([0_u8]);
                if !slug_source.is_empty() {
                    slug_source.push('-');
                }
                slug_source.push_str(&raw.to_string_lossy());
            }
            root_slug(&slug_source)
        }
        PathStyle::Posix => {
            hasher.update(b"posix\0".as_slice());
            hasher.update(root.as_os_str().as_encoded_bytes());
            root_slug(&root.to_string_lossy())
        }
    };
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        let _ = write!(hex, "{b:02x}");
    }
    format!("{slug}-{hex}.{SNAPSHOT_EXTENSION}")
}

fn root_slug(root: &str) -> String {
    let mut slug = String::new();
    for ch in root.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug: String = slug.trim_end_matches('-').chars().take(32).collect();
    if slug.is_empty() {
        "root".to_owned()
    } else {
        slug
    }
}

/// Opt-in per-root snapshot cache directory with free-space, retention, and
/// `0700`/`0600` permission guardrails.
#[derive(Clone, Debug)]
pub struct SnapshotCache {
    dir: PathBuf,
}

impl SnapshotCache {
    #[must_use]
    pub const fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    #[must_use]
    pub fn default_location() -> Option<Self> {
        default_cache_dir().map(Self::new)
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Expected path for caching a snapshot of `(root, style)`.
    #[must_use]
    pub fn path_for(&self, root: &Path, style: PathStyle) -> PathBuf {
        self.dir.join(cache_file_name(root, style))
    }

    /// List valid cached snapshots newest-first. A missing directory returns an
    /// empty list.
    #[must_use]
    pub fn list(&self) -> Vec<CachedSnapshot> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != SNAPSHOT_EXTENSION) {
                continue;
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if let Ok(header) = read_snapshot_header(&path) {
                found.push(CachedSnapshot {
                    path,
                    bytes: meta.len(),
                    header,
                });
            }
        }
        found.sort_by(|a, b| {
            b.header
                .scanned_at
                .cmp(&a.header.scanned_at)
                .then_with(|| a.path.cmp(&b.path))
        });
        found
    }

    /// Count and total bytes of all `.pwrdisk` files currently in the cache.
    #[must_use]
    pub fn summary(&self) -> (usize, u64) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return (0, 0);
        };
        let mut count = 0usize;
        let mut bytes = 0u64;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != SNAPSHOT_EXTENSION) {
                continue;
            }
            if let Ok(meta) = fs::metadata(&path)
                && meta.is_file()
            {
                count += 1;
                bytes = bytes.saturating_add(meta.len());
            }
        }
        (count, bytes)
    }

    /// Look up the valid, non-expired cached snapshot for `(root, style)`.
    #[must_use]
    pub fn find_for_root(
        &self,
        root: &Path,
        style: PathStyle,
        now_unix: i64,
        max_age_secs: u64,
    ) -> Option<CachedSnapshot> {
        let path = self.path_for(root, style);
        let meta = fs::metadata(&path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let header = read_snapshot_header(&path).ok()?;
        if header.path_style != style || !style.same(&header.root, root) {
            return None;
        }
        if is_expired(header.scanned_at, now_unix, max_age_secs) {
            return None;
        }
        Some(CachedSnapshot {
            path,
            bytes: meta.len(),
            header,
        })
    }

    /// Save `tree` into the per-root cache, enforcing free-space guardrails,
    /// `max_total_bytes`, `max_snapshots`, and `max_age_secs`.
    pub fn save_for_root(
        &self,
        tree: &Tree,
        meta: &SnapshotMeta,
        policy: &CachePolicy,
        now_unix: i64,
    ) -> io::Result<PathBuf> {
        if policy.max_snapshots == 0 || policy.max_total_bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "snapshot cache retention limit is zero",
            ));
        }
        let estimated = estimate_snapshot_bytes(tree, meta);
        if estimated > policy.max_total_bytes {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                format!(
                    "snapshot ({estimated} bytes) exceeds cache size cap ({} bytes)",
                    policy.max_total_bytes
                ),
            ));
        }

        // Check free-space guardrails BEFORE touching the cache directory.
        let probe_dir = existing_ancestor(&self.dir).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "snapshot cache ancestor directory does not exist",
            )
        })?;
        check_snapshot_write_budget(probe_dir, &policy.budget, estimated)?;

        make_private_dir(&self.dir)?;
        let dest = self.path_for(&meta.root, meta.path_style);
        self.prune_for_incoming(&dest, estimated, policy, now_unix);

        save_snapshot(tree, meta, &dest, Some(&policy.budget))?;
        Ok(dest)
    }

    /// Remove expired entries and evict oldest entries (other roots) so adding
    /// `incoming_bytes` at `dest` respects `max_snapshots` and
    /// `max_total_bytes`.
    fn prune_for_incoming(
        &self,
        dest: &Path,
        incoming_bytes: u64,
        policy: &CachePolicy,
        now_unix: i64,
    ) {
        /// Only unlink orphaned `.writing-*.tmp` files older than one hour so
        /// concurrent background cache writers never delete each other's active
        /// temporary files mid-write.
        const STALE_TEMP_AGE_SECS: u64 = 3_600;
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut kept: Vec<(PathBuf, u64, i64)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            // Clean up only stale temp files left by a prior crash.
            if name_str.starts_with(".writing-") && name_str.ends_with(".tmp") {
                if is_stale_temp(&path, now_unix, STALE_TEMP_AGE_SECS) {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if path.extension().is_none_or(|ext| ext != SNAPSHOT_EXTENSION) {
                continue;
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            match read_snapshot_header(&path) {
                Ok(header)
                    if !is_expired(
                        header.scanned_at,
                        now_unix,
                        policy.max_age_secs,
                    ) =>
                {
                    // Existing file for the same root will be replaced in place.
                    if path != dest {
                        kept.push((path, meta.len(), header.scanned_at));
                    }
                }
                _ => {
                    // Remove corrupt or expired cached snapshot.
                    let _ = fs::remove_file(&path);
                }
            }
        }
        // Sort oldest first with deterministic path tiebreak so eviction drops
        // the stalest entries consistently regardless of filesystem order.
        kept.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        let mut total_bytes: u64 = kept.iter().map(|&(_, b, _)| b).sum();
        let mut count = kept.len();
        for (path, bytes, _) in kept {
            let need_count_evict = count + 1 > policy.max_snapshots;
            let need_size_evict = total_bytes.saturating_add(incoming_bytes)
                > policy.max_total_bytes;
            if !need_count_evict && !need_size_evict {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total_bytes = total_bytes.saturating_sub(bytes);
                count = count.saturating_sub(1);
            }
        }
    }

    /// Delete the cached snapshot for `(root, path_style)`, if present (e.g.
    /// immediately after files under `root` are removed). Returns `Ok(true)` if
    /// a cached file was removed.
    pub fn invalidate_root(
        &self,
        root: &Path,
        path_style: PathStyle,
    ) -> io::Result<bool> {
        let path = self.path_for(root, path_style);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Delete every cached `.pwrdisk` and temporary `.writing-*.tmp` file in
    /// this cache directory, leaving any unrelated files untouched.
    pub fn clear(&self) -> io::Result<ClearReport> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(ClearReport::default());
            }
            Err(err) => return Err(err),
        };
        let mut report = ClearReport::default();
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let is_snapshot = path
                .extension()
                .is_some_and(|ext| ext == SNAPSHOT_EXTENSION);
            let is_temp =
                name_str.starts_with(".writing-") && name_str.ends_with(".tmp");
            if !is_snapshot && !is_temp {
                continue;
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let len = meta.len();
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            }
            if is_snapshot {
                report.removed_files += 1;
                report.removed_bytes = report.removed_bytes.saturating_add(len);
            }
        }
        Ok(report)
    }
}

const fn is_expired(scanned_at: i64, now_unix: i64, max_age_secs: u64) -> bool {
    if max_age_secs == 0 || scanned_at <= 0 || now_unix <= scanned_at {
        return false;
    }
    now_unix.saturating_sub(scanned_at).unsigned_abs() > max_age_secs
}

fn is_stale_temp(path: &Path, now_unix: i64, max_age_secs: u64) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(since_epoch) = modified.duration_since(std::time::UNIX_EPOCH) else {
        return true;
    };
    let Ok(mtime_unix) = i64::try_from(since_epoch.as_secs()) else {
        return false;
    };
    is_expired(mtime_unix, now_unix, max_age_secs)
}

fn existing_ancestor(path: &Path) -> Option<&Path> {
    path.ancestors().find(|dir| dir.is_dir())
}

fn make_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(unix)]
fn set_private_file_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "matches the Unix signature which returns chmod io::Result"
)]
const fn set_private_file_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}
