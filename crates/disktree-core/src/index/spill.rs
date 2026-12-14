//! Bounded-write, ephemeral disk spilling for cold tree buffers.
//!
//! Spilling is strictly an optimization: a full disk (zero bytes free) is a
//! primary use case for PwrDisk, so every write is gated by an explicit byte
//! budget and live free-space floor, uses sequential `write` syscalls (never
//! `PROT_WRITE` `mmap`, which raises `SIGBUS` on `ENOSPC`), and falls back
//! transparently to holding all buffers in RAM on any space or I/O error.
//!
//! Two stages keep write amplification at 1.0x on top of the compact tree
//! layout:
//!
//! 1. **Stage 1 (during build)**: completed 4 MiB leaf chunks in
//!    [`super::compact::ChunkedBytes`] stream sequentially to an unlinked
//!    scratch file once accumulated leaf bytes pass
//!    [`SpillBudget::min_spill_bytes`]. Leaf blocks are never read while
//!    walking, so each full chunk's `Vec<u8>` is dropped as soon as it lands.
//!    At the end of `Tree::build`, the unlinked file is mapped read-only for
//!    `aggregate`, `classify`, `sharing::refresh`, and browsing.
//! 2. **Stage 2 (after finalizing totals, sharing, and classification)**: the
//!    sealed cold tables (`dirs`, remaining `leaves` tail chunks, interned and
//!    inline `names` chunks + `ids`, and clone allocation tables) are written
//!    once sequentially to a second unlinked scratch file and mapped read-only
//!    if they fit inside the remaining write budget and free-space floor.

use std::fmt;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::marker::PhantomData;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::Arc;

#[cfg(any(target_os = "macos", test))]
use crate::space::NativeSpace;
use crate::space::{SpaceInfo, space_info};

/// Minimum accumulated bytes before a scan opens a scratch file (64 MiB).
///
/// In [`SpillPolicy::Auto`], this acts as a hard lower floor even under
/// critical OS memory pressure (normal scans use a much higher host-RAM
/// watermark so scans that fit comfortably in RAM write 0 bytes). In
/// [`SpillPolicy::Bounded`], spilling activates as soon as accumulated bytes
/// reach this threshold.
pub const DEFAULT_MIN_SPILL_BYTES: u64 = 64 * 1024 * 1024;

/// Hard per-scan write ceiling across Stage 1 and Stage 2 (16 GiB).
///
/// Large enough for a 20 TB-scale volume (~6 GiB spilled across Stage 1 +
/// Stage 2, with ~3× headroom for denser drives), while live free-space
/// guardrails (`min_free_bytes`, `min_free_percent`, `max_free_divisor`)
/// automatically scale the effective cap down on tighter volumes.
pub const DEFAULT_MAX_WRITE_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// Minimum free space required on the spill volume before writing (4 GiB).
pub const DEFAULT_MIN_FREE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Minimum percentage of volume capacity that must remain free.
pub const DEFAULT_MIN_FREE_PERCENT: u8 = 5;

/// Never consume more than `available / DEFAULT_MAX_FREE_DIVISOR` of free space.
pub const DEFAULT_MAX_FREE_DIVISOR: u64 = 10;

/// Sequential write chunk size for Stage 2 POD slices (4 MiB).
const WRITE_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// Re-query live volume free space and purge allocator caches every 32 MiB
/// written during Stage 1 streaming.
const SPACE_RECHECK_BYTES: usize = 32 * 1024 * 1024;

/// Re-query host RAM / OS memory pressure at most once per 32 MiB of newly
/// completed leaf chunks while waiting in [`SpillPolicy::Auto`].
const MEMORY_CHECK_INTERVAL_BYTES: u64 = 32 * 1024 * 1024;

/// Fallback Stage 1 leaf watermark when the host OS does not report RAM (1 GiB).
const FALLBACK_AUTO_STAGE1_BYTES: u64 = 1024 * 1024 * 1024;

/// Fallback Stage 2 total-tree watermark when the host OS does not report RAM
/// (2 GiB).
const FALLBACK_AUTO_STAGE2_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Alignment of each typed region inside the Stage 2 / snapshot container
/// (64 KiB): a multiple of 4 KiB x86 pages, 16 KiB Apple Silicon pages, and
/// 64 KiB Windows allocation granularity, as well as every `SpillPod`
/// alignment.
pub(super) const REGION_ALIGN: usize = 64 * 1024;

/// Magic header identifying a PwrDisk compact spill / snapshot container.
pub(super) const CONTAINER_MAGIC: [u8; 8] = *b"PWRDISK\0";

/// Binary container format version.
///
/// Version 2 stores 8-byte-aligned `BlockLoc` offsets inside `DirSlot`,
/// expanding inline spillable leaf capacity from 2 GiB (512 chunks) to
/// 16 GiB (4,096 chunks).
pub(super) const CONTAINER_VERSION: u32 = 2;

/// Fixed byte length of the container header at offset 0.
pub(super) const FIXED_HEADER_LEN: usize = 96;

/// Container flag: file holds full reloadable snapshot metadata, trailer, and
/// payload integrity checksum. When clear, the file is an ephemeral Stage 2
/// scratch container holding only sealed bulk sections.
pub(super) const CONTAINER_FLAG_PERSISTENT: u8 = 1 << 0;

/// Native endianness tag stored in [`ContainerHeader::endianness`].
pub(super) const fn native_endian_tag() -> u8 {
    if cfg!(target_endian = "little") { 0 } else { 1 }
}

/// Versioned fixed-width header at offset 0 of every compact spill / snapshot
/// container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ContainerHeader {
    pub(super) version: u32,
    pub(super) endianness: u8,
    pub(super) flags: u8,
    pub(super) dir_slot_size: u8,
    pub(super) chunk_shift: u8,
    pub(super) shared_clone_size: u8,
    pub(super) partial_clone_size: u8,
    pub(super) file_len: u64,
    pub(super) meta_offset: u64,
    pub(super) meta_len: u64,
    pub(super) sections_offset: u64,
    pub(super) sections_len: u64,
    pub(super) trailer_offset: u64,
    pub(super) trailer_len: u64,
    pub(super) payload_crc32: u32,
    pub(super) meta_crc32: u32,
}

impl ContainerHeader {
    pub(super) fn encode(&self) -> [u8; FIXED_HEADER_LEN] {
        let mut buf = [0_u8; FIXED_HEADER_LEN];
        buf[0..8].copy_from_slice(&CONTAINER_MAGIC);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[12] = self.endianness;
        buf[13] = self.flags;
        buf[14] = self.dir_slot_size;
        buf[15] = self.chunk_shift;
        buf[16] = self.shared_clone_size;
        buf[17] = self.partial_clone_size;
        // [18..20] reserved = 0; [20..24] header_crc32 filled below.
        buf[24..32].copy_from_slice(&self.file_len.to_le_bytes());
        buf[32..40].copy_from_slice(&self.meta_offset.to_le_bytes());
        buf[40..48].copy_from_slice(&self.meta_len.to_le_bytes());
        buf[48..56].copy_from_slice(&self.sections_offset.to_le_bytes());
        buf[56..64].copy_from_slice(&self.sections_len.to_le_bytes());
        buf[64..72].copy_from_slice(&self.trailer_offset.to_le_bytes());
        buf[72..80].copy_from_slice(&self.trailer_len.to_le_bytes());
        buf[80..84].copy_from_slice(&self.payload_crc32.to_le_bytes());
        buf[84..88].copy_from_slice(&self.meta_crc32.to_le_bytes());
        // [88..96] reserved2 = 0.
        let crc = Self::compute_header_crc(&buf);
        buf[20..24].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    fn compute_header_crc(buf: &[u8; FIXED_HEADER_LEN]) -> u32 {
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&buf[0..20]);
        hasher.update(&[0_u8; 4]);
        hasher.update(&buf[24..FIXED_HEADER_LEN]);
        hasher.finalize()
    }

    pub(super) fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() < FIXED_HEADER_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated snapshot container header",
            ));
        }
        let buf: &[u8; FIXED_HEADER_LEN] =
            bytes[..FIXED_HEADER_LEN].try_into().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid snapshot header length",
                )
            })?;
        if buf[0..8] != CONTAINER_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a PwrDisk snapshot file (bad magic)",
            ));
        }
        let stored_crc =
            u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
        let computed_crc = Self::compute_header_crc(buf);
        if stored_crc != computed_crc {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "corrupted snapshot header checksum",
            ));
        }
        let version = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        if version != CONTAINER_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported snapshot format version {version}"),
            ));
        }
        let endianness = buf[12];
        if endianness != native_endian_tag() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot endianness does not match this machine",
            ));
        }
        let flags = buf[13];
        if flags & !CONTAINER_FLAG_PERSISTENT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot header has unknown flags",
            ));
        }
        if buf[18] != 0 || buf[19] != 0 || buf[88..96] != [0_u8; 8] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot header has non-zero reserved bytes",
            ));
        }
        let read_u64 = |range: std::ops::Range<usize>| {
            u64::from_le_bytes(buf[range].try_into().expect("8 bytes"))
        };
        let read_u32 = |range: std::ops::Range<usize>| {
            u32::from_le_bytes(buf[range].try_into().expect("4 bytes"))
        };
        Ok(Self {
            version,
            endianness,
            flags,
            dir_slot_size: buf[14],
            chunk_shift: buf[15],
            shared_clone_size: buf[16],
            partial_clone_size: buf[17],
            file_len: read_u64(24..32),
            meta_offset: read_u64(32..40),
            meta_len: read_u64(40..48),
            sections_offset: read_u64(48..56),
            sections_len: read_u64(56..64),
            trailer_offset: read_u64(64..72),
            trailer_len: read_u64(72..80),
            payload_crc32: read_u32(80..84),
            meta_crc32: read_u32(84..88),
        })
    }
}

/// Byte span and element count of one typed POD section inside a container.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SectionSpan {
    pub(super) offset: u64,
    pub(super) byte_len: u64,
    pub(super) elem_len: u64,
}

/// Byte span of one raw byte or UTF-8 string chunk inside a container.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ChunkSpan {
    pub(super) offset: u64,
    pub(super) len: u64,
}

/// Section directory embedded in every compact spill / snapshot container.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct SectionTable {
    pub(super) dirs: SectionSpan,
    pub(super) dict_ids: SectionSpan,
    pub(super) shared: SectionSpan,
    pub(super) clones: SectionSpan,
    pub(super) leaves_chunks: Vec<ChunkSpan>,
    pub(super) dict_str_chunks: Vec<ChunkSpan>,
    pub(super) inline_str_chunks: Vec<ChunkSpan>,
}

impl SectionTable {
    pub(super) const fn encoded_len(&self) -> usize {
        // 4 SectionSpans (24 bytes each) + 3 u32 chunk counts + 16 bytes per chunk.
        4 * 24
            + 3 * 4
            + (self.leaves_chunks.len()
                + self.dict_str_chunks.len()
                + self.inline_str_chunks.len())
                * 16
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.encoded_len());
        let push_span = |out: &mut Vec<u8>, s: SectionSpan| {
            out.extend_from_slice(&s.offset.to_le_bytes());
            out.extend_from_slice(&s.byte_len.to_le_bytes());
            out.extend_from_slice(&s.elem_len.to_le_bytes());
        };
        let push_chunks = |out: &mut Vec<u8>, chunks: &[ChunkSpan]| {
            let count =
                u32::try_from(chunks.len()).expect("chunk count fits in u32");
            out.extend_from_slice(&count.to_le_bytes());
            for c in chunks {
                out.extend_from_slice(&c.offset.to_le_bytes());
                out.extend_from_slice(&c.len.to_le_bytes());
            }
        };
        push_span(&mut out, self.dirs);
        push_span(&mut out, self.dict_ids);
        push_span(&mut out, self.shared);
        push_span(&mut out, self.clones);
        push_chunks(&mut out, &self.leaves_chunks);
        push_chunks(&mut out, &self.dict_str_chunks);
        push_chunks(&mut out, &self.inline_str_chunks);
        out
    }

    pub(super) fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut pos = 0usize;
        let read_u32 = |pos: &mut usize| -> io::Result<u32> {
            let slice = bytes.get(*pos..*pos + 4).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated section table",
                )
            })?;
            *pos += 4;
            Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
        };
        let read_u64 = |pos: &mut usize| -> io::Result<u64> {
            let slice = bytes.get(*pos..*pos + 8).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated section table",
                )
            })?;
            *pos += 8;
            Ok(u64::from_le_bytes(
                slice.try_into().expect("8 bytes verified"),
            ))
        };
        let read_span = |pos: &mut usize| -> io::Result<SectionSpan> {
            Ok(SectionSpan {
                offset: read_u64(pos)?,
                byte_len: read_u64(pos)?,
                elem_len: read_u64(pos)?,
            })
        };
        let read_chunks = |pos: &mut usize,
                           max_chunks: usize|
         -> io::Result<Vec<ChunkSpan>> {
            let count = read_u32(pos)? as usize;
            if count > max_chunks {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "section table chunk count exceeds MAX_CHUNKS",
                ));
            }
            let needed = count.checked_mul(16).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "section table chunk byte length overflow",
                )
            })?;
            if bytes.len().saturating_sub(*pos) < needed {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated section table chunk list",
                ));
            }
            let mut out = Vec::with_capacity(count);
            for _ in 0..count {
                out.push(ChunkSpan {
                    offset: read_u64(pos)?,
                    len: read_u64(pos)?,
                });
            }
            Ok(out)
        };
        let dirs = read_span(&mut pos)?;
        let dict_ids = read_span(&mut pos)?;
        let shared = read_span(&mut pos)?;
        let clones = read_span(&mut pos)?;
        let leaves_chunks =
            read_chunks(&mut pos, super::compact::MAX_LEAF_CHUNKS)?;
        let dict_str_chunks =
            read_chunks(&mut pos, super::compact::MAX_CHUNKS)?;
        let inline_str_chunks =
            read_chunks(&mut pos, super::compact::MAX_CHUNKS)?;
        if pos != bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "trailing bytes in section table",
            ));
        }
        Ok(Self {
            dirs,
            dict_ids,
            shared,
            clones,
            leaves_chunks,
            dict_str_chunks,
            inline_str_chunks,
        })
    }
}

/// Sequential writer that tracks byte offset and streams CRC32 without extra
/// reads or memory copies.
pub(super) struct HashingWriter<'a> {
    file: &'a mut File,
    hasher: crc32fast::Hasher,
    written: u64,
    hash_enabled: bool,
}

impl<'a> HashingWriter<'a> {
    pub(super) fn new(file: &'a mut File) -> Self {
        Self {
            file,
            hasher: crc32fast::Hasher::new(),
            written: 0,
            hash_enabled: true,
        }
    }

    pub(super) fn write_unhashed(&mut self, bytes: &[u8]) -> io::Result<()> {
        write_checked(self.file, bytes)?;
        self.written = self
            .written
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| io::Error::other("snapshot file offset overflow"))?;
        Ok(())
    }

    pub(super) fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        for chunk in bytes.chunks(WRITE_CHUNK_BYTES) {
            write_checked(self.file, chunk)?;
            if self.hash_enabled {
                self.hasher.update(chunk);
            }
            self.written =
                self.written.checked_add(chunk.len() as u64).ok_or_else(
                    || io::Error::other("snapshot file offset overflow"),
                )?;
        }
        Ok(())
    }

    pub(super) fn pad_to_align(&mut self, align: usize) -> io::Result<u64> {
        let rem = (self.written as usize) % align;
        if rem != 0 {
            const ZEROS: [u8; 4096] = [0; 4096];
            let mut left = align - rem;
            while left > 0 {
                let take = left.min(ZEROS.len());
                self.write_all(&ZEROS[..take])?;
                left -= take;
            }
        }
        Ok(self.written)
    }

    #[allow(
        unsafe_code,
        reason = "SpillPod guarantees zero padding and initialized bytes"
    )]
    pub(super) fn write_pod<T: SpillPod>(
        &mut self,
        slice: &[T],
    ) -> io::Result<u64> {
        let byte_len =
            slice.len().checked_mul(size_of::<T>()).ok_or_else(|| {
                io::Error::other("snapshot slice length overflow")
            })?;
        if byte_len == 0 {
            return Ok(0);
        }
        // SAFETY: `SpillPod` guarantees `T` has zero padding and all bytes
        // are initialized.
        let bytes = unsafe {
            std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), byte_len)
        };
        self.write_all(bytes)?;
        Ok(byte_len as u64)
    }

    pub(super) const fn position(&self) -> u64 {
        self.written
    }

    pub(super) fn finish_crc32(self) -> u32 {
        self.hasher.finalize()
    }
}

/// Check live volume free space (including macOS Finder purgeable-aware
/// available capacity) against `budget` before writing a persistent snapshot of
/// `needed_bytes`. Returns `StorageFull` without touching disk if below floor
/// or over budget.
pub(super) fn check_snapshot_write_budget(
    dir: &Path,
    budget: &SpillBudget,
    needed_bytes: u64,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(table) = std::fs::read_to_string("/proc/self/mounts") {
            let resolved = dir.canonicalize().unwrap_or_else(|_| dir.into());
            if is_memory_backed_mount(
                &crate::space::parse_mounts(&table),
                &resolved,
            ) {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "refusing to write scan snapshot onto a RAM-backed filesystem",
                ));
            }
        }
    }
    let mut sample = None;
    let space = query_space(dir, 0, &mut sample)?;
    let cap = effective_write_cap(budget, space, 0).map_err(|reason| {
        let msg = match reason {
            SpillFallback::LowFreeSpace => {
                "insufficient free disk space to write scan snapshot"
            }
            SpillFallback::BudgetReached => {
                "scan snapshot exceeds configured write budget"
            }
            SpillFallback::MemoryBackedFs => {
                "refusing to write scan snapshot onto a RAM-backed filesystem"
            }
            SpillFallback::IoError => "could not query disk space for snapshot",
        };
        io::Error::new(io::ErrorKind::StorageFull, msg)
    })?;
    if needed_bytes > cap as u64 {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "scan snapshot ({needed_bytes} bytes) exceeds available write headroom ({cap} bytes)"
            ),
        ));
    }
    Ok(())
}

/// Minimum bytes worth opening a Stage 2 file for when `dirs` did not fit.
const STAGE2_MIN_USEFUL_BYTES: usize = 4 * 1024 * 1024;

/// How a scan may spill cold tree buffers to ephemeral scratch files.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SpillPolicy {
    /// Keep all tree buffers in RAM. Zero scratch files, zero writes.
    Off,
    /// Smart default-on spilling: writes zero bytes while the tree fits
    /// comfortably in RAM; activates automatically under OS memory pressure
    /// or high tree-to-RAM watermark, self-selecting a real-disk scratch
    /// directory and scaling writes within live free-space guardrails.
    Auto(SpillBudget),
    /// Explicit threshold-triggered bounded spilling (deterministic
    /// [`SpillBudget::min_spill_bytes`] activation for tests, benchmarks, or
    /// explicit `--disk-spill` overrides).
    Bounded(SpillBudget),
}

impl Default for SpillPolicy {
    fn default() -> Self {
        Self::Auto(SpillBudget::default())
    }
}

impl SpillPolicy {
    /// Underlying write/space budget when spilling is enabled.
    pub const fn budget(&self) -> Option<&SpillBudget> {
        match self {
            Self::Off => None,
            Self::Auto(budget) | Self::Bounded(budget) => Some(budget),
        }
    }

    /// Whether spilling is enabled (automatic or explicit bounded).
    pub const fn is_enabled(&self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Whether spilling uses automatic memory-pressure / RAM-watermark
    /// activation.
    pub const fn is_auto(&self) -> bool {
        matches!(self, Self::Auto(_))
    }
}

/// Host OS memory pressure signal used by [`SpillPolicy::Auto`].
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum MemoryPressure {
    /// RAM is plentiful; spill only above the high tree-to-RAM watermark.
    #[default]
    Normal,
    /// Host memory is tight or OS reports warning pressure; spill earlier.
    Warn,
    /// Host memory is critically low or OS reports critical pressure; spill
    /// as soon as accumulated bytes pass the minimum floor.
    Critical,
}

/// Snapshot of host physical RAM and OS memory pressure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostMemory {
    /// Total physical RAM in bytes.
    pub total_bytes: u64,
    /// Immediately available (free + clean reclaimable page cache) RAM in bytes.
    pub available_bytes: u64,
    /// OS-reported memory pressure level.
    pub pressure: MemoryPressure,
}

/// Combine OS pressure signal with available-RAM ratios so every platform
/// responds smoothly when free RAM gets tight even without a kernel pressure
/// notification.
#[must_use]
pub fn effective_memory_pressure(host: HostMemory) -> MemoryPressure {
    let mut pressure = host.pressure;
    if host.total_bytes > 0 {
        let avail_pct = (u128::from(host.available_bytes) * 100)
            / u128::from(host.total_bytes);
        if host.available_bytes < 512 * 1024 * 1024 || avail_pct < 6 {
            pressure = pressure.max(MemoryPressure::Critical);
        } else if host.available_bytes < 1536 * 1024 * 1024 || avail_pct < 12 {
            pressure = pressure.max(MemoryPressure::Warn);
        }
    }
    pressure
}

/// Stage 1 leaf-byte activation watermark for [`SpillPolicy::Auto`].
///
/// Under `Normal` pressure with plentiful RAM (for example, a 32 GiB machine
/// scanning a 1 TB drive with ~175 MiB of packed leaves), returns ~1 GiB so
/// normal scans write **0 bytes** and never open a scratch file. Under `Warn`
/// or `Critical` pressure, or on 20 TB-scale scans whose leaf buffers grow
/// past 1 GiB, activates automatically to cap peak RAM.
#[must_use]
pub fn auto_stage1_threshold(host: HostMemory) -> u64 {
    auto_stage1_threshold_with_floor(host, DEFAULT_MIN_SPILL_BYTES)
}

fn auto_stage1_threshold_with_floor(host: HostMemory, floor: u64) -> u64 {
    const NORMAL_MAX: u64 = 1024 * 1024 * 1024;
    const WARN_MAX: u64 = 256 * 1024 * 1024;

    let normal = (host.total_bytes / 32)
        .min(NORMAL_MAX)
        .min(host.available_bytes / 4)
        .max(floor);
    match effective_memory_pressure(host) {
        MemoryPressure::Critical => floor,
        MemoryPressure::Warn => (host.available_bytes / 8)
            .min(WARN_MAX)
            .min(normal)
            .max(floor),
        MemoryPressure::Normal => normal,
    }
}

/// Stage 2 total-tree activation watermark for [`SpillPolicy::Auto`] when
/// Stage 1 did not already spill.
#[must_use]
pub fn auto_stage2_threshold(host: HostMemory) -> u64 {
    auto_stage2_threshold_with_floor(host, 2 * DEFAULT_MIN_SPILL_BYTES)
}

fn auto_stage2_threshold_with_floor(host: HostMemory, floor: u64) -> u64 {
    const NORMAL_MAX: u64 = 2 * 1024 * 1024 * 1024;
    const WARN_MAX: u64 = 512 * 1024 * 1024;

    let normal = (host.total_bytes / 16)
        .min(NORMAL_MAX)
        .min(host.available_bytes / 3)
        .max(floor);
    match effective_memory_pressure(host) {
        MemoryPressure::Critical => floor,
        MemoryPressure::Warn => (host.available_bytes / 6)
            .min(WARN_MAX)
            .min(normal)
            .max(floor),
        MemoryPressure::Normal => normal,
    }
}

/// Parse Linux `/proc/meminfo` into `(total_bytes, available_bytes)`.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(
        dead_code,
        reason = "used on Linux at runtime and tested everywhere"
    )
)]
fn parse_linux_meminfo(contents: &str) -> Option<(u64, u64)> {
    let mut total_kib = None;
    let mut avail_kib = None;
    let mut free_kib = 0_u64;
    let mut buffers_kib = 0_u64;
    let mut cached_kib = 0_u64;
    for line in contents.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let val = rest
            .split_whitespace()
            .next()
            .and_then(|tok| tok.parse::<u64>().ok());
        let Some(kib) = val else {
            continue;
        };
        match key {
            "MemTotal" => total_kib = Some(kib),
            "MemAvailable" => avail_kib = Some(kib),
            "MemFree" => free_kib = kib,
            "Buffers" => buffers_kib = kib,
            "Cached" => cached_kib = kib,
            _ => {}
        }
    }
    let total = total_kib?.saturating_mul(1024);
    let avail = avail_kib
        .unwrap_or_else(|| {
            free_kib
                .saturating_add(buffers_kib)
                .saturating_add(cached_kib)
        })
        .saturating_mul(1024)
        .min(total);
    Some((total, avail))
}

/// Parse Linux `/proc/pressure/memory` PSI stalls into [`MemoryPressure`].
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(
        dead_code,
        reason = "used on Linux at runtime and tested everywhere"
    )
)]
fn parse_linux_memory_psi(contents: &str) -> MemoryPressure {
    let mut some_avg10 = 0.0_f64;
    let mut full_avg10 = 0.0_f64;
    for line in contents.lines() {
        let is_full = line.starts_with("full ");
        let is_some = line.starts_with("some ");
        if !is_full && !is_some {
            continue;
        }
        for tok in line.split_whitespace().skip(1) {
            if let Some(raw) = tok.strip_prefix("avg10=")
                && let Ok(val) = raw.parse::<f64>()
            {
                if is_full {
                    full_avg10 = val;
                } else {
                    some_avg10 = val;
                }
            }
        }
    }
    if full_avg10 >= 10.0 {
        MemoryPressure::Critical
    } else if some_avg10 >= 25.0 || full_avg10 >= 2.0 {
        MemoryPressure::Warn
    } else {
        MemoryPressure::Normal
    }
}

/// Query current host RAM and OS memory pressure.
#[must_use]
pub fn host_memory() -> Option<HostMemory> {
    #[cfg(test)]
    if let Some(overridden) = fault::host_memory_override() {
        return Some(overridden);
    }
    query_host_memory_os()
}

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "sysctlbyname and Mach host_statistics64 for RAM and pressure"
)]
fn query_host_memory_os() -> Option<HostMemory> {
    use std::ffi::CStr;

    // Exact Darwin `<mach/vm_statistics.h>` rev1 layout (`HOST_VM_INFO64_REV1_COUNT`
    // = 38 `natural_t` words, stable across all macOS 10.9+ / Apple Silicon SDKs).
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct VmStatistics64Rev1 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }

    const HOST_VM_INFO64: i32 = 4;
    const HOST_VM_INFO64_REV1_COUNT: u32 =
        (size_of::<VmStatistics64Rev1>() / size_of::<u32>()) as u32;
    const KERN_SUCCESS: i32 = 0;

    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn mach_task_self() -> u32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        fn host_statistics64(
            host_priv: u32,
            flavor: i32,
            host_info64_out: *mut u32,
            host_info64_out_cnt: *mut u32,
        ) -> i32;
    }

    fn sysctl_u64(name: &CStr) -> Option<u64> {
        let mut val = 0_u64;
        let mut size = size_of::<u64>();
        // SAFETY: valid NUL-terminated name and writable u64 buffer.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&raw mut val).cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && size == size_of::<u64>()).then_some(val)
    }

    fn sysctl_u32(name: &CStr) -> Option<u32> {
        let mut val = 0_u32;
        let mut size = size_of::<u32>();
        // SAFETY: valid NUL-terminated name and writable u32 buffer.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&raw mut val).cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && size == size_of::<u32>()).then_some(val)
    }

    let total_bytes = sysctl_u64(c"hw.memsize")?;
    let page_size = anon_page_size() as u64;

    let mut stats = VmStatistics64Rev1::default();
    let mut count = HOST_VM_INFO64_REV1_COUNT;
    // SAFETY: `mach_host_self()` returns a host port send right; `stats` is
    // aligned and sized for `HOST_VM_INFO64_REV1_COUNT` `u32` words.
    let rc = unsafe {
        let host = mach_host_self();
        let rc = host_statistics64(
            host,
            HOST_VM_INFO64,
            (&raw mut stats).cast::<u32>(),
            &raw mut count,
        );
        let _ = mach_port_deallocate(mach_task_self(), host);
        rc
    };
    if rc != KERN_SUCCESS {
        return None;
    }
    // Per `<mach/vm_statistics.h>`, `free_count` already includes
    // `speculative_count`. Adding `external_page_count` (clean file-backed
    // cache) gives immediately available RAM without counting dirty anonymous
    // inactive pages that require compression or swap.
    let avail_pages = u64::from(stats.free_count)
        .saturating_add(u64::from(stats.external_page_count));
    let available_bytes =
        avail_pages.saturating_mul(page_size).min(total_bytes);

    // Darwin `NOTE_MEMORYSTATUS_PRESSURE_{NORMAL=1, WARN=2, CRITICAL=4}`.
    let pressure = match sysctl_u32(c"kern.memorystatus_vm_pressure_level") {
        Some(level) if level >= 4 => MemoryPressure::Critical,
        Some(level) if level >= 2 => MemoryPressure::Warn,
        _ => MemoryPressure::Normal,
    };

    Some(HostMemory {
        total_bytes,
        available_bytes,
        pressure,
    })
}

#[cfg(target_os = "linux")]
fn query_host_memory_os() -> Option<HostMemory> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let (total_bytes, available_bytes) = parse_linux_meminfo(&meminfo)?;
    let pressure = std::fs::read_to_string("/proc/pressure/memory")
        .ok()
        .map_or(MemoryPressure::Normal, |text| parse_linux_memory_psi(&text));
    Some(HostMemory {
        total_bytes,
        available_bytes,
        pressure,
    })
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "Win32 GlobalMemoryStatusEx queries physical and available RAM"
)]
fn query_host_memory_os() -> Option<HostMemory> {
    use windows_sys::Win32::System::SystemInformation::{
        GlobalMemoryStatusEx, MEMORYSTATUSEX,
    };
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        dwMemoryLoad: 0,
        ullTotalPhys: 0,
        ullAvailPhys: 0,
        ullTotalPageFile: 0,
        ullAvailPageFile: 0,
        ullTotalVirtual: 0,
        ullAvailVirtual: 0,
        ullAvailExtendedVirtual: 0,
    };
    // SAFETY: `dwLength` is initialized to `size_of::<MEMORYSTATUSEX>()`.
    let ok = unsafe { GlobalMemoryStatusEx(&raw mut status) };
    if ok == 0 || status.ullTotalPhys == 0 {
        return None;
    }
    let pressure = if status.dwMemoryLoad >= 90 {
        MemoryPressure::Critical
    } else if status.dwMemoryLoad >= 82 {
        MemoryPressure::Warn
    } else {
        MemoryPressure::Normal
    };
    Some(HostMemory {
        total_bytes: status.ullTotalPhys,
        available_bytes: status.ullAvailPhys.min(status.ullTotalPhys),
        pressure,
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
const fn query_host_memory_os() -> Option<HostMemory> {
    None
}

/// Limits governing bounded-write disk spilling.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SpillBudget {
    /// Minimum accumulated bytes before opening a scratch file.
    pub min_spill_bytes: u64,
    /// Hard upper bound on total bytes written across Stage 1 and Stage 2.
    pub max_write_bytes: u64,
    /// Minimum free bytes required on the spill volume before writing.
    pub min_free_bytes: u64,
    /// Minimum percentage of volume capacity that must be free (`0..=100`).
    pub min_free_percent: u8,
    /// Never write more than `available / max_free_divisor` of currently free
    /// space on the spill volume (`0` disables the fractional cap).
    pub max_free_divisor: u64,
    /// After finalizing totals and classification, also spill the sealed
    /// `dirs`, `names`, tail `leaves`, and cold clone/sharing tables if they
    /// fit inside the remaining budget.
    pub spill_sealed_nodes: bool,
    /// Optional explicit directory for unlinked scratch files; `None`
    /// auto-selects a local real-disk temporary folder.
    pub dir: Option<PathBuf>,
}

impl Default for SpillBudget {
    fn default() -> Self {
        Self {
            min_spill_bytes: DEFAULT_MIN_SPILL_BYTES,
            max_write_bytes: DEFAULT_MAX_WRITE_BYTES,
            min_free_bytes: DEFAULT_MIN_FREE_BYTES,
            min_free_percent: DEFAULT_MIN_FREE_PERCENT,
            max_free_divisor: DEFAULT_MAX_FREE_DIVISOR,
            spill_sealed_nodes: true,
            dir: None,
        }
    }
}

/// Why spilling was skipped, stopped early, or rolled back to RAM.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
pub enum SpillFallback {
    /// Volume free space was zero or below the configured floor.
    LowFreeSpace,
    /// The scratch directory lives on a memory-backed filesystem (`tmpfs`/`ramfs`).
    MemoryBackedFs,
    /// The per-scan write budget was reached; remaining data stayed in RAM.
    BudgetReached,
    /// Creating, writing, or mapping a scratch file failed (for example
    /// `ENOSPC`); the spill rolled back to RAM without failing the scan.
    IoError,
}

/// Accounting for a tree's ephemeral disk spill.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(default)]
pub struct SpillStats {
    /// Total logical bytes written to scratch files while building and sealing
    /// this tree (including any bytes written before a mid-scan rollback).
    pub bytes_written: u64,
    /// Name dictionary and inline directory name bytes currently backed by a
    /// read-only spill mapping.
    pub names_spilled_bytes: u64,
    /// Directory slot and packed leaf bytes currently backed by a read-only
    /// spill mapping.
    pub nodes_spilled_bytes: u64,
    /// Side-table allocation bytes currently backed by a read-only spill mapping.
    pub allocations_spilled_bytes: u64,
    /// Directory sharing summary table bytes currently backed by a read-only
    /// spill mapping.
    pub sharings_spilled_bytes: u64,
    /// Reason spilling was skipped, capped, or rolled back, if any.
    pub fallback: Option<SpillFallback>,
}

impl SpillStats {
    /// Total bytes currently backed by read-only spill mappings.
    pub const fn spilled_bytes(&self) -> u64 {
        self.names_spilled_bytes
            + self.nodes_spilled_bytes
            + self.allocations_spilled_bytes
            + self.sharings_spilled_bytes
    }
}

/// Last observed Finder/OS reclaimable-available sample during a scan.
///
/// On macOS, `CacheDelete` is queried at most once per minute per volume.
/// Carrying a conservative bound forward lets mid-scan rechecks and Stage 2
/// keep using Finder's available space until the next `CacheDelete` refresh.
#[derive(Clone, Copy, Debug)]
pub(super) struct ReclaimableSample {
    reclaimable: u64,
    purgeable: u64,
    bytes_written: u64,
}

fn apply_reclaimable_sample(
    space: SpaceInfo,
    is_fresh: bool,
    bytes_written: u64,
    sample: &mut Option<ReclaimableSample>,
) -> SpaceInfo {
    let reported = space.reclaimable_available();
    if let Some(reclaimable) = reported
        && (is_fresh || sample.is_none())
    {
        *sample = Some(ReclaimableSample {
            reclaimable,
            purgeable: reclaimable.saturating_sub(space.available),
            bytes_written,
        });
        return space;
    }
    let Some(prev) = *sample else {
        return space;
    };
    let spent = bytes_written.saturating_sub(prev.bytes_written);
    let by_raw = space.available.saturating_add(prev.purgeable);
    let by_spend = prev.reclaimable.saturating_sub(spent);
    let mut estimated = by_raw.min(by_spend);
    if let Some(cached) = reported {
        estimated = estimated.min(cached);
    }
    estimated = estimated.max(space.available).min(space.total);
    let mut native = space.native.unwrap_or_default();
    native.available = Some(estimated);
    SpaceInfo {
        native: Some(native),
        ..space
    }
}

/// Per-tree spill configuration and cumulative write history.
#[derive(Clone, Debug)]
pub(super) struct SpillState {
    pub(super) policy: SpillPolicy,
    pub(super) bytes_written: u64,
    pub(super) fallback: Option<SpillFallback>,
    pub(super) reclaimable_sample: Option<ReclaimableSample>,
}

impl Default for SpillState {
    fn default() -> Self {
        Self::new(SpillPolicy::Off)
    }
}

impl SpillState {
    pub(super) const fn new(policy: SpillPolicy) -> Self {
        Self {
            policy,
            bytes_written: 0,
            fallback: None,
            reclaimable_sample: None,
        }
    }
}

/// Pure free-space check returning the maximum bytes that may be written right
/// now without violating `budget`.
///
/// Uses [`SpaceInfo::reclaimable_available`] (Finder's "Available" capacity
/// including purgeable space on macOS) when present, falling back to raw
/// `space.available`.
pub fn effective_write_cap(
    budget: &SpillBudget,
    space: SpaceInfo,
    already_written: u64,
) -> Result<usize, SpillFallback> {
    let available = space.reclaimable_available().unwrap_or(space.available);
    let percent_floor = if budget.min_free_percent > 0 {
        if space.total == 0 {
            return Err(SpillFallback::LowFreeSpace);
        }
        let pct = u128::from(budget.min_free_percent.min(100));
        let floor = (u128::from(space.total) * pct).div_ceil(100);
        u64::try_from(floor).unwrap_or(u64::MAX)
    } else {
        0
    };
    let min_floor = budget.min_free_bytes.max(percent_floor);
    if available == 0 || available < min_floor {
        return Err(SpillFallback::LowFreeSpace);
    }
    let remaining_budget =
        budget.max_write_bytes.saturating_sub(already_written);
    if remaining_budget == 0 {
        return Err(SpillFallback::BudgetReached);
    }
    let headroom = available.saturating_sub(min_floor);
    if headroom == 0 {
        return Err(SpillFallback::LowFreeSpace);
    }
    let remaining_fractional = if budget.max_free_divisor > 0 {
        let total_pool = u128::from(available) + u128::from(already_written);
        let allowed = total_pool / u128::from(budget.max_free_divisor);
        let allowed = u64::try_from(allowed).unwrap_or(u64::MAX);
        allowed.saturating_sub(already_written)
    } else {
        u64::MAX
    };
    if remaining_fractional == 0 {
        return Err(if already_written > 0 {
            SpillFallback::BudgetReached
        } else {
            SpillFallback::LowFreeSpace
        });
    }
    let cap = remaining_budget.min(headroom).min(remaining_fractional);
    Ok(usize::try_from(cap).unwrap_or(usize::MAX))
}

/// Whether `path` resolves onto a RAM-backed mount such as `tmpfs` or `ramfs`.
///
/// Spilling onto a memory-backed filesystem would copy data from RAM into RAM
/// while paying syscall overhead.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(
        dead_code,
        reason = "used on Linux at runtime and tested on every platform"
    )
)]
pub fn is_memory_backed_mount(
    mounts: &[crate::space::Mount],
    path: &Path,
) -> bool {
    mounts
        .iter()
        .filter(|mount| path.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.as_os_str().len())
        .is_some_and(|mount| {
            matches!(
                mount.fstype.as_str(),
                "tmpfs" | "ramfs" | "devtmpfs" | "zram"
            )
        })
}

/// Whether `path` resolves onto a network or remote mount where an active
/// read-only `mmap` could raise `SIGBUS` if the mount disconnects.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(
        dead_code,
        reason = "used on Linux at runtime and tested on every platform"
    )
)]
pub fn is_network_mount(mounts: &[crate::space::Mount], path: &Path) -> bool {
    mounts
        .iter()
        .filter(|mount| path.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.as_os_str().len())
        .is_some_and(|mount| {
            matches!(
                mount.fstype.as_str(),
                "nfs"
                    | "nfs4"
                    | "cifs"
                    | "smb"
                    | "smbfs"
                    | "smb3"
                    | "afpfs"
                    | "webdav"
                    | "fuse.sshfs"
                    | "sshfs"
                    | "9p"
                    | "afs"
                    | "ceph"
                    | "glusterfs"
            )
        })
}

/// Classification of a candidate scratch directory's backing filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScratchMountKind {
    LocalDisk,
    MemoryBacked,
    RemoteOrRemovable,
}

#[cfg(target_os = "linux")]
fn classify_scratch_mount(dir: &Path) -> ScratchMountKind {
    let Ok(table) = std::fs::read_to_string("/proc/self/mounts") else {
        return ScratchMountKind::LocalDisk;
    };
    let mounts = crate::space::parse_mounts(&table);
    let resolved = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    if is_memory_backed_mount(&mounts, &resolved) {
        ScratchMountKind::MemoryBacked
    } else if is_network_mount(&mounts, &resolved) {
        ScratchMountKind::RemoteOrRemovable
    } else {
        ScratchMountKind::LocalDisk
    }
}

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "statfs checks MNT_LOCAL and filesystem type for scratch dir"
)]
fn classify_scratch_mount(dir: &Path) -> ScratchMountKind {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt as _;

    let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
        return ScratchMountKind::LocalDisk;
    };
    // SAFETY: `statfs` writes into a zeroed `libc::statfs` struct.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid NUL-terminated path and writable struct pointer.
    let rc = unsafe { libc::statfs(cpath.as_ptr(), &raw mut stat) };
    if rc != 0 {
        return ScratchMountKind::LocalDisk;
    }
    // SAFETY: `f_fstypename` is NUL-terminated by the Darwin kernel.
    let fstype =
        unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) }.to_string_lossy();
    if matches!(fstype.as_ref(), "tmpfs" | "ramfs" | "devfs") {
        return ScratchMountKind::MemoryBacked;
    }
    if (stat.f_flags & (libc::MNT_LOCAL as u32)) == 0 {
        return ScratchMountKind::RemoteOrRemovable;
    }
    ScratchMountKind::LocalDisk
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "Win32 GetDriveTypeW filters RAM disks and network/removable drives"
)]
fn classify_scratch_mount(dir: &Path) -> ScratchMountKind {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    const DRIVE_RAMDISK: u32 = 6;

    let Some(root) = dir.ancestors().last() else {
        return ScratchMountKind::LocalDisk;
    };
    let mut wide: Vec<u16> = root.as_os_str().encode_wide().collect();
    if !wide.ends_with(&[b'\\' as u16]) {
        wide.push(b'\\' as u16);
    }
    wide.push(0);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    match unsafe { GetDriveTypeW(wide.as_ptr()) } {
        DRIVE_RAMDISK => ScratchMountKind::MemoryBacked,
        DRIVE_REMOTE | DRIVE_REMOVABLE | DRIVE_CDROM => {
            ScratchMountKind::RemoteOrRemovable
        }
        _ => ScratchMountKind::LocalDisk,
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
const fn classify_scratch_mount(_dir: &Path) -> ScratchMountKind {
    ScratchMountKind::LocalDisk
}

/// Ordered automatic scratch directory candidates when `SpillBudget::dir` is
/// `None`. Always prefers local disk-backed ephemeral directories and skips
/// RAM-backed mounts (such as `/tmp` on Linux `tmpfs`).
fn auto_scratch_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !path.as_os_str().is_empty() && !out.contains(&path) {
            out.push(path);
        }
    };
    push_unique(std::env::temp_dir());
    #[cfg(target_os = "linux")]
    {
        push_unique(PathBuf::from("/var/tmp"));
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
            push_unique(PathBuf::from(xdg));
        } else if let Some(home) = std::env::home_dir() {
            push_unique(home.join(".cache"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        push_unique(PathBuf::from("/tmp"));
        if let Some(home) = std::env::home_dir() {
            push_unique(home.join("Library/Caches"));
        }
    }
    out
}

/// Choose the first local real-disk scratch directory candidate with enough
/// free-space headroom and return `(dir, effective_write_cap)`.
fn select_scratch_candidate<F, G>(
    candidates: &[PathBuf],
    budget: &SpillBudget,
    already_written: u64,
    mut classify: F,
    mut space_of: G,
) -> Result<(PathBuf, usize), SpillFallback>
where
    F: FnMut(&Path) -> Option<ScratchMountKind>,
    G: FnMut(&Path) -> io::Result<SpaceInfo>,
{
    let mut saw_memory_backed = false;
    let mut best_error: Option<SpillFallback> = None;
    for dir in candidates {
        match classify(dir) {
            None | Some(ScratchMountKind::RemoteOrRemovable) => continue,
            Some(ScratchMountKind::MemoryBacked) => {
                saw_memory_backed = true;
                continue;
            }
            Some(ScratchMountKind::LocalDisk) => {}
        }
        let Ok(space) = space_of(dir) else {
            best_error.get_or_insert(SpillFallback::IoError);
            continue;
        };
        match effective_write_cap(budget, space, already_written) {
            Ok(cap) => return Ok((dir.clone(), cap)),
            Err(reason) => {
                best_error = Some(match best_error {
                    Some(SpillFallback::BudgetReached) => {
                        SpillFallback::BudgetReached
                    }
                    _ => reason,
                });
            }
        }
    }
    Err(best_error.unwrap_or(if saw_memory_backed {
        SpillFallback::MemoryBackedFs
    } else {
        SpillFallback::IoError
    }))
}

/// Resolve a safe, local real-disk scratch directory and compute its live
/// effective write cap without creating any file.
fn resolve_spill_dir_and_cap(
    budget: &SpillBudget,
    already_written: u64,
    sample: &mut Option<ReclaimableSample>,
) -> Result<(PathBuf, usize), SpillFallback> {
    // Explicit override: honor strictly, never silently redirect to another volume.
    if let Some(dir) = &budget.dir {
        if !dir.is_dir() {
            return Err(SpillFallback::IoError);
        }
        match classify_scratch_mount(dir) {
            ScratchMountKind::MemoryBacked => {
                return Err(SpillFallback::MemoryBackedFs);
            }
            ScratchMountKind::RemoteOrRemovable => {
                return Err(SpillFallback::IoError);
            }
            ScratchMountKind::LocalDisk => {}
        }
        let space = query_space(dir, already_written, sample)
            .map_err(|_| SpillFallback::IoError)?;
        let cap = effective_write_cap(budget, space, already_written)?;
        return Ok((dir.clone(), cap));
    }

    // Self-configuring mode: iterate prioritized local real-disk candidates
    // (e.g. automatically falling back from tmpfs `/tmp` to `/var/tmp` on Linux).
    let candidates = auto_scratch_candidates();
    let initial_sample = *sample;
    let mut winning_sample = initial_sample;
    let selected = select_scratch_candidate(
        &candidates,
        budget,
        already_written,
        |dir| dir.is_dir().then(|| classify_scratch_mount(dir)),
        |dir| {
            let mut candidate_sample = initial_sample;
            let space =
                query_space(dir, already_written, &mut candidate_sample)?;
            winning_sample = candidate_sample;
            Ok(space)
        },
    )?;
    *sample = winning_sample;
    Ok(selected)
}

fn query_space(
    dir: &Path,
    bytes_written: u64,
    sample: &mut Option<ReclaimableSample>,
) -> io::Result<SpaceInfo> {
    #[cfg(test)]
    if let Some(space) = fault::space_override() {
        return Ok(space);
    }
    #[allow(unused_mut, reason = "macOS attaches Finder reclaimable available")]
    let mut space = space_info(dir)?;
    #[cfg(target_os = "macos")]
    let is_fresh = match crate::macos::reclaimable_available(
        dir,
        space.total,
        space.available,
    ) {
        Some(crate::macos::ReclaimableAvailable::Fresh(reclaimable)) => {
            space.native = Some(NativeSpace {
                used: None,
                available: Some(reclaimable),
            });
            true
        }
        Some(crate::macos::ReclaimableAvailable::Cached(reclaimable)) => {
            space.native = Some(NativeSpace {
                used: None,
                available: Some(reclaimable),
            });
            false
        }
        None => false,
    };
    #[cfg(not(target_os = "macos"))]
    let is_fresh = true;
    Ok(apply_reclaimable_sample(
        space,
        is_fresh,
        bytes_written,
        sample,
    ))
}

/// Ask the platform allocator to return freed large buffers (such as dropped
/// leaf chunks or spilled Stage 2 tables) to the OS immediately.
#[cfg(target_os = "macos")]
fn release_allocator_cache() {
    crate::macos::release_unused_memory();
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(
    unsafe_code,
    reason = "malloc_trim releases freed heap pages back to Linux"
)]
fn release_allocator_cache() {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }
    // SAFETY: `malloc_trim(0)` is a thread-safe glibc hint to trim arenas.
    unsafe {
        let _ = malloc_trim(0);
    }
}

#[cfg(not(any(
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
)))]
const fn release_allocator_cache() {}

#[cfg(test)]
thread_local! {
    pub(super) static MAYBE_SPILL_CHUNK_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(super) static SCRATCH_FILE_OPENS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(super) static BUF_COW_COPIES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn create_scratch_file(dir: &Path) -> io::Result<File> {
    #[cfg(test)]
    if fault::should_fail_open() {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "injected scratch open failure",
        ));
    }
    #[cfg(test)]
    SCRATCH_FILE_OPENS.set(SCRATCH_FILE_OPENS.get() + 1);
    // `tempfile_in` opens exclusively and unlinks immediately on Unix, and
    // sets `FILE_SHARE_NONE | FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE`
    // on Windows: zero leaked files on crash, zero path exposure.
    tempfile::tempfile_in(dir)
}

fn write_checked(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    fault::check_write(bytes.len())?;
    file.write_all(bytes)
}

/// An immutable, read-only memory mapping of a private unlinked scratch file.
///
/// The file is never mapped writable (`PROT_READ` only), so `ENOSPC` cannot
/// raise `SIGBUS`, and clean pages can be evicted by the OS without swap I/O.
#[allow(
    unsafe_code,
    reason = "read-only mmap of private unlinked scratch file"
)]
pub(super) struct ReadMapping {
    ptr: NonNull<u8>,
    len: usize,
    #[cfg(windows)]
    _file: File,
}

// SAFETY: `ReadMapping` owns a read-only (`PROT_READ` / `FILE_MAP_READ`) view
// of a private unlinked file that is never modified after mapping.
#[allow(unsafe_code, reason = "immutable read-only mapping is thread-safe")]
unsafe impl Send for ReadMapping {}

// SAFETY: as above; concurrent reads through `&[u8]` have no data races.
#[allow(unsafe_code, reason = "immutable read-only mapping is thread-safe")]
unsafe impl Sync for ReadMapping {}

impl fmt::Debug for ReadMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadMapping")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl ReadMapping {
    #[cfg(not(windows))]
    #[allow(unsafe_code, reason = "rustix::mm::mmap for read-only spill file")]
    fn map(file: File, len: usize) -> io::Result<Self> {
        use rustix::mm::{MapFlags, ProtFlags, mmap};
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot map zero-length spill file",
            ));
        }
        // SAFETY: `file` is a valid open descriptor of at least `len` bytes
        // created exclusively by this process and never mutated again. Mapping
        // with `PROT_READ | MAP_SHARED` exposes immutable bytes and lets the
        // kernel reclaim clean pages without swap writes.
        let raw = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ,
                MapFlags::SHARED,
                &file,
                0,
            )
        }
        .map_err(io::Error::from)?;
        let ptr = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned null pointer"))?;
        // Dropping `file` closes the fd while the mapping keeps the unlinked
        // inode alive until `munmap`, avoiding extra open descriptors per tree.
        drop(file);
        Ok(Self { ptr, len })
    }

    #[cfg(windows)]
    #[allow(
        unsafe_code,
        reason = "Win32 CreateFileMappingW/MapViewOfFile for read-only spill"
    )]
    fn map(file: File, len: usize) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle as _;

        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY,
        };

        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot map zero-length spill file",
            ));
        }
        // SAFETY: `file` is a valid handle of at least `len` bytes, opened
        // exclusively by this process with `FILE_FLAG_DELETE_ON_CLOSE`.
        let mapping = unsafe {
            CreateFileMappingW(
                file.as_raw_handle(),
                std::ptr::null(),
                PAGE_READONLY,
                0,
                0,
                std::ptr::null(),
            )
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `mapping` is a valid read-only section object covering `len`.
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len) };
        let map_error = view.Value.is_null().then(io::Error::last_os_error);
        // SAFETY: closing the section handle while the view exists is valid;
        // the mapped view retains its kernel reference until `UnmapViewOfFile`.
        unsafe {
            CloseHandle(mapping);
        }
        let Some(ptr) = NonNull::new(view.Value.cast::<u8>()) else {
            return Err(map_error.unwrap_or_else(|| {
                io::Error::other("MapViewOfFile returned null pointer")
            }));
        };
        Ok(Self {
            ptr,
            len,
            _file: file,
        })
    }

    pub(super) fn map_file(file: File, len: usize) -> io::Result<Self> {
        Self::map(file, len)
    }

    const fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    pub(super) const fn len(&self) -> usize {
        self.len
    }

    #[allow(unsafe_code, reason = "borrow immutable mapped byte slice")]
    pub(super) const fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` points to `self.len` immutable mapped bytes.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    #[allow(unsafe_code, reason = "borrow immutable mapped byte subslice")]
    fn subslice(&self, offset: usize, len: usize) -> &[u8] {
        assert!(
            offset.checked_add(len).is_some_and(|end| end <= self.len),
            "mapped subslice out of bounds"
        );
        // SAFETY: bounds checked above; `self.ptr` points to `self.len`
        // immutable bytes for the lifetime of `&self`.
        unsafe {
            std::slice::from_raw_parts(self.ptr.as_ptr().add(offset), len)
        }
    }
}

impl Drop for ReadMapping {
    #[cfg(not(windows))]
    #[allow(unsafe_code, reason = "rustix::mm::munmap pairs with mmap")]
    fn drop(&mut self) {
        // SAFETY: `(self.ptr, self.len)` came from `rustix::mm::mmap` and is
        // unmapped exactly once here.
        let _ =
            unsafe { rustix::mm::munmap(self.ptr.as_ptr().cast(), self.len) };
    }

    #[cfg(windows)]
    #[allow(unsafe_code, reason = "UnmapViewOfFile pairs with MapViewOfFile")]
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{
            MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile,
        };
        // SAFETY: `self.ptr` came from `MapViewOfFile` and is unmapped once.
        let _ = unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr.as_ptr().cast(),
            })
        };
    }
}

/// Plain-old-data element that may be written sequentially to a private
/// ephemeral scratch file and mapped back read-only in the same process.
///
/// # Safety
///
/// Implementors must guarantee:
/// 1. `align_of::<Self>() <= REGION_ALIGN` and `size_of::<Self>() > 0`.
/// 2. `write_all_initialized` writes exactly `slice.len() * size_of::<Self>()`
///    fully initialized bytes whose bit pattern is a valid representation of
///    `slice` in the current process (no uninitialized padding or niche bytes
///    are ever exposed as `&[u8]`).
#[allow(
    unsafe_code,
    reason = "trait encodes invariants for POD spill mappings"
)]
pub(super) unsafe trait SpillPod:
    Copy + Send + Sync + 'static
{
    fn write_all_initialized(slice: &[Self], file: &mut File)
    -> io::Result<()>;
}

/// Write a slice of zero-padding, always-initialized `T` values directly.
///
/// # Safety
///
/// Every byte in every `T` value must be initialized (no struct padding and
/// no enums with uninitialized payload bytes).
#[allow(
    unsafe_code,
    reason = "caller guarantees zero uninitialized bytes in T"
)]
pub(super) unsafe fn write_zero_pad_pod<T: Copy>(
    slice: &[T],
    file: &mut File,
) -> io::Result<()> {
    let byte_len = slice
        .len()
        .checked_mul(size_of::<T>())
        .ok_or_else(|| io::Error::other("spill slice byte length overflow"))?;
    if byte_len == 0 {
        return Ok(());
    }
    // SAFETY: caller guarantees `T` has no padding or uninitialized bytes, so
    // the entire `byte_len` span is initialized and valid as `&[u8]`.
    let bytes = unsafe {
        std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), byte_len)
    };
    // Stream in 4 MiB chunks so fault injection and OS write buffering stay
    // bounded and consistent across Stage 1 and Stage 2.
    for chunk in bytes.chunks(WRITE_CHUNK_BYTES) {
        write_checked(file, chunk)?;
    }
    Ok(())
}

/// `u8` has zero padding and is always initialized.
#[allow(unsafe_code, reason = "u8 has no padding or uninitialized bytes")]
unsafe impl SpillPod for u8 {
    fn write_all_initialized(
        slice: &[Self],
        file: &mut File,
    ) -> io::Result<()> {
        // SAFETY: `u8` has zero padding and is always initialized.
        unsafe { write_zero_pad_pod(slice, file) }
    }
}

/// `u32` has zero padding and is always initialized.
#[allow(unsafe_code, reason = "u32 has no padding or uninitialized bytes")]
unsafe impl SpillPod for u32 {
    fn write_all_initialized(
        slice: &[Self],
        file: &mut File,
    ) -> io::Result<()> {
        // SAFETY: `u32` has zero padding and is always initialized.
        unsafe { write_zero_pad_pod(slice, file) }
    }
}

/// Read-only memory-mapped slice of `T` residing at an aligned offset inside a
/// shared [`ReadMapping`].
pub(super) struct MappedSlice<T: SpillPod> {
    mapping: Arc<ReadMapping>,
    offset: usize,
    len: usize,
    _marker: PhantomData<[T]>,
}

impl<T: SpillPod> fmt::Debug for MappedSlice<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MappedSlice")
            .field("offset", &self.offset)
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl<T: SpillPod> MappedSlice<T> {
    pub(super) fn try_new(
        mapping: Arc<ReadMapping>,
        offset: usize,
        len: usize,
    ) -> io::Result<Self> {
        let byte_len = len.checked_mul(size_of::<T>()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "mapped slice byte length overflow",
            )
        })?;
        if !offset.is_multiple_of(align_of::<T>()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unaligned mapped POD section",
            ));
        }
        if offset
            .checked_add(byte_len)
            .is_none_or(|end| end > mapping.len())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "mapped POD section out of bounds",
            ));
        }
        Ok(Self {
            mapping,
            offset,
            len,
            _marker: PhantomData,
        })
    }

    fn new(mapping: Arc<ReadMapping>, offset: usize, len: usize) -> Self {
        Self::try_new(mapping, offset, len).expect("valid internal spill slice")
    }

    pub(super) const fn len(&self) -> usize {
        self.len
    }

    #[allow(unsafe_code, reason = "borrow immutable mapped POD slice")]
    pub(super) fn as_slice(&self) -> &[T] {
        // SAFETY: `new` verified `offset` is aligned for `T` and
        // `offset + len * size_of::<T>() <= mapping.len()`. The mapping holds
        // valid, immutable `T` values written by `T::write_all_initialized` in
        // this process.
        unsafe {
            let ptr = self.mapping.as_ptr().add(self.offset).cast::<T>();
            std::slice::from_raw_parts(ptr, self.len)
        }
    }
}

/// Read-only memory-mapped UTF-8 string chunk inside a shared [`ReadMapping`].
#[derive(Debug)]
pub(super) struct MappedStrSlice {
    mapping: Arc<ReadMapping>,
    offset: usize,
    len: usize,
}

impl MappedStrSlice {
    /// Validate bounds AND UTF-8 before constructing a mapped string slice
    /// from an external snapshot file.
    pub(super) fn try_new_utf8(
        mapping: Arc<ReadMapping>,
        offset: usize,
        len: usize,
    ) -> io::Result<Self> {
        if offset
            .checked_add(len)
            .is_none_or(|end| end > mapping.len())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "mapped string chunk out of bounds",
            ));
        }
        if std::str::from_utf8(mapping.subslice(offset, len)).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid UTF-8 in mapped string chunk",
            ));
        }
        Ok(Self {
            mapping,
            offset,
            len,
        })
    }

    fn new(mapping: Arc<ReadMapping>, offset: usize, len: usize) -> Self {
        assert!(
            offset
                .checked_add(len)
                .is_some_and(|end| end <= mapping.len()),
            "mapped string slice out of bounds"
        );
        Self {
            mapping,
            offset,
            len,
        }
    }

    pub(super) const fn len(&self) -> usize {
        self.len
    }

    #[allow(
        unsafe_code,
        reason = "only valid &str UTF-8 slices are written into this private file"
    )]
    pub(super) fn as_str(&self) -> &str {
        // SAFETY: `seal_stage2` writes exclusively `&str` UTF-8 bytes into an
        // unlinked, exclusively opened scratch file and maps that exact span
        // read-only. No external writer can observe or mutate the file.
        unsafe {
            std::str::from_utf8_unchecked(
                self.mapping.subslice(self.offset, self.len),
            )
        }
    }
}

/// Byte threshold above which macOS buffers switch from `Vec`/`String` to
/// direct anonymous `mmap` so dropping or spilling them returns pages to the
/// kernel immediately instead of retaining them in `libmalloc`'s
/// `MallocLargeCache`.
#[cfg(target_os = "macos")]
const ANON_THRESHOLD_BYTES: usize = 4 * 1024 * 1024;

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "sysconf(_SC_PAGESIZE) queries OS page size")]
fn anon_page_size() -> usize {
    // SAFETY: `sysconf(_SC_PAGESIZE)` is thread-safe and reads a kernel constant.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size)
        .ok()
        .filter(|&s| s >= 4096)
        .unwrap_or(16_384)
}

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "direct anonymous mmap slab bypasses macOS MallocLargeCache"
)]
pub(super) struct AnonBytes {
    ptr: NonNull<u8>,
    len: usize,
    cap: usize,
}

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "uniquely owned anonymous mapping is Send + Sync"
)]
unsafe impl Send for AnonBytes {}

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "uniquely owned anonymous mapping is Send + Sync"
)]
unsafe impl Sync for AnonBytes {}

#[cfg(target_os = "macos")]
impl fmt::Debug for AnonBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnonBytes")
            .field("len", &self.len)
            .field("cap", &self.cap)
            .finish_non_exhaustive()
    }
}

#[cfg(target_os = "macos")]
impl AnonBytes {
    #[allow(
        unsafe_code,
        reason = "rustix::mm::mmap_anonymous allocates page-aligned anonymous slab"
    )]
    fn try_new(capacity: usize) -> io::Result<Self> {
        use rustix::mm::{MapFlags, ProtFlags, mmap_anonymous};
        let cap = align_up(capacity.max(1), anon_page_size());
        // SAFETY: anonymous private read-write mapping with zero-initialized
        // demand-paged memory.
        let raw = unsafe {
            mmap_anonymous(
                std::ptr::null_mut(),
                cap,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::PRIVATE,
            )
        }
        .map_err(io::Error::from)?;
        let ptr = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap_anonymous returned null"))?;
        Ok(Self { ptr, len: 0, cap })
    }

    const fn len(&self) -> usize {
        self.len
    }

    const fn capacity(&self) -> usize {
        self.cap
    }

    #[allow(unsafe_code, reason = "borrow initialized byte prefix")]
    const fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` is valid for `self.cap >= self.len` initialized
        // bytes (anonymous mmap pages are zero-filled and `0..self.len` written).
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    #[allow(unsafe_code, reason = "mutably borrow initialized byte prefix")]
    const fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: unique `&mut self`; `self.len <= self.cap`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    #[allow(unsafe_code, reason = "append into reserved anonymous slab")]
    fn extend_from_slice(&mut self, bytes: &[u8]) {
        let new_len = self
            .len
            .checked_add(bytes.len())
            .expect("AnonBytes length overflow");
        assert!(new_len <= self.cap, "AnonBytes capacity exceeded");
        if !bytes.is_empty() {
            // SAFETY: destination `self.ptr + self.len .. self.ptr + new_len`
            // is within `self.cap` and non-overlapping with `bytes`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    self.ptr.as_ptr().add(self.len),
                    bytes.len(),
                );
            }
            self.len = new_len;
        }
    }
}

#[cfg(target_os = "macos")]
impl Clone for AnonBytes {
    fn clone(&self) -> Self {
        let mut copy = Self::try_new(self.cap)
            .expect("failed to allocate AnonBytes clone");
        copy.extend_from_slice(self.as_slice());
        copy
    }
}

#[cfg(target_os = "macos")]
impl Drop for AnonBytes {
    #[allow(unsafe_code, reason = "munmap pairs with mmap_anonymous")]
    fn drop(&mut self) {
        // SAFETY: `(self.ptr, self.cap)` came from `mmap_anonymous` and is
        // unmapped once here, returning physical pages immediately.
        let _ =
            unsafe { rustix::mm::munmap(self.ptr.as_ptr().cast(), self.cap) };
    }
}

/// Owned byte chunk backing [`ByteChunk::Ram`]: uses `Vec<u8>` for small
/// buffers and direct 4 MiB anonymous `mmap` slabs on macOS so Stage 1/2
/// spilling returns physical pages immediately without `MallocLargeCache`.
#[derive(Clone, Debug)]
pub(super) enum ChunkBytes {
    Vec(Vec<u8>),
    #[cfg(target_os = "macos")]
    Slab(AnonBytes),
}

impl ChunkBytes {
    pub(super) fn with_capacity(cap: usize) -> Self {
        #[cfg(target_os = "macos")]
        if cap >= ANON_THRESHOLD_BYTES
            && let Ok(slab) = AnonBytes::try_new(cap)
        {
            return Self::Slab(slab);
        }
        Self::Vec(Vec::with_capacity(cap))
    }

    #[allow(
        clippy::missing_const_for_fn,
        reason = "macOS promotes large slabs into anonymous mmap"
    )]
    pub(super) fn from_vec(v: Vec<u8>) -> Self {
        #[cfg(target_os = "macos")]
        if v.len() >= ANON_THRESHOLD_BYTES
            && let Ok(mut slab) = AnonBytes::try_new(v.len())
        {
            slab.extend_from_slice(&v);
            return Self::Slab(slab);
        }
        Self::Vec(v)
    }

    pub(super) const fn len(&self) -> usize {
        match self {
            Self::Vec(v) => v.len(),
            #[cfg(target_os = "macos")]
            Self::Slab(s) => s.len(),
        }
    }

    pub(super) const fn capacity(&self) -> usize {
        match self {
            Self::Vec(v) => v.capacity(),
            #[cfg(target_os = "macos")]
            Self::Slab(s) => s.capacity(),
        }
    }

    #[inline]
    pub(super) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Vec(v) => v,
            #[cfg(target_os = "macos")]
            Self::Slab(s) => s.as_slice(),
        }
    }

    #[inline]
    pub(super) fn as_mut_slice(&mut self) -> &mut [u8] {
        match self {
            Self::Vec(v) => v,
            #[cfg(target_os = "macos")]
            Self::Slab(s) => s.as_mut_slice(),
        }
    }

    pub(super) fn reserve_to(&mut self, target_cap: usize) {
        if target_cap <= self.capacity() {
            return;
        }
        #[cfg(target_os = "macos")]
        if target_cap >= ANON_THRESHOLD_BYTES
            && let Ok(mut slab) = AnonBytes::try_new(target_cap)
        {
            slab.extend_from_slice(self.as_slice());
            *self = Self::Slab(slab);
            return;
        }
        match self {
            Self::Vec(v) => v.reserve_exact(target_cap - v.len()),
            #[cfg(target_os = "macos")]
            Self::Slab(s) => {
                let mut next = Vec::with_capacity(target_cap);
                next.extend_from_slice(s.as_slice());
                *self = Self::Vec(next);
            }
        }
    }

    pub(super) fn extend_from_slice(&mut self, bytes: &[u8]) {
        match self {
            Self::Vec(v) => v.extend_from_slice(bytes),
            #[cfg(target_os = "macos")]
            Self::Slab(s) => s.extend_from_slice(bytes),
        }
    }

    pub(super) fn shrink_if_sparse(&mut self) {
        match self {
            Self::Vec(v) => {
                if v.capacity() - v.len() > 64 * 1024 {
                    v.shrink_to_fit();
                }
            }
            #[cfg(target_os = "macos")]
            Self::Slab(s) => {
                // Untouched pages in an anonymous mmap never fault into
                // physical footprint; only compact very small tail slabs.
                if s.len() < 512 * 1024 {
                    *self = Self::Vec(s.as_slice().to_vec());
                }
            }
        }
    }
}

/// Owned UTF-8 string chunk backing [`StrChunk::Ram`]: uses `String` for small
/// chunks and direct 4 MiB anonymous `mmap` slabs on macOS.
#[derive(Clone, Debug)]
pub(super) enum ChunkStr {
    String(String),
    #[cfg(target_os = "macos")]
    Slab(AnonBytes),
}

impl ChunkStr {
    pub(super) fn with_capacity(cap: usize) -> Self {
        #[cfg(target_os = "macos")]
        if cap >= ANON_THRESHOLD_BYTES
            && let Ok(slab) = AnonBytes::try_new(cap)
        {
            return Self::Slab(slab);
        }
        Self::String(String::with_capacity(cap))
    }

    pub(super) const fn from_string(s: String) -> Self {
        Self::String(s)
    }

    pub(super) const fn len(&self) -> usize {
        match self {
            Self::String(s) => s.len(),
            #[cfg(target_os = "macos")]
            Self::Slab(s) => s.len(),
        }
    }

    pub(super) const fn capacity(&self) -> usize {
        match self {
            Self::String(s) => s.capacity(),
            #[cfg(target_os = "macos")]
            Self::Slab(s) => s.capacity(),
        }
    }

    #[inline]
    #[allow(
        unsafe_code,
        reason = "ChunkStr::Slab only accepts valid char / &str UTF-8 pushes"
    )]
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::String(s) => s,
            #[cfg(target_os = "macos")]
            Self::Slab(s) => {
                // SAFETY: `ChunkStr::Slab` is mutated exclusively via `push`
                // and `push_str` with valid UTF-8 bytes.
                unsafe { std::str::from_utf8_unchecked(s.as_slice()) }
            }
        }
    }

    pub(super) fn reserve_to(&mut self, target_cap: usize) {
        if target_cap <= self.capacity() {
            return;
        }
        #[cfg(target_os = "macos")]
        if target_cap >= ANON_THRESHOLD_BYTES
            && let Ok(mut slab) = AnonBytes::try_new(target_cap)
        {
            slab.extend_from_slice(self.as_str().as_bytes());
            *self = Self::Slab(slab);
            return;
        }
        match self {
            Self::String(s) => s.reserve_exact(target_cap - s.len()),
            #[cfg(target_os = "macos")]
            Self::Slab(_) => {
                let mut next = String::with_capacity(target_cap);
                next.push_str(self.as_str());
                *self = Self::String(next);
            }
        }
    }

    pub(super) fn push(&mut self, ch: char) {
        match self {
            Self::String(s) => s.push(ch),
            #[cfg(target_os = "macos")]
            Self::Slab(s) => {
                let mut buf = [0_u8; 4];
                s.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
        }
    }

    pub(super) fn push_str(&mut self, text: &str) {
        match self {
            Self::String(s) => s.push_str(text),
            #[cfg(target_os = "macos")]
            Self::Slab(s) => s.extend_from_slice(text.as_bytes()),
        }
    }

    pub(super) fn shrink_if_sparse(&mut self) {
        match self {
            Self::String(s) => {
                if s.capacity() - s.len() > 64 * 1024 {
                    s.shrink_to_fit();
                }
            }
            #[cfg(target_os = "macos")]
            Self::Slab(s) => {
                if s.len() < 512 * 1024 {
                    *self = Self::String(self.as_str().to_owned());
                }
            }
        }
    }
}

/// Direct anonymous `mmap`-backed growable vector of `SpillPod` values on
/// macOS so large Stage 2 buffers (`dirs`, `dict_ids`, `shared`, `clones`)
/// return physical pages to the kernel immediately on spill or drop.
#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "anonymous mmap POD vector bypasses macOS MallocLargeCache"
)]
pub(super) struct AnonVec<T: SpillPod> {
    ptr: NonNull<T>,
    len: usize,
    cap: usize,
    mapped_bytes: usize,
    _marker: PhantomData<T>,
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "uniquely owned mapping of Send+Sync SpillPod")]
unsafe impl<T: SpillPod> Send for AnonVec<T> {}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "uniquely owned mapping of Send+Sync SpillPod")]
unsafe impl<T: SpillPod> Sync for AnonVec<T> {}

#[cfg(target_os = "macos")]
impl<T: SpillPod> fmt::Debug for AnonVec<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnonVec")
            .field("len", &self.len)
            .field("cap", &self.cap)
            .finish_non_exhaustive()
    }
}

#[cfg(target_os = "macos")]
impl<T: SpillPod> AnonVec<T> {
    #[allow(
        unsafe_code,
        reason = "mmap_anonymous provides page-aligned memory for SpillPod"
    )]
    fn try_with_capacity(min_cap: usize) -> io::Result<Self> {
        use rustix::mm::{MapFlags, ProtFlags, mmap_anonymous};
        let elem_size = size_of::<T>();
        let needed_bytes = min_cap
            .max(1)
            .checked_mul(elem_size)
            .ok_or_else(|| io::Error::other("AnonVec byte size overflow"))?;
        let mapped_bytes = align_up(needed_bytes, anon_page_size());
        let cap = mapped_bytes / elem_size;
        // SAFETY: page-aligned anonymous private RW mapping; `align_of::<T>() <= page_size`.
        let raw = unsafe {
            mmap_anonymous(
                std::ptr::null_mut(),
                mapped_bytes,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::PRIVATE,
            )
        }
        .map_err(io::Error::from)?;
        let ptr = NonNull::new(raw.cast::<T>())
            .ok_or_else(|| io::Error::other("mmap_anonymous returned null"))?;
        Ok(Self {
            ptr,
            len: 0,
            cap,
            mapped_bytes,
            _marker: PhantomData,
        })
    }

    #[allow(unsafe_code, reason = "parallel copy into freshly mapped AnonVec")]
    fn try_from_slice_par(src: &[T]) -> io::Result<Self> {
        use rayon::prelude::*;
        let mut out = Self::try_with_capacity(src.len())?;
        if !src.is_empty() {
            // SAFETY: `out.cap >= src.len()`, `T: Copy` (no drop glue).
            let dst = unsafe {
                std::slice::from_raw_parts_mut(out.ptr.as_ptr(), src.len())
            };
            dst.par_chunks_mut(64 * 1024)
                .zip(src.par_chunks(64 * 1024))
                .for_each(|(d, s)| d.copy_from_slice(s));
            out.len = src.len();
        }
        Ok(out)
    }

    const fn len(&self) -> usize {
        self.len
    }

    const fn capacity(&self) -> usize {
        self.cap
    }

    #[allow(unsafe_code, reason = "borrow initialized prefix of AnonVec")]
    const fn as_slice(&self) -> &[T] {
        // SAFETY: `0..self.len` are initialized `T` elements.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    #[allow(unsafe_code, reason = "mutably borrow initialized prefix")]
    const fn as_mut_slice(&mut self) -> &mut [T] {
        // SAFETY: unique `&mut self`; `0..self.len` are initialized `T`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    #[allow(unsafe_code, reason = "write one initialized T within capacity")]
    fn push(&mut self, value: T) {
        assert!(self.len < self.cap, "AnonVec capacity exceeded");
        // SAFETY: `self.len < self.cap` and `ptr` is properly aligned for `T`.
        unsafe {
            self.ptr.as_ptr().add(self.len).write(value);
        }
        self.len += 1;
    }

    #[allow(unsafe_code, reason = "copy T slice within capacity")]
    fn extend_from_slice(&mut self, other: &[T]) {
        let new_len = self
            .len
            .checked_add(other.len())
            .expect("AnonVec length overflow");
        assert!(new_len <= self.cap, "AnonVec capacity exceeded");
        if !other.is_empty() {
            // SAFETY: non-overlapping write of `Copy` values within `cap`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    other.as_ptr(),
                    self.ptr.as_ptr().add(self.len),
                    other.len(),
                );
            }
            self.len = new_len;
        }
    }

    const fn truncate(&mut self, len: usize) {
        if len < self.len {
            // `T: SpillPod` implies `Copy`, so no drop glue.
            self.len = len;
        }
    }
}

#[cfg(target_os = "macos")]
impl<T: SpillPod> Drop for AnonVec<T> {
    #[allow(unsafe_code, reason = "munmap pairs with mmap_anonymous")]
    fn drop(&mut self) {
        // SAFETY: `(self.ptr, self.mapped_bytes)` came from `mmap_anonymous`.
        let _ = unsafe {
            rustix::mm::munmap(self.ptr.as_ptr().cast(), self.mapped_bytes)
        };
    }
}

/// One 4 MiB chunk inside [`super::compact::ChunkedBytes`].
#[derive(Debug)]
pub(super) enum ByteChunk {
    Ram(ChunkBytes),
    /// Written to the unlinked Stage 1 file and dropped from RAM while
    /// `Builder` is still walking; converted to `Spilled` on `finish_stage1`.
    Staged {
        offset: usize,
        len: usize,
    },
    Spilled(Arc<MappedSlice<u8>>),
}

impl Clone for ByteChunk {
    fn clone(&self) -> Self {
        match self {
            Self::Ram(v) => Self::Ram(v.clone()),
            Self::Spilled(m) => Self::Spilled(Arc::clone(m)),
            Self::Staged { .. } => {
                panic!(
                    "cannot clone ChunkedBytes while Stage 1 writer is active"
                )
            }
        }
    }
}

impl ByteChunk {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Ram(v) => v.len(),
            Self::Staged { len, .. } => *len,
            Self::Spilled(m) => m.len(),
        }
    }

    pub(super) fn capacity(&self) -> usize {
        match self {
            Self::Ram(v) => v.capacity(),
            Self::Staged { len, .. } => *len,
            Self::Spilled(m) => m.len(),
        }
    }

    pub(super) fn spilled_bytes(&self) -> u64 {
        match self {
            Self::Spilled(m) => m.len() as u64,
            Self::Ram(_) | Self::Staged { .. } => 0,
        }
    }

    #[inline]
    pub(super) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Ram(v) => v.as_slice(),
            Self::Spilled(m) => m.as_slice(),
            Self::Staged { .. } => {
                panic!(
                    "cannot read ChunkedBytes while Stage 1 writer is active"
                )
            }
        }
    }
}

/// One 4 MiB chunk inside [`super::compact::ChunkedStrings`].
#[derive(Debug)]
pub(super) enum StrChunk {
    Ram(ChunkStr),
    Spilled(Arc<MappedStrSlice>),
}

impl Clone for StrChunk {
    fn clone(&self) -> Self {
        match self {
            Self::Ram(s) => Self::Ram(s.clone()),
            Self::Spilled(m) => Self::Spilled(Arc::clone(m)),
        }
    }
}

impl StrChunk {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Ram(s) => s.len(),
            Self::Spilled(m) => m.len(),
        }
    }

    pub(super) fn capacity(&self) -> usize {
        match self {
            Self::Ram(s) => s.capacity(),
            Self::Spilled(m) => m.len(),
        }
    }

    pub(super) fn spilled_bytes(&self) -> u64 {
        match self {
            Self::Spilled(m) => m.len() as u64,
            Self::Ram(_) => 0,
        }
    }

    #[inline]
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Ram(s) => s.as_str(),
            Self::Spilled(m) => m.as_str(),
        }
    }
}

/// Activation strategy for [`ChunkSpillWriter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivationMode {
    /// Activate once accumulated leaf bytes cross `auto_stage1_threshold(host)`
    /// (always at least `budget.min_spill_bytes`).
    Auto,
    /// Activate deterministically once accumulated leaf bytes reach
    /// `budget.min_spill_bytes`.
    Bounded,
}

/// Streaming Stage 1 writer for completed leaf chunks during `Tree::build`.
#[derive(Debug)]
pub(super) struct ChunkSpillWriter {
    budget: SpillBudget,
    mode: ActivationMode,
    phase: SpillPhase,
    /// Includes committed writes even if the chunks later return to RAM.
    bytes_written: u64,
    reclaimable_sample: Option<ReclaimableSample>,
}

#[derive(Debug)]
enum SpillPhase {
    /// Count each completed chunk once while waiting for the threshold.
    Waiting(SpillThreshold),
    Writing(ActiveSpill),
    /// The budget ran out. Earlier chunks can still be read and mapped.
    Capped(StagedFile),
    /// Open failed or all staged chunks have been recovered.
    Ram(SpillFallback),
}

#[derive(Debug)]
struct SpillThreshold {
    counted: usize,
    bytes: u64,
    last_mem_check_bytes: u64,
    cached_auto_threshold: Option<u64>,
}

impl SpillThreshold {
    const fn new() -> Self {
        Self {
            counted: 0,
            bytes: 0,
            last_mem_check_bytes: 0,
            cached_auto_threshold: None,
        }
    }

    /// Size of the first nonempty chunk once enough completed bytes exist
    /// (and, in `Auto` mode, host memory pressure / watermark allows spilling).
    fn first_ready(
        &mut self,
        completed: &[ByteChunk],
        minimum: u64,
        mode: ActivationMode,
        force_mem_check: bool,
    ) -> Option<usize> {
        for chunk in completed.iter().skip(self.counted) {
            #[cfg(test)]
            MAYBE_SPILL_CHUNK_VISITS.set(MAYBE_SPILL_CHUNK_VISITS.get() + 1);
            self.bytes = self.bytes.saturating_add(chunk.len() as u64);
            self.counted += 1;
        }
        if self.bytes == 0 || self.bytes < minimum {
            return None;
        }
        if mode == ActivationMode::Auto {
            let should_check = force_mem_check
                || self.cached_auto_threshold.is_none()
                || self.bytes.saturating_sub(self.last_mem_check_bytes)
                    >= MEMORY_CHECK_INTERVAL_BYTES;
            if should_check {
                let threshold = host_memory().map_or_else(
                    || FALLBACK_AUTO_STAGE1_BYTES.max(minimum),
                    |host| auto_stage1_threshold_with_floor(host, minimum),
                );
                self.last_mem_check_bytes = self.bytes;
                self.cached_auto_threshold = Some(threshold);
            }
            if self.bytes < self.cached_auto_threshold.unwrap_or(minimum) {
                return None;
            }
        }
        completed.iter().map(ByteChunk::len).find(|&len| len > 0)
    }
}

#[derive(Debug)]
struct StagedFile {
    file: File,
    len: usize,
}

#[derive(Debug)]
struct ActiveSpill {
    staged: StagedFile,
    dir: PathBuf,
    effective_cap: usize,
    next_chunk: usize,
    last_space_check: usize,
    dropped_since_purge: usize,
}

impl ChunkSpillWriter {
    pub(super) const fn new(budget: SpillBudget) -> Self {
        Self {
            budget,
            mode: ActivationMode::Bounded,
            phase: SpillPhase::Waiting(SpillThreshold::new()),
            bytes_written: 0,
            reclaimable_sample: None,
        }
    }

    pub(super) const fn new_auto(budget: SpillBudget) -> Self {
        Self {
            budget,
            mode: ActivationMode::Auto,
            phase: SpillPhase::Waiting(SpillThreshold::new()),
            bytes_written: 0,
            reclaimable_sample: None,
        }
    }

    pub(super) fn read_staged_block(
        &mut self,
        chunk_offset: usize,
        chunk_len: usize,
        block_offset: usize,
    ) -> io::Result<Vec<u8>> {
        let staged = match &mut self.phase {
            SpillPhase::Writing(active) => &mut active.staged,
            SpillPhase::Capped(staged) => staged,
            _ => return Err(io::Error::other("missing Stage 1 scratch file")),
        };
        staged.read_staged_block(chunk_offset, chunk_len, block_offset)
    }

    /// Spill whole completed chunks, leaving the tail alone until finish.
    pub(super) fn maybe_spill(
        &mut self,
        chunks: &mut [ByteChunk],
        completed: usize,
    ) {
        self.maybe_spill_inner(chunks, completed, false);
    }

    fn maybe_spill_inner(
        &mut self,
        chunks: &mut [ByteChunk],
        completed: usize,
        force_mem_check: bool,
    ) {
        let phase = std::mem::replace(
            &mut self.phase,
            SpillPhase::Waiting(SpillThreshold::new()),
        );
        let mut active = match phase {
            SpillPhase::Waiting(mut threshold) => {
                let Some(first_len) = threshold.first_ready(
                    &chunks[..completed],
                    self.budget.min_spill_bytes,
                    self.mode,
                    force_mem_check,
                ) else {
                    self.phase = SpillPhase::Waiting(threshold);
                    return;
                };
                match ActiveSpill::open(
                    &self.budget,
                    first_len,
                    &mut self.reclaimable_sample,
                ) {
                    Ok(active) => active,
                    Err(reason) => {
                        self.phase = SpillPhase::Ram(reason);
                        return;
                    }
                }
            }
            SpillPhase::Writing(active) => active,
            stopped => {
                self.phase = stopped;
                return;
            }
        };

        let result = active.spill_range(
            &mut chunks[..completed],
            &self.budget,
            &mut self.bytes_written,
            &mut self.reclaimable_sample,
        );
        if matches!(result, Ok(()) | Err(SpillFallback::BudgetReached))
            && active.dropped_since_purge >= SPACE_RECHECK_BYTES
        {
            active.dropped_since_purge = 0;
            release_allocator_cache();
        }
        self.phase = match result {
            Ok(()) => SpillPhase::Writing(active),
            Err(SpillFallback::BudgetReached) => {
                SpillPhase::Capped(active.staged)
            }
            Err(reason) => {
                active.staged.rollback(chunks);
                SpillPhase::Ram(reason)
            }
        };
    }

    /// Flush the final tail and consume the file to seal its staged chunks.
    pub(super) fn finish(
        mut self,
        chunks: &mut [ByteChunk],
        state: &mut SpillState,
    ) {
        self.maybe_spill_inner(chunks, chunks.len(), true);
        let fallback = match self.phase {
            SpillPhase::Waiting(_) => None,
            SpillPhase::Ram(reason) => Some(reason),
            SpillPhase::Writing(active) => active.staged.seal(chunks).err(),
            SpillPhase::Capped(staged) => Some(
                staged
                    .seal(chunks)
                    .err()
                    .unwrap_or(SpillFallback::BudgetReached),
            ),
        };
        state.bytes_written =
            state.bytes_written.saturating_add(self.bytes_written);
        if self.reclaimable_sample.is_some() {
            state.reclaimable_sample = self.reclaimable_sample;
        }
        state.fallback = state.fallback.or(fallback);
    }
}

impl ActiveSpill {
    fn open(
        budget: &SpillBudget,
        first_len: usize,
        sample: &mut Option<ReclaimableSample>,
    ) -> Result<Self, SpillFallback> {
        let (dir, effective_cap) =
            resolve_spill_dir_and_cap(budget, 0, sample)?;
        if first_len > effective_cap {
            return Err(SpillFallback::BudgetReached);
        }
        let file =
            create_scratch_file(&dir).map_err(|_| SpillFallback::IoError)?;
        Ok(Self {
            staged: StagedFile { file, len: 0 },
            dir,
            effective_cap,
            next_chunk: 0,
            last_space_check: 0,
            dropped_since_purge: 0,
        })
    }

    fn spill_range(
        &mut self,
        completed: &mut [ByteChunk],
        budget: &SpillBudget,
        bytes_written: &mut u64,
        sample: &mut Option<ReclaimableSample>,
    ) -> Result<(), SpillFallback> {
        while self.next_chunk < completed.len() {
            if self.staged.len.saturating_sub(self.last_space_check)
                >= SPACE_RECHECK_BYTES
            {
                let space = query_space(&self.dir, *bytes_written, sample)
                    .map_err(|_| SpillFallback::IoError)?;
                let remaining =
                    effective_write_cap(budget, space, *bytes_written)?;
                self.effective_cap = self.staged.len.saturating_add(remaining);
                self.last_space_check = self.staged.len;
            }
            let chunk = &mut completed[self.next_chunk];
            if let ByteChunk::Ram(vec) = chunk
                && !vec.as_slice().is_empty()
            {
                let len = vec.len();
                if len > self.effective_cap.saturating_sub(self.staged.len) {
                    return Err(SpillFallback::BudgetReached);
                }
                write_checked(&mut self.staged.file, vec.as_slice())
                    .map_err(|_| SpillFallback::IoError)?;
                let offset = self.staged.len;
                self.staged.len += len;
                *bytes_written = bytes_written.saturating_add(len as u64);
                *chunk = ByteChunk::Staged { offset, len };
                self.dropped_since_purge += len;
            }
            self.next_chunk += 1;
        }
        Ok(())
    }
}

impl StagedFile {
    /// Read one length-prefixed leaf block from a chunk already staged in the
    /// Stage 1 scratch file, restoring the file cursor to `self.len` so
    /// subsequent Stage 1 writes keep appending at EOF.
    fn read_staged_block(
        &mut self,
        chunk_offset: usize,
        chunk_len: usize,
        block_offset: usize,
    ) -> io::Result<Vec<u8>> {
        let file = &mut self.file;
        if block_offset >= chunk_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staged block offset out of bounds",
            ));
        }
        let start = chunk_offset
            .checked_add(block_offset)
            .ok_or_else(|| io::Error::other("staged block offset overflow"))?;
        let avail = chunk_len - block_offset;
        let hdr_cap = avail.min(5);
        let mut hdr = [0_u8; 5];
        let read_result = (|| -> io::Result<Vec<u8>> {
            file.seek(SeekFrom::Start(start as u64))?;
            file.read_exact(&mut hdr[..hdr_cap])?;
            if !hdr[..hdr_cap].iter().any(|&b| b & 0x80 == 0) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unterminated staged block length varint",
                ));
            }
            let mut pos = 0;
            let block_len =
                super::compact::get_varint_u32(&hdr[..hdr_cap], &mut pos)
                    as usize;
            if pos.checked_add(block_len).is_none_or(|end| end > avail) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "staged block length exceeds chunk bounds",
                ));
            }
            let payload_start = start.checked_add(pos).ok_or_else(|| {
                io::Error::other("staged payload offset overflow")
            })?;
            let mut out = vec![0_u8; block_len];
            file.seek(SeekFrom::Start(payload_start as u64))?;
            file.read_exact(&mut out)?;
            Ok(out)
        })();
        let restore_result = file.seek(SeekFrom::Start(self.len as u64));
        let block = read_result?;
        restore_result?;
        Ok(block)
    }

    /// Recover all committed chunks before the unlinked file is dropped.
    fn rollback(mut self, chunks: &mut [ByteChunk]) {
        for chunk in chunks {
            let ByteChunk::Staged { offset, len } = *chunk else {
                continue;
            };
            let mut recovered = vec![0u8; len];
            let read_ok = self
                .file
                .seek(SeekFrom::Start(offset as u64))
                .and_then(|_| self.file.read_exact(&mut recovered))
                .is_ok();
            assert!(
                read_ok,
                "failed to read back committed Stage 1 leaf chunk during RAM rollback"
            );
            *chunk = ByteChunk::Ram(ChunkBytes::from_vec(recovered));
        }
    }

    fn seal(self, chunks: &mut [ByteChunk]) -> Result<(), SpillFallback> {
        if self.len == 0 {
            return Ok(());
        }
        let mapped = self
            .file
            .try_clone()
            .and_then(|dup| ReadMapping::map(dup, self.len));
        let Ok(mapping) = mapped else {
            self.rollback(chunks);
            return Err(SpillFallback::IoError);
        };
        let mapping = Arc::new(mapping);
        for chunk in chunks {
            if let ByteChunk::Staged { offset, len } = *chunk {
                *chunk = ByteChunk::Spilled(Arc::new(MappedSlice::new(
                    Arc::clone(&mapping),
                    offset,
                    len,
                )));
            }
        }
        release_allocator_cache();
        Ok(())
    }
}

/// A buffer that lives in RAM (standard `Vec` or macOS direct anonymous `mmap`
/// once past 4 MiB) or in a read-only Stage 2 / snapshot mapping.
///
/// Reading (`Deref<Target = [T]>`) is uniform; mutating lazily copies back to
/// RAM once without writing any extra bytes to disk; cloning a spilled buffer
/// is an O(1) `Arc::clone`.
#[derive(Debug)]
pub(super) enum Buf<T: SpillPod> {
    Ram(Vec<T>),
    #[cfg(target_os = "macos")]
    Anon(AnonVec<T>),
    Spilled(Arc<MappedSlice<T>>),
}

impl<T: SpillPod> Default for Buf<T> {
    fn default() -> Self {
        Self::Ram(Vec::new())
    }
}

impl<T: SpillPod> From<Vec<T>> for Buf<T> {
    fn from(v: Vec<T>) -> Self {
        Self::Ram(v)
    }
}

impl<T: SpillPod> Deref for Buf<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T: SpillPod> Buf<T> {
    /// Allocate a `len`-element buffer initialized with `value`, using direct
    /// anonymous `mmap` on macOS once `len * size_of::<T>() >= 4 MiB` so
    /// large temporary scratch vectors (`relayout`'s permutation table) unmap
    /// immediately on drop instead of lingering in `MallocLargeCache`.
    pub(super) fn filled(value: T, len: usize) -> Self {
        #[cfg(target_os = "macos")]
        if len.saturating_mul(size_of::<T>()) >= ANON_THRESHOLD_BYTES
            && let Ok(mut anon) = AnonVec::try_with_capacity(len)
        {
            // SAFETY: `anon.cap >= len`, `T: Copy` (no drop glue).
            #[allow(
                unsafe_code,
                reason = "initialize newly mapped AnonVec prefix with value"
            )]
            unsafe {
                let slice =
                    std::slice::from_raw_parts_mut(anon.ptr.as_ptr(), len);
                slice.fill(value);
                anon.len = len;
            }
            return Self::Anon(anon);
        }
        Self::Ram(vec![value; len])
    }

    pub(super) fn as_slice(&self) -> &[T] {
        match self {
            Self::Ram(v) => v,
            #[cfg(target_os = "macos")]
            Self::Anon(a) => a.as_slice(),
            Self::Spilled(m) => m.as_slice(),
        }
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Ram(v) => v.len(),
            #[cfg(target_os = "macos")]
            Self::Anon(a) => a.len(),
            Self::Spilled(m) => m.len(),
        }
    }

    pub(super) fn capacity(&self) -> usize {
        match self {
            Self::Ram(v) => v.capacity(),
            #[cfg(target_os = "macos")]
            Self::Anon(a) => a.capacity(),
            Self::Spilled(m) => m.len(),
        }
    }

    pub(super) fn spilled_bytes(&self) -> u64 {
        match self {
            Self::Ram(_) => 0,
            #[cfg(target_os = "macos")]
            Self::Anon(_) => 0,
            Self::Spilled(m) => (m.len() * size_of::<T>()) as u64,
        }
    }

    /// Reserve room with ~1.25× growth; on macOS switches to direct anonymous
    /// `mmap` once the buffer reaches `ANON_THRESHOLD_BYTES` (4 MiB) so
    /// dropping or spilling it bypasses `MallocLargeCache`.
    pub(super) fn reserve_quarter(&mut self, additional: usize) {
        let len = self.len();
        let needed = len.checked_add(additional).expect("Buf length overflow");
        if !matches!(self, Self::Spilled(_)) && needed <= self.capacity() {
            return;
        }
        let next = if needed < 4096 {
            needed.next_power_of_two()
        } else {
            needed.max(len + len / 4)
        };
        #[cfg(target_os = "macos")]
        if next.saturating_mul(size_of::<T>()) >= ANON_THRESHOLD_BYTES
            && let Ok(mut anon) = AnonVec::try_with_capacity(next)
        {
            anon.extend_from_slice(self.as_slice());
            *self = Self::Anon(anon);
            return;
        }
        match self {
            Self::Ram(v) => v.reserve_exact(next - v.len()),
            #[cfg(target_os = "macos")]
            Self::Anon(a) => {
                let mut v = Vec::with_capacity(next);
                v.extend_from_slice(a.as_slice());
                *self = Self::Ram(v);
            }
            Self::Spilled(mapped) => {
                let mut v = Vec::with_capacity(next);
                v.extend_from_slice(mapped.as_slice());
                *self = Self::Ram(v);
            }
        }
    }

    /// Obtain mutable slice access, copying back to RAM on first mutation if
    /// currently backed by a read-only spill mapping.
    pub(super) fn make_mut_slice(&mut self) -> &mut [T] {
        if let Self::Spilled(mapped) = self {
            #[cfg(test)]
            BUF_COW_COPIES.set(BUF_COW_COPIES.get() + 1);
            let slice = mapped.as_slice();
            #[cfg(target_os = "macos")]
            if slice.len().saturating_mul(size_of::<T>())
                >= ANON_THRESHOLD_BYTES
                && let Ok(anon) = AnonVec::try_from_slice_par(slice)
            {
                *self = Self::Anon(anon);
            } else {
                *self = Self::Ram(super::copied(slice));
            }
            #[cfg(not(target_os = "macos"))]
            {
                *self = Self::Ram(super::copied(slice));
            }
        }
        match self {
            Self::Ram(v) => v,
            #[cfg(target_os = "macos")]
            Self::Anon(a) => a.as_mut_slice(),
            Self::Spilled(_) => unreachable!(),
        }
    }

    /// Obtain mutable `Vec` access, copying back to RAM on first mutation if
    /// currently backed by a read-only spill mapping or anonymous mapping.
    pub(super) fn make_mut_vec(&mut self) -> &mut Vec<T> {
        match self {
            Self::Ram(_) => {}
            #[cfg(target_os = "macos")]
            Self::Anon(anon) => {
                *self = Self::Ram(super::copied(anon.as_slice()));
            }
            Self::Spilled(mapped) => {
                #[cfg(test)]
                BUF_COW_COPIES.set(BUF_COW_COPIES.get() + 1);
                *self = Self::Ram(super::copied(mapped.as_slice()));
            }
        }
        match self {
            Self::Ram(v) => v,
            #[cfg(target_os = "macos")]
            Self::Anon(_) => unreachable!(),
            Self::Spilled(_) => unreachable!(),
        }
    }

    pub(super) fn truncate(&mut self, len: usize) {
        if let Self::Spilled(mapped) = self {
            let src = &mapped.as_slice()[..mapped.len().min(len)];
            *self = Self::Ram(super::copied(src));
            return;
        }
        match self {
            Self::Ram(v) => v.truncate(len),
            #[cfg(target_os = "macos")]
            Self::Anon(a) => a.truncate(len),
            Self::Spilled(_) => unreachable!(),
        }
    }

    pub(super) fn shrink_to_fit(&mut self) {
        match self {
            Self::Ram(v) => v.shrink_to_fit(),
            #[cfg(target_os = "macos")]
            Self::Anon(a) => {
                // Untouched tail pages never fault; reallocate only if
                // significant committed pages were truncated away.
                if a.capacity() > a.len() + a.len() / 2
                    && let Ok(exact) = AnonVec::try_from_slice_par(a.as_slice())
                {
                    *a = exact;
                }
            }
            Self::Spilled(_) => {}
        }
    }

    pub(super) fn par_clone(&self) -> Self {
        match self {
            Self::Ram(v) => Self::Ram(super::copied(v)),
            #[cfg(target_os = "macos")]
            Self::Anon(a) => AnonVec::try_from_slice_par(a.as_slice())
                .map_or_else(
                    |_| Self::Ram(super::copied(a.as_slice())),
                    Self::Anon,
                ),
            Self::Spilled(m) => Self::Spilled(Arc::clone(m)),
        }
    }

    pub(super) fn push(&mut self, value: T) {
        if matches!(self, Self::Spilled(_)) || self.len() == self.capacity() {
            self.reserve_quarter(1);
        }
        match self {
            Self::Ram(v) => v.push(value),
            #[cfg(target_os = "macos")]
            Self::Anon(a) => a.push(value),
            Self::Spilled(_) => unreachable!(),
        }
    }

    pub(super) fn clear(&mut self) {
        match self {
            Self::Ram(v) => v.clear(),
            #[cfg(target_os = "macos")]
            Self::Anon(_) => *self = Self::Ram(Vec::new()),
            Self::Spilled(_) => *self = Self::Ram(Vec::new()),
        }
    }

    pub(super) fn extend_from_slice(&mut self, other: &[T]) {
        if other.is_empty() {
            return;
        }
        if matches!(self, Self::Spilled(_))
            || self.len().saturating_add(other.len()) > self.capacity()
        {
            self.reserve_quarter(other.len());
        }
        match self {
            Self::Ram(v) => v.extend_from_slice(other),
            #[cfg(target_os = "macos")]
            Self::Anon(a) => a.extend_from_slice(other),
            Self::Spilled(_) => unreachable!(),
        }
    }
}

const fn align_up(value: usize, align: usize) -> usize {
    let rem = value % align;
    if rem == 0 {
        value
    } else {
        value + (align - rem)
    }
}

/// Planned Stage 2 region for one typed buffer.
struct RegionPlan {
    offset: usize,
    byte_len: usize,
    elem_len: usize,
}

/// Planned Stage 2 region for one chunk inside `ChunkedBytes` or `ChunkedStrings`.
struct ChunkPlan {
    index: usize,
    offset: usize,
    len: usize,
}

fn plan_region<T: SpillPod>(
    buf: &Buf<T>,
    cursor: &mut usize,
    cap: usize,
) -> Option<RegionPlan> {
    if matches!(buf, Buf::Spilled(_)) {
        return None;
    }
    let slice = buf.as_slice();
    if slice.is_empty() {
        return None;
    }
    let byte_len = slice.len().checked_mul(size_of::<T>())?;
    let offset = align_up(*cursor, REGION_ALIGN);
    let end = offset.checked_add(byte_len)?;
    if end > cap {
        return None;
    }
    *cursor = end;
    Some(RegionPlan {
        offset,
        byte_len,
        elem_len: slice.len(),
    })
}

fn plan_byte_chunks(
    chunks: &[ByteChunk],
    cursor: &mut usize,
    cap: usize,
) -> (Vec<ChunkPlan>, bool) {
    let mut plans = Vec::new();
    let mut skipped_any = false;
    for (index, chunk) in chunks.iter().enumerate() {
        let ByteChunk::Ram(vec) = chunk else {
            continue;
        };
        if vec.len() == 0 {
            continue;
        }
        let offset = *cursor;
        let Some(end) = offset.checked_add(vec.len()) else {
            skipped_any = true;
            continue;
        };
        if end > cap {
            skipped_any = true;
            continue;
        }
        *cursor = end;
        plans.push(ChunkPlan {
            index,
            offset,
            len: vec.len(),
        });
    }
    (plans, skipped_any)
}

fn plan_str_chunks(
    chunks: &[StrChunk],
    cursor: &mut usize,
    cap: usize,
) -> (Vec<ChunkPlan>, bool) {
    let mut plans = Vec::new();
    let mut skipped_any = false;
    for (index, chunk) in chunks.iter().enumerate() {
        let StrChunk::Ram(s) = chunk else {
            continue;
        };
        if s.len() == 0 {
            continue;
        }
        let offset = *cursor;
        let Some(end) = offset.checked_add(s.len()) else {
            skipped_any = true;
            continue;
        };
        if end > cap {
            skipped_any = true;
            continue;
        }
        *cursor = end;
        plans.push(ChunkPlan {
            index,
            offset,
            len: s.len(),
        });
    }
    (plans, skipped_any)
}

fn pad_to(
    file: &mut File,
    written: &mut usize,
    target: usize,
) -> io::Result<()> {
    // `REGION_ALIGN` is 64 KiB, so a static zero page writes any gap in a
    // handful of calls.
    const ZEROS: [u8; 4096] = [0; 4096];
    let gap = target.saturating_sub(*written);
    if gap == 0 {
        return Ok(());
    }
    let mut left = gap;
    while left > 0 {
        let take = left.min(ZEROS.len());
        write_checked(file, &ZEROS[..take])?;
        *written += take;
        left -= take;
    }
    Ok(())
}

/// Mutable bundle of sealed cold buffers passed into Stage 2 spilling.
pub(super) struct Stage2Targets<'a, D, S, C, L, SS, SC, DS, DD>
where
    D: SpillPod,
    S: SpillPod,
    C: SpillPod,
    L: SpillPod,
    SS: SpillPod,
    SC: SpillPod,
    DS: SpillPod,
    DD: SpillPod,
{
    pub(super) dirs: &'a mut Buf<D>,
    pub(super) leaves: &'a mut [ByteChunk],
    pub(super) dict_strings: &'a mut [StrChunk],
    pub(super) dir_inline_strings: &'a mut [StrChunk],
    pub(super) dict_ids: &'a mut Buf<u32>,
    pub(super) shared: &'a mut Buf<S>,
    pub(super) clones: &'a mut Buf<C>,
    pub(super) links: &'a mut Buf<L>,
    pub(super) sharing_simple: &'a mut Buf<SS>,
    pub(super) sharing_compact: &'a mut Buf<SC>,
    pub(super) dir_sharing_sparse: &'a mut Buf<DS>,
    pub(super) dir_sharing_dense: &'a mut Buf<DD>,
}

/// Stage 2: write sealed cold buffers once sequentially to one unlinked scratch
/// file if they fit inside the remaining write budget and live free-space
/// floor, then map read-only and drop the heap `Vec`s / `String`s.
///
/// On any space limit or I/O failure, the unlinked Stage 2 file is closed
/// immediately and every in-RAM buffer remains untouched.
pub(super) fn seal_stage2<D, S, C, L, SS, SC, DS, DD>(
    state: &mut SpillState,
    total_tree_bytes: u64,
    targets: &mut Stage2Targets<'_, D, S, C, L, SS, SC, DS, DD>,
) where
    D: SpillPod,
    S: SpillPod,
    C: SpillPod,
    L: SpillPod,
    SS: SpillPod,
    SC: SpillPod,
    DS: SpillPod,
    DD: SpillPod,
{
    let (budget, is_auto) = match &state.policy {
        SpillPolicy::Off => return,
        SpillPolicy::Auto(budget) => (budget, true),
        SpillPolicy::Bounded(budget) => (budget, false),
    };
    if !budget.spill_sealed_nodes {
        return;
    }
    if matches!(
        state.fallback,
        Some(
            SpillFallback::LowFreeSpace
                | SpillFallback::MemoryBackedFs
                | SpillFallback::IoError
                | SpillFallback::BudgetReached
        )
    ) {
        return;
    }
    if is_auto {
        // When Stage 1 already spilled (memory pressure or high leaf watermark
        // already crossed), also seal Stage 2 cold buffers inside remaining
        // budget. Otherwise keep the tree completely in RAM (0 scratch files,
        // 0 bytes written) unless total tree bytes cross the host-RAM Stage 2
        // watermark.
        if state.bytes_written == 0 {
            let stage2_floor = budget.min_spill_bytes.saturating_mul(2);
            let threshold = host_memory().map_or_else(
                || FALLBACK_AUTO_STAGE2_BYTES.max(stage2_floor),
                |host| auto_stage2_threshold_with_floor(host, stage2_floor),
            );
            if total_tree_bytes < threshold {
                return;
            }
        }
    } else if total_tree_bytes < budget.min_spill_bytes {
        // Bounded mode: small trees stay completely in RAM.
        return;
    }

    let (dir, cap) = match resolve_spill_dir_and_cap(
        budget,
        state.bytes_written,
        &mut state.reclaimable_sample,
    ) {
        Ok(res) => res,
        Err(reason) => {
            state.fallback = Some(reason);
            return;
        }
    };

    // Reserve room for the versioned container header at offset 0 and the
    // trailing section table so ephemeral Stage 2 uses the exact same container
    // layout as persistent snapshots while staying strictly within `cap`.
    let section_table_reserve = 4 * 24
        + 3 * 4
        + (targets.leaves.len()
            + targets.dict_strings.len()
            + targets.dir_inline_strings.len())
            * 16;
    let Some(data_cap) = cap.checked_sub(section_table_reserve) else {
        state.fallback = Some(SpillFallback::BudgetReached);
        return;
    };
    if data_cap <= FIXED_HEADER_LEN {
        state.fallback = Some(SpillFallback::BudgetReached);
        return;
    }

    let mut cursor = FIXED_HEADER_LEN;
    let dirs_plan = plan_region(targets.dirs, &mut cursor, data_cap);
    let (leaves_plans, leaves_skipped) =
        plan_byte_chunks(targets.leaves, &mut cursor, data_cap);
    let (dict_plans, dict_skipped) =
        plan_str_chunks(targets.dict_strings, &mut cursor, data_cap);
    let (inline_plans, inline_skipped) =
        plan_str_chunks(targets.dir_inline_strings, &mut cursor, data_cap);
    let ids_plan = plan_region(targets.dict_ids, &mut cursor, data_cap);
    let clones_plan = plan_region(targets.clones, &mut cursor, data_cap);
    let shared_plan = plan_region(targets.shared, &mut cursor, data_cap);
    let links_plan = plan_region(targets.links, &mut cursor, data_cap);
    let sharing_simple_plan =
        plan_region(targets.sharing_simple, &mut cursor, data_cap);
    let sharing_compact_plan =
        plan_region(targets.sharing_compact, &mut cursor, data_cap);
    let dir_sharing_sparse_plan =
        plan_region(targets.dir_sharing_sparse, &mut cursor, data_cap);
    let dir_sharing_dense_plan =
        plan_region(targets.dir_sharing_dense, &mut cursor, data_cap);

    let was_skipped =
        |plan: &Option<RegionPlan>, is_spilled: bool, is_empty: bool| {
            plan.is_none() && !is_spilled && !is_empty
        };
    let dirs_skipped = was_skipped(
        &dirs_plan,
        matches!(targets.dirs, Buf::Spilled(_)),
        targets.dirs.is_empty(),
    );
    let ids_skipped = was_skipped(
        &ids_plan,
        matches!(targets.dict_ids, Buf::Spilled(_)),
        targets.dict_ids.is_empty(),
    );
    let clones_skipped = was_skipped(
        &clones_plan,
        matches!(targets.clones, Buf::Spilled(_)),
        targets.clones.is_empty(),
    );
    let shared_skipped = was_skipped(
        &shared_plan,
        matches!(targets.shared, Buf::Spilled(_)),
        targets.shared.is_empty(),
    );
    let links_skipped = was_skipped(
        &links_plan,
        matches!(targets.links, Buf::Spilled(_)),
        targets.links.is_empty(),
    );
    let sharing_simple_skipped = was_skipped(
        &sharing_simple_plan,
        matches!(targets.sharing_simple, Buf::Spilled(_)),
        targets.sharing_simple.is_empty(),
    );
    let sharing_compact_skipped = was_skipped(
        &sharing_compact_plan,
        matches!(targets.sharing_compact, Buf::Spilled(_)),
        targets.sharing_compact.is_empty(),
    );
    let dir_sharing_sparse_skipped = was_skipped(
        &dir_sharing_sparse_plan,
        matches!(targets.dir_sharing_sparse, Buf::Spilled(_)),
        targets.dir_sharing_sparse.is_empty(),
    );
    let dir_sharing_dense_skipped = was_skipped(
        &dir_sharing_dense_plan,
        matches!(targets.dir_sharing_dense, Buf::Spilled(_)),
        targets.dir_sharing_dense.is_empty(),
    );

    if dirs_skipped
        || leaves_skipped
        || dict_skipped
        || inline_skipped
        || ids_skipped
        || clones_skipped
        || shared_skipped
        || links_skipped
        || sharing_simple_skipped
        || sharing_compact_skipped
        || dir_sharing_sparse_skipped
        || dir_sharing_dense_skipped
    {
        state.fallback = Some(SpillFallback::BudgetReached);
    }

    let payload_bytes = dirs_plan.as_ref().map_or(0, |p| p.byte_len)
        + leaves_plans.iter().map(|p| p.len).sum::<usize>()
        + dict_plans.iter().map(|p| p.len).sum::<usize>()
        + inline_plans.iter().map(|p| p.len).sum::<usize>()
        + ids_plan.as_ref().map_or(0, |p| p.byte_len)
        + clones_plan.as_ref().map_or(0, |p| p.byte_len)
        + shared_plan.as_ref().map_or(0, |p| p.byte_len)
        + links_plan.as_ref().map_or(0, |p| p.byte_len)
        + sharing_simple_plan.as_ref().map_or(0, |p| p.byte_len)
        + sharing_compact_plan.as_ref().map_or(0, |p| p.byte_len)
        + dir_sharing_sparse_plan.as_ref().map_or(0, |p| p.byte_len)
        + dir_sharing_dense_plan.as_ref().map_or(0, |p| p.byte_len);

    // Avoid creating a Stage 2 file when nothing meaningful fit in the
    // remaining budget (unless `dirs` itself fit).
    if payload_bytes == 0
        || (dirs_plan.is_none() && payload_bytes < STAGE2_MIN_USEFUL_BYTES)
    {
        return;
    }

    let section_table = SectionTable {
        dirs: dirs_plan.as_ref().map_or_else(SectionSpan::default, |p| {
            SectionSpan {
                offset: p.offset as u64,
                byte_len: p.byte_len as u64,
                elem_len: p.elem_len as u64,
            }
        }),
        dict_ids: ids_plan.as_ref().map_or_else(SectionSpan::default, |p| {
            SectionSpan {
                offset: p.offset as u64,
                byte_len: p.byte_len as u64,
                elem_len: p.elem_len as u64,
            }
        }),
        shared: shared_plan.as_ref().map_or_else(SectionSpan::default, |p| {
            SectionSpan {
                offset: p.offset as u64,
                byte_len: p.byte_len as u64,
                elem_len: p.elem_len as u64,
            }
        }),
        clones: clones_plan.as_ref().map_or_else(SectionSpan::default, |p| {
            SectionSpan {
                offset: p.offset as u64,
                byte_len: p.byte_len as u64,
                elem_len: p.elem_len as u64,
            }
        }),
        leaves_chunks: leaves_plans
            .iter()
            .map(|p| ChunkSpan {
                offset: p.offset as u64,
                len: p.len as u64,
            })
            .collect(),
        dict_str_chunks: dict_plans
            .iter()
            .map(|p| ChunkSpan {
                offset: p.offset as u64,
                len: p.len as u64,
            })
            .collect(),
        inline_str_chunks: inline_plans
            .iter()
            .map(|p| ChunkSpan {
                offset: p.offset as u64,
                len: p.len as u64,
            })
            .collect(),
    };
    let sections_bytes = section_table.encode();
    let sections_offset = cursor;
    let total_file_len = sections_offset + sections_bytes.len();
    let header = ContainerHeader {
        version: CONTAINER_VERSION,
        endianness: native_endian_tag(),
        flags: 0,
        dir_slot_size: size_of::<D>() as u8,
        chunk_shift: super::compact::CHUNK_SHIFT as u8,
        shared_clone_size: size_of::<S>() as u8,
        partial_clone_size: size_of::<C>() as u8,
        file_len: total_file_len as u64,
        meta_offset: 0,
        meta_len: 0,
        sections_offset: sections_offset as u64,
        sections_len: sections_bytes.len() as u64,
        trailer_offset: 0,
        trailer_len: 0,
        payload_crc32: 0,
        meta_crc32: 0,
    };
    let header_bytes = header.encode();

    let Ok(mut file) = create_scratch_file(&dir) else {
        state.fallback = Some(SpillFallback::IoError);
        return;
    };

    let mut written = 0usize;
    let write_res = (|| -> io::Result<()> {
        write_checked(&mut file, &header_bytes)?;
        written += header_bytes.len();
        if let Some(plan) = &dirs_plan {
            pad_to(&mut file, &mut written, plan.offset)?;
            D::write_all_initialized(targets.dirs.as_slice(), &mut file)?;
            written += plan.byte_len;
        }
        for plan in &leaves_plans {
            pad_to(&mut file, &mut written, plan.offset)?;
            write_checked(&mut file, targets.leaves[plan.index].as_slice())?;
            written += plan.len;
        }
        for plan in &dict_plans {
            pad_to(&mut file, &mut written, plan.offset)?;
            write_checked(
                &mut file,
                targets.dict_strings[plan.index].as_str().as_bytes(),
            )?;
            written += plan.len;
        }
        for plan in &inline_plans {
            pad_to(&mut file, &mut written, plan.offset)?;
            write_checked(
                &mut file,
                targets.dir_inline_strings[plan.index].as_str().as_bytes(),
            )?;
            written += plan.len;
        }
        if let Some(plan) = &ids_plan {
            pad_to(&mut file, &mut written, plan.offset)?;
            u32::write_all_initialized(targets.dict_ids.as_slice(), &mut file)?;
            written += plan.byte_len;
        }
        if let Some(plan) = &clones_plan {
            pad_to(&mut file, &mut written, plan.offset)?;
            C::write_all_initialized(targets.clones.as_slice(), &mut file)?;
            written += plan.byte_len;
        }
        if let Some(plan) = &shared_plan {
            pad_to(&mut file, &mut written, plan.offset)?;
            S::write_all_initialized(targets.shared.as_slice(), &mut file)?;
            written += plan.byte_len;
        }
        if let Some(plan) = &links_plan {
            pad_to(&mut file, &mut written, plan.offset)?;
            L::write_all_initialized(targets.links.as_slice(), &mut file)?;
            written += plan.byte_len;
        }
        if let Some(plan) = &sharing_simple_plan {
            pad_to(&mut file, &mut written, plan.offset)?;
            SS::write_all_initialized(
                targets.sharing_simple.as_slice(),
                &mut file,
            )?;
            written += plan.byte_len;
        }
        if let Some(plan) = &sharing_compact_plan {
            pad_to(&mut file, &mut written, plan.offset)?;
            SC::write_all_initialized(
                targets.sharing_compact.as_slice(),
                &mut file,
            )?;
            written += plan.byte_len;
        }
        if let Some(plan) = &dir_sharing_sparse_plan {
            pad_to(&mut file, &mut written, plan.offset)?;
            DS::write_all_initialized(
                targets.dir_sharing_sparse.as_slice(),
                &mut file,
            )?;
            written += plan.byte_len;
        }
        if let Some(plan) = &dir_sharing_dense_plan {
            pad_to(&mut file, &mut written, plan.offset)?;
            DD::write_all_initialized(
                targets.dir_sharing_dense.as_slice(),
                &mut file,
            )?;
            written += plan.byte_len;
        }
        pad_to(&mut file, &mut written, sections_offset)?;
        write_checked(&mut file, &sections_bytes)?;
        written += sections_bytes.len();
        Ok(())
    })();

    state.bytes_written = state.bytes_written.saturating_add(written as u64);

    if write_res.is_err() {
        // Dropping the unlinked file frees every written block immediately;
        // every in-RAM buffer is completely untouched.
        drop(file);
        state.fallback = Some(SpillFallback::IoError);
        return;
    }

    let Ok(mapping) = ReadMapping::map(file, written) else {
        state.fallback = Some(SpillFallback::IoError);
        return;
    };
    let mapping = Arc::new(mapping);

    if let Some(plan) = dirs_plan {
        *targets.dirs = Buf::Spilled(Arc::new(MappedSlice::new(
            Arc::clone(&mapping),
            plan.offset,
            plan.elem_len,
        )));
    }
    for plan in leaves_plans {
        targets.leaves[plan.index] = ByteChunk::Spilled(Arc::new(
            MappedSlice::new(Arc::clone(&mapping), plan.offset, plan.len),
        ));
    }
    for plan in dict_plans {
        targets.dict_strings[plan.index] = StrChunk::Spilled(Arc::new(
            MappedStrSlice::new(Arc::clone(&mapping), plan.offset, plan.len),
        ));
    }
    for plan in inline_plans {
        targets.dir_inline_strings[plan.index] = StrChunk::Spilled(Arc::new(
            MappedStrSlice::new(Arc::clone(&mapping), plan.offset, plan.len),
        ));
    }
    if let Some(plan) = ids_plan {
        *targets.dict_ids = Buf::Spilled(Arc::new(MappedSlice::new(
            Arc::clone(&mapping),
            plan.offset,
            plan.elem_len,
        )));
    }
    if let Some(plan) = clones_plan {
        *targets.clones = Buf::Spilled(Arc::new(MappedSlice::new(
            Arc::clone(&mapping),
            plan.offset,
            plan.elem_len,
        )));
    }
    if let Some(plan) = shared_plan {
        *targets.shared = Buf::Spilled(Arc::new(MappedSlice::new(
            Arc::clone(&mapping),
            plan.offset,
            plan.elem_len,
        )));
    }
    if let Some(plan) = links_plan {
        *targets.links = Buf::Spilled(Arc::new(MappedSlice::new(
            Arc::clone(&mapping),
            plan.offset,
            plan.elem_len,
        )));
    }
    if let Some(plan) = sharing_simple_plan {
        *targets.sharing_simple = Buf::Spilled(Arc::new(MappedSlice::new(
            Arc::clone(&mapping),
            plan.offset,
            plan.elem_len,
        )));
    }
    if let Some(plan) = sharing_compact_plan {
        *targets.sharing_compact = Buf::Spilled(Arc::new(MappedSlice::new(
            Arc::clone(&mapping),
            plan.offset,
            plan.elem_len,
        )));
    }
    if let Some(plan) = dir_sharing_sparse_plan {
        *targets.dir_sharing_sparse = Buf::Spilled(Arc::new(MappedSlice::new(
            Arc::clone(&mapping),
            plan.offset,
            plan.elem_len,
        )));
    }
    if let Some(plan) = dir_sharing_dense_plan {
        *targets.dir_sharing_dense = Buf::Spilled(Arc::new(MappedSlice::new(
            mapping,
            plan.offset,
            plan.elem_len,
        )));
    }
    // Ask the platform allocator to return the just-dropped large `Vec`s /
    // `String`s back to the kernel immediately.
    release_allocator_cache();
}

#[cfg(test)]
pub mod fault {
    use std::cell::RefCell;
    use std::io;
    use std::sync::{Mutex, RwLock};

    use super::HostMemory;
    use crate::space::SpaceInfo;

    /// Deterministic fault injection for testing full-disk, `ENOSPC`, and
    /// memory-pressure transitions without needing a real full partition or
    /// host OOM.
    #[derive(Clone, Debug)]
    pub struct Plan {
        pub space: Option<SpaceInfo>,
        pub host_memory: Option<HostMemory>,
        pub host_memory_sequence: Vec<HostMemory>,
        pub fail_open: bool,
        pub fail_write_after: Option<usize>,
        pub written_so_far: usize,
    }

    impl Plan {
        pub const fn space(space: SpaceInfo) -> Self {
            Self {
                space: Some(space),
                host_memory: None,
                host_memory_sequence: Vec::new(),
                fail_open: false,
                fail_write_after: None,
                written_so_far: 0,
            }
        }

        pub const fn host_memory(host: HostMemory) -> Self {
            Self {
                space: None,
                host_memory: Some(host),
                host_memory_sequence: Vec::new(),
                fail_open: false,
                fail_write_after: None,
                written_so_far: 0,
            }
        }

        pub const fn host_memory_sequence(seq: Vec<HostMemory>) -> Self {
            Self {
                space: None,
                host_memory: None,
                host_memory_sequence: seq,
                fail_open: false,
                fail_write_after: None,
                written_so_far: 0,
            }
        }

        pub const fn fail_open() -> Self {
            Self {
                space: None,
                host_memory: None,
                host_memory_sequence: Vec::new(),
                fail_open: true,
                fail_write_after: None,
                written_so_far: 0,
            }
        }

        pub const fn fail_write_after(bytes: usize) -> Self {
            Self {
                space: None,
                host_memory: None,
                host_memory_sequence: Vec::new(),
                fail_open: false,
                fail_write_after: Some(bytes),
                written_so_far: 0,
            }
        }
    }

    thread_local! {
        static ACTIVE: RefCell<Option<Plan>> = const { RefCell::new(None) };
    }

    static GLOBAL_LOCK: RwLock<()> = RwLock::new(());
    static GLOBAL_ACTIVE: Mutex<Option<Plan>> = Mutex::new(None);

    struct ResetLocal;

    impl Drop for ResetLocal {
        fn drop(&mut self) {
            ACTIVE.with_borrow_mut(|slot| *slot = None);
        }
    }

    struct ResetGlobal;

    impl Drop for ResetGlobal {
        fn drop(&mut self) {
            *GLOBAL_ACTIVE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    /// Run `f` with a thread-local fault plan installed; clears on exit/panic.
    pub fn with<R>(plan: Plan, f: impl FnOnce() -> R) -> R {
        let _shared = GLOBAL_LOCK
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ACTIVE.with_borrow_mut(|slot| *slot = Some(plan));
        let _guard = ResetLocal;
        f()
    }

    /// Run `f` with a process-wide fault plan installed (needed when worker
    /// threads inside `scan::scan` run on Rayon pools). Serializes against
    /// other fault-injected tests via `GLOBAL_LOCK`.
    pub fn with_global<R>(plan: Plan, f: impl FnOnce() -> R) -> R {
        let _exclusive = GLOBAL_LOCK
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *GLOBAL_ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(plan);
        let _guard = ResetGlobal;
        f()
    }

    pub(super) fn host_memory_override() -> Option<HostMemory> {
        let take = |plan: &mut Plan| -> Option<HostMemory> {
            if plan.host_memory_sequence.is_empty() {
                plan.host_memory
            } else if plan.host_memory_sequence.len() > 1 {
                Some(plan.host_memory_sequence.remove(0))
            } else {
                Some(plan.host_memory_sequence[0])
            }
        };
        if let Some(host) =
            ACTIVE.with_borrow_mut(|slot| slot.as_mut().and_then(take))
        {
            return Some(host);
        }
        GLOBAL_ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .and_then(take)
    }

    pub(super) fn space_override() -> Option<SpaceInfo> {
        if let Some(space) =
            ACTIVE.with_borrow(|slot| slot.as_ref().and_then(|p| p.space))
        {
            return Some(space);
        }
        GLOBAL_ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|p| p.space)
    }

    pub(super) fn should_fail_open() -> bool {
        if ACTIVE.with_borrow(|slot| slot.as_ref().is_some_and(|p| p.fail_open))
        {
            return true;
        }
        GLOBAL_ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|p| p.fail_open)
    }

    pub(super) fn check_write(len: usize) -> io::Result<()> {
        let local = ACTIVE.with_borrow_mut(|slot| {
            let plan = slot.as_mut()?;
            let limit = plan.fail_write_after?;
            let next = plan.written_so_far.saturating_add(len);
            if next > limit {
                return Some(Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "injected ENOSPC during spill write",
                )));
            }
            plan.written_so_far = next;
            Some(Ok(()))
        });
        if let Some(res) = local {
            return res;
        }
        let mut global = GLOBAL_ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(plan) = global.as_mut()
            && let Some(limit) = plan.fail_write_after
        {
            let next = plan.written_so_far.saturating_add(len);
            if next > limit {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "injected ENOSPC during spill write",
                ));
            }
            plan.written_so_far = next;
        }
        drop(global);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::Mount;

    #[test]
    fn zero_bytes_free_refuses_to_spill() {
        let budget = SpillBudget::default();
        let zero = SpaceInfo {
            total: 1_000_000_000_000,
            free: 0,
            available: 0,
            native: None,
        };
        assert_eq!(
            effective_write_cap(&budget, zero, 0),
            Err(SpillFallback::LowFreeSpace)
        );
    }

    #[test]
    fn free_space_below_floor_or_percent_refuses_to_spill() {
        let budget = SpillBudget {
            min_free_bytes: 4 * 1024 * 1024 * 1024,
            min_free_percent: 5,
            max_free_divisor: 10,
            max_write_bytes: 2 * 1024 * 1024 * 1024,
            ..SpillBudget::default()
        };
        // Below 4 GiB absolute floor.
        let low_abs = SpaceInfo {
            total: 50 * 1024 * 1024 * 1024,
            free: 3 * 1024 * 1024 * 1024,
            available: 3 * 1024 * 1024 * 1024,
            native: None,
        };
        assert_eq!(
            effective_write_cap(&budget, low_abs, 0),
            Err(SpillFallback::LowFreeSpace)
        );
        // Above 4 GiB, but below 5% of a 1 TiB volume (40 GiB < 51.2 GiB).
        let low_pct = SpaceInfo {
            total: 1024 * 1024 * 1024 * 1024,
            free: 40 * 1024 * 1024 * 1024,
            available: 40 * 1024 * 1024 * 1024,
            native: None,
        };
        assert_eq!(
            effective_write_cap(&budget, low_pct, 0),
            Err(SpillFallback::LowFreeSpace)
        );
        // Healthy volume: capped by fractional headroom (10% of 10 GiB = 1 GiB)
        // rather than the 2 GiB global max.
        let healthy = SpaceInfo {
            total: 100 * 1024 * 1024 * 1024,
            free: 10 * 1024 * 1024 * 1024,
            available: 10 * 1024 * 1024 * 1024,
            native: None,
        };
        assert_eq!(
            effective_write_cap(&budget, healthy, 0),
            Ok(1024 * 1024 * 1024)
        );
    }

    #[test]
    fn effective_write_cap_enforces_percentage_headroom_and_cumulative_divisor()
    {
        let mib = 1024_u64 * 1024;
        let gib = 1024 * mib;

        // 1 TiB volume with 5% floor (51.2 GiB = 52_428.8 MiB => ceil = 53_687_091_200 B).
        // With 100 MiB above the 5% floor, headroom must cap writes at 100 MiB,
        // not `max_write_bytes` (2 GiB).
        let total = 1024 * gib;
        let five_pct = (u128::from(total) * 5).div_ceil(100) as u64;
        let near_pct_floor = SpaceInfo {
            total,
            free: five_pct + 100 * mib,
            available: five_pct + 100 * mib,
            native: None,
        };
        let budget_pct = SpillBudget {
            max_free_divisor: 0,
            ..SpillBudget::default()
        };
        assert_eq!(
            effective_write_cap(&budget_pct, near_pct_floor, 0),
            Ok((100 * mib) as usize)
        );

        // 10 GiB initial free space with max_free_divisor = 10 => cumulative
        // spill cap is 1 GiB across Stage 1 rechecks and Stage 2.
        let budget = SpillBudget::default();
        let initial = SpaceInfo {
            total: 100 * gib,
            free: 10 * gib,
            available: 10 * gib,
            native: None,
        };
        assert_eq!(effective_write_cap(&budget, initial, 0), Ok(gib as usize));

        // After 512 MiB written (9.5 GiB left), only 512 MiB remains of the
        // 1 GiB fractional cap.
        let mid = SpaceInfo {
            total: 100 * gib,
            free: 10 * gib - 512 * mib,
            available: 10 * gib - 512 * mib,
            native: None,
        };
        assert_eq!(
            effective_write_cap(&budget, mid, 512 * mib),
            Ok((512 * mib) as usize)
        );

        // After 1 GiB written (9 GiB left), fractional cap is exhausted and
        // returns BudgetReached (preserving spilled prefix instead of rolling
        // back to RAM while 9 GiB is still free).
        let at_cap = SpaceInfo {
            total: 100 * gib,
            free: 9 * gib,
            available: 9 * gib,
            native: None,
        };
        assert_eq!(
            effective_write_cap(&budget, at_cap, gib),
            Err(SpillFallback::BudgetReached)
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        #[test]
        fn effective_write_cap_never_violates_floors_or_cumulative_divisor(
            total in 1_u64..100_000_000_000,
            avail_pct in 0_u64..=100,
            already_written in 0_u64..10_000_000_000,
            min_free_bytes in 0_u64..5_000_000_000,
            min_free_percent in 0_u8..=50,
            max_free_divisor in 0_u64..=20,
            max_write_bytes in 0_u64..10_000_000_000,
        ) {
            let available = total * avail_pct / 100;
            let budget = SpillBudget {
                min_spill_bytes: 0,
                max_write_bytes,
                min_free_bytes,
                min_free_percent,
                max_free_divisor,
                spill_sealed_nodes: true,
                dir: None,
            };
            let space = SpaceInfo {
                total,
                free: available,
                available,
                native: None,
            };
            if let Ok(cap) = effective_write_cap(&budget, space, already_written) {
                let cap = cap as u64;
                proptest::prop_assert!(cap > 0);
                proptest::prop_assert!(
                    already_written.saturating_add(cap) <= max_write_bytes
                );
                let after = available
                    .checked_sub(cap)
                    .expect("cap must not exceed available");
                proptest::prop_assert!(after >= min_free_bytes);
                if min_free_percent > 0 {
                    proptest::prop_assert!(
                        u128::from(after) * 100
                            >= u128::from(total) * u128::from(min_free_percent)
                    );
                }
                if max_free_divisor > 0 {
                    let pool = u128::from(available) + u128::from(already_written);
                    let total_written = u128::from(already_written) + u128::from(cap);
                    proptest::prop_assert!(
                        total_written * u128::from(max_free_divisor) <= pool
                    );
                }
            }
        }
    }

    #[test]
    fn finder_reclaimable_available_counts_toward_free_space_floor() {
        let budget = SpillBudget::default();
        let gib = 1024_u64 * 1024 * 1024;
        // 2 TiB volume with 87 GiB raw free (< 5% of 2 TiB) but 165 GiB
        // Finder-available (including purgeable space, > 8% of 2 TiB).
        let raw_only = SpaceInfo {
            total: 2048 * gib,
            free: 87 * gib,
            available: 87 * gib,
            native: None,
        };
        assert_eq!(
            effective_write_cap(&budget, raw_only, 0),
            Err(SpillFallback::LowFreeSpace)
        );

        let with_purgeable = SpaceInfo {
            native: Some(NativeSpace {
                used: None,
                available: Some(165 * gib),
            }),
            ..raw_only
        };
        // 165 GiB / 10 (max_free_divisor) = 16.5 GiB > 16 GiB max_write_bytes,
        // so the cap is bounded cleanly by `budget.max_write_bytes`.
        assert_eq!(
            effective_write_cap(&budget, with_purgeable, 0),
            Ok(usize::try_from(budget.max_write_bytes).expect("fits usize"))
        );

        // Truly full volume (zero raw and zero reclaimable) still refuses.
        let truly_full = SpaceInfo {
            total: 2048 * gib,
            free: 0,
            available: 0,
            native: Some(NativeSpace {
                used: Some(2048 * gib),
                available: Some(0),
            }),
        };
        assert_eq!(
            effective_write_cap(&budget, truly_full, 0),
            Err(SpillFallback::LowFreeSpace)
        );
    }

    #[test]
    fn reclaimable_sample_carries_forward_conservatively_during_cooldown() {
        let gib = 1024_u64 * 1024 * 1024;
        let total = 2048 * gib;
        let mut sample = None;

        // Initial Finder sample: 87 GiB raw + 78 GiB purgeable = 165 GiB.
        let initial = apply_reclaimable_sample(
            SpaceInfo {
                total,
                free: 87 * gib,
                available: 87 * gib,
                native: Some(NativeSpace {
                    used: None,
                    available: Some(165 * gib),
                }),
            },
            true,
            0,
            &mut sample,
        );
        assert_eq!(initial.reclaimable_available(), Some(165 * gib));

        // After 1 GiB written by Stage 1, macOS omits native.available (e.g.
        // InFlight) inside its 1-minute cooldown: raw dropped 1 GiB -> 164 GiB.
        let after_write = apply_reclaimable_sample(
            SpaceInfo {
                total,
                free: 86 * gib,
                available: 86 * gib,
                native: None,
            },
            false,
            gib,
            &mut sample,
        );
        assert_eq!(after_write.reclaimable_available(), Some(164 * gib));

        // Even when macOS returns a Cached cooldown hit (`is_fresh == false`)
        // with the pre-write 165 GiB value because OS cache purging kept raw
        // free flat (87 GiB), the spend clamp still enforces 165 - 1 = 164 GiB
        // and does NOT overwrite the baseline sample.
        let cached_after_purge = apply_reclaimable_sample(
            SpaceInfo {
                total,
                free: 87 * gib,
                available: 87 * gib,
                native: Some(NativeSpace {
                    used: None,
                    available: Some(165 * gib),
                }),
            },
            false,
            gib,
            &mut sample,
        );
        assert_eq!(cached_after_purge.reclaimable_available(), Some(164 * gib));

        // After another 1 GiB written (2 GiB total) under cooldown, the
        // original baseline still clamps to 165 - 2 = 163 GiB.
        let cached_after_second_write = apply_reclaimable_sample(
            SpaceInfo {
                total,
                free: 88 * gib,
                available: 88 * gib,
                native: Some(NativeSpace {
                    used: None,
                    available: Some(165 * gib),
                }),
            },
            false,
            2 * gib,
            &mut sample,
        );
        assert_eq!(
            cached_after_second_write.reclaimable_available(),
            Some(163 * gib)
        );

        // If macOS purged 2 GiB (so raw went up to 88 GiB) after 1 GiB written,
        // the carry-forward never double-counts purged space: stays at 164 GiB.
        let after_purge = apply_reclaimable_sample(
            SpaceInfo {
                total,
                free: 88 * gib,
                available: 88 * gib,
                native: None,
            },
            false,
            gib,
            &mut sample,
        );
        assert_eq!(after_purge.reclaimable_available(), Some(164 * gib));

        // If another process wrote 50 GiB (raw dropped to 36 GiB), the estimate
        // drops conservatively to 36 + 78 = 114 GiB.
        let after_external_write = apply_reclaimable_sample(
            SpaceInfo {
                total,
                free: 36 * gib,
                available: 36 * gib,
                native: None,
            },
            false,
            gib,
            &mut sample,
        );
        assert_eq!(
            after_external_write.reclaimable_available(),
            Some(114 * gib)
        );

        // A Fresh CacheDelete probe after cooldown expires replaces the
        // baseline sample.
        let refreshed = apply_reclaimable_sample(
            SpaceInfo {
                total,
                free: 85 * gib,
                available: 85 * gib,
                native: Some(NativeSpace {
                    used: None,
                    available: Some(160 * gib),
                }),
            },
            true,
            2 * gib,
            &mut sample,
        );
        assert_eq!(refreshed.reclaimable_available(), Some(160 * gib));
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        #[test]
        fn reclaimable_carry_forward_stays_within_conservative_bounds(
            total in 1_u64..10_000_000,
            raw0_pct in 0_u64..=100,
            purge_pct in 0_u64..=100,
            raw1_pct in 0_u64..=100,
            spent in 0_u64..10_000_000,
            provide_cached in proptest::bool::ANY,
        ) {
            let raw0 = total * raw0_pct / 100;
            let purge0 = (total - raw0) * purge_pct / 100;
            let reclaim0 = raw0 + purge0;
            let raw1 = total * raw1_pct / 100;

            let mut sample = None;
            let _ = apply_reclaimable_sample(
                SpaceInfo {
                    total,
                    free: raw0,
                    available: raw0,
                    native: Some(NativeSpace {
                        used: None,
                        available: Some(reclaim0),
                    }),
                },
                true,
                0,
                &mut sample,
            );
            let native = provide_cached.then(|| NativeSpace {
                used: None,
                available: Some(
                    reclaim0
                        .saturating_sub(raw0.saturating_sub(raw1))
                        .max(raw1)
                        .min(total),
                ),
            });
            let next = apply_reclaimable_sample(
                SpaceInfo {
                    total,
                    free: raw1,
                    available: raw1,
                    native,
                },
                false,
                spent,
                &mut sample,
            );
            let est = next
                .reclaimable_available()
                .expect("cached sample populates reclaimable_available");
            proptest::prop_assert!(est >= raw1);
            proptest::prop_assert!(est <= total);
            proptest::prop_assert!(est <= raw1.saturating_add(purge0));
            proptest::prop_assert!(
                est <= reclaim0.saturating_sub(spent).max(raw1)
            );
        }
    }

    #[test]
    fn linux_tmpfs_and_ramfs_mounts_are_detected() {
        let mounts = vec![
            Mount {
                source: "/dev/nvme0n1p2".to_string(),
                point: PathBuf::from("/"),
                fstype: "ext4".to_string(),
                options: String::new(),
            },
            Mount {
                source: "tmpfs".to_string(),
                point: PathBuf::from("/tmp"),
                fstype: "tmpfs".to_string(),
                options: String::new(),
            },
            Mount {
                source: "ramfs".to_string(),
                point: PathBuf::from("/mnt/ram"),
                fstype: "ramfs".to_string(),
                options: String::new(),
            },
        ];
        assert!(is_memory_backed_mount(&mounts, Path::new("/tmp")));
        assert!(is_memory_backed_mount(&mounts, Path::new("/tmp/pwrdisk")));
        assert!(is_memory_backed_mount(&mounts, Path::new("/mnt/ram/sub")));
        assert!(!is_memory_backed_mount(&mounts, Path::new("/var/tmp")));
    }

    #[test]
    fn maybe_spill_scales_linearly_in_chunk_count_below_threshold() {
        let mut counts = Vec::new();
        for n in [32usize, 64, 128] {
            let budget = SpillBudget {
                min_spill_bytes: u64::MAX,
                ..SpillBudget::default()
            };
            let mut writer = ChunkSpillWriter::new(budget);
            let mut chunks = Vec::with_capacity(n);
            MAYBE_SPILL_CHUNK_VISITS.set(0);
            for _ in 0..n {
                chunks
                    .push(ByteChunk::Ram(ChunkBytes::from_vec(vec![0_u8; 64])));
                let completed = chunks.len();
                writer.maybe_spill(&mut chunks, completed);
            }
            counts.push((n, MAYBE_SPILL_CHUNK_VISITS.get()));
        }
        for (n, visits) in counts {
            assert!(
                visits <= n * 2,
                "expected O(n) chunk visits below min_spill_bytes for n={n}, got {visits}"
            );
        }
    }

    #[test]
    fn open_file_creates_zero_scratch_files_when_first_chunk_exceeds_cap() {
        let budget = SpillBudget {
            min_spill_bytes: 1024,
            max_write_bytes: 2048,
            min_free_bytes: 0,
            min_free_percent: 0,
            max_free_divisor: 0,
            spill_sealed_nodes: true,
            dir: None,
        };
        let ample = SpaceInfo {
            total: 1024 * 1024 * 1024,
            free: 512 * 1024 * 1024,
            available: 512 * 1024 * 1024,
            native: None,
        };
        let mut writer = ChunkSpillWriter::new(budget);
        let mut chunks =
            vec![ByteChunk::Ram(ChunkBytes::from_vec(vec![1_u8; 4096]))];
        SCRATCH_FILE_OPENS.set(0);
        fault::with(fault::Plan::space(ample), || {
            writer.maybe_spill(&mut chunks, 1);
        });
        assert_eq!(
            SCRATCH_FILE_OPENS.get(),
            0,
            "must not open a scratch file when not even chunk 0 fits in cap"
        );
        assert!(matches!(
            writer.phase,
            SpillPhase::Ram(SpillFallback::BudgetReached)
        ));
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            cases: 64,
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        // The oracle takes the longest prefix of *whole* blocks that fits.
        // An I/O failure restores that prefix to RAM, a cap preserves it.
        #[test]
        fn stage_one_keeps_exact_blocks_across_cap_rollback_and_seal(
            sizes in proptest::collection::vec(1_usize..8, 1..9),
            threshold in 0_u64..24,
            cap in 0_u64..32,
            fail_after in proptest::option::of(0_usize..32),
            tail in 0_usize..9,
        ) {
            check_stage_one(&sizes, threshold, cap, fail_after, tail);
        }
    }

    // Linux may put TMPDIR on tmpfs, which the writer deliberately refuses.
    #[cfg(target_os = "linux")]
    fn spill_oracle_dir() -> tempfile::TempDir {
        let mounts = crate::space::mount_table().expect("read mount table");
        [
            std::env::temp_dir(),
            PathBuf::from("/var/tmp"),
            PathBuf::from("."),
        ]
        .into_iter()
        .filter_map(|parent| parent.canonicalize().ok())
        .filter(|parent| !is_memory_backed_mount(&mounts, parent))
        .find_map(|parent| tempfile::tempdir_in(parent).ok())
        .expect("set TMPDIR to a writable disk-backed directory")
    }

    fn check_stage_one(
        sizes: &[usize],
        threshold: u64,
        cap: u64,
        fail_after: Option<usize>,
        tail: usize,
    ) {
        let blocks: Vec<Vec<u8>> = sizes
            .iter()
            .enumerate()
            .map(|(i, size)| {
                let mut bytes = vec![i as u8; size + 1];
                bytes[0] = *size as u8;
                bytes
            })
            .collect();
        let mut chunks: Vec<_> = blocks
            .iter()
            .map(|b| ByteChunk::Ram(ChunkBytes::from_vec(b.clone())))
            .collect();
        #[cfg(target_os = "linux")]
        let dir = spill_oracle_dir();
        #[cfg(not(target_os = "linux"))]
        let dir = tempfile::tempdir().expect("scratch directory");
        let budget = SpillBudget {
            min_spill_bytes: threshold,
            max_write_bytes: cap,
            min_free_bytes: 0,
            min_free_percent: 0,
            max_free_divisor: 0,
            dir: Some(dir.path().to_owned()),
            spill_sealed_nodes: false,
        };
        let space = SpaceInfo {
            total: 1024,
            free: 1024,
            available: 1024,
            native: None,
        };
        let mut writer = ChunkSpillWriter::new(budget);
        let expected = |completed: usize| {
            let mut written = 0;
            if blocks[..completed].iter().map(Vec::len).sum::<usize>() as u64
                >= threshold
            {
                for block in &blocks[..completed] {
                    let next = written + block.len();
                    if next as u64 > cap {
                        return (
                            written,
                            written,
                            Some(SpillFallback::BudgetReached),
                        );
                    }
                    if fail_after.is_some_and(|limit| next > limit) {
                        return (written, 0, Some(SpillFallback::IoError));
                    }
                    written = next;
                }
            }
            (written, written, None)
        };
        fault::with(
            fault::Plan {
                fail_write_after: fail_after,
                ..fault::Plan::space(space)
            },
            || {
                for completed in 0..=chunks.len().saturating_sub(tail) {
                    writer.maybe_spill(&mut chunks, completed);
                    let (written, staged, _) = expected(completed);
                    assert_eq!(writer.bytes_written, written as u64);
                    let mut offset = 0;
                    for (chunk, block) in chunks.iter().zip(&blocks) {
                        if offset < staged {
                            let ByteChunk::Staged { offset: at, len } = chunk
                            else {
                                panic!("expected staged prefix")
                            };
                            assert_eq!((*at, *len), (offset, block.len()));
                            assert_eq!(
                                writer
                                    .read_staged_block(*at, *len, 0)
                                    .expect("read staged"),
                                block[1..]
                            );
                        } else {
                            assert_eq!(chunk.as_slice(), block);
                        }
                        offset += block.len();
                    }
                }

                let mut state = SpillState::default();
                writer.finish(&mut chunks, &mut state);
                let (written, mapped, fallback) = expected(chunks.len());
                assert_eq!(state.bytes_written, written as u64);
                assert_eq!(state.fallback, fallback);
                assert_eq!(
                    chunks.iter().map(ByteChunk::spilled_bytes).sum::<u64>(),
                    mapped as u64
                );
                for (chunk, block) in chunks.iter().zip(&blocks) {
                    assert_eq!(chunk.as_slice(), block);
                }
            },
        );
    }

    #[test]
    fn read_staged_block_rejects_out_of_bounds_offset() {
        let budget = SpillBudget {
            min_spill_bytes: 0,
            max_write_bytes: 1024 * 1024,
            min_free_bytes: 0,
            min_free_percent: 0,
            max_free_divisor: 0,
            spill_sealed_nodes: false,
            dir: None,
        };
        let ample = SpaceInfo {
            total: 1024 * 1024 * 1024,
            free: 512 * 1024 * 1024,
            available: 512 * 1024 * 1024,
            native: None,
        };
        let mut writer = ChunkSpillWriter::new(budget);
        // Valid 1-byte length prefix (len=3) + 3 payload bytes = 4 bytes total.
        let mut chunks =
            vec![ByteChunk::Ram(ChunkBytes::from_vec(vec![3, 10, 20, 30]))];
        fault::with(fault::Plan::space(ample), || {
            writer.maybe_spill(&mut chunks, 1);
        });
        let ByteChunk::Staged { offset, len } = chunks[0] else {
            panic!("expected chunk 0 to be staged");
        };
        assert_eq!(
            writer.read_staged_block(offset, len, 0).expect("valid"),
            vec![10, 20, 30]
        );
        assert!(
            writer.read_staged_block(offset, len, len).is_err(),
            "offset == chunk_len must return Err, not panic"
        );
        assert!(
            writer.read_staged_block(offset, len, len + 10).is_err(),
            "offset > chunk_len must return Err, not panic"
        );
    }

    #[test]
    fn parse_linux_meminfo_and_psi_cover_normal_warn_critical() {
        let with_avail = "\
MemTotal:       33554432 kB
MemFree:         2097152 kB
MemAvailable:   16777216 kB
Buffers:          524288 kB
Cached:          8388608 kB
";
        assert_eq!(
            parse_linux_meminfo(with_avail),
            Some((32 * 1024 * 1024 * 1024, 16 * 1024 * 1024 * 1024))
        );
        let legacy = "\
MemTotal:       16777216 kB
MemFree:         1048576 kB
Buffers:          524288 kB
Cached:          2621440 kB
";
        assert_eq!(
            parse_linux_meminfo(legacy),
            Some((16 * 1024 * 1024 * 1024, 4 * 1024 * 1024 * 1024))
        );
        assert_eq!(parse_linux_meminfo("garbage"), None);

        assert_eq!(
            parse_linux_memory_psi(
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n\
                 full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"
            ),
            MemoryPressure::Normal
        );
        assert_eq!(
            parse_linux_memory_psi(
                "some avg10=30.50 avg60=10.00 avg300=2.00 total=99\n\
                 full avg10=0.50 avg60=0.10 avg300=0.00 total=10\n"
            ),
            MemoryPressure::Warn
        );
        assert_eq!(
            parse_linux_memory_psi(
                "some avg10=50.00 avg60=20.00 avg300=5.00 total=100\n\
                 full avg10=12.00 avg60=5.00 avg300=1.00 total=50\n"
            ),
            MemoryPressure::Critical
        );
    }

    #[test]
    fn auto_watermarks_stay_silent_for_normal_scans_and_drop_under_pressure() {
        let gib = 1024_u64 * 1024 * 1024;
        let mib = 1024_u64 * 1024;

        // Healthy 32 GiB workstation with 16 GiB available:
        // Stage 1 watermark is 1 GiB leaves, Stage 2 is 2 GiB total tree — so
        // a 1 TB drive (~175 MiB leaves, ~303 MiB total) writes 0 bytes.
        let healthy_32g = HostMemory {
            total_bytes: 32 * gib,
            available_bytes: 16 * gib,
            pressure: MemoryPressure::Normal,
        };
        assert_eq!(
            effective_memory_pressure(healthy_32g),
            MemoryPressure::Normal
        );
        assert_eq!(auto_stage1_threshold(healthy_32g), gib);
        assert_eq!(auto_stage2_threshold(healthy_32g), 2 * gib);

        // Tight available RAM (< 12% or < 1.5 GiB) escalates to Warn even if
        // OS pressure still says Normal.
        let tight_32g = HostMemory {
            total_bytes: 32 * gib,
            available_bytes: 2 * gib,
            pressure: MemoryPressure::Normal,
        };
        assert_eq!(effective_memory_pressure(tight_32g), MemoryPressure::Warn);
        assert!(auto_stage1_threshold(tight_32g) <= 256 * mib);

        // Critical OS pressure drops straight to the 64 MiB floor.
        let critical = HostMemory {
            total_bytes: 32 * gib,
            available_bytes: 8 * gib,
            pressure: MemoryPressure::Critical,
        };
        assert_eq!(
            effective_memory_pressure(critical),
            MemoryPressure::Critical
        );
        assert_eq!(auto_stage1_threshold(critical), DEFAULT_MIN_SPILL_BYTES);
        assert_eq!(auto_stage2_threshold(critical), 128 * mib);
    }

    #[test]
    fn self_configuring_scratch_skips_tmpfs_and_network_mounts() {
        let mounts = vec![
            Mount {
                source: "/dev/nvme0n1p2".to_string(),
                point: PathBuf::from("/"),
                fstype: "ext4".to_string(),
                options: String::new(),
            },
            Mount {
                source: "tmpfs".to_string(),
                point: PathBuf::from("/tmp"),
                fstype: "tmpfs".to_string(),
                options: String::new(),
            },
            Mount {
                source: "/dev/zram0".to_string(),
                point: PathBuf::from("/mnt/zram"),
                fstype: "zram".to_string(),
                options: String::new(),
            },
            Mount {
                source: "nas:/export".to_string(),
                point: PathBuf::from("/mnt/nfs"),
                fstype: "nfs4".to_string(),
                options: String::new(),
            },
        ];
        assert!(is_memory_backed_mount(&mounts, Path::new("/tmp")));
        assert!(is_memory_backed_mount(&mounts, Path::new("/mnt/zram/sub")));
        assert!(is_network_mount(&mounts, Path::new("/mnt/nfs/scratch")));
        assert!(!is_network_mount(&mounts, Path::new("/var/tmp")));

        let gib = 1024_u64 * 1024 * 1024;
        let ample = SpaceInfo {
            total: 500 * gib,
            free: 200 * gib,
            available: 200 * gib,
            native: None,
        };
        let full = SpaceInfo {
            total: 500 * gib,
            free: 0,
            available: 0,
            native: None,
        };
        let budget = SpillBudget::default();
        let candidates = vec![
            PathBuf::from("/tmp"),
            PathBuf::from("/mnt/nfs"),
            PathBuf::from("/var/tmp"),
        ];
        let classify_linux = |p: &Path| {
            if is_memory_backed_mount(&mounts, p) {
                Some(ScratchMountKind::MemoryBacked)
            } else if is_network_mount(&mounts, p) {
                Some(ScratchMountKind::RemoteOrRemovable)
            } else {
                Some(ScratchMountKind::LocalDisk)
            }
        };
        // Skips tmpfs `/tmp` and network `/mnt/nfs`, automatically picks `/var/tmp`.
        let (picked, cap) = select_scratch_candidate(
            &candidates,
            &budget,
            0,
            classify_linux,
            |_| Ok(ample),
        )
        .expect("selects /var/tmp");
        assert_eq!(picked, PathBuf::from("/var/tmp"));
        assert_eq!(cap as u64, budget.max_write_bytes);

        // If every candidate is memory-backed, reports MemoryBackedFs.
        assert_eq!(
            select_scratch_candidate(
                &[PathBuf::from("/tmp"), PathBuf::from("/mnt/zram")],
                &budget,
                0,
                |_| Some(ScratchMountKind::MemoryBacked),
                |_| Ok(ample),
            ),
            Err(SpillFallback::MemoryBackedFs)
        );

        // If real disks are full, reports LowFreeSpace without picking tmpfs.
        assert_eq!(
            select_scratch_candidate(
                &candidates,
                &budget,
                0,
                classify_linux,
                |_| Ok(full),
            ),
            Err(SpillFallback::LowFreeSpace)
        );

        // Missing explicit override never redirects to boot temp; returns IoError.
        let missing = SpillBudget {
            dir: Some(PathBuf::from("/nonexistent-pwrdisk-scratch-override")),
            ..SpillBudget::default()
        };
        let mut sample = None;
        assert_eq!(
            resolve_spill_dir_and_cap(&missing, 0, &mut sample),
            Err(SpillFallback::IoError)
        );
    }

    #[test]
    fn auto_stage1_transitions_from_normal_to_critical_mid_scan() {
        let gib = 1024_u64 * 1024 * 1024;
        let mib = 1024_u64 * 1024;
        let ample = SpaceInfo {
            total: 500 * gib,
            free: 200 * gib,
            available: 200 * gib,
            native: None,
        };
        let normal = HostMemory {
            total_bytes: 32 * gib,
            available_bytes: 16 * gib,
            pressure: MemoryPressure::Normal,
        };
        let critical = HostMemory {
            total_bytes: 32 * gib,
            available_bytes: 256 * mib,
            pressure: MemoryPressure::Critical,
        };
        let budget = SpillBudget {
            min_spill_bytes: 1024,
            max_write_bytes: 512 * mib,
            min_free_bytes: 0,
            min_free_percent: 0,
            max_free_divisor: 0,
            spill_sealed_nodes: false,
            dir: None,
        };
        let mut writer = ChunkSpillWriter::new_auto(budget);
        // 10 chunks of 4 MiB each (40 MiB total > MEMORY_CHECK_INTERVAL_BYTES = 32 MiB):
        // first check sees Normal (threshold 1 GiB -> 0 files opened);
        // once 32 MiB more accumulates, second check sees Critical -> retroactively spills all chunks.
        let mut chunks: Vec<ByteChunk> = (0..10_u8)
            .map(|i| {
                let mut v = vec![i; 4 * 1024 * 1024];
                v[0] = 3;
                ByteChunk::Ram(ChunkBytes::from_vec(v))
            })
            .collect();
        let mut plan =
            fault::Plan::host_memory_sequence(vec![normal, critical]);
        plan.space = Some(ample);

        SCRATCH_FILE_OPENS.set(0);
        fault::with(plan, || {
            writer.maybe_spill(&mut chunks, 2);
            assert_eq!(
                SCRATCH_FILE_OPENS.get(),
                0,
                "Normal pressure below watermark must open 0 scratch files"
            );
            assert!(matches!(writer.phase, SpillPhase::Waiting(_)));

            // Reaching 10 chunks (40 MiB, >= 32 MiB delta) triggers re-check -> Critical.
            writer.maybe_spill(&mut chunks, 10);
            assert_eq!(SCRATCH_FILE_OPENS.get(), 1);
            assert!(matches!(writer.phase, SpillPhase::Writing(_)));

            let mut state = SpillState::default();
            writer.finish(&mut chunks, &mut state);
            assert_eq!(state.fallback, None);
            assert_eq!(state.bytes_written, 10 * 4 * 1024 * 1024);
            for (i, chunk) in chunks.iter().enumerate() {
                assert_eq!(chunk.spilled_bytes(), 4 * 1024 * 1024);
                assert_eq!(chunk.as_slice()[0], 3);
                assert_eq!(chunk.as_slice()[1], i as u8);
            }
        });
    }

    #[test]
    fn auto_thresholds_never_increase_when_pressure_worsens() {
        let gib = 1024_u64 * 1024 * 1024;
        // 4 GiB host with 1.6 GiB available (40% free): worsening OS pressure
        // from Normal -> Warn -> Critical must never raise the spill threshold.
        let normal = HostMemory {
            total_bytes: 4 * gib,
            available_bytes: 1638 * 1024 * 1024,
            pressure: MemoryPressure::Normal,
        };
        let warn = HostMemory {
            pressure: MemoryPressure::Warn,
            ..normal
        };
        let critical = HostMemory {
            pressure: MemoryPressure::Critical,
            ..normal
        };
        assert!(
            auto_stage1_threshold(warn) <= auto_stage1_threshold(normal),
            "stage1 warn={} > normal={}",
            auto_stage1_threshold(warn),
            auto_stage1_threshold(normal)
        );
        assert!(
            auto_stage1_threshold(critical) <= auto_stage1_threshold(warn),
            "stage1 critical={} > warn={}",
            auto_stage1_threshold(critical),
            auto_stage1_threshold(warn)
        );
        assert!(
            auto_stage2_threshold(warn) <= auto_stage2_threshold(normal),
            "stage2 warn={} > normal={}",
            auto_stage2_threshold(warn),
            auto_stage2_threshold(normal)
        );
        assert!(
            auto_stage2_threshold(critical) <= auto_stage2_threshold(warn),
            "stage2 critical={} > warn={}",
            auto_stage2_threshold(critical),
            auto_stage2_threshold(warn)
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            cases: 256,
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        #[test]
        fn proptest_auto_thresholds_are_monotone_in_pressure_and_free_space(
            total_mib in proptest::prop_oneof![
                0_u64..=(16 * 1024),
                0_u64..=(512 * 1024),
            ],
            avail_a_mib in proptest::prop_oneof![
                0_u64..=(16 * 1024),
                0_u64..=(512 * 1024),
            ],
            avail_b_mib in proptest::prop_oneof![
                0_u64..=(16 * 1024),
                0_u64..=(512 * 1024),
            ],
            floor_mib in 0_u64..=512,
        ) {
            let mib = 1024_u64 * 1024;
            let total = total_mib * mib;
            let avail_lo = avail_a_mib.min(avail_b_mib).min(total_mib) * mib;
            let avail_hi = avail_a_mib.max(avail_b_mib).min(total_mib) * mib;
            let floor = floor_mib * mib;

            let normal = HostMemory {
                total_bytes: total,
                available_bytes: avail_hi,
                pressure: MemoryPressure::Normal,
            };
            let warn = HostMemory {
                pressure: MemoryPressure::Warn,
                ..normal
            };
            let critical = HostMemory {
                pressure: MemoryPressure::Critical,
                ..normal
            };
            let tighter = HostMemory {
                total_bytes: total,
                available_bytes: avail_lo,
                pressure: MemoryPressure::Normal,
            };

            let s1_n = auto_stage1_threshold_with_floor(normal, floor);
            let s1_w = auto_stage1_threshold_with_floor(warn, floor);
            let s1_c = auto_stage1_threshold_with_floor(critical, floor);
            let s1_tight = auto_stage1_threshold_with_floor(tighter, floor);
            proptest::prop_assert!(s1_c >= floor);
            proptest::prop_assert!(s1_c <= s1_w, "stage1 critical={s1_c} > warn={s1_w}");
            proptest::prop_assert!(s1_w <= s1_n, "stage1 warn={s1_w} > normal={s1_n}");
            proptest::prop_assert!(
                s1_tight <= s1_n,
                "stage1 tighter={s1_tight} > normal={s1_n}"
            );

            let s2_n = auto_stage2_threshold_with_floor(normal, floor);
            let s2_w = auto_stage2_threshold_with_floor(warn, floor);
            let s2_c = auto_stage2_threshold_with_floor(critical, floor);
            let s2_tight = auto_stage2_threshold_with_floor(tighter, floor);
            proptest::prop_assert!(s2_c >= floor);
            proptest::prop_assert!(s2_c <= s2_w, "stage2 critical={s2_c} > warn={s2_w}");
            proptest::prop_assert!(s2_w <= s2_n, "stage2 warn={s2_w} > normal={s2_n}");
            proptest::prop_assert!(
                s2_tight <= s2_n,
                "stage2 tighter={s2_tight} > normal={s2_n}"
            );
        }
    }
}
