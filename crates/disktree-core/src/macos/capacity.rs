//! Native presentation counters, never inputs to removal measurements.

use std::collections::BTreeMap;
use std::ffi::{CString, OsString, c_char, c_int, c_void};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::space::{MACOS_DATA_VOLUME, NativeSpace};

use super::AttrList;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFURLVolumeAvailableCapacityForImportantUsageKey: *const c_void;
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: *const c_void,
        bytes: *const u8,
        length: isize,
        directory: u8,
    ) -> *const c_void;
    fn CFURLCopyResourcePropertyForKey(
        url: *const c_void,
        key: *const c_void,
        value: *mut *const c_void,
        error: *mut *const c_void,
    ) -> u8;
    fn CFGetTypeID(value: *const c_void) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(
        number: *const c_void,
        kind: isize,
        value: *mut c_void,
    ) -> u8;
    fn CFRelease(value: *const c_void);
}

unsafe extern "C" {
    fn getattrlist(
        path: *const c_char,
        attributes: *mut AttrList,
        buffer: *mut c_void,
        length: usize,
        options: u64,
    ) -> c_int;
}

struct OwnedCf(*const c_void);

impl Drop for OwnedCf {
    fn drop(&mut self) {
        // SAFETY: constructed only for a non-null Create/Copy result; this
        // owner releases exactly the retained reference returned by CF.
        unsafe { CFRelease(self.0) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProbeSample {
    /// Raw free blocks observed on the volume alongside the native query.
    raw_available: u64,
    /// Native macOS important-usage available capacity, always `>= raw_available`.
    available: u64,
}

trait CapacityProbe {
    fn important_available(
        &mut self,
        volume: &MountedVolume,
    ) -> Option<ProbeSample>;
}

struct SystemProbe {
    raw_before: u64,
}

impl CapacityProbe for SystemProbe {
    fn important_available(
        &mut self,
        volume: &MountedVolume,
    ) -> Option<ProbeSample> {
        let available = query_important_available(&volume.root)?;
        // Discard only if the mount was replaced while CoreFoundation was
        // measuring. Ordinary background writes on a live disk move `statvfs`
        // by a few blocks during the XPC call; anchor the sample to the
        // post-query raw reading rather than discarding a valid estimate.
        if volume_uuid(&volume.root) != Some(volume.uuid) {
            return None;
        }
        let raw_after = crate::space::space_info(&volume.root).ok()?;
        validate_probe(
            self.raw_before,
            raw_after.available,
            raw_after.total,
            available,
        )
    }
}

/// Validate a native macOS important-usage reading taken while raw free blocks
/// moved from `raw_before` to `raw_after`.
///
/// macOS can return `0` in a restricted process while raw free blocks are
/// positive; reject readings below both raw observations or above capacity.
/// If a zero-purgeable volume frees blocks between the native query and
/// `raw_after`, clamp up to `raw_after` so `raw_available <= available <= total`
/// always holds.
fn validate_probe(
    raw_before: u64,
    raw_after: u64,
    total: u64,
    reported: u64,
) -> Option<ProbeSample> {
    if raw_after > total
        || reported > total
        || reported < raw_before.min(raw_after)
    {
        return None;
    }
    Some(ProbeSample {
        raw_available: raw_after,
        available: reported.max(raw_after).min(total),
    })
}

/// Reconcile a fresh raw free-space reading (`raw_now`, `total`) with a cached
/// macOS important-usage probe (`sample`).
///
/// - Always stays within `raw_now..=total` (for `raw_now <= total`).
/// - When raw free blocks grow (`raw_now > sample.raw_available`), macOS may
///   have purged bytes already counted in `sample.available`, so never add
///   the cached purgeable delta a second time.
/// - When raw free blocks shrink (`raw_now < sample.raw_available`), shift the
///   estimate down by the same delta instead of hiding purgeable capacity on
///   routine background disk writes.
fn reconcile(raw_now: u64, total: u64, sample: ProbeSample) -> u64 {
    if raw_now >= total {
        return total;
    }
    let purgeable = sample.available.saturating_sub(sample.raw_available);
    let projected = if raw_now >= sample.raw_available {
        sample.available.max(raw_now)
    } else {
        raw_now.saturating_add(purgeable)
    };
    projected.clamp(raw_now, total)
}

fn reconcile_within_total(
    raw_now: u64,
    total: u64,
    sample: ProbeSample,
) -> Option<u64> {
    if raw_now > total {
        return None;
    }
    let purgeable = sample.available.saturating_sub(sample.raw_available);
    let projected = if raw_now >= sample.raw_available {
        sample.available.max(raw_now)
    } else {
        raw_now.saturating_add(purgeable)
    };
    (projected <= total).then_some(projected)
}

/// Outcome of a Finder reclaimable-available query on macOS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReclaimableAvailable {
    /// Fresh measurement from macOS `CacheDelete`.
    Fresh(u64),
    /// Cooldown cache hit carried forward from an earlier `CacheDelete`
    /// probe; callers that track their own cumulative writes clamp against
    /// bytes written since the last fresh sample.
    Cached(u64),
}

enum SampleFreshness {
    Fresh(ProbeSample),
    Cached(ProbeSample),
}

impl SampleFreshness {
    const fn sample(self) -> ProbeSample {
        match self {
            Self::Fresh(sample) | Self::Cached(sample) => sample,
        }
    }
}

// CoreFoundation's important-usage key goes through CacheDelete on macOS
// 27. A miss can write roughly 120 persisted log lines. Include failed
// lookups in the same budget so an unavailable estimate cannot spin.
const REFRESH_INTERVAL: Duration = Duration::from_mins(1);

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct MountedVolume {
    root: PathBuf,
    uuid: [u8; 16],
}

#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    probe: Option<ProbeSample>,
}

enum Entry {
    InFlight {
        generation: u64,
        previous: Option<ProbeSample>,
    },
    Ready(Sample),
}

struct SamplerState {
    next_generation: u64,
    entries: BTreeMap<MountedVolume, Entry>,
}

struct CapacitySampler {
    samples: Mutex<SamplerState>,
}

impl CapacitySampler {
    const fn new() -> Self {
        Self {
            samples: Mutex::new(SamplerState {
                next_generation: 0,
                entries: BTreeMap::new(),
            }),
        }
    }

    fn sample_probe(
        &self,
        volume: MountedVolume,
        total: u64,
        refresh: bool,
        clock: impl Fn() -> Instant,
        probe: &mut impl CapacityProbe,
    ) -> Option<SampleFreshness> {
        let generation = {
            let mut state = self.samples.lock().ok()?;
            let now = clock();
            let previous = match state.entries.get(&volume) {
                Some(Entry::InFlight { previous, .. }) => {
                    return previous.map(SampleFreshness::Cached);
                }
                Some(Entry::Ready(sample))
                    if now.duration_since(sample.at) < REFRESH_INTERVAL =>
                {
                    return sample.probe.map(SampleFreshness::Cached);
                }
                Some(Entry::Ready(sample)) => sample.probe,
                None => None,
            };
            if !refresh {
                return None;
            }
            state.entries.retain(|_, entry| match entry {
                Entry::InFlight { .. } => true,
                Entry::Ready(sample) => {
                    now.duration_since(sample.at) < REFRESH_INTERVAL
                }
            });
            state.next_generation = state.next_generation.wrapping_add(1);
            let generation = state.next_generation;
            // Keep the reservation for the entire call without blocking
            // readers or refreshes of other volumes.
            state.entries.insert(
                volume.clone(),
                Entry::InFlight {
                    generation,
                    previous,
                },
            );
            generation
        };
        let probed = probe.important_available(&volume).filter(|sample| {
            sample.available >= sample.raw_available
                && sample.available <= total
        });
        let mut state = self.samples.lock().ok()?;
        let still_current = matches!(
            state.entries.get(&volume),
            Some(Entry::InFlight {
                generation: active,
                ..
            }) if *active == generation
        );
        if !still_current {
            // An explicit invalidation (and possibly a newer probe) superseded
            // this in-flight query; discard the stale result rather than
            // committing it for 60 seconds or clobbering a fresher entry.
            return None;
        }
        state.entries.insert(
            volume,
            Entry::Ready(Sample {
                at: clock(),
                probe: probed,
            }),
        );
        drop(state);
        probed.map(SampleFreshness::Fresh)
    }

    fn available(
        &self,
        volume: MountedVolume,
        raw_available: u64,
        total: u64,
        refresh: bool,
        clock: impl Fn() -> Instant,
        probe: &mut impl CapacityProbe,
    ) -> Option<u64> {
        self.sample_probe(volume, total, refresh, clock, probe)
            .map(|hit| reconcile(raw_available, total, hit.sample()))
    }

    fn reclaimable(
        &self,
        volume: MountedVolume,
        total: u64,
        raw_available: u64,
        clock: impl Fn() -> Instant,
        probe: &mut impl CapacityProbe,
    ) -> Option<ReclaimableAvailable> {
        self.sample_probe(volume, total, true, clock, probe)
            .and_then(|hit| match hit {
                SampleFreshness::Fresh(sample) => {
                    reconcile_within_total(raw_available, total, sample)
                        .map(ReclaimableAvailable::Fresh)
                }
                SampleFreshness::Cached(sample) => {
                    reconcile_within_total(raw_available, total, sample)
                        .map(ReclaimableAvailable::Cached)
                }
            })
    }

    fn invalidate(&self, volume: &MountedVolume) {
        if let Ok(mut state) = self.samples.lock() {
            state.entries.remove(volume);
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn seed(&self, volume: MountedVolume, probe: ProbeSample) -> bool {
        self.samples.lock().is_ok_and(|mut state| {
            state.entries.insert(
                volume,
                Entry::Ready(Sample {
                    at: Instant::now(),
                    probe: Some(probe),
                }),
            );
            true
        })
    }
}

/// What a test build has in place of `CacheDelete`.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        CAPACITY, MountedVolume, capacity_probe_root, mount_root,
        validate_probe, volume_uuid,
    };

    /// Queries that reached CoreFoundation, and so `CacheDelete`.
    pub(super) static SYSTEM_QUERIES: AtomicUsize = AtomicUsize::new(0);

    /// Always: a test build answers as macOS without an estimate does. A
    /// function rather than a constant, so the real query beside it still
    /// compiles and counts, and a test sees any path that reaches it.
    pub(super) const fn answer_locally() -> bool {
        true
    }

    /// Purgeable-space queries this process sent to `CacheDelete`.
    pub fn system_queries() -> usize {
        SYSTEM_QUERIES.load(Ordering::Relaxed)
    }

    /// Cache `purgeable` bytes above raw free space for `path`'s volume.
    ///
    /// The entry is what a fresh `CacheDelete` answer leaves. False when the
    /// volume has no identity to cache under, or the figure cannot fit.
    pub fn seed_estimate(path: &Path, purgeable: u64) -> bool {
        let Some(root) = mount_root(path) else {
            return false;
        };
        let root = capacity_probe_root(&root);
        let Some(uuid) = volume_uuid(&root) else {
            return false;
        };
        let Ok(raw) = crate::space::space_info(&root) else {
            return false;
        };
        let reported = raw.available.saturating_add(purgeable);
        validate_probe(raw.available, raw.available, raw.total, reported)
            .is_some_and(|probe| {
                CAPACITY.seed(MountedVolume { root, uuid }, probe)
            })
    }
}

static CAPACITY: CapacitySampler = CapacitySampler::new();

/// The volume's important-usage capacity, which CoreFoundation gets from
/// `CacheDelete`. A test build never asks: each query writes about 120 log
/// lines, and its answer lands in a cache every test in the process reads.
fn query_important_available(path: &Path) -> Option<u64> {
    #[cfg(any(test, feature = "test-support"))]
    if test_support::answer_locally() {
        return None;
    }
    read_important_available(path)
}

fn read_important_available(path: &Path) -> Option<u64> {
    #[cfg(any(test, feature = "test-support"))]
    test_support::SYSTEM_QUERIES
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let bytes = path.as_os_str().as_bytes();
    let length = isize::try_from(bytes.len()).ok()?;
    // SAFETY: CF copies the borrowed filesystem bytes. The default
    // allocator and directory flag are valid; null is handled below.
    let url = unsafe {
        CFURLCreateFromFileSystemRepresentation(
            std::ptr::null(),
            bytes.as_ptr(),
            length,
            1,
        )
    };
    if url.is_null() {
        return None;
    }
    let url = OwnedCf(url);
    let mut value = std::ptr::null();
    // SAFETY: url is retained, the key is a system-owned CFString, and
    // value is writable. A null error pointer declines an error object.
    let copied = unsafe {
        CFURLCopyResourcePropertyForKey(
            url.0,
            kCFURLVolumeAvailableCapacityForImportantUsageKey,
            &raw mut value,
            std::ptr::null_mut(),
        )
    };
    if value.is_null() {
        return None;
    }
    let value = OwnedCf(value);
    // SAFETY: value is a retained CF object. Check its runtime type before
    // asking for the signed 64-bit CFNumber representation (type code 4).
    let mut bytes = 0_i64;
    let valid = unsafe {
        copied != 0
            && CFGetTypeID(value.0) == CFNumberGetTypeID()
            && CFNumberGetValue(value.0, 4, (&raw mut bytes).cast()) != 0
    };
    valid.then(|| u64::try_from(bytes).ok()).flatten()
}

fn mount_root(path: &Path) -> Option<PathBuf> {
    let stat = rustix::fs::statfs(path).ok()?;
    let root = mount_field(&stat.f_mntonname);
    (!root.is_empty()).then(|| PathBuf::from(root))
}

fn mount_field(field: &[c_char]) -> OsString {
    OsString::from_vec(
        field
            .iter()
            .take_while(|&&byte| byte != 0)
            .map(|&byte| byte as u8)
            .collect(),
    )
}

pub(super) fn volume_used(path: &Path) -> Option<u64> {
    // SPACEUSED is volume allocation, excluding the shared free pool.
    let buffer = volume_attribute::<12>(path, 0x0080_0000)?;
    Some(u64::from_ne_bytes(buffer[4..].try_into().ok()?))
}

fn volume_uuid(path: &Path) -> Option<[u8; 16]> {
    // ATTR_VOL_UUID identifies the filesystem across changes in device
    // numbers. A zero UUID does not identify a volume.
    let buffer = volume_attribute::<20>(path, 0x0004_0000)?;
    let uuid = buffer[4..].try_into().ok()?;
    (uuid != [0; 16]).then_some(uuid)
}

fn volume_attribute<const N: usize>(
    path: &Path,
    attribute: u32,
) -> Option<[u8; N]> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut attrs = AttrList {
        bitmapcount: 5,
        reserved: 0,
        commonattr: 0,
        // ATTR_VOL_INFO is required when asking for any volume attribute.
        volattr: 0x8000_0000 | attribute,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut buffer = [0_u8; N];
    // SAFETY: path is NUL-terminated, the attribute list has the Darwin ABI,
    // and buffer.len() is the exact size of the writable byte buffer.
    let result = unsafe {
        getattrlist(
            path.as_ptr(),
            &raw mut attrs,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            0,
        )
    };
    if result != 0
        || u32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?) as usize != N
    {
        return None;
    }
    Some(buffer)
}

/// Normalize `/` to `/System/Volumes/Data` when the startup volume group's
/// writable Data volume is mounted there. Both share one APFS container pool;
/// probing the writable Data mount avoids read-only sealed-snapshot quirks and
/// shares one `CacheDelete` budget entry between `/` and paths under Data.
fn capacity_probe_root(root: &Path) -> PathBuf {
    if root == Path::new("/")
        && mount_root(Path::new(MACOS_DATA_VOLUME))
            .is_some_and(|mounted| mounted == Path::new(MACOS_DATA_VOLUME))
    {
        PathBuf::from(MACOS_DATA_VOLUME)
    } else {
        root.to_path_buf()
    }
}

pub fn invalidate_cache(path: &Path) {
    let Some(root) = mount_root(path) else {
        return;
    };
    let probe_root = capacity_probe_root(&root);
    let Some(uuid) = volume_uuid(&probe_root) else {
        return;
    };
    CAPACITY.invalidate(&MountedVolume {
        root: probe_root,
        uuid,
    });
}

/// Finder's available capacity for a volume (including purgeable space),
/// sharing the per-volume 1-minute `CacheDelete` refresh budget with
/// [`presentation`].
pub fn reclaimable_available(
    path: &Path,
    total: u64,
    raw_available: u64,
) -> Option<ReclaimableAvailable> {
    let root = mount_root(path)?;
    let probe_root = capacity_probe_root(&root);
    let uuid = volume_uuid(&probe_root)?;
    CAPACITY.reclaimable(
        MountedVolume {
            root: probe_root,
            uuid,
        },
        total,
        raw_available,
        Instant::now,
        &mut SystemProbe {
            raw_before: raw_available,
        },
    )
}

pub fn presentation(
    path: &Path,
    total: u64,
    raw_available: u64,
    refresh: bool,
) -> Option<NativeSpace> {
    let root = mount_root(path)?;
    let used =
        if root == Path::new("/") || root == Path::new(MACOS_DATA_VOLUME) {
            // Finder presents the startup System/Data volume group. Preboot,
            // Recovery and VM also consume shared capacity, but not this figure.
            volume_used(Path::new("/"))
                .zip(volume_used(Path::new(MACOS_DATA_VOLUME)))
                .and_then(|(system, data)| system.checked_add(data))
        } else {
            volume_used(&root)
        }
        .filter(|used| *used <= total);
    let probe_root = capacity_probe_root(&root);
    // This API already includes purgeable space. Zero while raw free is
    // positive (as in a restricted process) is unavailable, not a measurement.
    let available = volume_uuid(&probe_root)
        .and_then(|uuid| {
            CAPACITY.available(
                MountedVolume {
                    root: probe_root,
                    uuid,
                },
                raw_available,
                total,
                refresh,
                Instant::now,
                &mut SystemProbe {
                    raw_before: raw_available,
                },
            )
        })
        .filter(|available| *available >= raw_available && *available <= total);
    (used.is_some() || available.is_some())
        .then_some(NativeSpace { used, available })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::strategy::Strategy as _;
    use std::process::Command;

    // One logging backend call is approximately 120 lines on macOS 27.
    const CALLS_PER_VOLUME_REFRESH: usize = 1;
    const CALLS_PER_CACHED_SAMPLE: usize = 0;

    struct CountingProbe {
        calls: usize,
        result: Option<ProbeSample>,
    }

    impl CapacityProbe for CountingProbe {
        fn important_available(
            &mut self,
            _: &MountedVolume,
        ) -> Option<ProbeSample> {
            self.calls += 1;
            self.result
        }
    }

    const fn sample(raw_available: u64, available: u64) -> ProbeSample {
        ProbeSample {
            raw_available,
            available,
        }
    }

    fn fixture(id: u8) -> MountedVolume {
        MountedVolume {
            root: PathBuf::from("/Volumes/Fixture"),
            uuid: [id; 16],
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Action {
        /// Background non-purgeable writes consume `bytes` of raw free blocks.
        Write(u64),
        /// Background non-purgeable delete frees `bytes` of raw free blocks.
        Free(u64),
        /// macOS purges `bytes` of purgeable data into raw free blocks.
        Purge(u64),
        /// Poll the live meter after `elapsed_ms`.
        Tick { elapsed_ms: u64, refresh: bool },
        /// Explicit removal completed; invalidate cached purgeable estimate.
        Invalidate,
    }

    fn action_strategy() -> impl proptest::strategy::Strategy<Value = Action> {
        proptest::prop_oneof![
            (1_u64..=50_000).prop_map(Action::Write),
            (1_u64..=50_000).prop_map(Action::Free),
            (1_u64..=50_000).prop_map(Action::Purge),
            (0_u64..=75_000, proptest::bool::ANY).prop_map(
                |(elapsed_ms, refresh)| Action::Tick {
                    elapsed_ms,
                    refresh,
                }
            ),
            proptest::strategy::Just(Action::Invalidate),
        ]
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        #[test]
        fn refreshes_within_a_minute_share_one_probe_and_reconcile_drift(
            offsets in proptest::collection::vec(1..60_000_u64, 1..100),
            raw in 1_u64..100,
            changed in 0_u64..200,
            purgeable in proptest::option::of(0_u64..100),
        ) {
            let total = 300_u64;
            let sampler = CapacitySampler::new();
            let probe_sample =
                purgeable.map(|purgeable| ProbeSample {
                    raw_available: raw,
                    available: raw + purgeable,
                });
            let mut probe = CountingProbe {
                calls: 0,
                result: probe_sample,
            };
            let start = Instant::now();
            let mut read = |bytes, now| {
                sampler.available(
                    fixture(1),
                    bytes,
                    total,
                    true,
                    || now,
                    &mut probe,
                )
            };
            proptest::prop_assert_eq!(
                read(raw, start),
                probe_sample.map(|sample| sample.available)
            );
            for offset in offsets {
                let now = start + Duration::from_millis(offset);
                let expected = probe_sample
                    .map(|sample| reconcile(changed, total, sample));
                proptest::prop_assert_eq!(read(changed, now), expected);
                proptest::prop_assert_eq!(
                    read(raw, now),
                    probe_sample.map(|sample| sample.available)
                );
            }
            proptest::prop_assert_eq!(probe.calls, CALLS_PER_VOLUME_REFRESH);
        }

        #[test]
        fn sampler_model_preserves_bounds_budget_and_non_double_counting(
            initial_raw in 0_u64..200_000,
            initial_purgeable in 0_u64..200_000,
            initial_retained in 0_u64..200_000,
            actions in proptest::collection::vec(action_strategy(), 1..40),
        ) {
            struct LiveOracleProbe {
                calls: usize,
                raw: u64,
                purgeable: u64,
                total: u64,
            }
            impl CapacityProbe for LiveOracleProbe {
                fn important_available(
                    &mut self,
                    _: &MountedVolume,
                ) -> Option<ProbeSample> {
                    self.calls += 1;
                    let reported =
                        self.raw.saturating_add(self.purgeable).min(self.total);
                    validate_probe(self.raw, self.raw, self.total, reported)
                }
            }

            let total = initial_raw + initial_purgeable + initial_retained;
            let sampler = CapacitySampler::new();
            let mut probe = LiveOracleProbe {
                calls: 0,
                raw: initial_raw,
                purgeable: initial_purgeable,
                total,
            };
            let start = Instant::now();
            let mut now = start;
            let mut last_probe_at: Option<Instant> = None;
            let mut last_probe: Option<ProbeSample> = None;
            let mut expected_calls = 0_usize;

            for action in actions {
                match action {
                    Action::Write(bytes) => {
                        probe.raw = probe.raw.saturating_sub(bytes);
                    }
                    Action::Free(bytes) => {
                        let used = total.saturating_sub(probe.raw);
                        let non_purgeable = used.saturating_sub(probe.purgeable);
                        let freed = bytes.min(non_purgeable);
                        probe.raw = probe.raw.saturating_add(freed).min(total);
                    }
                    Action::Purge(bytes) => {
                        let purged = bytes.min(probe.purgeable);
                        probe.purgeable -= purged;
                        probe.raw = probe.raw.saturating_add(purged).min(total);
                    }
                    Action::Invalidate => {
                        sampler.invalidate(&fixture(1));
                        last_probe_at = None;
                        last_probe = None;
                    }
                    Action::Tick { elapsed_ms, refresh } => {
                        now += Duration::from_millis(elapsed_ms);
                        let fresh = last_probe_at.is_some_and(|at| {
                            now.duration_since(at) < REFRESH_INTERVAL
                        });
                        let result = sampler.available(
                            fixture(1),
                            probe.raw,
                            total,
                            refresh,
                            || now,
                            &mut probe,
                        );
                        if fresh {
                            let sample =
                                last_probe.expect("fresh model has a sample");
                            let expected =
                                reconcile(probe.raw, total, sample);
                            proptest::prop_assert_eq!(result, Some(expected));
                            // Reconciled estimate stays in [raw, total] and
                            // never inflates purgeable above what macOS said.
                            proptest::prop_assert!(expected >= probe.raw);
                            proptest::prop_assert!(expected <= total);
                            let sampled_purge = sample
                                .available
                                .saturating_sub(sample.raw_available);
                            proptest::prop_assert!(
                                expected - probe.raw <= sampled_purge
                            );
                        } else if refresh {
                            expected_calls += 1;
                            let sample = ProbeSample {
                                raw_available: probe.raw,
                                available: probe
                                    .raw
                                    .saturating_add(probe.purgeable)
                                    .min(total),
                            };
                            last_probe_at = Some(now);
                            last_probe = Some(sample);
                            proptest::prop_assert_eq!(
                                result,
                                Some(sample.available)
                            );
                        } else {
                            proptest::prop_assert_eq!(result, None);
                        }
                        proptest::prop_assert_eq!(probe.calls, expected_calls);
                    }
                }
            }
        }

        #[test]
        fn validate_probe_handles_concurrent_drift_and_rejects_impossibles(
            total in 1_u64..1_000_000,
            raw_before in 0_u64..1_000_000,
            raw_after in 0_u64..1_000_000,
            reported in 0_u64..1_200_000,
        ) {
            let raw_before = raw_before.min(total);
            let raw_after = raw_after.min(total);
            let result = validate_probe(raw_before, raw_after, total, reported);
            if reported > total || reported < raw_before.min(raw_after) {
                proptest::prop_assert_eq!(result, None);
            } else {
                let sample = result.expect("valid probe");
                proptest::prop_assert_eq!(sample.raw_available, raw_after);
                proptest::prop_assert!(sample.available >= raw_after);
                proptest::prop_assert!(sample.available <= total);
            }
        }
    }

    #[test]
    fn four_kib_write_after_probe_keeps_reconciled_available() {
        let sampler = CapacitySampler::new();
        let raw0 = 36_058_812_416_u64;
        let total = 1_995_165_736_960_u64;
        let mut probe = CountingProbe {
            calls: 0,
            result: Some(sample(raw0, 154_842_200_027)),
        };
        let start = Instant::now();
        assert_eq!(
            sampler.available(
                fixture(1),
                raw0,
                total,
                true,
                || start,
                &mut probe
            ),
            Some(154_842_200_027)
        );
        // 1.2s later, 4 KiB of normal OS writes shrink raw free space.
        let raw1 = raw0 - 4096;
        let next = sampler.available(
            fixture(1),
            raw1,
            total,
            true,
            || start + Duration::from_millis(1200),
            &mut probe,
        );
        assert_eq!(next, Some(154_842_200_027 - 4096));
        assert_eq!(probe.calls, CALLS_PER_VOLUME_REFRESH);
    }

    #[test]
    fn four_kib_drift_during_probe_still_returns_estimate() {
        let raw_before = 36_058_812_416_u64;
        let raw_after = raw_before - 4096;
        let total = 1_995_165_736_960_u64;
        let reported = 154_842_200_027_u64;
        let probed =
            validate_probe(raw_before, raw_after, total, reported).unwrap();
        assert_eq!(probed.raw_available, raw_after);
        assert_eq!(probed.available, reported);
    }

    #[test]
    fn validate_probe_rejects_zero_sentinel_but_keeps_zero_purgeable_growth() {
        // Restricted process reports 0 while raw free blocks are positive.
        assert_eq!(validate_probe(100, 100, 1000, 0), None);
        // Zero-purgeable volume frees 4 KiB right after CFURL returns 100.
        let probed = validate_probe(100, 104, 1000, 100).unwrap();
        assert_eq!(probed.raw_available, 104);
        assert_eq!(probed.available, 104);
    }

    #[test]
    fn macos_purge_does_not_double_count_cached_purgeable() {
        let sampler = CapacitySampler::new();
        let total = 2_000_u64;
        let mut probe = CountingProbe {
            calls: 0,
            result: Some(sample(36, 155)),
        };
        let start = Instant::now();
        assert_eq!(
            sampler.available(
                fixture(1),
                36,
                total,
                true,
                || start,
                &mut probe
            ),
            Some(155)
        );
        // macOS purges 50 into raw free (36 -> 86). Available stays 155, not 205.
        assert_eq!(
            sampler.available(
                fixture(1),
                86,
                total,
                false,
                || start + Duration::from_secs(2),
                &mut probe,
            ),
            Some(155)
        );
        // Even if raw free exceeds 155 (175), available rises only to 175.
        assert_eq!(
            sampler.available(
                fixture(1),
                175,
                total,
                true,
                || start + Duration::from_secs(4),
                &mut probe,
            ),
            Some(175)
        );
        assert_eq!(probe.calls, CALLS_PER_VOLUME_REFRESH);
    }

    #[test]
    fn invalidate_triggers_fresh_probe_after_removal() {
        let sampler = CapacitySampler::new();
        let total = 2_000_u64;
        let mut probe = CountingProbe {
            calls: 0,
            result: Some(sample(36, 155)),
        };
        let start = Instant::now();
        assert_eq!(
            sampler.available(
                fixture(1),
                36,
                total,
                true,
                || start,
                &mut probe
            ),
            Some(155)
        );
        // User deletes 50 of non-purgeable data; invalidate so next refresh
        // asks macOS instead of waiting 60 seconds.
        sampler.invalidate(&fixture(1));
        probe.result = Some(sample(86, 205));
        assert_eq!(
            sampler.available(
                fixture(1),
                86,
                total,
                true,
                || start + Duration::from_secs(5),
                &mut probe,
            ),
            Some(205)
        );
        assert_eq!(probe.calls, 2 * CALLS_PER_VOLUME_REFRESH);
    }

    #[test]
    fn invalidate_while_in_flight_discards_stale_probe_and_allows_fresh_probe()
    {
        struct InvalidatingProbe<'a> {
            cache: &'a CapacitySampler,
            start: Instant,
            run_replacement_before_return: bool,
            stale_result: ProbeSample,
            fresh_result: ProbeSample,
        }
        impl CapacityProbe for InvalidatingProbe<'_> {
            fn important_available(
                &mut self,
                volume: &MountedVolume,
            ) -> Option<ProbeSample> {
                // Removal finishes while the pre-removal probe is in flight.
                self.cache.invalidate(volume);
                if self.run_replacement_before_return {
                    let mut post_removal = CountingProbe {
                        calls: 0,
                        result: Some(self.fresh_result),
                    };
                    assert_eq!(
                        self.cache.available(
                            volume.clone(),
                            self.fresh_result.raw_available,
                            2_000,
                            true,
                            || self.start + Duration::from_secs(1),
                            &mut post_removal,
                        ),
                        Some(self.fresh_result.available)
                    );
                    assert_eq!(post_removal.calls, CALLS_PER_VOLUME_REFRESH);
                }
                Some(self.stale_result)
            }
        }

        // Case A: invalidation arrives during probe, no replacement runs yet.
        // The stale probe must not populate Ready; the next refresh probes.
        let cache = CapacitySampler::new();
        let start = Instant::now();
        let mut stale = InvalidatingProbe {
            cache: &cache,
            start,
            run_replacement_before_return: false,
            stale_result: sample(36, 155),
            fresh_result: sample(86, 205),
        };
        assert_eq!(
            cache.available(fixture(1), 36, 2_000, true, || start, &mut stale),
            None
        );
        let mut after = CountingProbe {
            calls: 0,
            result: Some(sample(86, 205)),
        };
        assert_eq!(
            cache.available(
                fixture(1),
                86,
                2_000,
                true,
                || start + Duration::from_secs(2),
                &mut after
            ),
            Some(205)
        );
        assert_eq!(after.calls, CALLS_PER_VOLUME_REFRESH);

        // Case B: invalidation + replacement probe completes before the stale
        // probe returns. The stale return must not overwrite the fresh Ready.
        let cache = CapacitySampler::new();
        let mut raced = InvalidatingProbe {
            cache: &cache,
            start,
            run_replacement_before_return: true,
            stale_result: sample(36, 155),
            fresh_result: sample(86, 205),
        };
        assert_eq!(
            cache.available(fixture(1), 36, 2_000, true, || start, &mut raced),
            None
        );
        let mut unused = CountingProbe {
            calls: 0,
            result: Some(sample(0, 0)),
        };
        assert_eq!(
            cache.available(
                fixture(1),
                86,
                2_000,
                false,
                || start + Duration::from_secs(2),
                &mut unused
            ),
            Some(205)
        );
        assert_eq!(unused.calls, CALLS_PER_CACHED_SAMPLE);
    }

    #[test]
    fn reclaimable_distinguishes_fresh_probes_from_cooldown_cache_hits() {
        let cache = CapacitySampler::new();
        let mut probe = CountingProbe {
            calls: 0,
            result: Some(sample(87, 165)),
        };
        let start = Instant::now();

        // First call misses the cache and performs a fresh probe.
        assert_eq!(
            cache.reclaimable(fixture(1), 200, 87, || start, &mut probe),
            Some(ReclaimableAvailable::Fresh(165))
        );
        assert_eq!(probe.calls, 1);

        // Cooldown hit within 1 minute returns Cached without re-probing,
        // adjusted downward when raw free drops.
        let t1 = start + Duration::from_secs(10);
        assert_eq!(
            cache.reclaimable(fixture(1), 200, 80, || t1, &mut probe),
            Some(ReclaimableAvailable::Cached(158))
        );
        assert_eq!(probe.calls, 1);

        // Cooldown hit when raw free stays flat still marks the result Cached
        // so callers clamp against their own cumulative writes.
        let t2 = start + Duration::from_secs(20);
        assert_eq!(
            cache.reclaimable(fixture(1), 200, 87, || t2, &mut probe),
            Some(ReclaimableAvailable::Cached(165))
        );
        assert_eq!(probe.calls, 1);

        // Cooldown hit never drops below raw_available and filters out > total.
        assert_eq!(
            cache.reclaimable(fixture(1), 200, 180, || t2, &mut probe),
            Some(ReclaimableAvailable::Cached(180))
        );
        assert_eq!(
            cache.reclaimable(fixture(1), 150, 87, || t2, &mut probe),
            None
        );

        // After the 1-minute cooldown expires, a new Fresh probe runs.
        probe.result = Some(sample(82, 150));
        let t3 = start + REFRESH_INTERVAL + Duration::from_secs(1);
        assert_eq!(
            cache.reclaimable(fixture(1), 200, 82, || t3, &mut probe),
            Some(ReclaimableAvailable::Fresh(150))
        );
        assert_eq!(probe.calls, 2);
    }

    #[test]
    fn reclaimable_rejects_out_of_range_probes_across_cooldown_and_scales_o1() {
        let start = Instant::now();

        // Case 1: restricted process returns Some(0) while raw_available > 0.
        // Neither the initial call nor subsequent cooldown calls may expose it.
        let cache_zero = CapacitySampler::new();
        let mut probe_zero = CountingProbe {
            calls: 0,
            result: Some(sample(87, 0)),
        };
        assert_eq!(
            cache_zero.reclaimable(
                fixture(1),
                200,
                87,
                || start,
                &mut probe_zero
            ),
            None
        );
        for k in [10usize, 20, 40] {
            for step in 0..k {
                let t = start + Duration::from_millis((step as u64 + 1) * 100);
                assert_eq!(
                    cache_zero.reclaimable(
                        fixture(1),
                        200,
                        80,
                        || t,
                        &mut probe_zero
                    ),
                    None,
                    "invalid Some(0) probe must stay None during cooldown"
                );
            }
            assert_eq!(
                probe_zero.calls, 1,
                "cooldown hits must stay O(1) in probe calls at k={k}"
            );
        }

        // Case 2: probe returns Some(> total). Even if raw_available later
        // drops enough that `avail - drop_in_raw <= total`, cooldown must stay
        // None rather than surfacing a bogus value.
        let cache_over = CapacitySampler::new();
        let mut probe_over = CountingProbe {
            calls: 0,
            result: Some(sample(100, 250)),
        };
        assert_eq!(
            cache_over.reclaimable(
                fixture(2),
                200,
                100,
                || start,
                &mut probe_over
            ),
            None
        );
        let t1 = start + Duration::from_secs(10);
        assert_eq!(
            cache_over.reclaimable(fixture(2), 200, 40, || t1, &mut probe_over),
            None
        );
        assert_eq!(probe_over.calls, 1);
    }

    #[test]
    fn probe_can_take_the_cache_lock_and_keeps_previous_while_in_flight() {
        struct LockCheckingProbe<'a> {
            cache: &'a CapacitySampler,
            start: Instant,
            expected_during_flight: Option<u64>,
            next_result: Option<ProbeSample>,
        }
        impl CapacityProbe for LockCheckingProbe<'_> {
            fn important_available(
                &mut self,
                _: &MountedVolume,
            ) -> Option<ProbeSample> {
                assert!(self.cache.samples.try_lock().is_ok());
                let mut other = CountingProbe {
                    calls: 0,
                    result: Some(sample(100, 120)),
                };
                let later = || self.start + Duration::from_mins(2);
                // Even a stalled call keeps its reservation (0 extra probes on
                // fixture 1) and returns the reconciled previous estimate so
                // concurrent readers do not flash back to raw free space.
                assert_eq!(
                    self.cache.available(
                        fixture(1),
                        100,
                        500,
                        true,
                        later,
                        &mut other
                    ),
                    self.expected_during_flight
                );
                assert_eq!(
                    self.cache.available(
                        fixture(2),
                        100,
                        500,
                        false,
                        later,
                        &mut other
                    ),
                    None
                );
                assert_eq!(other.calls, CALLS_PER_CACHED_SAMPLE);
                assert_eq!(
                    self.cache.available(
                        fixture(2),
                        100,
                        500,
                        true,
                        later,
                        &mut other
                    ),
                    Some(120)
                );
                assert_eq!(other.calls, CALLS_PER_VOLUME_REFRESH);
                self.next_result
            }
        }
        let cache = CapacitySampler::new();
        let start = Instant::now();
        let mut first = LockCheckingProbe {
            cache: &cache,
            start,
            expected_during_flight: None,
            next_result: Some(sample(100, 110)),
        };
        assert_eq!(
            cache.available(fixture(1), 100, 500, true, || start, &mut first),
            Some(110)
        );
        // On a 60s refresh, concurrent reads see the reconciled previous value
        // (110) while the refresh is in flight instead of flashing `None`.
        let mut second = LockCheckingProbe {
            cache: &cache,
            start: start + Duration::from_mins(2),
            expected_during_flight: Some(110),
            next_result: Some(sample(100, 130)),
        };
        assert_eq!(
            cache.available(
                fixture(1),
                100,
                500,
                true,
                || start + Duration::from_mins(2),
                &mut second
            ),
            Some(130)
        );
    }

    #[test]
    fn unavailable_sample_is_reused_on_the_next_tick() {
        let sampler = CapacitySampler::new();
        let mut probe = CountingProbe {
            calls: 0,
            result: None,
        };
        let start = Instant::now();
        let mut read = |now| {
            sampler.available(fixture(1), 100, 500, true, || now, &mut probe)
        };
        assert_eq!(read(start), None);
        assert_eq!(read(start + Duration::from_millis(1)), None);
        assert_eq!(probe.calls, CALLS_PER_VOLUME_REFRESH);
    }

    #[test]
    fn replacement_at_the_same_mount_has_its_own_budget() {
        let cache = CapacitySampler::new();
        let mut probe = CountingProbe {
            calls: 0,
            result: Some(sample(100, 110)),
        };
        let now = Instant::now;
        assert_eq!(
            cache.available(fixture(1), 100, 500, true, now, &mut probe),
            Some(110)
        );
        probe.result = Some(sample(100, 120));
        assert_eq!(
            cache.available(fixture(2), 100, 500, false, now, &mut probe),
            None
        );
        assert_eq!(
            cache.available(fixture(2), 100, 500, true, now, &mut probe),
            Some(120)
        );
        assert_eq!(probe.calls, 2 * CALLS_PER_VOLUME_REFRESH);
    }

    #[test]
    fn cached_reads_are_free_and_a_hit_does_not_extend_expiry() {
        let sampler = CapacitySampler::new();
        let mut probe = CountingProbe {
            calls: 0,
            result: Some(sample(100, 110)),
        };
        let start = Instant::now();
        let mut read = |now, refresh| {
            sampler.available(fixture(1), 100, 500, refresh, || now, &mut probe)
        };
        assert_eq!(read(start, false), None);
        assert_eq!(read(start, true), Some(110));
        assert_eq!(read(start + Duration::from_secs(59), true), Some(110));
        let expired = start + Duration::from_mins(1);
        assert_eq!(read(expired, false), None);
        assert_eq!(probe.calls, CALLS_PER_VOLUME_REFRESH);
        probe.result = Some(sample(100, 120));
        assert_eq!(
            sampler.available(
                fixture(1),
                100,
                500,
                true,
                || expired,
                &mut probe
            ),
            Some(120)
        );
        assert_eq!(probe.calls, 2 * CALLS_PER_VOLUME_REFRESH);
    }

    /// diskutil is an independent oracle for volume allocation. Test only
    /// the owned image: the startup disk changes under other processes.
    fn diskutil_used(root: &Path) -> u64 {
        let device = crate::space::device_for(root).expect("image device");
        let device = device.strip_prefix("/dev/").expect("BSD device");
        let list = Command::new("diskutil")
            .args(["apfs", "list", "-plist"])
            .output()
            .expect("diskutil");
        assert!(list.status.success());
        let file = tempfile::NamedTempFile::new().expect("plist");
        std::fs::write(file.path(), list.stdout).expect("write plist");
        let json = Command::new("plutil")
            .args(["-extract", "Containers", "json", "-o", "-"])
            .arg(file.path())
            .output()
            .expect("plutil");
        assert!(json.status.success());
        let containers: Vec<serde_json::Value> =
            serde_json::from_slice(&json.stdout).expect("containers");
        containers
            .iter()
            .filter_map(|container| container["Volumes"].as_array())
            .flatten()
            .find(|volume| volume["DeviceIdentifier"].as_str() == Some(device))
            .and_then(|volume| volume["CapacityInUse"].as_u64())
            .expect("owned volume allocation")
    }

    #[test]
    fn native_volume_usage_matches_diskutil_before_and_after_writes() {
        let image = crate::test_paths::disk_image::Image::new();
        for bytes in [0, 1_048_576, 3_145_728] {
            std::fs::write(image.root().join("sel/data"), vec![7; bytes])
                .expect("owned fixture write");
            // Flush through the fixture's ownership-checked remount, so
            // diskutil and getattrlist observe committed allocation.
            image.free();
            let root = image.root();
            let before = volume_used(&root).expect("native allocation");
            let oracle = diskutil_used(&root);
            let after = volume_used(&root).expect("native allocation");
            assert!(
                (before.min(after)..=before.max(after)).contains(&oracle),
                "diskutil {oracle}, native {before}..{after}"
            );
            let raw = crate::space::space_info(&root).expect("raw counters");
            let display = presentation(&root, raw.total, raw.available, false)
                .expect("native counters");
            assert_eq!(display.used, Some(after));
            if let Some(available) = display.available {
                assert!((raw.available..=raw.total).contains(&available));
            }
        }
        drop(image);
    }
}
