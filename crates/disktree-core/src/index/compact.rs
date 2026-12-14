//! Compact encodings and chunked arenas that grow without doubling copies.
//!
//! A `Vec` that grows to hundreds of megabytes doubles its capacity, holding
//! up to 50 % unused headroom and transiently needing 3× memory during a
//! `realloc` copy. Fixed-size chunks grow in 4 MiB steps with zero copies.

use std::borrow::Cow;

use rayon::prelude::*;
use rustc_hash::FxHashMap;

use super::spill::{
    ByteChunk, ChunkBytes, ChunkSpillWriter, ChunkStr, SpillPolicy, SpillState,
    StrChunk,
};

/// Shift for 4 MiB chunks (`1 << 22` bytes).
pub(super) const CHUNK_SHIFT: u32 = 22;
/// Four MiB per chunk: large enough that a whole-disk tree holds ~100 chunks
/// (freed in < 1 ms) and small enough that tail slack is under 4 MiB.
pub(super) const CHUNK_SIZE: usize = 1 << CHUNK_SHIFT;
const CHUNK_MASK: u32 = (1 << CHUNK_SHIFT) - 1;
/// Alignment shift for packed leaf blocks inside [`ChunkedBytes`] (8 bytes).
///
/// Aligning leaf blocks to 8-byte units lets a 32-bit [`BlockLoc`] address
/// 4,096 × 4 MiB = **16 GiB** of inline spillable leaf chunks (~1.1–1.4 billion
/// files, >4× a 20 TB drive) while keeping `DirSlot` at 28 bytes.
pub(super) const BLOCK_ALIGN_SHIFT: u32 = 3;
const BLOCK_ALIGN: usize = 1 << BLOCK_ALIGN_SHIFT;
const LEAF_UNIT_SHIFT: u32 = CHUNK_SHIFT - BLOCK_ALIGN_SHIFT;
const LEAF_UNIT_MASK: u32 = (1 << LEAF_UNIT_SHIFT) - 1;
/// Top bit of a `u32` locator marks an out-of-line block in `overflow`.
pub(super) const OVERFLOW_BIT: u32 = 1 << 31;
/// Maximum number of inline 4 MiB string chunks addressable in 31 bits
/// (512 × 4 MiB = 2 GiB). Past that, strings fall back to `overflow`.
pub(super) const MAX_CHUNKS: usize = 1 << (31 - CHUNK_SHIFT);
/// Maximum number of inline 4 MiB leaf chunks addressable in 31 bits with
/// 8-byte block alignment (4,096 × 4 MiB = 16 GiB).
pub(super) const MAX_LEAF_CHUNKS: usize = 1 << (31 - LEAF_UNIT_SHIFT);

/// Exact `u64` byte count packed into 32 bits for the common cases.
///
/// Tag bits (top two bits):
/// - `00`: exact bytes (`0 .. 2^30`, up to 1 GiB)
/// - `01`: 512-byte blocks (`0 .. 2^30 * 512`, up to 512 GiB)
/// - `10`: 4096-byte blocks (`0 .. 2^30 * 4096`, up to 4 TiB)
/// - `11`: index into `overflow: Vec<u64>` (any exact `u64` up to `u64::MAX`)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CompactBytes(u32);

impl CompactBytes {
    const TAG_SHIFT: u32 = 30;
    const PAYLOAD_MASK: u32 = (1 << Self::TAG_SHIFT) - 1;
    const EXACT: u32 = 0;
    const BLOCKS_512: u32 = 1;
    const BLOCKS_4K: u32 = 2;
    const OVERFLOW: u32 = 3;

    pub(super) fn encode(value: u64, overflow: &mut Vec<u64>) -> Self {
        if let Some(inline) = Self::try_inline(value) {
            return inline;
        }
        let index = u32::try_from(overflow.len())
            .ok()
            .filter(|i| *i <= Self::PAYLOAD_MASK)
            .expect("fewer than one billion overflow byte values");
        overflow.push(value);
        Self((Self::OVERFLOW << Self::TAG_SHIFT) | index)
    }

    /// Encode `value`, reusing `previous`'s overflow slot in place when it
    /// already had one so repeated aggregation passes do not leak slots.
    pub(super) fn replace(
        previous: Self,
        value: u64,
        overflow: &mut Vec<u64>,
    ) -> Self {
        if let Some(inline) = Self::try_inline(value) {
            return inline;
        }
        if previous.tag() == Self::OVERFLOW {
            overflow[previous.payload() as usize] = value;
            return previous;
        }
        Self::encode(value, overflow)
    }

    pub(super) const fn try_inline(value: u64) -> Option<Self> {
        let limit = Self::PAYLOAD_MASK as u64;
        if value <= limit {
            return Some(Self((Self::EXACT << Self::TAG_SHIFT) | value as u32));
        }
        if value.trailing_zeros() >= 12 {
            let blocks = value >> 12;
            if blocks <= limit {
                return Some(Self(
                    (Self::BLOCKS_4K << Self::TAG_SHIFT) | blocks as u32,
                ));
            }
        }
        if value.trailing_zeros() >= 9 {
            let blocks = value >> 9;
            if blocks <= limit {
                return Some(Self(
                    (Self::BLOCKS_512 << Self::TAG_SHIFT) | blocks as u32,
                ));
            }
        }
        None
    }

    pub(super) fn decode(self, overflow: &[u64]) -> u64 {
        let payload = u64::from(self.payload());
        match self.tag() {
            Self::EXACT => payload,
            Self::BLOCKS_512 => payload << 9,
            Self::BLOCKS_4K => payload << 12,
            _ => overflow[payload as usize],
        }
    }

    pub(super) const fn is_overflow(self) -> bool {
        self.tag() == Self::OVERFLOW
    }

    pub(super) const fn raw(self) -> u32 {
        self.0
    }

    pub(super) const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    pub(super) const fn tag(self) -> u32 {
        self.0 >> Self::TAG_SHIFT
    }

    pub(super) const fn payload(self) -> u32 {
        self.0 & Self::PAYLOAD_MASK
    }
}

/// Exact Unix seconds packed into 32 bits for 1970..2106, with an overflow
/// vector for negative or post-2106 timestamps.
///
/// - `0`: unknown (`0`)
/// - `1..=u32::MAX - 1`: exact Unix timestamp `1..=4_294_967_294`
/// - `u32::MAX`: sentinel for an entry in `overflow` (keyed by directory id)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CompactTime(u32);

impl CompactTime {
    pub(super) const ZERO: Self = Self(0);
    pub(super) const OVERFLOW: u32 = u32::MAX;

    pub(super) fn try_inline(secs: i64) -> Option<Self> {
        if secs == 0 {
            Some(Self::ZERO)
        } else if secs > 0 && secs < i64::from(Self::OVERFLOW) {
            Some(Self(secs as u32))
        } else {
            None
        }
    }

    pub(super) const fn is_overflow(self) -> bool {
        self.0 == Self::OVERFLOW
    }

    pub(super) const fn raw(self) -> u32 {
        self.0
    }

    pub(super) const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }
}

/// Write `value` as unsigned LEB128 into `out`.
#[inline]
pub(super) fn put_varint_u64(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Read unsigned LEB128 from `bytes` starting at `*pos`.
#[inline]
pub(super) fn get_varint_u64(bytes: &[u8], pos: &mut usize) -> u64 {
    let mut value = 0_u64;
    let mut shift = 0_u32;
    loop {
        let byte = bytes[*pos];
        *pos += 1;
        value |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return value;
        }
        shift += 7;
    }
}

/// Write `value` as unsigned LEB128 into `out`.
#[inline]
pub(super) fn put_varint_u32(mut value: u32, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Read unsigned LEB128 `u32` from `bytes` starting at `*pos`.
#[inline]
pub(super) fn get_varint_u32(bytes: &[u8], pos: &mut usize) -> u32 {
    let mut value = 0_u32;
    let mut shift = 0_u32;
    loop {
        let byte = bytes[*pos];
        *pos += 1;
        value |= u32::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return value;
        }
        shift += 7;
    }
}

/// Checked unsigned LEB128 `u64` decoder for untrusted snapshot bytes.
#[inline]
pub(super) fn try_get_varint_u64(
    bytes: &[u8],
    pos: &mut usize,
) -> Result<u64, &'static str> {
    let mut value = 0_u64;
    let mut shift = 0_u32;
    loop {
        let &byte = bytes.get(*pos).ok_or("truncated u64 varint")?;
        *pos += 1;
        if shift == 63 && byte > 1 {
            return Err("u64 varint overflow");
        }
        value |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift >= 64 {
            return Err("u64 varint too long");
        }
    }
}

/// Checked unsigned LEB128 `u32` decoder for untrusted snapshot bytes.
#[inline]
pub(super) fn try_get_varint_u32(
    bytes: &[u8],
    pos: &mut usize,
) -> Result<u32, &'static str> {
    let mut value = 0_u32;
    let mut shift = 0_u32;
    loop {
        let &byte = bytes.get(*pos).ok_or("truncated u32 varint")?;
        *pos += 1;
        if shift == 28 && byte > 0x0F {
            return Err("u32 varint overflow");
        }
        value |= u32::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift >= 32 {
            return Err("u32 varint too long");
        }
    }
}

/// A locator into [`ChunkedBytes`].
///
/// Zero is valid only when paired with a non-zero leaf count; empty blocks do
/// not allocate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct BlockLoc(pub(super) u32);

impl BlockLoc {
    pub(super) const EMPTY: Self = Self(0);

    const fn inline(chunk: usize, offset: usize) -> Self {
        debug_assert!(chunk < MAX_LEAF_CHUNKS);
        debug_assert!(offset < CHUNK_SIZE);
        debug_assert!(offset.is_multiple_of(BLOCK_ALIGN));
        Self(
            ((chunk as u32) << LEAF_UNIT_SHIFT)
                | ((offset >> BLOCK_ALIGN_SHIFT) as u32),
        )
    }

    const fn overflow(index: usize) -> Self {
        Self(OVERFLOW_BIT | (index as u32))
    }

    pub(super) const fn is_overflow(self) -> bool {
        self.0 & OVERFLOW_BIT != 0
    }

    pub(super) const fn chunk(self) -> usize {
        (self.0 >> LEAF_UNIT_SHIFT) as usize
    }

    pub(super) const fn offset(self) -> usize {
        ((self.0 & LEAF_UNIT_MASK) as usize) << BLOCK_ALIGN_SHIFT
    }

    pub(super) const fn overflow_index(self) -> usize {
        (self.0 & !OVERFLOW_BIT) as usize
    }
}

#[inline]
const fn encode_len_varint(mut value: u32) -> ([u8; 5], usize) {
    let mut out = [0_u8; 5];
    let mut i = 0;
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out[i] = byte;
            return (out, i + 1);
        }
        out[i] = byte | 0x80;
        i += 1;
    }
}

/// Append-only arena of variable-sized contiguous byte blocks, backed by fixed
/// 4 MiB chunks so growth never reallocates or copies earlier blocks.
///
/// Each block is prefixed by its LEB128 byte length (in chunks) or sized by its
/// `Box<[u8]>` (in `overflow`), so a caller holding only [`BlockLoc`] gets the
/// exact `&[u8]` slice back in O(1).
#[derive(Default)]
pub(super) struct ChunkedBytes {
    chunks: Vec<ByteChunk>,
    overflow: Vec<Box<[u8]>>,
    /// Original slot capacity for inline blocks that were replaced in place
    /// with a shorter payload, so subsequent toggles (e.g. Bytes <-> Files)
    /// reuse the original slot instead of spilling new blocks. Empty on
    /// freshly built trees.
    slot_cap: FxHashMap<BlockLoc, u32>,
    /// Active Stage 1 spill writer while building under `SpillPolicy::Bounded`.
    writer: Option<Box<ChunkSpillWriter>>,
}

impl Clone for ChunkedBytes {
    fn clone(&self) -> Self {
        let (chunks, overflow) = rayon::join(
            || self.chunks.par_iter().cloned().collect(),
            || self.overflow.par_iter().cloned().collect(),
        );
        Self {
            chunks,
            overflow,
            slot_cap: self.slot_cap.clone(),
            writer: None,
        }
    }
}

impl ChunkedBytes {
    pub(super) fn for_policy(policy: &SpillPolicy) -> Self {
        let writer = match policy {
            SpillPolicy::Off => None,
            SpillPolicy::Auto(budget) => {
                Some(Box::new(ChunkSpillWriter::new_auto(budget.clone())))
            }
            SpillPolicy::Bounded(budget) => {
                Some(Box::new(ChunkSpillWriter::new(budget.clone())))
            }
        };
        Self {
            chunks: Vec::new(),
            overflow: Vec::new(),
            slot_cap: FxHashMap::default(),
            writer,
        }
    }

    /// Store `block` as one contiguous slice and return its locator.
    pub(super) fn push(&mut self, block: &[u8]) -> BlockLoc {
        let len = u32::try_from(block.len()).expect("block fits in u32");
        let (hdr, hdr_len) = encode_len_varint(len);
        let total = hdr_len.saturating_add(block.len());
        // Single blocks larger than a chunk live in exact-sized overflow
        // buffers; `MAX_LEAF_CHUNKS` is checked below only when opening a new
        // chunk so the final inline chunk still fills completely.
        if total > CHUNK_SIZE {
            return self.push_overflow(block);
        }
        let need_new = match self.chunks.last() {
            Some(ByteChunk::Ram(chunk)) => {
                let pad =
                    (BLOCK_ALIGN - (chunk.len() % BLOCK_ALIGN)) % BLOCK_ALIGN;
                chunk.len() + pad + total > CHUNK_SIZE
            }
            None | Some(ByteChunk::Staged { .. } | ByteChunk::Spilled(_)) => {
                true
            }
        };
        if need_new {
            if self.chunks.len() >= MAX_LEAF_CHUNKS {
                return self.push_overflow(block);
            }
            let completed = self.chunks.len();
            if completed > 0
                && let Some(writer) = &mut self.writer
            {
                writer.maybe_spill(&mut self.chunks, completed);
            }
            // Start small on tiny trees so unit tests and small scans do not
            // reserve 4 MiB for a handful of files.
            let initial = if self.chunks.is_empty() {
                total.next_power_of_two().clamp(1024, CHUNK_SIZE)
            } else {
                CHUNK_SIZE
            };
            self.chunks
                .push(ByteChunk::Ram(ChunkBytes::with_capacity(initial)));
        }
        let chunk_idx = self.chunks.len() - 1;
        let ByteChunk::Ram(chunk) = &mut self.chunks[chunk_idx] else {
            unreachable!("active tail chunk is always in RAM");
        };
        let pad = (BLOCK_ALIGN - (chunk.len() % BLOCK_ALIGN)) % BLOCK_ALIGN;
        let needed = chunk.len() + pad + total;
        if needed > chunk.capacity() {
            let next = needed.next_power_of_two().min(CHUNK_SIZE);
            chunk.reserve_to(next);
        }
        if pad > 0 {
            const ZEROS: [u8; BLOCK_ALIGN] = [0; BLOCK_ALIGN];
            chunk.extend_from_slice(&ZEROS[..pad]);
        }
        let offset = chunk.len();
        chunk.extend_from_slice(&hdr[..hdr_len]);
        chunk.extend_from_slice(block);
        BlockLoc::inline(chunk_idx, offset)
    }

    fn push_overflow(&mut self, block: &[u8]) -> BlockLoc {
        let index = self.overflow.len();
        assert!(index < (OVERFLOW_BIT as usize), "too many overflow blocks");
        self.overflow.push(block.to_vec().into_boxed_slice());
        BlockLoc::overflow(index)
    }

    /// The contiguous bytes of the block at `loc`.
    #[inline]
    pub(super) fn get(&self, loc: BlockLoc) -> &[u8] {
        if loc.is_overflow() {
            return &self.overflow[loc.overflow_index()];
        }
        let chunk = self.chunks[loc.chunk()].as_slice();
        let mut pos = loc.offset();
        let len = get_varint_u32(chunk, &mut pos) as usize;
        &chunk[pos..pos + len]
    }

    /// Like [`Self::get`], but also reads blocks whose chunk has already been
    /// staged to the Stage 1 scratch file while `Builder` is still active.
    pub(super) fn get_maybe_staged(&mut self, loc: BlockLoc) -> Cow<'_, [u8]> {
        if loc.is_overflow() {
            return Cow::Borrowed(&self.overflow[loc.overflow_index()]);
        }
        match &self.chunks[loc.chunk()] {
            ByteChunk::Ram(_) | ByteChunk::Spilled(_) => {
                Cow::Borrowed(self.get(loc))
            }
            &ByteChunk::Staged { offset, len } => {
                let writer = self
                    .writer
                    .as_mut()
                    .expect("staged chunk requires active Stage 1 writer");
                let block = writer
                    .read_staged_block(offset, len, loc.offset())
                    .expect("failed to read back committed Stage 1 leaf block");
                Cow::Owned(block)
            }
        }
    }

    /// Replace the block at `loc` with `replacement`: in place when it fits in
    /// the existing slot (and the chunk is in RAM), otherwise as a new block.
    pub(super) fn replace(
        &mut self,
        loc: BlockLoc,
        replacement: &[u8],
    ) -> BlockLoc {
        if loc.is_overflow() {
            self.overflow[loc.overflow_index()] =
                replacement.to_vec().into_boxed_slice();
            return loc;
        }
        if let ByteChunk::Ram(chunk) = &mut self.chunks[loc.chunk()] {
            let offset = loc.offset();
            let mut pos = offset;
            let old_len = get_varint_u32(chunk.as_slice(), &mut pos) as usize;
            let old_slot = (pos - offset) + old_len;
            let cap = self
                .slot_cap
                .get(&loc)
                .copied()
                .map_or(old_slot, |c| c as usize);
            let new_len =
                u32::try_from(replacement.len()).expect("block fits in u32");
            let (hdr, hdr_len) = encode_len_varint(new_len);
            let needed = hdr_len + replacement.len();
            if needed <= cap {
                let buf = chunk.as_mut_slice();
                buf[offset..offset + hdr_len].copy_from_slice(&hdr[..hdr_len]);
                buf[offset + hdr_len..offset + needed]
                    .copy_from_slice(replacement);
                if needed < cap {
                    self.slot_cap.insert(
                        loc,
                        u32::try_from(cap).expect("slot cap fits"),
                    );
                } else {
                    self.slot_cap.remove(&loc);
                }
                return loc;
            }
        }
        self.slot_cap.remove(&loc);
        self.push(replacement)
    }

    /// Seal Stage 1 spilling at the end of `Tree::build`.
    pub(super) fn finish_stage1(&mut self, state: &mut SpillState) {
        if let Some(writer) = self.writer.take() {
            writer.finish(&mut self.chunks, state);
        }
    }

    /// Shrink the active tail chunk if a small tree grew past its actual use.
    pub(super) fn seal(&mut self) {
        if let Some(ByteChunk::Ram(last)) = self.chunks.last_mut() {
            last.shrink_if_sparse();
        }
    }

    pub(super) fn chunks(&self) -> &[ByteChunk] {
        &self.chunks
    }

    pub(super) fn chunks_mut(&mut self) -> &mut [ByteChunk] {
        &mut self.chunks
    }

    pub(super) fn overflow(&self) -> &[Box<[u8]>] {
        &self.overflow
    }

    pub(super) const fn slot_cap(&self) -> &FxHashMap<BlockLoc, u32> {
        &self.slot_cap
    }

    pub(super) const fn from_parts(
        chunks: Vec<ByteChunk>,
        overflow: Vec<Box<[u8]>>,
        slot_cap: FxHashMap<BlockLoc, u32>,
    ) -> Self {
        Self {
            chunks,
            overflow,
            slot_cap,
            writer: None,
        }
    }

    /// Validate that `loc` points to an in-bounds block and return its slice.
    pub(super) fn validate_get(
        &self,
        loc: BlockLoc,
    ) -> Result<&[u8], &'static str> {
        if loc.is_overflow() {
            return self
                .overflow
                .get(loc.overflow_index())
                .map(AsRef::as_ref)
                .ok_or("leaf overflow block index out of bounds");
        }
        let chunk = self
            .chunks
            .get(loc.chunk())
            .ok_or("leaf chunk index out of bounds")?
            .as_slice();
        let mut pos = loc.offset();
        if pos >= chunk.len() {
            return Err("leaf block offset out of bounds");
        }
        let len = try_get_varint_u32(chunk, &mut pos)? as usize;
        let end = pos.checked_add(len).ok_or("leaf block length overflow")?;
        if end > chunk.len() {
            return Err("leaf block extends past chunk end");
        }
        Ok(&chunk[pos..end])
    }

    pub(super) fn spilled_bytes(&self) -> u64 {
        self.chunks.iter().map(ByteChunk::spilled_bytes).sum()
    }

    pub(super) fn bytes(&self) -> (usize, usize) {
        let chunk_used: usize = self.chunks.iter().map(ByteChunk::len).sum();
        let chunk_cap: usize =
            self.chunks.iter().map(ByteChunk::capacity).sum();
        let over_used: usize = self.overflow.iter().map(|b| b.len()).sum();
        let slot_used = self.slot_cap.len() * size_of::<(BlockLoc, u32)>();
        let slot_cap =
            self.slot_cap.capacity() * (size_of::<(BlockLoc, u32)>() + 1);
        let meta = self.chunks.capacity() * size_of::<ByteChunk>()
            + self.overflow.capacity() * size_of::<Box<[u8]>>()
            + slot_cap;
        (
            chunk_used + over_used + slot_used,
            chunk_cap + over_used + meta,
        )
    }
}

/// Append-only arena of UTF-8 strings backed by fixed 4 MiB chunks.
///
/// Every stored string is preceded by its length as a `char` (same invariant as
/// the original `Store::names`: `MAX_NAME_BYTES = 4096` is far below the UTF-16
/// surrogate range), so lookups return `&str` in O(1) without UTF-8 validation
/// or `unsafe`.
#[derive(Default)]
pub(super) struct ChunkedStrings {
    chunks: Vec<StrChunk>,
    overflow: Vec<Box<str>>,
}

impl Clone for ChunkedStrings {
    fn clone(&self) -> Self {
        let (chunks, overflow) = rayon::join(
            || self.chunks.par_iter().cloned().collect(),
            || self.overflow.par_iter().cloned().collect(),
        );
        Self { chunks, overflow }
    }
}

impl ChunkedStrings {
    /// Store `text` only if it fits in the 2 GiB inline chunk space (bit 31 = 0).
    /// Returns `None` without pushing into `overflow` when inline chunks are full.
    pub(super) fn try_push_inline(&mut self, text: &str) -> Option<u32> {
        assert!(
            text.len() <= super::MAX_NAME_BYTES,
            "a name of {}",
            text.len()
        );
        let prefix = char::from_u32(
            u32::try_from(text.len()).expect("name length fits in u32"),
        )
        .expect("name length below surrogates");
        let total = prefix.len_utf8() + text.len();
        if total > CHUNK_SIZE {
            return None;
        }
        let need_new = match self.chunks.last() {
            Some(StrChunk::Ram(chunk)) => chunk.len() + total > CHUNK_SIZE,
            None | Some(StrChunk::Spilled(_)) => true,
        };
        if need_new {
            if self.chunks.len() >= MAX_CHUNKS {
                return None;
            }
            let initial = if self.chunks.is_empty() {
                total.next_power_of_two().clamp(1024, CHUNK_SIZE)
            } else {
                CHUNK_SIZE
            };
            self.chunks
                .push(StrChunk::Ram(ChunkStr::with_capacity(initial)));
        }
        let chunk_idx = self.chunks.len() - 1;
        let StrChunk::Ram(chunk) = &mut self.chunks[chunk_idx] else {
            unreachable!("active tail chunk is always in RAM");
        };
        if chunk.len() + total > chunk.capacity() {
            let next =
                (chunk.len() + total).next_power_of_two().min(CHUNK_SIZE);
            chunk.reserve_to(next);
        }
        let offset = chunk.len();
        chunk.push(prefix);
        chunk.push_str(text);
        Some(((chunk_idx as u32) << CHUNK_SHIFT) | (offset as u32))
    }

    /// Store `text` and return a `u32` locator whose top bit is 0 for inline
    /// chunks (up to 2 GiB) and 1 for `overflow`.
    pub(super) fn push(&mut self, text: &str) -> u32 {
        self.try_push_inline(text)
            .unwrap_or_else(|| self.push_overflow(text))
    }

    fn push_overflow(&mut self, text: &str) -> u32 {
        let index = self.overflow.len();
        assert!(index < (OVERFLOW_BIT as usize), "too many overflow strings");
        self.overflow.push(text.into());
        OVERFLOW_BIT | (index as u32)
    }

    #[inline]
    pub(super) fn get(&self, loc: u32) -> &str {
        if loc & OVERFLOW_BIT != 0 {
            return &self.overflow[(loc & !OVERFLOW_BIT) as usize];
        }
        let chunk = self.chunks[(loc >> CHUNK_SHIFT) as usize].as_str();
        let rest = &chunk[(loc & CHUNK_MASK) as usize..];
        let mut chars = rest.chars();
        let len = chars.next().map_or(0, |c| c as usize);
        let start = rest.len() - chars.as_str().len();
        &rest[start..start + len]
    }

    pub(super) fn seal(&mut self) {
        if let Some(StrChunk::Ram(last)) = self.chunks.last_mut() {
            last.shrink_if_sparse();
        }
    }

    pub(super) fn chunks(&self) -> &[StrChunk] {
        &self.chunks
    }

    pub(super) fn chunks_mut(&mut self) -> &mut [StrChunk] {
        &mut self.chunks
    }

    pub(super) fn overflow(&self) -> &[Box<str>] {
        &self.overflow
    }

    pub(super) const fn from_parts(
        chunks: Vec<StrChunk>,
        overflow: Vec<Box<str>>,
    ) -> Self {
        Self { chunks, overflow }
    }

    /// Validate that `loc` resolves to a well-formed UTF-8 string slice.
    pub(super) fn validate_get(&self, loc: u32) -> Result<&str, &'static str> {
        if loc & OVERFLOW_BIT != 0 {
            return self
                .overflow
                .get((loc & !OVERFLOW_BIT) as usize)
                .map(AsRef::as_ref)
                .ok_or("string overflow index out of bounds");
        }
        let chunk = self
            .chunks
            .get((loc >> CHUNK_SHIFT) as usize)
            .ok_or("string chunk index out of bounds")?
            .as_str();
        let offset = (loc & CHUNK_MASK) as usize;
        if offset >= chunk.len() || !chunk.is_char_boundary(offset) {
            return Err("string locator offset out of bounds or mid-char");
        }
        let rest = &chunk[offset..];
        let mut chars = rest.chars();
        let prefix = chars.next().ok_or("missing string length prefix")?;
        let len = prefix as usize;
        if len > super::MAX_NAME_BYTES {
            return Err("stored string length exceeds MAX_NAME_BYTES");
        }
        let start = rest.len() - chars.as_str().len();
        let end = start.checked_add(len).ok_or("stored string end overflow")?;
        if end > rest.len() || !rest.is_char_boundary(end) {
            return Err("stored string slice out of bounds or mid-char");
        }
        Ok(&rest[start..end])
    }

    pub(super) fn spilled_bytes(&self) -> u64 {
        self.chunks.iter().map(StrChunk::spilled_bytes).sum()
    }

    pub(super) fn bytes(&self) -> (usize, usize) {
        let chunk_used: usize = self.chunks.iter().map(StrChunk::len).sum();
        let chunk_cap: usize = self.chunks.iter().map(StrChunk::capacity).sum();
        let over_used: usize = self.overflow.iter().map(|s| s.len()).sum();
        let meta = self.chunks.capacity() * size_of::<StrChunk>()
            + self.overflow.capacity() * size_of::<Box<str>>();
        (chunk_used + over_used, chunk_cap + over_used + meta)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn compact_bytes_round_trips_every_u64(
            values in prop::collection::vec(
                prop_oneof![
                    any::<u64>(),
                    (0_u64..1_000_000).prop_map(|n| n * 4096),
                    (0_u64..1_000_000).prop_map(|n| n * 512),
                    0_u64..100_000,
                ],
                1..64,
            )
        ) {
            let mut overflow = Vec::new();
            let encoded: Vec<_> = values
                .iter()
                .map(|&v| CompactBytes::encode(v, &mut overflow))
                .collect();
            for (c, &expected) in encoded.iter().zip(&values) {
                prop_assert_eq!(c.decode(&overflow), expected);
            }
        }

        #[test]
        fn varint_round_trips_every_u64(value in any::<u64>()) {
            let mut buf = Vec::new();
            put_varint_u64(value, &mut buf);
            let mut pos = 0;
            prop_assert_eq!(get_varint_u64(&buf, &mut pos), value);
            prop_assert_eq!(pos, buf.len());
        }
    }

    #[test]
    fn chunked_bytes_and_strings_round_trip_and_replace() {
        let mut bytes = ChunkedBytes::default();
        let a = bytes.push(b"hello world");
        let b = bytes.push(b"second");
        assert_eq!(bytes.get(a), b"hello world");
        assert_eq!(bytes.get(b), b"second");
        // Smaller replacement stays in place.
        let a2 = bytes.replace(a, b"short");
        assert_eq!(a2, a);
        assert_eq!(bytes.get(a2), b"short");
        // Larger replacement allocates a new slot without disturbing `b`.
        let a3 = bytes.replace(a2, b"much longer replacement");
        assert_ne!(a3, a2);
        assert_eq!(bytes.get(a3), b"much longer replacement");
        assert_eq!(bytes.get(b), b"second");

        let mut strings = ChunkedStrings::default();
        let s1 = strings.push("");
        let s2 = strings.push("hello 🦀");
        let long = "é".repeat(500);
        let s3 = strings.push(&long);
        assert_eq!(strings.get(s1), "");
        assert_eq!(strings.get(s2), "hello 🦀");
        assert_eq!(strings.get(s3), long);
    }

    #[test]
    fn block_loc_supports_16gib_leaf_chunks_past_2gib_boundary() {
        // 8-byte alignment expands addressable inline spillable leaf chunks
        // from 512 (2 GiB) to 4,096 (16 GiB) while keeping BlockLoc 4 bytes.
        assert_eq!(size_of::<BlockLoc>(), 4);
        assert_eq!(MAX_LEAF_CHUNKS, 4096);
        for chunk_idx in [0usize, 1, 511, 512, 1024, 2048, MAX_LEAF_CHUNKS - 1]
        {
            for offset in [0usize, 8, 64, CHUNK_SIZE - 8] {
                let loc = BlockLoc::inline(chunk_idx, offset);
                assert!(
                    !loc.is_overflow(),
                    "chunk {chunk_idx} offset {offset} must not set OVERFLOW_BIT"
                );
                assert_eq!((loc.chunk(), loc.offset()), (chunk_idx, offset));
            }
        }
    }

    #[test]
    fn chunked_bytes_fills_last_inline_chunk_before_overflow() {
        // Pre-populate MAX_LEAF_CHUNKS - 1 prior chunks with the last one full
        // so `first` opens the final inline chunk (index 4095) with ~4 MiB free.
        let mut prior: Vec<ByteChunk> = (0..MAX_LEAF_CHUNKS - 2)
            .map(|_| ByteChunk::Ram(ChunkBytes::from_vec(Vec::new())))
            .collect();
        prior.push(ByteChunk::Ram(ChunkBytes::from_vec(vec![0u8; CHUNK_SIZE])));
        let mut arena =
            ChunkedBytes::from_parts(prior, Vec::new(), FxHashMap::default());
        let first = arena.push(b"first-in-last-chunk");
        let second = arena.push(b"second-in-last-chunk");
        assert!(!first.is_overflow());
        assert_eq!(first.chunk(), MAX_LEAF_CHUNKS - 1);
        assert!(
            !second.is_overflow(),
            "second small block must still fit in chunk {} instead of spilling to overflow",
            MAX_LEAF_CHUNKS - 1
        );
        assert_eq!(second.chunk(), MAX_LEAF_CHUNKS - 1);
        assert_eq!(arena.get(first), b"first-in-last-chunk");
        assert_eq!(arena.get(second), b"second-in-last-chunk");
        assert!(arena.overflow().is_empty());
    }
}
