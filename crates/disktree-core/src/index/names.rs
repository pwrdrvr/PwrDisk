//! Bloom-filtered repeated-name dictionary.
//!
//! Real disks repeat most filenames thousands of times (`index.js`, `mod.rs`,
//! `.git`, `package.json`), while a long tail of singletons (UUIDs, git loose
//! object hashes, mangled build outputs) appears once and never again.
//!
//! Interning every name wastes hash-table and offset-table memory on singletons;
//! storing every name verbatim wastes 1 GiB on a whole disk. Instead, a compact
//! "seen once" Bloom filter admits a name to the dictionary only on its second
//! occurrence. First occurrences sit inline in leaf blocks (with zero offset
//! overhead) or in `dir_names` for directories; second and later occurrences
//! share a single dictionary entry referenced by a 2-byte (`0..65536`) or
//! 3-byte ID. The Bloom filter and lookup hash table are dropped as soon as the
//! tree finishes building.

use std::hash::{Hash as _, Hasher as _};

use rustc_hash::FxHasher;

use super::compact::ChunkedStrings;
use super::spill::{Buf, StrChunk};

/// Maximum repeated names kept in the dictionary.
///
/// On a 55.6M-node whole disk, ~1.29M names repeat; at 20 TB (~292M entries),
/// ~3–4M names repeat. Capping at 4M keeps dictionary IDs inside 3 bytes
/// (`< 1 << 24`), grows dynamically from 4 KiB so small scans pay nothing, and
/// drops the temporary lookup table (at most 32 MiB) in `seal()`.
const DICT_CAP: usize = 1 << 22;

/// Empty slot sentinel in the open-addressed table.
const EMPTY: u32 = u32::MAX;

/// Top bit of a `DirNameRef` distinguishes an inline directory name from a
/// dictionary ID.
const DIR_INLINE_BIT: u32 = 1 << 31;

/// How a leaf's name is represented after interning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LeafName {
    /// Repeated name in [`NameDict::dict`]; IDs `< 65536` pack into 2 bytes.
    Dict(u32),
    /// First occurrence (or dictionary full): store UTF-8 bytes inline in the
    /// leaf block.
    Inline,
}

/// How a directory's name is stored in a `DirSlot`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DirNameRef(pub(super) u32);

impl DirNameRef {
    const fn dict(id: u32) -> Self {
        Self(id)
    }

    const fn inline(loc: u32) -> Self {
        Self(DIR_INLINE_BIT | loc)
    }

    pub(super) const fn is_inline(self) -> bool {
        self.0 & DIR_INLINE_BIT != 0
    }

    pub(super) const fn payload(self) -> u32 {
        self.0 & !DIR_INLINE_BIT
    }
}

/// Temporary build-only state for deduplicating names; dropped in [`NameDict::seal`].
struct InternState {
    /// Two-probe Bloom filter recording names seen at least once. Starts small
    /// (4 KiB) for small trees and grows up to 8 MiB only on multi-million-node
    /// scans, keeping peak overhead proportional to tree size.
    seen_bits: Vec<u64>,
    seen_inserts: usize,
    /// Open-addressed hash table storing `dict_id`s (`EMPTY` = vacant).
    /// Always a power-of-two length, load factor <= 0.55.
    table: Vec<u32>,
}

impl InternState {
    fn new() -> Self {
        Self {
            // 4 KiB initial filter (32k bits): negligible for tests, fast to
            // cache-hit on small trees.
            seen_bits: vec![0; 512],
            seen_inserts: 0,
            table: vec![EMPTY; 1024],
        }
    }

    /// Test whether `hash` was already seen; if not, mark it seen and return
    /// `false`. Grows the filter cleanly up to 8 MiB (67M bits) before
    /// saturation degrades singleton filtering.
    fn mark_seen(&mut self, hash: u64) -> bool {
        // Grow up to 32 MiB (4M u64 words = 268M bits) when load exceeds
        // ~12% (~8 bits per distinct name, < 4% false-positive rate), covering
        // 30M+ distinct names on 20 TB drives while staying at 4–8 MiB on 1 TB
        // scans and 4 KiB on small trees. Doubling resets the filter once; any
        // repeated name seen again after a resize simply takes one more hit to
        // enter `dict`, which costs at most one inline copy of that name.
        const MAX_WORDS: usize = 1 << 22;
        let total_bits = (self.seen_bits.len() as u64) * 64;
        let mask = total_bits - 1;
        let b1 = (hash & mask) as usize;
        let b2 =
            ((hash.rotate_right(29) ^ 0x9E37_79B9_7F4A_7C15) & mask) as usize;
        let m1 = 1_u64 << (b1 & 63);
        let m2 = 1_u64 << (b2 & 63);
        let w1 = b1 >> 6;
        let w2 = b2 >> 6;
        let already =
            (self.seen_bits[w1] & m1) != 0 && (self.seen_bits[w2] & m2) != 0;
        if !already {
            self.seen_bits[w1] |= m1;
            self.seen_bits[w2] |= m2;
            self.seen_inserts += 1;
            if self.seen_bits.len() < MAX_WORDS
                && self.seen_inserts * 8 > self.seen_bits.len() * 64
            {
                let next_words = (self.seen_bits.len() * 4).min(MAX_WORDS);
                self.seen_bits = vec![0; next_words];
                self.seen_inserts = 0;
            }
        }
        already
    }
}

/// Hash a filename once (can be called off-lock on worker threads).
#[inline]
pub(super) fn hash_name(name: &str) -> u64 {
    let mut hasher = FxHasher::default();
    name.hash(&mut hasher);
    hasher.finish()
}

/// Repeated-name dictionary plus inline directory names.
pub(super) struct NameDict {
    /// Interned repeated strings, stored in 4 MiB chunks.
    strings: ChunkedStrings,
    /// Locator in `strings` for each dictionary ID `0..ids.len()`.
    ids: Buf<u32>,
    /// Inline (singleton) directory names. Separate from `strings` so a
    /// directory's `DirNameRef` stays 32 bits with bit 31 = 1.
    dir_inline: ChunkedStrings,
    /// `Some` while building, `None` after [`Self::seal`].
    intern: Option<InternState>,
}

impl Default for NameDict {
    fn default() -> Self {
        Self {
            strings: ChunkedStrings::default(),
            ids: Buf::default(),
            dir_inline: ChunkedStrings::default(),
            intern: Some(InternState::new()),
        }
    }
}

impl Clone for NameDict {
    fn clone(&self) -> Self {
        let (strings, (ids, dir_inline)) = rayon::join(
            || self.strings.clone(),
            || rayon::join(|| self.ids.par_clone(), || self.dir_inline.clone()),
        );
        Self {
            strings,
            ids,
            dir_inline,
            // A cloned finished tree stays sealed.
            intern: None,
        }
    }
}

impl NameDict {
    /// Intern a leaf name using its precomputed `hash`.
    ///
    /// Returns [`LeafName::Dict`] if the name is already in the dictionary or
    /// has been seen before (promoting it into the dictionary), or
    /// [`LeafName::Inline`] on its first appearance (or if the dictionary is
    /// full or sealed).
    pub(super) fn intern_leaf(&mut self, name: &str, hash: u64) -> LeafName {
        // Single-byte and empty names are already <= 2 bytes inline (1 byte
        // length + 0..1 byte payload), so keeping them inline saves dictionary
        // slots for longer repeated names.
        if name.len() <= 1 {
            return LeafName::Inline;
        }
        let Some(id) = self.lookup_or_promote(name, hash) else {
            return LeafName::Inline;
        };
        LeafName::Dict(id)
    }

    /// Store a directory's name, interning it if repeated and otherwise
    /// placing it in `dir_inline`.
    pub(super) fn intern_dir(&mut self, name: &str, hash: u64) -> DirNameRef {
        if let Some(id) = self.lookup_or_promote(name, hash) {
            return DirNameRef::dict(id);
        }
        // Try the 2 GiB inline directory-name arena first without leaking into
        // `dir_inline.overflow`; if full, fall back directly to `strings`/`ids`.
        if let Some(loc) = self.dir_inline.try_push_inline(name) {
            debug_assert_eq!(loc & DIR_INLINE_BIT, 0);
            DirNameRef::inline(loc)
        } else {
            let loc = self.strings.push(name);
            let id = u32::try_from(self.ids.len()).expect("dict id fits");
            self.ids.push(loc);
            DirNameRef::dict(id)
        }
    }

    fn lookup_or_promote(&mut self, name: &str, hash: u64) -> Option<u32> {
        let intern = self.intern.as_mut()?;
        let mask = intern.table.len() - 1;
        let mut slot = (hash as usize) & mask;
        loop {
            let entry = intern.table[slot];
            if entry == EMPTY {
                break;
            }
            if self.strings.get(self.ids[entry as usize]) == name {
                return Some(entry);
            }
            slot = (slot + 1) & mask;
        }
        if self.ids.len() >= DICT_CAP {
            return None;
        }
        if !intern.mark_seen(hash) {
            return None;
        }
        // Second+ occurrence: admit into the dictionary.
        let id = u32::try_from(self.ids.len()).expect("dict id fits in u32");
        let loc = self.strings.push(name);
        self.ids.push(loc);
        intern.table[slot] = id;
        // Rehash at ~55% load so probing stays 1-2 steps.
        if self.ids.len() * 10 > intern.table.len() * 5 {
            self.grow_table();
        }
        Some(id)
    }

    fn grow_table(&mut self) {
        let Some(intern) = self.intern.as_mut() else {
            return;
        };
        // `intern_dir` can append directly to `self.ids` when `dir_inline`
        // overflows without calling `grow_table`, so size the table from
        // `self.ids.len()` (at least 2x + 1, power-of-two) to guarantee <50%
        // load and prevent infinite probing.
        let min_len = self
            .ids
            .len()
            .saturating_mul(2)
            .saturating_add(1)
            .next_power_of_two();
        let new_len = intern.table.len().saturating_mul(2).max(min_len);
        let mask = new_len - 1;
        let mut new_table = vec![EMPTY; new_len];
        for (id, &loc) in self.ids.iter().enumerate() {
            let name = self.strings.get(loc);
            let mut slot = (hash_name(name) as usize) & mask;
            while new_table[slot] != EMPTY {
                slot = (slot + 1) & mask;
            }
            new_table[slot] = id as u32;
        }
        intern.table = new_table;
    }

    /// Look up an interned dictionary string by its ID.
    #[inline]
    pub(super) fn get_dict(&self, id: u32) -> &str {
        self.strings.get(self.ids[id as usize])
    }

    /// Look up a directory's name.
    #[inline]
    pub(super) fn get_dir(&self, name: DirNameRef) -> &str {
        if name.is_inline() {
            self.dir_inline.get(name.payload())
        } else {
            self.get_dict(name.payload())
        }
    }

    /// Drop build-only interning tables and trim active chunk slack.
    pub(super) fn seal(&mut self) {
        self.intern = None;
        if self.ids.capacity() - self.ids.len() > 16 * 1024 {
            self.ids.shrink_to_fit();
        }
        self.strings.seal();
        self.dir_inline.seal();
    }

    pub(super) const fn strings(&self) -> &ChunkedStrings {
        &self.strings
    }

    pub(super) const fn dir_inline(&self) -> &ChunkedStrings {
        &self.dir_inline
    }

    pub(super) const fn ids(&self) -> &Buf<u32> {
        &self.ids
    }

    pub(super) const fn from_parts(
        strings: ChunkedStrings,
        ids: Buf<u32>,
        dir_inline: ChunkedStrings,
    ) -> Self {
        Self {
            strings,
            ids,
            dir_inline,
            intern: None,
        }
    }

    pub(super) fn stage2_parts_mut(
        &mut self,
    ) -> (&mut [StrChunk], &mut [StrChunk], &mut Buf<u32>) {
        (
            self.strings.chunks_mut(),
            self.dir_inline.chunks_mut(),
            &mut self.ids,
        )
    }

    pub(super) fn spilled_bytes(&self) -> u64 {
        self.strings.spilled_bytes()
            + self.dir_inline.spilled_bytes()
            + self.ids.spilled_bytes()
    }

    pub(super) fn bytes(&self) -> (usize, usize) {
        let (s_used, s_cap) = self.strings.bytes();
        let (d_used, d_cap) = self.dir_inline.bytes();
        let ids_used = self.ids.len() * size_of::<u32>();
        let ids_cap = self.ids.capacity() * size_of::<u32>();
        let intern_cap = self.intern.as_ref().map_or(0, |st| {
            st.seen_bits.capacity() * size_of::<u64>()
                + st.table.capacity() * size_of::<u32>()
        });
        (
            s_used + d_used + ids_used,
            s_cap + d_cap + ids_cap + intern_cap,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn singletons_stay_inline_and_repeats_share_one_dict_id() {
        let mut dict = NameDict::default();
        // First occurrence stays inline.
        let h = hash_name("package.json");
        assert_eq!(dict.intern_leaf("package.json", h), LeafName::Inline);
        // Second occurrence enters dict; third gets the same ID.
        let second = dict.intern_leaf("package.json", h);
        let LeafName::Dict(id) = second else {
            panic!("expected repeated name to be interned");
        };
        assert_eq!(dict.intern_leaf("package.json", h), LeafName::Dict(id));
        assert_eq!(dict.get_dict(id), "package.json");

        // Single-byte names stay inline so they never spend a dict slot.
        let short = hash_name("a");
        assert_eq!(dict.intern_leaf("a", short), LeafName::Inline);
        assert_eq!(dict.intern_leaf("a", short), LeafName::Inline);

        // Directory names round-trip both inline and interned.
        let d1 = dict.intern_dir("unique-dir", hash_name("unique-dir"));
        let d2 = dict.intern_dir("package.json", h);
        assert_eq!(dict.get_dir(d1), "unique-dir");
        assert_eq!(dict.get_dir(d2), "package.json");

        dict.seal();
        assert_eq!(dict.get_dict(id), "package.json");
        assert_eq!(dict.get_dir(d1), "unique-dir");
        assert_eq!(dict.get_dir(d2), "package.json");
    }

    #[test]
    fn intern_dir_falls_back_to_dict_without_leaking_dir_inline_overflow() {
        use super::super::compact::{CHUNK_SIZE, MAX_CHUNKS};
        use super::super::spill::{ChunkStr, StrChunk};

        // Simulate `dir_inline` having reached `MAX_CHUNKS` (2 GiB) with its
        // last chunk full so the next singleton directory name cannot fit.
        let mut chunks: Vec<StrChunk> = (0..MAX_CHUNKS - 1)
            .map(|_| StrChunk::Ram(ChunkStr::from_string(String::new())))
            .collect();
        chunks
            .push(StrChunk::Ram(ChunkStr::from_string("x".repeat(CHUNK_SIZE))));
        let mut dict = NameDict {
            dir_inline: ChunkedStrings::from_parts(chunks, Vec::new()),
            ..NameDict::default()
        };

        let r = dict.intern_dir("overflow-dir", hash_name("overflow-dir"));
        assert_eq!(dict.get_dir(r), "overflow-dir");
        assert!(
            dict.dir_inline.overflow().is_empty(),
            "intern_dir must not leak unreachable copies into dir_inline.overflow"
        );
    }

    #[test]
    fn grow_table_resizes_past_dir_inline_overflow_burst() {
        use super::super::compact::{CHUNK_SIZE, MAX_CHUNKS};
        use super::super::spill::{ChunkStr, StrChunk};

        // Simulate `dir_inline` full at `MAX_CHUNKS` so `intern_dir` falls back
        // directly to `strings`/`ids`, growing `ids` past `intern.table.len()`.
        let mut chunks: Vec<StrChunk> = (0..MAX_CHUNKS - 1)
            .map(|_| StrChunk::Ram(ChunkStr::from_string(String::new())))
            .collect();
        chunks
            .push(StrChunk::Ram(ChunkStr::from_string("x".repeat(CHUNK_SIZE))));
        let mut dict = NameDict {
            dir_inline: ChunkedStrings::from_parts(chunks, Vec::new()),
            ..NameDict::default()
        };
        // Use a large Bloom filter (matching a multi-million-entry scan) so
        // singleton directory names do not false-positive and trigger early
        // table growth during the dir_inline overflow burst.
        dict.intern.as_mut().expect("unsealed").seen_bits = vec![0; 65_536];

        // Initial `intern.table.len()` is 1024; push 2,200 fallback dirs so
        // `ids.len() = 2200` exceeds `2 * table.len()` (pre-fix `grow_table`
        // only doubled to 2048 and spun forever trying to place the 2049th ID).
        let mut refs = Vec::with_capacity(2200);
        for i in 0..2200u32 {
            let name = format!("overflow-dir-{i:04}");
            refs.push((dict.intern_dir(&name, hash_name(&name)), name));
        }

        // Trigger `lookup_or_promote` -> `grow_table`.
        let h = hash_name("repeated-trigger");
        assert_eq!(dict.intern_leaf("repeated-trigger", h), LeafName::Inline);
        let promoted = dict.intern_leaf("repeated-trigger", h);
        assert!(matches!(promoted, LeafName::Dict(_)));

        let table_len = dict.intern.as_ref().expect("unsealed").table.len();
        assert!(
            table_len >= dict.ids.len() * 2,
            "grow_table must maintain <50% load after dir_inline fallback burst: table_len={table_len}, ids_len={}",
            dict.ids.len()
        );
        for (r, expected) in &refs {
            assert_eq!(dict.get_dir(*r), expected);
        }
    }
}
