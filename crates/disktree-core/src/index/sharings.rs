//! Compact tiered storage for directory [`Sharing`] summaries.
//!
//! A whole APFS disk keeps sharing figures on 4.35 million directories, which
//! at 72 bytes per [`Sharing`] struct costs ~300 MiB. Most directories beneath
//! a cloned tree are wholly shared (`ALL_SHARED`, stored in 2 bits on the
//! directory slot at 0 bytes), or mix plain files with wholly shared clones
//! (`SimpleSharing`, 8 bytes), or fit in 28-byte [`CompactSharing`]. Anything
//! wider falls back to the full 72-byte struct, so every field is lossless.

use super::compact::CompactBytes;
use super::spill::{Buf, SpillPod, write_zero_pad_pod};
use crate::sharing::{Estimate, Sharing};

/// Two-bit tier tag packed into the top bits of a [`SharingRef`].
const TAG_SHIFT: u32 = 30;
const INDEX_MASK: u32 = (1 << TAG_SHIFT) - 1;
pub(super) const SIMPLE: u32 = 1;
pub(super) const COMPACT: u32 = 2;
pub(super) const FULL: u32 = 3;

/// Reference to one entry in [`SharingTable`], or `NONE` (0).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SharingRef(u32);

const _: () = assert!(size_of::<SharingRef>() == 4);

// SAFETY: `SharingRef` wraps a single `u32` (4 bytes, zero padding).
#[allow(unsafe_code, reason = "SharingRef is 4 bytes with zero padding")]
unsafe impl SpillPod for SharingRef {
    fn write_all_initialized(
        slice: &[Self],
        file: &mut std::fs::File,
    ) -> std::io::Result<()> {
        // SAFETY: size assertion above guarantees zero padding.
        unsafe { write_zero_pad_pod(slice, file) }
    }
}

/// One `(dir_idx, SharingRef)` entry in a sparse directory sharing index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub(super) struct SparseSharingEntry {
    pub(super) dir_idx: u32,
    pub(super) sharing: SharingRef,
}

const _: () = assert!(size_of::<SparseSharingEntry>() == 8);

// SAFETY: `SparseSharingEntry` is `(u32, SharingRef)` = 8 bytes with zero padding.
#[allow(
    unsafe_code,
    reason = "SparseSharingEntry is 8 bytes with zero padding"
)]
unsafe impl SpillPod for SparseSharingEntry {
    fn write_all_initialized(
        slice: &[Self],
        file: &mut std::fs::File,
    ) -> std::io::Result<()> {
        // SAFETY: size assertion above guarantees zero padding.
        unsafe { write_zero_pad_pod(slice, file) }
    }
}

impl SharingRef {
    pub(super) const NONE: Self = Self(0);

    pub(super) const fn raw(self) -> u32 {
        self.0
    }

    pub(super) const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    fn new(tag: u32, index: usize) -> Self {
        let index = u32::try_from(index)
            .ok()
            .filter(|i| *i <= INDEX_MASK)
            .expect("fewer than one billion sharing records");
        Self((tag << TAG_SHIFT) | index)
    }

    pub(super) const fn is_none(self) -> bool {
        self.0 == 0
    }

    pub(super) const fn tag(self) -> u32 {
        self.0 >> TAG_SHIFT
    }

    pub(super) const fn index(self) -> usize {
        (self.0 & INDEX_MASK) as usize
    }
}

/// Directory containing a mix of plain files and wholly shared clones with no
/// internal duplicates, unknown private sizes, or partial estimates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SimpleSharing {
    pub(super) files: u32,
    pub(super) bytes: CompactBytes,
}

const _: () = assert!(size_of::<SimpleSharing>() == 8);

// SAFETY: `SimpleSharing` is two `u32`-layout fields (8 bytes, zero padding).
#[allow(unsafe_code, reason = "SimpleSharing is 8 bytes with zero padding")]
unsafe impl SpillPod for SimpleSharing {
    fn write_all_initialized(
        slice: &[Self],
        file: &mut std::fs::File,
    ) -> std::io::Result<()> {
        // SAFETY: size assertion above guarantees zero padding.
        unsafe { write_zero_pad_pod(slice, file) }
    }
}

/// General sharing record whose counters fit in 32 bits and byte totals fit
/// inline in [`CompactBytes`] (up to 4 TiB for 4 KiB-aligned sizes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CompactSharing {
    pub(super) files: u32,
    pub(super) bytes: CompactBytes,
    pub(super) private_bytes: CompactBytes,
    pub(super) duplicate_bytes: CompactBytes,
    pub(super) lower: CompactBytes,
    pub(super) upper: CompactBytes,
    /// Bits 0..3: `groups_truncated | (has_estimate << 1) | (partial << 2)`.
    /// Bits 3..32: `unknown_files` (up to 536M).
    pub(super) flags_and_unknown: u32,
}

const _: () = assert!(size_of::<CompactSharing>() == 28);

// SAFETY: `CompactSharing` is seven `u32`-layout fields (28 bytes, zero padding).
#[allow(unsafe_code, reason = "CompactSharing is 28 bytes with zero padding")]
unsafe impl SpillPod for CompactSharing {
    fn write_all_initialized(
        slice: &[Self],
        file: &mut std::fs::File,
    ) -> std::io::Result<()> {
        // SAFETY: size assertion above guarantees zero padding.
        unsafe { write_zero_pad_pod(slice, file) }
    }
}

const FLAG_TRUNCATED: u32 = 1 << 0;
const FLAG_HAS_ESTIMATE: u32 = 1 << 1;
const FLAG_PARTIAL: u32 = 1 << 2;
const UNKNOWN_SHIFT: u32 = 3;
const MAX_UNKNOWN: u64 = (1_u64 << (32 - UNKNOWN_SHIFT)) - 1;

/// Whether `sharing` is 100 % implied by a directory's own `(dir_files, dir_bytes)`
/// (every file beneath the directory is a wholly shared clone with no internal
/// duplicates, no unknown private sizes, and zero reclaimable lower/upper).
pub(super) fn is_all_shared(
    sharing: &Sharing,
    dir_files: u64,
    dir_bytes: u64,
) -> bool {
    sharing.files == dir_files
        && sharing.bytes == dir_bytes
        && sharing.private_bytes == 0
        && sharing.duplicate_bytes == 0
        && sharing.unknown_files == 0
        && !sharing.groups_truncated
        && sharing.estimate
            == Some(Estimate {
                lower: 0,
                upper: 0,
                partial: false,
            })
}

/// Reconstruct the [`Sharing`] implied by the `ALL_SHARED` inline mode.
pub(super) const fn all_shared_summary(
    dir_files: u64,
    dir_bytes: u64,
) -> Sharing {
    Sharing {
        files: dir_files,
        bytes: dir_bytes,
        private_bytes: 0,
        duplicate_bytes: 0,
        unknown_files: 0,
        groups_truncated: false,
        estimate: Some(Estimate {
            lower: 0,
            upper: 0,
            partial: false,
        }),
    }
}

enum Packed {
    Simple(SimpleSharing),
    Compact(CompactSharing),
    Full(Sharing),
}

impl Packed {
    fn of(sharing: Sharing, dir_bytes: u64) -> Self {
        let exact_plain = dir_bytes.checked_sub(sharing.bytes);
        if sharing.private_bytes == 0
            && sharing.duplicate_bytes == 0
            && sharing.unknown_files == 0
            && !sharing.groups_truncated
            && let Some(plain) = exact_plain
            && sharing.estimate
                == Some(Estimate {
                    lower: plain,
                    upper: plain,
                    partial: false,
                })
            && let Ok(files) = u32::try_from(sharing.files)
            && let Some(bytes) = CompactBytes::try_inline(sharing.bytes)
        {
            return Self::Simple(SimpleSharing { files, bytes });
        }
        if let Ok(files) = u32::try_from(sharing.files)
            && sharing.unknown_files <= MAX_UNKNOWN
            && let Some(bytes) = CompactBytes::try_inline(sharing.bytes)
            && let Some(private_bytes) =
                CompactBytes::try_inline(sharing.private_bytes)
            && let Some(duplicate_bytes) =
                CompactBytes::try_inline(sharing.duplicate_bytes)
        {
            let (has_est, est_lower, est_upper, partial) =
                match sharing.estimate {
                    Some(est) => (true, est.lower, est.upper, est.partial),
                    None => (false, 0, 0, false),
                };
            if let Some(lower) = CompactBytes::try_inline(est_lower)
                && let Some(upper) = CompactBytes::try_inline(est_upper)
            {
                let mut flags = (sharing.unknown_files as u32) << UNKNOWN_SHIFT;
                if sharing.groups_truncated {
                    flags |= FLAG_TRUNCATED;
                }
                if has_est {
                    flags |= FLAG_HAS_ESTIMATE;
                }
                if partial {
                    flags |= FLAG_PARTIAL;
                }
                return Self::Compact(CompactSharing {
                    files,
                    bytes,
                    private_bytes,
                    duplicate_bytes,
                    lower,
                    upper,
                    flags_and_unknown: flags,
                });
            }
        }
        Self::Full(sharing)
    }
}

/// Tiered side tables holding non-`ALL_SHARED` directory [`Sharing`] figures.
#[derive(Default)]
pub(super) struct SharingTable {
    simple: Buf<SimpleSharing>,
    compact: Buf<CompactSharing>,
    full: Vec<Sharing>,
}

impl Clone for SharingTable {
    fn clone(&self) -> Self {
        let ((simple, compact), full) = rayon::join(
            || {
                rayon::join(
                    || self.simple.par_clone(),
                    || self.compact.par_clone(),
                )
            },
            || super::copied(&self.full),
        );
        Self {
            simple,
            compact,
            full,
        }
    }
}

impl SharingTable {
    pub(super) fn push(
        &mut self,
        sharing: Sharing,
        dir_bytes: u64,
    ) -> SharingRef {
        match Packed::of(sharing, dir_bytes) {
            Packed::Simple(rec) => {
                let idx = self.simple.len();
                self.simple.push(rec);
                SharingRef::new(SIMPLE, idx)
            }
            Packed::Compact(rec) => {
                let idx = self.compact.len();
                self.compact.push(rec);
                SharingRef::new(COMPACT, idx)
            }
            Packed::Full(rec) => {
                let idx = self.full.len();
                self.full.push(rec);
                SharingRef::new(FULL, idx)
            }
        }
    }

    /// Replace an existing record in place when the new value uses the same
    /// tier, so re-running `aggregate` does not grow the tables.
    pub(super) fn replace(
        &mut self,
        existing: SharingRef,
        sharing: Sharing,
        dir_bytes: u64,
    ) -> SharingRef {
        let packed = Packed::of(sharing, dir_bytes);
        match (existing.tag(), packed) {
            (SIMPLE, Packed::Simple(rec)) => {
                self.simple.make_mut_slice()[existing.index()] = rec;
                existing
            }
            (COMPACT, Packed::Compact(rec)) => {
                self.compact.make_mut_slice()[existing.index()] = rec;
                existing
            }
            (FULL, Packed::Full(rec)) => {
                self.full[existing.index()] = rec;
                existing
            }
            (_, Packed::Simple(rec)) => {
                let idx = self.simple.len();
                self.simple.push(rec);
                SharingRef::new(SIMPLE, idx)
            }
            (_, Packed::Compact(rec)) => {
                let idx = self.compact.len();
                self.compact.push(rec);
                SharingRef::new(COMPACT, idx)
            }
            (_, Packed::Full(rec)) => {
                let idx = self.full.len();
                self.full.push(rec);
                SharingRef::new(FULL, idx)
            }
        }
    }

    pub(super) fn get(&self, r: SharingRef, dir_bytes: u64) -> Option<Sharing> {
        match r.tag() {
            SIMPLE => {
                let SimpleSharing { files, bytes } = self.simple[r.index()];
                let bytes = bytes.decode(&[]);
                let plain = dir_bytes.saturating_sub(bytes);
                Some(Sharing {
                    files: u64::from(files),
                    bytes,
                    private_bytes: 0,
                    duplicate_bytes: 0,
                    unknown_files: 0,
                    groups_truncated: false,
                    estimate: Some(Estimate {
                        lower: plain,
                        upper: plain,
                        partial: false,
                    }),
                })
            }
            COMPACT => {
                let CompactSharing {
                    files,
                    bytes,
                    private_bytes,
                    duplicate_bytes,
                    lower,
                    upper,
                    flags_and_unknown,
                } = self.compact[r.index()];
                let has_est = flags_and_unknown & FLAG_HAS_ESTIMATE != 0;
                Some(Sharing {
                    files: u64::from(files),
                    bytes: bytes.decode(&[]),
                    private_bytes: private_bytes.decode(&[]),
                    duplicate_bytes: duplicate_bytes.decode(&[]),
                    unknown_files: u64::from(
                        flags_and_unknown >> UNKNOWN_SHIFT,
                    ),
                    groups_truncated: flags_and_unknown & FLAG_TRUNCATED != 0,
                    estimate: has_est.then(|| Estimate {
                        lower: lower.decode(&[]),
                        upper: upper.decode(&[]),
                        partial: flags_and_unknown & FLAG_PARTIAL != 0,
                    }),
                })
            }
            FULL => Some(self.full[r.index()]),
            _ => None,
        }
    }

    pub(super) fn simple(&self) -> &[SimpleSharing] {
        &self.simple
    }

    pub(super) fn compact(&self) -> &[CompactSharing] {
        &self.compact
    }

    pub(super) fn full(&self) -> &[Sharing] {
        &self.full
    }

    pub(super) fn from_parts(
        simple: Vec<SimpleSharing>,
        compact: Vec<CompactSharing>,
        full: Vec<Sharing>,
    ) -> Self {
        Self {
            simple: Buf::from(simple),
            compact: Buf::from(compact),
            full,
        }
    }

    pub(super) const fn stage2_parts_mut(
        &mut self,
    ) -> (&mut Buf<SimpleSharing>, &mut Buf<CompactSharing>) {
        (&mut self.simple, &mut self.compact)
    }

    pub(super) fn spilled_bytes(&self) -> u64 {
        self.simple.spilled_bytes() + self.compact.spilled_bytes()
    }

    pub(super) fn len(&self) -> usize {
        self.simple.len() + self.compact.len() + self.full.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn bytes(&self) -> (usize, usize) {
        (
            self.simple.len() * size_of::<SimpleSharing>()
                + self.compact.len() * size_of::<CompactSharing>()
                + self.full.len() * size_of::<Sharing>(),
            self.simple.capacity() * size_of::<SimpleSharing>()
                + self.compact.capacity() * size_of::<CompactSharing>()
                + self.full.capacity() * size_of::<Sharing>(),
        )
    }

    pub(super) fn shrink(&mut self) {
        if self.simple.capacity() - self.simple.len() > 16 * 1024 {
            self.simple.shrink_to_fit();
        }
        if self.compact.capacity() - self.compact.len() > 16 * 1024 {
            self.compact.shrink_to_fit();
        }
        if self.full.capacity() - self.full.len() > 1024 {
            self.full.shrink_to_fit();
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn sharing_records_stay_small() {
        assert_eq!(size_of::<SimpleSharing>(), 8);
        assert_eq!(size_of::<CompactSharing>(), 28);
        assert_eq!(size_of::<Sharing>(), 72);
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn sharing_table_round_trips_every_sharing(
            dir_bytes in any::<u64>(),
            files in any::<u64>(),
            bytes in any::<u64>(),
            private_bytes in any::<u64>(),
            duplicate_bytes in any::<u64>(),
            unknown_files in any::<u64>(),
            groups_truncated in any::<bool>(),
            estimate in prop::option::of((any::<u64>(), any::<u64>(), any::<bool>())),
        ) {
            let sharing = Sharing {
                files,
                bytes,
                private_bytes,
                duplicate_bytes,
                unknown_files,
                groups_truncated,
                estimate: estimate.map(|(lower, upper, partial)| Estimate {
                    lower,
                    upper,
                    partial,
                }),
            };
            let mut table = SharingTable::default();
            let r = table.push(sharing, dir_bytes);
            prop_assert_eq!(table.get(r, dir_bytes), Some(sharing));
            let r2 = table.replace(r, sharing, dir_bytes);
            prop_assert_eq!(r2, r);
            prop_assert_eq!(table.get(r2, dir_bytes), Some(sharing));
        }
    }
}
