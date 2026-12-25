//! Free space on the volume a path lives on.
//!
//! This is what makes "amount of crap I found" a real number rather than an
//! estimate: the app measures the volume before and after a removal, and shows
//! the projection while marking.

use std::io;
use std::path::{Component, Path, PathBuf};

use rustc_hash::FxHashMap;

/// A volume's capacity in bytes.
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
pub struct SpaceInfo {
    /// Total size of the volume.
    pub total: u64,
    /// Free blocks, including the reserve only root may write to.
    pub free: u64,
    /// Free blocks this user may actually write; what `df -h` reports.
    pub available: u64,
    /// Optional OS presentation counters, separate from raw removal samples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativeSpace>,
}

/// Native volume/group usage and availability including reclaimable space.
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
pub struct NativeSpace {
    pub used: Option<u64>,
    pub available: Option<u64>,
}

impl SpaceInfo {
    /// Capacity unavailable to this user, including any filesystem reserve.
    /// This complements the meter's free space, even on shared APFS pools.
    pub const fn display_used(&self) -> u64 {
        self.total.saturating_sub(self.display_available())
    }

    /// Free blocks this user can write now, without reclaiming other data.
    pub const fn display_available(&self) -> u64 {
        self.available
    }

    /// OS volume/group allocation, a separate scope from the capacity meter.
    pub const fn native_used(&self) -> Option<u64> {
        match self.native {
            Some(NativeSpace {
                used: Some(used), ..
            }) if used <= self.total => Some(used),
            _ => None,
        }
    }

    /// OS capacity estimate including reclaimable data, never free space.
    pub const fn reclaimable_available(&self) -> Option<u64> {
        match self.native {
            Some(NativeSpace {
                available: Some(available),
                ..
            }) if available >= self.available && available <= self.total => {
                Some(available)
            }
            _ => None,
        }
    }

    /// Additional availability reported by the OS, never added a second time.
    pub fn purgeable(&self) -> Option<u64> {
        self.reclaimable_available()
            .map(|available| available - self.available)
    }

    /// Headline capacity figure and scope label (`"available"` when macOS
    /// reports a valid important-usage estimate, otherwise `"free"`).
    /// Raw free-block counters remain separate for bars, guards and removal
    /// accounting.
    pub const fn headline_for_macos(&self, macos: bool) -> (u64, &'static str) {
        if macos && let Some(available) = self.reclaimable_available() {
            return (available, "available");
        }
        (self.display_available(), "free")
    }

    /// [`Self::headline_for_macos`] for the current platform.
    pub const fn headline(&self) -> (u64, &'static str) {
        self.headline_for_macos(cfg!(target_os = "macos"))
    }

    /// Explain the headline without counting the OS's purgeable estimate twice.
    pub fn purgeable_note_for_macos(&self, macos: bool) -> Option<String> {
        let available = self
            .reclaimable_available()
            .filter(|available| *available > self.available)?;
        if macos {
            Some(format!(
                "{} free now \u{00b7} \u{2248} {} purgeable",
                crate::size::human_bytes(self.available),
                crate::size::human_bytes(available - self.available)
            ))
        } else {
            Some(format!(
                "\u{2248} {} including reclaimable space",
                crate::size::human_bytes(available)
            ))
        }
    }

    /// [`Self::purgeable_note_for_macos`] for the current platform.
    pub fn purgeable_note(&self) -> Option<String> {
        self.purgeable_note_for_macos(cfg!(target_os = "macos"))
    }

    /// Space in use, computed from `free` rather than `available` so the figure
    /// does not jump when a reserve is opened to root.
    pub const fn used(&self) -> u64 {
        self.total.saturating_sub(self.free)
    }

    /// Share of the volume in use, `0.0..=1.0`.
    pub fn used_fraction(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            (self.used() as f64 / self.total as f64) as f32
        }
    }

    /// Free space after `bytes` are removed, saturating at the volume size and
    /// never counting the same byte twice.
    #[must_use]
    pub fn after_removing(&self, bytes: u64) -> Self {
        let available = self.available.saturating_add(bytes).min(self.total);
        let free = self.free.saturating_add(bytes).min(self.total);
        Self {
            total: self.total,
            free,
            available,
            native: self.native.map(|native| NativeSpace {
                used: native
                    .used
                    .filter(|used| *used <= self.total)
                    .map(|used| used.saturating_sub(bytes)),
                // The marks might themselves be purgeable. Credit only raw
                // free space exceeding what macOS already made available.
                available: native
                    .available
                    .filter(|native| {
                        *native >= self.available && *native <= self.total
                    })
                    .map(|native| native.max(available).min(self.total)),
            }),
        }
    }
}

/// A volume's used bytes can estimate a whole-volume walk, but a folder's
/// unknown size cannot use its containing disk as a completion denominator.
pub(crate) fn scan_volume_used(
    root: &Path,
    disk_root: Option<&Path>,
    space: Option<SpaceInfo>,
    platform: &str,
) -> Option<u64> {
    let whole_volume = disk_root == Some(root)
        // The Data mount is exposed as `/` by `volume_root_for` on macOS.
        || (platform == "macos"
            && disk_root == Some(Path::new("/"))
            && root == Path::new("/System/Volumes/Data"));
    space
        .filter(|_| whole_volume)
        .map(|space| space.used())
        .filter(|&used| used > 0)
}

/// Read the space on the volume containing `path`.
#[cfg(windows)]
pub fn space_info(path: &Path) -> io::Result<SpaceInfo> {
    crate::windows::space_info(path)
}

/// Read the space on the volume containing `path`.
#[cfg(not(windows))]
pub fn space_info(path: &Path) -> io::Result<SpaceInfo> {
    let stat = rustix::fs::statvfs(path)?;
    // `f_frsize` is the fragment size the block counts are expressed in;
    // `f_bsize` is only a hint for I/O. Some filesystems report zero for
    // `f_frsize`, so fall back rather than claiming a zero-sized volume.
    let block = if stat.f_frsize == 0 {
        stat.f_bsize
    } else {
        stat.f_frsize
    };
    let space = SpaceInfo {
        total: stat.f_blocks.saturating_mul(block),
        free: stat.f_bfree.saturating_mul(block),
        available: stat.f_bavail.saturating_mul(block),
        native: None,
    };
    Ok(space)
}

/// OS-facing counters using a cached purgeable estimate when one is fresh.
/// Never asks macOS to recompute its purgeable estimate.
pub fn display_space_info(path: &Path) -> io::Result<SpaceInfo> {
    display_space(path, false)
}

/// Refresh the live meter, including at most one macOS purgeable query per
/// mounted volume per minute. Raw free space is always measured afresh.
pub fn refresh_display_space_info(path: &Path) -> io::Result<SpaceInfo> {
    display_space(path, true)
}

/// Drop any cached macOS purgeable estimate for `path`'s volume so the next
/// refresh asks the OS afresh (for example after an explicit removal).
#[cfg(target_os = "macos")]
pub fn invalidate_display_space_cache(path: &Path) {
    crate::macos::invalidate_space_cache(path);
}

/// Drop any cached macOS purgeable estimate for `path`'s volume; a no-op
/// off macOS.
#[cfg(not(target_os = "macos"))]
pub const fn invalidate_display_space_cache(_path: &Path) {}

/// What test builds have in place of macOS's purgeable-space query. Only
/// macOS asks `CacheDelete`; elsewhere the count is zero and nothing seeds.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::path::Path;

    /// Cache a purgeable estimate for `path`'s volume, as a query would.
    ///
    /// The estimate is `purgeable` bytes above raw free space, left where
    /// another caller's `CacheDelete` query would leave it. False where
    /// there is no such cache or the volume has no identity.
    #[cfg(target_os = "macos")]
    pub fn seed_purgeable_estimate(path: &Path, purgeable: u64) -> bool {
        crate::macos::capacity_test_support::seed_estimate(path, purgeable)
    }

    /// Cache a purgeable estimate for `path`'s volume, as a query would.
    ///
    /// Only macOS keeps such a cache, so this always says false.
    #[cfg(not(target_os = "macos"))]
    pub const fn seed_purgeable_estimate(
        _path: &Path,
        _purgeable: u64,
    ) -> bool {
        false
    }

    /// Purgeable-space queries this process sent to `CacheDelete`.
    #[cfg(target_os = "macos")]
    pub fn purgeable_system_queries() -> usize {
        crate::macos::capacity_test_support::system_queries()
    }

    /// Purgeable-space queries this process sent to `CacheDelete`: none,
    /// since only macOS asks it.
    #[cfg(not(target_os = "macos"))]
    pub const fn purgeable_system_queries() -> usize {
        0
    }
}

fn display_space(path: &Path, refresh: bool) -> io::Result<SpaceInfo> {
    #[cfg(not(target_os = "macos"))]
    let _ = refresh;
    let space = space_info(path)?;
    #[cfg(target_os = "macos")]
    let space = SpaceInfo {
        native: crate::macos::space_presentation(
            path,
            space.total,
            space.available,
            refresh,
        ),
        ..space
    };
    Ok(space)
}

/// The volume a path is on, as Windows names it: `C:\`, a share, or the
/// folder a volume is mounted on.
#[cfg(windows)]
pub fn device_for(path: &Path) -> Option<String> {
    crate::windows::volume_root(path).map(|root| root.display().to_string())
}

/// The device a path's filesystem is mounted from, such as
/// `/dev/nvme0n1p2`: the mount with the longest prefix of `path` in
/// `/proc/self/mounts`. `None` where that table cannot be read.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn device_for(path: &Path) -> Option<String> {
    let table = std::fs::read_to_string("/proc/self/mounts").ok()?;
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    device_in(&table, &path)
}

/// [`device_for`] over a given mount table, for testing.
pub fn device_in(table: &str, path: &Path) -> Option<String> {
    table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let device = unescape_octal(fields.next()?);
            let mount = unescape_octal(fields.next()?);
            path.starts_with(&mount).then_some((mount.len(), device))
        })
        .max_by_key(|(length, _)| *length)
        .map(|(_, device)| device)
}

/// One line of the mount table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    /// What is mounted: a device, or a name like `tmpfs` or `systemd-1`.
    pub source: String,
    pub point: PathBuf,
    pub fstype: String,
    pub options: String,
}

/// Parse `/proc/self/mounts`.
pub fn parse_mounts(table: &str) -> Vec<Mount> {
    table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            // Escaped as in mountinfo: space, tab, newline and backslash.
            let source = unescape_octal(fields.next()?);
            let point = PathBuf::from(unescape_octal(fields.next()?));
            let fstype = fields.next()?.to_string();
            let options = fields.next().unwrap_or_default().to_string();
            Some(Mount {
                source,
                point,
                fstype,
                options,
            })
        })
        .collect()
}

/// Mount points below `root` that are not part of `root`'s volume, which a
/// scan of that volume must not enter.
///
/// "The volume" is the mount *source*, not the device number: btrfs gives
/// every subvolume its own `st_dev`, so `/home` on Omarchy looks like a
/// different filesystem from `/` though it is the same disk. Everything
/// else is left out: pseudo filesystems (`/proc`, `/sys`), tmpfs, other
/// disks, network shares, and automount points — entering one of those
/// would mount a NAS just to measure it. Snapshot subvolumes are left out
/// too, because every file in them shares its blocks with the live one and
/// counting them would count the disk twice.
pub fn foreign_mounts(mounts: &[Mount], root: &Path) -> Vec<PathBuf> {
    let Some(own) = mounts
        .iter()
        .filter(|mount| root.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.as_os_str().len())
    else {
        return Vec::new();
    };
    mounts
        .iter()
        .filter(|mount| mount.point != root && mount.point.starts_with(root))
        .filter(|mount| {
            mount.source != own.source
                || mount.fstype != own.fstype
                || is_snapshot(mount)
        })
        .map(|mount| mount.point.clone())
        .collect()
}

fn is_snapshot(mount: &Mount) -> bool {
    let named = mount
        .point
        .file_name()
        .is_some_and(|name| name == ".snapshots");
    named
        || mount.options.split(',').any(|option| {
            option.starts_with("subvol=") && option.contains("snapshots")
        })
}

/// The mount table `/proc/self/mounts` holds, where the platform keeps one.
///
/// `None` on macOS and Windows, which have no such table and tell a path's
/// volume from the path itself, and wherever `/proc` cannot be read. Read
/// once by whoever asks per frame: [`attribution`] takes it, because the
/// review screen plans on every frame.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn mount_table() -> Option<Vec<Mount>> {
    std::fs::read_to_string("/proc/self/mounts")
        .ok()
        .map(|table| parse_mounts(&table))
}

/// [`mount_table`] where there is no `/proc/self/mounts` to read.
#[cfg(any(target_os = "macos", windows))]
pub const fn mount_table() -> Option<Vec<Mount>> {
    None
}

/// Which volume's free space a removal gives back, as far as the meter can
/// tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attribution {
    /// The scanned volume: what is removed here is what the meter, which
    /// measures this volume, sees come back.
    Scanned,
    /// Another volume. The space comes back there, so projecting it here
    /// would lend one disk another's bytes.
    Other,
    /// Nothing says which: no saving is claimed.
    Unknown,
}

/// Which volume's free space removing `path` gives back, judged against the
/// volume `root` is on.
///
/// The scan's own rule decides ([`foreign_mounts`]): a volume is the mount
/// *source* and type, not a device number, so `/home` on its own Btrfs
/// subvolume is part of the `/` a user scans, while another disk, a tmpfs, a
/// network share and a snapshot subvolume are not. Marks are not bounded by
/// that rule — `-X` crosses filesystems, and a disk mounted under the root
/// can be marked — so the meter, which measures one volume, has to ask.
///
/// `mounts` is a read of [`mount_table`], kept by the caller because this is
/// asked for every frame; `None` falls back to what the platform itself
/// calls the disk a path is on, the test the scan falls back to when the
/// table cannot be read.
pub fn attribution(
    mounts: Option<&[Mount]>,
    root: &Path,
    path: &Path,
) -> Attribution {
    match mounts {
        Some(mounts) => attribution_in(mounts, root, path),
        None => attributed_by_platform(root, path),
    }
}

/// [`attribution`] over a given mount table.
fn attribution_in(mounts: &[Mount], root: &Path, path: &Path) -> Attribution {
    compare_mounts(covering(mounts, root), covering(mounts, path))
}

fn compare_mounts(own: Option<&Mount>, other: Option<&Mount>) -> Attribution {
    let (Some(own), Some(other)) = (own, other) else {
        // A path no mount point covers, as one reached through a spelling
        // the table does not carry: there is nothing to attribute it to.
        return Attribution::Unknown;
    };
    if same_volume(own, other) {
        Attribution::Scanned
    } else {
        Attribution::Other
    }
}

/// Bind a set of target lookups to one mount snapshot and scanned volume.
pub(crate) fn attribution_for<'a>(
    mounts: Option<&'a [Mount]>,
    root: &'a Path,
) -> impl Fn(&Path) -> Attribution + 'a {
    let table = mounts.map(|mounts| {
        let index = MountIndex::new(mounts);
        let own = index.covering(root);
        (index, own)
    });
    move |path| match &table {
        Some((index, own)) => compare_mounts(*own, index.covering(path)),
        None => attributed_by_platform(root, path),
    }
}

/// Look up one component at a time and stop when the query leaves the
/// mount prefixes. Prefix zero represents the empty path.
struct MountIndex<'a> {
    edges: FxHashMap<(usize, Component<'a>), usize>,
    mounts: Vec<Option<(usize, &'a Mount)>>,
}

impl<'a> MountIndex<'a> {
    fn new(mounts: &'a [Mount]) -> Self {
        let mut index = Self {
            edges: FxHashMap::default(),
            mounts: vec![None],
        };
        for (position, mount) in mounts.iter().enumerate() {
            #[cfg(test)]
            ATTRIBUTION_WORK.set(ATTRIBUTION_WORK.get() + 1);
            let mut prefix = 0;
            for component in mount.point.components() {
                prefix = *index
                    .edges
                    .entry((prefix, component))
                    .or_insert_with(|| {
                        let next = index.mounts.len();
                        index.mounts.push(None);
                        next
                    });
            }
            // Equivalent spellings share a prefix. Keep the longest raw
            // spelling and favor the later row at equal lengths.
            let entry = &mut index.mounts[prefix];
            if entry.is_none_or(|(_, old)| {
                old.point.as_os_str().len() <= mount.point.as_os_str().len()
            }) {
                *entry = Some((position, mount));
            }
        }
        index
    }

    fn covering(&self, path: &Path) -> Option<&'a Mount> {
        let mut prefix = 0;
        let prefixes = path.components().map_while(|component| {
            #[cfg(test)]
            {
                ATTRIBUTION_WORK.set(ATTRIBUTION_WORK.get() + 1);
                ATTRIBUTION_HASHED_COMPONENTS
                    .set(ATTRIBUTION_HASHED_COMPONENTS.get() + 1);
            }
            prefix = *self.edges.get(&(prefix, component))?;
            Some(self.mounts[prefix])
        });
        std::iter::once(self.mounts[0])
            .chain(prefixes)
            .flatten()
            .max_by_key(|(position, mount)| {
                (mount.point.as_os_str().len(), *position)
            })
            .map(|(_, mount)| mount)
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static ATTRIBUTION_WORK: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    static ATTRIBUTION_HASHED_COMPONENTS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// The mount a path is shown by: the longest of the points above it.
fn covering<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    mounts
        .iter()
        .filter(|mount| {
            #[cfg(test)]
            ATTRIBUTION_WORK.set(ATTRIBUTION_WORK.get() + 1);
            path.starts_with(&mount.point)
        })
        .max_by_key(|mount| mount.point.as_os_str().len())
}

/// Whether two mounts are one volume, as the scan counts one: one mount, or
/// two mounts of the same source — a Btrfs subvolume beside its filesystem,
/// a bind mount of the same disk, the same disk mounted twice.
///
/// A snapshot subvolume is not its filesystem even though it shares the
/// source: its files share their blocks with the live ones, so removing them
/// gives back almost nothing, and the scan keeps out of it for the same
/// reason. The mount the scan itself asked for is kept at all events, since
/// removing something there empties the very space the meter reads. Only
/// the other mount is tested, as [`foreign_mounts`] does: a system booted
/// from a snapshot (openSUSE's Snapper default) has one at `/`, and its
/// `/var` and `/home` are still the scan's own.
fn same_volume(own: &Mount, other: &Mount) -> bool {
    if own.point == other.point {
        return true;
    }
    own.source == other.source
        && own.fstype == other.fstype
        && !is_snapshot(other)
}

/// [`attribution`] with no table to go by: what the platform itself says
/// about the path, which is what the scan compares in the same straits.
///
/// The device number is all Unix has without `/proc/self/mounts`: an equal
/// number is certainly the same filesystem, and a different one may be
/// another disk or another Btrfs subvolume of this one, which only the table
/// could tell apart, so nothing is claimed for it.
#[cfg(all(unix, not(target_os = "macos")))]
fn attributed_by_platform(root: &Path, path: &Path) -> Attribution {
    use std::os::unix::fs::MetadataExt as _;
    let (Ok(own), Ok(other)) =
        (std::fs::metadata(root), std::fs::metadata(path))
    else {
        return Attribution::Unknown;
    };
    if own.dev() == other.dev() {
        Attribution::Scanned
    } else {
        Attribution::Unknown
    }
}

/// [`attribution`] with no table to go by on macOS: the disk a path is
/// mounted on, with the Data volume's mount folded into `/` by
/// [`volume_root_for`], so `/Users` is the `/` the user thinks of.
#[cfg(target_os = "macos")]
fn attributed_by_platform(root: &Path, path: &Path) -> Attribution {
    compared(root, path, volume_root_for)
}

/// [`attribution`] with no table to go by on Windows: the volume a path is
/// mounted on, folded the way Windows folds spellings, so `C:\` and `c:\`.
#[cfg(windows)]
fn attributed_by_platform(root: &Path, path: &Path) -> Attribution {
    compared(root, path, |path| {
        crate::windows::volume_root(path)
            .map(|root| crate::windows::guard_key(&root))
    })
}

/// Two platform-named volume roots: one root is one volume.
#[cfg(any(target_os = "macos", windows))]
fn compared(
    root: &Path,
    path: &Path,
    volume: impl Fn(&Path) -> Option<PathBuf>,
) -> Attribution {
    let (Some(own), Some(other)) = (volume(root), volume(path)) else {
        return Attribution::Unknown;
    };
    if own == other {
        Attribution::Scanned
    } else {
        Attribution::Other
    }
}

/// There is no way to tell one volume from another here.
#[cfg(not(any(unix, windows)))]
const fn attributed_by_platform(_root: &Path, _path: &Path) -> Attribution {
    Attribution::Unknown
}

/// The top of the disk `path` lives on.
///
/// The shortest mount point above it with the same source. On Omarchy the home directory is the `@home`
/// subvolume at `/home`, and the disk is `/`; with a separate home disk it
/// would be `/home`.
pub fn volume_root(mounts: &[Mount], path: &Path) -> Option<PathBuf> {
    let own = mounts
        .iter()
        .filter(|mount| path.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.as_os_str().len())?;
    mounts
        .iter()
        .filter(|mount| {
            mount.source == own.source
                && mount.fstype == own.fstype
                && path.starts_with(&mount.point)
        })
        .min_by_key(|mount| mount.point.as_os_str().len())
        .map(|mount| mount.point.clone())
}

/// [`volume_root`] for this machine.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn volume_root_for(path: &Path) -> Option<PathBuf> {
    let table = std::fs::read_to_string("/proc/self/mounts").ok()?;
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    volume_root(&parse_mounts(&table), &path)
}

/// The top of the volume `path` lives on: its drive, such as `C:\`.
#[cfg(windows)]
pub fn volume_root_for(path: &Path) -> Option<PathBuf> {
    crate::windows::volume_root(path)
}

/// Every nested mount is a scan boundary, including bind mounts and
/// same-device subvolumes. Selecting a mount explicitly makes it a root.
pub fn mount_boundaries(mounts: &[Mount], root: &Path) -> Vec<PathBuf> {
    mounts
        .iter()
        .filter(|mount| mount.point != root && mount.point.starts_with(root))
        .map(|mount| mount.point.clone())
        .collect()
}

/// Boundaries from this machine's own mount namespace.
pub fn mount_boundaries_for(root: &Path) -> Option<Vec<PathBuf>> {
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Some(mount_boundaries(&mount_table()?, root))
    }
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("mount").output().ok()?;
        if !output.status.success() {
            return None;
        }
        // Data's firmlinks are another namespace for the same entries;
        // canonicalize keeps that spelling. A mount made through /Users
        // must also bound a scan through /System/Volumes/Data/Users.
        let alias = root
            .strip_prefix(MACOS_DATA_VOLUME)
            .ok()
            .map(|below| Path::new("/").join(below));
        Some(
            parse_macos_mounts(&String::from_utf8_lossy(&output.stdout))
                .into_iter()
                .filter(|point| point != root)
                .filter_map(|point| {
                    point
                        .strip_prefix(root)
                        .ok()
                        .or_else(|| {
                            alias.as_ref().and_then(|alias| {
                                point.strip_prefix(alias).ok()
                            })
                        })
                        .filter(|below| !below.as_os_str().is_empty())
                        .map(|below| root.join(below))
                })
                .collect(),
        )
    }
    #[cfg(windows)]
    {
        Some(
            crate::windows::mount_points()
                .into_iter()
                .filter(|point| point != root && point.starts_with(root))
                .collect(),
        )
    }
}

/// [`foreign_mounts`] for this machine; `None` when the mount table cannot
/// be read, so the caller can fall back to comparing devices.
#[cfg(not(windows))]
pub fn foreign_mounts_for(root: &Path) -> Option<Vec<PathBuf>> {
    let table = std::fs::read_to_string("/proc/self/mounts").ok()?;
    Some(foreign_mounts(&parse_mounts(&table), root))
}

/// One line of `/proc/self/mountinfo`.
///
/// What [`Mount`] says, plus which directory of the filesystem the mount
/// shows. `/proc/self/mounts` leaves that out, and it is what tells a bind
/// mount from the filesystem itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountView {
    /// Kernel filesystem identity; source names such as `tmpfs` repeat.
    pub device: String,
    pub source: String,
    pub fstype: String,
    pub point: PathBuf,
    /// The directory inside the filesystem that appears at `point`: `/` for
    /// a whole filesystem, `/@home` for a Btrfs subvolume, the bound
    /// directory for a bind mount.
    pub fs_root: PathBuf,
}

/// Parse `/proc/self/mountinfo`. Lines it cannot read are skipped.
pub fn parse_mountinfo(table: &str) -> Vec<MountView> {
    table
        .lines()
        .filter_map(|line| {
            // Optional fields run up to a lone `-`; after it come the type
            // and the source.
            let (left, right) = line.split_once(" - ")?;
            let mut left = left.split_whitespace().skip(2);
            let device = left.next()?.to_string();
            let fs_root = PathBuf::from(unescape_octal(left.next()?));
            let point = PathBuf::from(unescape_octal(left.next()?));
            let mut right = right.split_whitespace();
            let fstype = right.next()?.to_string();
            let source = unescape_octal(right.next()?);
            Some(MountView {
                device,
                source,
                fstype,
                point,
                fs_root,
            })
        })
        .collect()
}

/// The kernel writes space, tab, newline and backslash in mount fields as
/// three octal digits after a backslash. Decoded in one pass, so a name that
/// really contains `\040` is not decoded twice.
fn unescape_octal(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let digits = bytes.get(index + 1..index + 4);
        let value = digits
            .filter(|_| bytes[index] == b'\\')
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        if let Some(value) = value {
            out.push(value);
            index += 4;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Paths under `root` that show a directory the scan already reaches
/// another way, so walking them would count the same files twice.
///
/// A bind mount, a second mount of the same disk, or the top of a Btrfs
/// filesystem mounted beside its subvolumes all show one directory at two
/// paths. Device numbers cannot tell: a bind mount has its original's. The
/// mount table can, since each line names the filesystem and the directory
/// of it that is shown. When one directory is visible twice, the view
/// showing the widest part of the filesystem is kept, and the narrower one
/// is left out. The scanned root itself is never left out; if it is the
/// narrower view, its copy inside the wider one is.
pub fn repeated_mounts(mounts: &[MountView], root: &Path) -> Vec<PathBuf> {
    repeated_mounts_excluding(mounts, root, &[])
}

fn same_filesystem(left: &MountView, right: &MountView) -> bool {
    left.fstype == right.fstype
        && (left.device == right.device
            // Btrfs assigns device numbers per subvolume. Its block device
            // identifies the filesystem shared by those different roots.
            || (left.fstype == "btrfs"
                && left.source.starts_with("/dev/")
                && left.source == right.source))
}

fn covering_mount<'a>(
    mounts: &'a [MountView],
    path: &Path,
) -> Option<&'a MountView> {
    mounts
        .iter()
        .filter(|mount| path.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.components().count())
}

fn repeated_mounts_excluding(
    mounts: &[MountView],
    root: &Path,
    excluded: &[PathBuf],
) -> Vec<PathBuf> {
    let own = covering_mount(mounts, root);
    let mut visible: Vec<&MountView> = mounts
        .iter()
        .filter(|mount| {
            (mount.point.starts_with(root) || Some(*mount) == own)
                && !excluded.iter().any(|skip| mount.point.starts_with(skip))
        })
        .collect();
    visible.sort_by_key(|mount| {
        (
            mount.fs_root.components().count(),
            mount.point.components().count(),
            &mount.point,
        )
    });
    let mut kept: Vec<&MountView> = Vec::new();
    let mut repeated: Vec<PathBuf> = Vec::new();
    for mount in visible {
        let elsewhere = kept.iter().find_map(|wider| {
            if !same_filesystem(wider, mount) {
                return None;
            }
            let inside = mount.fs_root.strip_prefix(&wider.fs_root).ok()?;
            let path = wider.point.join(inside);
            if !path.starts_with(root)
                || path == mount.point
                || excluded
                    .iter()
                    .chain(&repeated)
                    .any(|skip| path.starts_with(skip))
            {
                return None;
            }
            // Another mount can hide the supposed original directory.
            let covering = covering_mount(mounts, &path)?;
            let relative = path.strip_prefix(&covering.point).ok()?;
            (same_filesystem(covering, mount)
                && covering.fs_root.join(relative) == mount.fs_root)
                .then_some(path)
        });
        let skip = elsewhere.map(|copy| {
            if mount.point != root && mount.point.starts_with(root) {
                mount.point.clone()
            } else {
                copy
            }
        });
        if let Some(skip) = skip
            && !root.starts_with(&skip)
            // A duplicate view can contain independently mounted data.
            // Keep it rather than hiding that data with its parent.
            && !mounts.iter().any(|child| child.point != skip && child.point.starts_with(&skip))
        {
            if skip != mount.point {
                kept.push(mount);
            }
            repeated.push(skip);
        } else {
            kept.push(mount);
        }
    }
    repeated
}

/// [`repeated_mounts`] for this machine, in `root`'s own spelling. Empty
/// where there is no `/proc/self/mountinfo`.
pub fn repeated_mounts_for(
    root: &Path,
    canonical: &Path,
    one_filesystem: bool,
) -> Vec<PathBuf> {
    let Ok(table) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    let excluded = if one_filesystem {
        foreign_mounts_for(canonical).unwrap_or_default()
    } else {
        Vec::new()
    };
    repeated_mounts_excluding(&parse_mountinfo(&table), canonical, &excluded)
        .iter()
        .filter_map(|path| path.strip_prefix(canonical).ok())
        .map(|below| root.join(below))
        .collect()
}

/// The mount points in what macOS's `mount` prints.
///
/// One per line: `/dev/disk3s5 on /System/Volumes/Data (apfs, local, …)`.
/// The point is
/// between the first ` on ` and the last ` (`, so a name with spaces or
/// brackets in it survives.
pub fn parse_macos_mounts(output: &str) -> Vec<PathBuf> {
    parse_macos_mount_table(output)
        .into_iter()
        .map(|mount| mount.point)
        .collect()
}

/// Every line of what macOS's `mount` prints, with its flags.
///
/// `/dev/disk3s5 on /System/Volumes/Data (apfs, local, nobrowse)` gives
/// source `/dev/disk3s5`, type `apfs` and options `local,nobrowse`. The
/// point is read as [`parse_macos_mounts`] reads it.
pub fn parse_macos_mount_table(output: &str) -> Vec<Mount> {
    output
        .lines()
        .filter_map(|line| {
            let (source, rest) = line.split_once(" on ")?;
            let (point, flags) = rest.rsplit_once(" (")?;
            let flags = flags.strip_suffix(')').unwrap_or(flags);
            let mut flags = flags.split(',').map(str::trim);
            let fstype = flags.next().unwrap_or_default().to_owned();
            Some(Mount {
                source: source.to_owned(),
                point: PathBuf::from(point),
                fstype,
                options: flags.collect::<Vec<_>>().join(","),
            })
        })
        .collect()
}

/// Where Time Machine mounts the snapshots it browses and backs up from.
const MACOS_TIME_MACHINE_SNAPSHOTS: &str = "/Volumes/.timemachine";

/// The mount points of Time Machine backup disks, from what
/// `tmutil destinationinfo` prints: a `Mount Point : /Volumes/…` line for
/// each destination that is mounted now.
pub fn parse_tmutil_destinations(output: &str) -> Vec<PathBuf> {
    output
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let value = value.trim();
            // macOS output, read the same on any host: `is_absolute` would
            // want a drive letter on Windows.
            (key.trim() == "Mount Point" && value.starts_with('/'))
                .then(|| PathBuf::from(value))
        })
        .collect()
}

/// Whether the chooser offers a macOS mount as a scan root: the disks
/// Finder shows.
///
/// macOS flags a mount it keeps out of Finder `nobrowse`: `/dev`, every
/// volume in `/System/Volumes` (the Data volume among them, which `/`
/// already reaches through its firmlinks), Time Machine's snapshot mounts
/// and Xcode's simulator and device mounts. Those, automounts, and Time
/// Machine backup disks (`backup_disks`) are left out. `/` is always
/// offered: it is the startup disk.
pub fn macos_offers_root(mount: &Mount, backup_disks: &[PathBuf]) -> bool {
    if mount.point == Path::new("/") {
        return true;
    }
    let hidden = mount
        .options
        .split(',')
        .any(|option| matches!(option.trim(), "nobrowse" | "automounted"));
    !hidden
        && !mount.point.as_os_str().is_empty()
        && mount.point.as_os_str() != MACOS_DATA_VOLUME
        && !matches!(mount.fstype.as_str(), "devfs" | "autofs")
        && !mount.point.starts_with(MACOS_TIME_MACHINE_SNAPSHOTS)
        && !backup_disks.contains(&mount.point)
}

/// The scan roots [`macos_offers_root`] keeps, in `mount`'s order, from
/// what `mount` and `tmutil destinationinfo` print.
pub fn macos_volume_roots_in(mounts: &str, destinations: &str) -> Vec<PathBuf> {
    let backup_disks = parse_tmutil_destinations(destinations);
    let mut seen: Vec<PathBuf> = Vec::new();
    for mount in parse_macos_mount_table(mounts) {
        // An overmount lists its point twice; the chooser shows it once.
        if macos_offers_root(&mount, &backup_disks)
            && !seen.contains(&mount.point)
        {
            seen.push(mount.point);
        }
    }
    seen
}

/// [`macos_volume_roots_in`] for this Mac. A `tmutil` that fails or is
/// missing names no backup disk; the `nobrowse` rule still applies.
#[cfg(target_os = "macos")]
fn macos_volume_roots() -> io::Result<Vec<PathBuf>> {
    use std::process::Command;

    let output = Command::new("mount").output()?;
    if !output.status.success() {
        return Err(io::Error::other("cannot list mounted volumes"));
    }
    let destinations = Command::new("/usr/bin/tmutil")
        .arg("destinationinfo")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map_or_default(|output| {
            String::from_utf8_lossy(&output.stdout).into_owned()
        });
    Ok(macos_volume_roots_in(
        &String::from_utf8_lossy(&output.stdout),
        &destinations,
    ))
}

/// Where the Data volume is mounted on macOS.
///
/// Since Catalina `/` is a read-only system volume, and everything the user
/// can write — `/Users`,
/// `/Applications`, `/Library`, `/private`, … — lives on the Data volume,
/// joined into `/` by firmlinks. The two report the same device, and
/// `/Users` and `/System/Volumes/Data/Users` are the same inode.
pub const MACOS_DATA_VOLUME: &str = "/System/Volumes/Data";

/// Directories under `root` a scan must never enter, whatever the volume
/// rules say, given where `root` really is (`canonical`).
///
/// On macOS: `/Network`, an automount point that would reach for a server.
/// The Data volume's firmlink aliases are excluded separately, so their
/// directories are not visited again. The
/// paths are returned in `root`'s own spelling, because that is how the walk
/// names what it finds.
pub fn never_scanned(root: &Path, canonical: &Path) -> Vec<PathBuf> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    std::iter::once("/Network")
        .filter_map(|skip| Path::new(skip).strip_prefix(canonical).ok())
        .filter(|below| !below.as_os_str().is_empty())
        .map(|below| root.join(below))
        .collect()
}

/// A Data mount below the root needs its firmlink aliases excluded.
/// Scanning Data directly still walks the entire volume once.
pub fn data_volume_below(root: &Path, canonical: &Path) -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    Path::new(MACOS_DATA_VOLUME)
        .strip_prefix(canonical)
        .ok()
        .filter(|below| !below.as_os_str().is_empty())
        .map(|below| root.join(below))
}

/// Data-relative destinations in macOS's `/usr/share/firmlinks` table.
///
/// Exclude exactly these subtrees, not their parents: Data's `System` and
/// `usr` can also contain files without a route through the system volume.
pub fn parse_macos_firmlinks(table: &str) -> io::Result<Vec<PathBuf>> {
    let invalid =
        || io::Error::new(io::ErrorKind::InvalidData, "Invalid firmlink table");
    let mut paths = Vec::new();
    for line in table.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (source, destination) =
            line.split_once('\t').ok_or_else(invalid)?;
        let source = source.trim().strip_prefix('/').ok_or_else(invalid)?;
        let destination = destination.trim();
        if destination.contains('\t') {
            return Err(invalid());
        }
        for path in [source, destination] {
            if path.is_empty()
                || Path::new(path).components().any(|part| {
                    !matches!(part, std::path::Component::Normal(_))
                })
            {
                return Err(invalid());
            }
        }
        paths.push(PathBuf::from(destination));
    }
    if paths.is_empty() {
        return Err(invalid());
    }
    Ok(paths)
}

/// The top of the disk `path` lives on: its mount point, from `statfs`.
///
/// The Data volume answers `/System/Volumes/Data`, but the disk a user
/// thinks of is `/`, which shows the same files under the names Finder uses
/// and adds the system volume beside them.
#[cfg(target_os = "macos")]
pub fn volume_root_for(path: &Path) -> Option<PathBuf> {
    let stat = rustix::fs::statfs(path).ok()?;
    let mount = PathBuf::from(c_chars(&stat.f_mntonname));
    if mount.as_os_str().is_empty() {
        return None;
    }
    Some(if mount == Path::new(MACOS_DATA_VOLUME) {
        PathBuf::from("/")
    } else {
        mount
    })
}

/// The device a path's filesystem is mounted from, such as
/// `/dev/disk3s5`, from `statfs`.
#[cfg(target_os = "macos")]
pub fn device_for(path: &Path) -> Option<String> {
    // `/` is a snapshot of the system volume (`disk3s1s1`); name the disk
    // the user's files are on instead, which is what the meter measures.
    let path = if path == Path::new("/") {
        Path::new(MACOS_DATA_VOLUME)
    } else {
        path
    };
    let stat = rustix::fs::statfs(path).ok()?;
    let device = c_chars(&stat.f_mntfromname);
    (!device.is_empty()).then_some(device)
}

/// A NUL-terminated C string field as text.
#[cfg(target_os = "macos")]
fn c_chars(field: &[std::ffi::c_char]) -> String {
    let bytes: Vec<u8> = field
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Nothing to leave out by path on Windows.
///
/// There, the only way into another volume below `root` is a folder that
/// volume is mounted on, which is a reparse point the walk treats as a link
/// and does not enter unless links are followed; other drives are separate
/// trees altogether.
#[cfg(windows)]
#[allow(
    clippy::unnecessary_wraps,
    reason = "the Option is the Unix answer when the mount table is missing"
)]
pub const fn foreign_mounts_for(_root: &Path) -> Option<Vec<PathBuf>> {
    Some(Vec::new())
}

/// A mounted volume the picker can switch the scan to: where it is mounted
/// and how much room it has. Listed by [`volumes`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Volume {
    /// Where the volume is mounted: `C:\` on Windows, `/` or `/home` on
    /// Linux, `/` on macOS.
    pub point: PathBuf,
    /// What is mounted there, when the table names it: a device such as
    /// `/dev/nvme0n1p2`, or a name like `tmpfs`.
    pub device: Option<String>,
    /// Free space on the volume now; `None` when it cannot be read.
    pub space: Option<SpaceInfo>,
}

/// Every volume worth offering as a scan root, fullest first.
///
/// Pseudo filesystems (`/proc`, `/sys`, tmpfs, …), snapshot subvolumes and
/// automount points are left out: switching the scan to one of those would
/// measure the wrong thing, the same reason [`foreign_mounts`] keeps a scan
/// from entering them. Same-device mounts remain individually selectable:
/// a scan no longer crosses into another mount implicitly.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn volumes() -> Vec<Volume> {
    let Ok(table) = std::fs::read_to_string("/proc/self/mounts") else {
        return Vec::new();
    };
    volumes_in(&parse_mounts(&table))
}

/// Read root candidates without opening them, measuring free space, or
/// touching network mounts. Discovery is not permission to start scanning.
pub fn volume_roots() -> io::Result<Vec<Volume>> {
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let mounts = mount_table()
            .ok_or_else(|| io::Error::other("cannot read mount table"))?;
        Ok(volume_roots_in(&mounts))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(macos_volume_roots()?
            .into_iter()
            .map(|point| Volume {
                point,
                device: None,
                space: None,
            })
            .collect())
    }
    #[cfg(windows)]
    {
        Ok(crate::windows::mount_points()
            .into_iter()
            .map(|point| Volume {
                point,
                device: None,
                space: None,
            })
            .collect())
    }
}

/// Every mount point on this machine, hidden ones included, read from the
/// mount table without probing any of them. The chooser asks whether a
/// recent root's volume is still mounted with this.
pub fn mount_points() -> io::Result<Vec<PathBuf>> {
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Ok(mount_table()
            .ok_or_else(|| io::Error::other("cannot read mount table"))?
            .into_iter()
            .map(|mount| mount.point)
            .collect())
    }
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("mount").output()?;
        if !output.status.success() {
            return Err(io::Error::other("cannot list mounted volumes"));
        }
        Ok(parse_macos_mounts(&String::from_utf8_lossy(&output.stdout)))
    }
    #[cfg(windows)]
    {
        Ok(crate::windows::mount_points())
    }
}

/// Root candidates from a mount table; deliberately never calls statvfs.
pub fn volume_roots_in(mounts: &[Mount]) -> Vec<Volume> {
    let mut seen: Vec<&Mount> = Vec::new();
    for mount in mounts {
        if !is_volume_candidate(mount) {
            continue;
        }
        // Nested mounts are not traversed. Even mounts sharing a device
        // must remain individually selectable; only overmounts collapse.
        if seen.iter().any(|known| known.point == mount.point) {
            continue;
        }
        seen.push(mount);
    }
    let mut volumes: Vec<Volume> = seen
        .iter()
        .map(|mount| Volume {
            point: mount.point.clone(),
            device: Some(mount.source.clone()),
            space: None,
        })
        .collect();
    volumes.sort_by(|left, right| left.point.cmp(&right.point));
    volumes
}

/// [`volumes`] over a given mount table, for testing.
pub fn volumes_in(mounts: &[Mount]) -> Vec<Volume> {
    let mut volumes = volume_roots_in(mounts);
    for volume in &mut volumes {
        volume.space = space_info(&volume.point).ok();
    }
    sort_by_free_space(&mut volumes);
    volumes
}

/// Fullest first; an unreadable volume sorts last.
fn sort_by_free_space(volumes: &mut [Volume]) {
    volumes.sort_by_key(|volume| {
        (
            volume.space.is_none(),
            volume.space.map_or(0, |space| space.available),
            volume.point.clone(),
        )
    });
}

/// Whether the mount is a real disk worth scanning: a device-backed
/// filesystem that is not a snapshot, an automount point, or one of the
/// pseudo filesystems the scan itself refuses to enter.
fn is_volume_candidate(mount: &Mount) -> bool {
    if is_snapshot(mount) {
        return false;
    }
    if mount
        .options
        .split(',')
        .any(|option| option == "automounted" || option.starts_with("autofs"))
    {
        return false;
    }
    // Sub-mounts under `/proc`, `/sys` and `/dev` (such as
    // `/proc/sys/fs/binfmt_misc` or `/sys/fs/bpf`) are kernel and device
    // interfaces, not storage volumes to offer for a scan.
    if mount.point.starts_with("/proc")
        || mount.point.starts_with("/sys")
        || mount.point.starts_with("/dev")
    {
        return false;
    }
    !matches!(
        mount.fstype.as_str(),
        "autofs"
            | "binfmt_misc"
            | "bpf"
            | "cgroup"
            | "cgroup2"
            | "configfs"
            | "debugfs"
            | "devpts"
            | "devtmpfs"
            | "efivarfs"
            | "fuse.portal"
            | "fusectl"
            | "hugetlbfs"
            | "mqueue"
            | "nsfs"
            | "overlay"
            | "proc"
            | "pstore"
            | "ramfs"
            | "securityfs"
            | "sysfs"
            | "tmpfs"
            | "tracefs"
    )
}

/// Every volume worth offering as a scan root, fullest first.
///
/// The roots [`macos_offers_root`] keeps: the Data volume's second mount is
/// the same disk under another name, and `/` already shows it through the
/// firmlinks joined into it.
#[cfg(target_os = "macos")]
pub fn volumes() -> Vec<Volume> {
    let Ok(points) = macos_volume_roots() else {
        return Vec::new();
    };
    let mut volumes: Vec<Volume> = points
        .iter()
        .map(|point| Volume {
            point: point.clone(),
            device: device_for(point),
            space: display_space_info(point).ok(),
        })
        .collect();
    sort_by_free_space(&mut volumes);
    volumes
}

/// Every place a volume is mounted that can be scanned.
///
/// Drive roots such as `D:\` and folders a volume is mounted on. Unready
/// drives (an empty card reader reports a path but no space) are left out,
/// since there is nothing to measure there.
#[cfg(windows)]
pub fn volumes() -> Vec<Volume> {
    let mut volumes: Vec<Volume> = crate::windows::mount_points()
        .into_iter()
        .filter_map(|point| {
            space_info(&point).ok().map(|space| Volume {
                point,
                device: None,
                space: Some(space),
            })
        })
        .collect();
    sort_by_free_space(&mut volumes);
    volumes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_estimates_require_a_whole_volume_and_known_used_space() {
        let space = Some(SpaceInfo {
            total: 1000,
            free: 100,
            available: 80,
            native: None,
        });
        let root = Path::new("/");
        let estimate = |path, disk, space, platform| {
            scan_volume_used(path, disk, space, platform)
        };
        assert_eq!(estimate(root, Some(root), space, "linux"), Some(900));
        assert_eq!(estimate(root, None, space, "linux"), None);
        assert_eq!(estimate(root, Some(root), None, "linux"), None);
        assert_eq!(
            estimate(root, Some(root), Some(SpaceInfo::default()), "linux"),
            None
        );
        assert_eq!(
            estimate(Path::new("/home"), Some(root), space, "linux"),
            None
        );
        let data = Path::new("/System/Volumes/Data");
        assert_eq!(estimate(data, Some(root), space, "macos"), Some(900));
        assert_eq!(estimate(data, Some(root), space, "linux"), None);
        assert_eq!(estimate(data, None, space, "macos"), None);
    }

    const OMARCHY: &str = "\
sys /sys sysfs rw 0 0
run /run tmpfs rw 0 0
/dev/mapper/root / btrfs rw,subvolid=256,subvol=/@ 0 0
/dev/mapper/root /home btrfs rw,subvolid=257,subvol=/@home 0 0
/dev/mapper/root /var/log btrfs rw,subvolid=258,subvol=/@log 0 0
/dev/mapper/root /.snapshots btrfs rw,subvolid=260,subvol=/@snapshots 0 0
/dev/nvme0n1p1 /boot vfat rw 0 0
systemd-1 /mnt/nas-home autofs rw,direct 0 0
tmpfs /tmp tmpfs rw 0 0
portal /run/user/1000/doc fuse.portal rw 0 0
";

    const MOUNTINFO: &str = "\
22 1 0:21 /@ / rw,relatime - btrfs /dev/mapper/root rw,subvol=/@
23 22 0:21 /@home /home rw,relatime - btrfs /dev/mapper/root rw,subvol=/@home
24 22 0:21 /@log /var/log rw,relatime - btrfs /dev/mapper/root rw,subvol=/@log
25 22 0:21 /@snapshots /.snapshots rw - btrfs /dev/mapper/root rw
26 22 0:30 / /data rw,relatime shared:5 - btrfs /dev/mapper/data rw
27 22 0:30 / /mnt/data rw,relatime shared:5 - btrfs /dev/mapper/data rw
28 22 0:31 / /tmp rw - tmpfs tmpfs rw
29 22 259:3 / /boot rw - vfat /dev/nvme0n1p1 rw
";

    fn repeated(table: &str, root: &str) -> Vec<PathBuf> {
        let mut paths =
            repeated_mounts(&parse_mountinfo(table), Path::new(root));
        paths.sort();
        paths
    }

    #[test]
    fn subvolumes_are_not_repeats_but_a_second_mount_of_a_disk_is() {
        assert_eq!(repeated(MOUNTINFO, "/"), [PathBuf::from("/mnt/data")]);
        assert!(repeated(MOUNTINFO, "/home/tobi").is_empty());
        assert!(repeated(MOUNTINFO, "/data").is_empty());
        assert!(
            repeated(MOUNTINFO, "/mnt/data").is_empty(),
            "the view that was asked for is scanned"
        );
    }

    #[test]
    fn a_bind_mount_inside_the_scan_is_left_out() {
        let table = format!(
            "{MOUNTINFO}30 23 0:21 /@home/tobi/src /srv/src rw - btrfs /dev/mapper/root rw\n"
        );
        assert_eq!(
            repeated(&table, "/"),
            [PathBuf::from("/mnt/data"), PathBuf::from("/srv/src")]
        );
        // From home, the original is outside the scan: nothing repeats.
        assert!(repeated(&table, "/home/tobi").is_empty());
        assert!(repeated(&table, "/srv").is_empty());
    }

    #[test]
    fn the_top_of_a_btrfs_disk_beside_its_subvolumes_is_counted_once() {
        let table = format!(
            "{MOUNTINFO}31 22 0:21 / /mnt/top rw - btrfs /dev/mapper/root rw\n"
        );
        // The root cannot be left out, so its copy under /mnt/top is; the
        // other subvolumes are seen under /mnt/top instead of twice.
        assert_eq!(
            repeated(&table, "/"),
            [
                PathBuf::from("/.snapshots"),
                PathBuf::from("/home"),
                PathBuf::from("/mnt/data"),
                PathBuf::from("/mnt/top/@"),
                PathBuf::from("/var/log"),
            ]
        );
    }

    #[test]
    fn unrelated_tmpfs_mounts_are_not_duplicates() {
        let table = "1 0 8:1 / / rw - ext4 /dev/root rw\n\
                     2 1 0:20 / /one rw - tmpfs tmpfs rw\n\
                     3 1 0:21 / /two rw - tmpfs tmpfs rw\n";
        assert!(repeated(table, "/").is_empty());
        let alias =
            format!("{table}4 1 0:20 / /three rw - tmpfs different-name rw\n");
        assert_eq!(repeated(&alias, "/"), [PathBuf::from("/three")]);
    }

    #[test]
    fn hidden_original_and_nested_mounts_are_preserved() {
        let hidden = "1 0 8:1 / / rw - ext4 /dev/root rw\n\
                      2 1 0:20 / /data rw - tmpfs tmpfs rw\n\
                      3 2 8:1 /data/source /data/bind rw - ext4 /dev/root rw\n";
        assert!(repeated(hidden, "/").is_empty());
        let nested = "1 0 8:1 / / rw - ext4 /dev/root rw\n\
                      2 1 8:1 /original /view rw - ext4 /dev/root rw\n\
                      3 2 0:20 / /view/unique rw - tmpfs tmpfs rw\n";
        assert!(repeated(nested, "/").is_empty());
    }

    #[test]
    fn excluded_views_cannot_replace_visible_files() {
        let mounts = parse_mountinfo(
            "1 0 8:1 / / rw - ext4 /dev/root rw\n\
                                     2 1 8:1 /original /view rw - ext4 /dev/root rw\n",
        );
        assert!(
            repeated_mounts_excluding(
                &mounts,
                Path::new("/"),
                &[PathBuf::from("/original")]
            )
            .is_empty()
        );
    }

    #[test]
    fn btrfs_subvolume_devices_can_differ() {
        let table = "1 0 0:20 /@ / rw - btrfs /dev/root rw\n\
                     2 1 0:21 /@home /home rw - btrfs /dev/root rw\n\
                     3 1 0:22 / /top rw - btrfs /dev/root rw\n";
        assert_eq!(
            repeated(table, "/"),
            [PathBuf::from("/home"), PathBuf::from("/top/@")]
        );
    }

    #[test]
    fn mountinfo_escapes_are_decoded_once() {
        let mounts = parse_mountinfo(
            "not a mount line\n\
             40 22 8:1 /a\\040b /media/My\\040Disk\\134040 rw - ext4 /dev/sda1 rw\n",
        );
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].fs_root, Path::new("/a b"));
        assert_eq!(mounts[0].point, Path::new("/media/My Disk\\040"));
        assert_eq!(mounts[0].source, "/dev/sda1");
        assert_eq!(mounts[0].fstype, "ext4");
    }

    #[test]
    fn mounts_escapes_are_decoded_once() {
        let table = "/dev/sda1 /media/My\\040Disk\\134040 ext4 rw 0 0\n\
                     //nas/My\\040Share /mnt/tab\\011name cifs rw 0 0\n";
        let mounts = parse_mounts(table);
        assert_eq!(mounts.len(), 2);
        assert_eq!(mounts[0].point, Path::new("/media/My Disk\\040"));
        assert_eq!(mounts[1].point, Path::new("/mnt/tab\tname"));
        assert_eq!(mounts[1].source, "//nas/My Share");
        assert_eq!(
            device_in(table, Path::new("/media/My Disk\\040/a")).as_deref(),
            Some("/dev/sda1")
        );
        assert_eq!(
            device_in(table, Path::new("/mnt/tab\tname/a")).as_deref(),
            Some("//nas/My Share")
        );
    }

    #[test]
    fn mount_sources_decode_tabs_newlines_and_literal_escape_text_once() {
        let source = "//nas/My Share\ttab\nline\\040";
        let table = "//nas/My\\040Share\\011tab\\012line\\134040 /mnt/share cifs rw 0 0\n";
        let mounts = parse_mounts(table);
        assert_eq!(mounts[0].source, source);
        assert_eq!(
            device_in(table, Path::new("/mnt/share/child")).as_deref(),
            Some(source)
        );
        assert_eq!(device_in(table, Path::new("/mnt/share-other")), None);
        let info = "1 0 0:1 / /mnt/share rw - cifs //nas/My\\040Share\\011tab\\012line\\134040 rw\n";
        assert_eq!(parse_mountinfo(info)[0].source, mounts[0].source);
    }

    #[test]
    fn volumes_with_least_space_come_first_and_unknowns_last() {
        let volume = |name: &str, available: Option<u64>| Volume {
            point: PathBuf::from(name),
            device: None,
            space: available.map(|available| SpaceInfo {
                total: 100,
                free: available,
                available,
                native: None,
            }),
        };
        let mut volumes = vec![
            volume("unknown", None),
            volume("roomy", Some(90)),
            volume("full", Some(0)),
            volume("nearly-full", Some(5)),
        ];
        sort_by_free_space(&mut volumes);
        let names: Vec<_> = volumes.iter().map(|v| v.point.clone()).collect();
        assert_eq!(
            names,
            ["full", "nearly-full", "roomy", "unknown"].map(PathBuf::from)
        );
    }

    #[test]
    fn discovery_candidates_do_not_probe_unavailable_mounts() {
        let table = parse_mounts(
            "/dev/root /not-present-disktree-root ext4 rw 0 0\n\
             /dev/root /not-present-disktree-bind ext4 rw 0 0\n\
             server:/share /unreachable-disktree-network nfs rw 0 0\n\
             systemd-1 /untriggered-disktree-autofs autofs rw 0 0\n",
        );
        let volumes = volume_roots_in(&table);
        assert_eq!(volumes.len(), 3);
        assert!(volumes.iter().all(|volume| volume.space.is_none()));
        assert!(
            !volumes.iter().any(|volume| volume.point
                == Path::new("/untriggered-disktree-autofs"))
        );
    }

    #[test]
    fn strict_scan_boundaries_include_same_device_and_bind_mounts() {
        let mounts = parse_mounts(
            "/dev/root / btrfs rw 0 0\n\
             /dev/root /home btrfs rw,subvol=@home 0 0\n\
             /dev/root /bind btrfs rw 0 0\n\
             /dev/other /external ext4 rw 0 0\n",
        );
        let boundaries = mount_boundaries(&mounts, Path::new("/"));
        assert_eq!(
            boundaries,
            ["/home", "/bind", "/external"].map(PathBuf::from)
        );
        assert!(mount_boundaries(&mounts, Path::new("/home")).is_empty());
    }

    #[test]
    fn a_volume_includes_its_subvolumes_and_nothing_else() {
        let mounts = parse_mounts(OMARCHY);
        let mut foreign = foreign_mounts(&mounts, Path::new("/"));
        foreign.sort();
        let expected: Vec<PathBuf> = [
            "/.snapshots",
            "/boot",
            "/mnt/nas-home",
            "/run",
            "/run/user/1000/doc",
            "/sys",
            "/tmp",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(foreign, expected, "/home and /var/log are the same disk");
    }

    #[test]
    fn volume_candidates_are_real_disks_not_pseudo_filesystems() {
        let mounts = parse_mounts(OMARCHY);
        let points: Vec<PathBuf> = volumes_in(&mounts)
            .iter()
            .map(|volume| volume.point.clone())
            .collect();
        // Same-device subvolumes stay selectable because a scan of the
        // parent now stops at their mount boundaries.
        assert!(points.contains(&PathBuf::from("/")), "{points:?}");
        assert!(points.contains(&PathBuf::from("/boot")), "{points:?}");
        assert!(points.contains(&PathBuf::from("/home")), "{points:?}");
        assert!(points.contains(&PathBuf::from("/var/log")), "{points:?}");
    }

    #[test]
    fn kernel_pseudo_filesystems_are_excluded_from_volume_candidates() {
        let table = "\
/dev/sda1 / ext4 rw 0 0
/dev/sdb1 /home ext4 rw 0 0
proc /proc proc rw 0 0
binfmt_misc /proc/sys/fs/binfmt_misc binfmt_misc rw 0 0
sysfs /sys sysfs rw 0 0
bpf /sys/fs/bpf bpf rw 0 0
efivarfs /sys/firmware/efi/efivars efivarfs rw 0 0
devtmpfs /dev devtmpfs rw 0 0
devpts /dev/pts devpts rw 0 0
none /mnt/ramdisk ramfs rw 0 0
";
        let volumes = volume_roots_in(&parse_mounts(table));
        assert!(volumes.iter().all(|volume| volume.space.is_none()));
        let points: Vec<_> = volumes
            .iter()
            .map(|volume| volume.point.as_path())
            .collect();
        assert_eq!(
            points,
            [Path::new("/"), Path::new("/home")],
            "only real storage disks remain as volume candidates"
        );
    }

    #[test]
    fn discovery_filters_types_and_whole_kernel_path_components() {
        let mounts = parse_mounts(
            "unknown /proc/unknown unknown rw 0 0\n\
             unknown /sys/unknown unknown rw 0 0\n\
             unknown /dev/unknown unknown rw 0 0\n\
             none /mnt/binfmt binfmt_misc rw 0 0\n\
             none /mnt/bpf bpf rw 0 0\n\
             none /mnt/efi efivarfs rw 0 0\n\
             none /mnt/ram ramfs rw 0 0\n\
             /dev/a /process ext4 rw 0 0\n\
             /dev/b /system btrfs rw 0 0\n\
             nas:/disk /device nfs rw 0 0\n",
        );
        let roots = volume_roots_in(&mounts);
        let points: Vec<_> = roots.iter().map(|v| v.point.as_path()).collect();
        assert_eq!(
            points,
            [
                Path::new("/device"),
                Path::new("/process"),
                Path::new("/system")
            ]
        );
        assert!(roots.iter().all(|v| v.space.is_none()));
    }

    #[test]
    fn separate_home_disk_is_its_own_volume() {
        let separate = parse_mounts(
            "/dev/sda1 / ext4 rw 0 0\n/dev/sdb1 /home ext4 rw 0 0\n",
        );
        let points: Vec<PathBuf> = volumes_in(&separate)
            .iter()
            .map(|volume| volume.point.clone())
            .collect();
        assert!(points.contains(&PathBuf::from("/")), "{points:?}");
        assert!(points.contains(&PathBuf::from("/home")), "{points:?}");
    }

    #[test]
    fn the_whole_disk_is_the_top_of_the_home_volume() {
        let mounts = parse_mounts(OMARCHY);
        let root = volume_root(&mounts, Path::new("/home/tobi"));
        assert_eq!(root, Some(PathBuf::from("/")), "@home is on the root disk");
        let separate = parse_mounts(
            "/dev/sda1 / ext4 rw 0 0\n/dev/sdb1 /home ext4 rw 0 0\n",
        );
        let root = volume_root(&separate, Path::new("/home/tobi"));
        assert_eq!(root, Some(PathBuf::from("/home")), "a separate home disk");
    }

    #[test]
    fn a_home_scan_has_no_foreign_mounts_here() {
        let mounts = parse_mounts(OMARCHY);
        assert!(foreign_mounts(&mounts, Path::new("/home/tobi")).is_empty());
    }

    #[test]
    fn attribution_lookup_work_stops_at_the_mount_prefix() {
        let root = Path::new("/scan");
        let mount = |point, source: &str| Mount {
            point,
            source: source.into(),
            fstype: "ext4".into(),
            options: "rw".into(),
        };
        let mut mounts = vec![mount(root.to_path_buf(), "root")];
        mounts.extend((0..64).map(|i| {
            let source = if i % 2 == 0 { "root" } else { "other" };
            mount(root.join(format!("share-{i}")), source)
        }));
        let indexed = attribution_for(Some(&mounts), root);

        let depths = [32, 64, 128];
        let counts = depths.map(|depth| {
            let suffix: PathBuf =
                std::iter::repeat_n("branch", depth).collect();
            ATTRIBUTION_HASHED_COMPONENTS.set(0);
            for mount in &mounts[1..] {
                let path = mount.point.join(&suffix).join("file");
                assert_eq!(
                    indexed(&path),
                    attribution_in(&mounts, root, &path)
                );
            }
            ATTRIBUTION_HASHED_COMPONENTS.get()
        });
        eprintln!(
            "hashed components for 64 targets at depths {depths:?}: {counts:?}"
        );
        let budget = mounts[1..]
            .iter()
            .map(|mount| mount.point.components().count() + 1)
            .sum::<usize>();
        assert!(
            counts.into_iter().all(|work| work <= budget),
            "{counts:?} exceeded {budget}"
        );
    }

    #[test]
    fn indexed_attribution_matches_linear_covering_on_ambiguous_tables() {
        let mounts = parse_mounts(
            "/dev/root /scan btrfs rw 0 0\n\
             /dev/old /scan/stack ext4 rw 0 0\n\
             /dev/root /scan/stack ext4 rw 0 0\n\
             /dev/other /scan////////////////nested// ext4 rw 0 0\n\
             /dev/root /scan/nested ext4 rw 0 0\n\
             /dev/root /scan/nested/deeper ext4 rw 0 0\n\
             /dev/root /scan/.snapshots btrfs rw,subvol=/@snapshots 0 0\n",
        );
        for root in ["/scan", "/scan/stack", "/scan/nested", "/unplaced"] {
            let root = Path::new(root);
            let indexed = attribution_for(Some(&mounts), root);
            for path in [
                "/scan/stack/file",
                "/scan/nested/file",
                "/scan/nested/deeper/file",
                "/scan/nested-sibling/file",
                "/scan/.snapshots/1/file",
                "/unplaced/file",
            ] {
                let path = Path::new(path);
                assert_eq!(indexed(path), attribution_in(&mounts, root, path));
            }
        }
    }

    #[test]
    fn a_volume_keeps_its_subvolumes_and_loses_everything_else() {
        let mounts = parse_mounts(OMARCHY);
        let there = |path: &str| {
            attribution(Some(&mounts), Path::new("/"), Path::new(path))
        };
        assert_eq!(there("/home/tobi/cache"), Attribution::Scanned);
        assert_eq!(there("/var/log/journal"), Attribution::Scanned);
        assert_eq!(there("/boot/vmlinuz"), Attribution::Other);
        assert_eq!(there("/mnt/nas-home/x"), Attribution::Other);
        assert_eq!(there("/tmp/x"), Attribution::Other);
        assert_eq!(
            there("/.snapshots/12/x"),
            Attribution::Other,
            "snapshot blocks are shared with the live files"
        );
        // Asking for the snapshot itself measures the snapshot, so its own
        // files are the space that report goes up by.
        assert_eq!(
            attribution(
                Some(&mounts),
                Path::new("/.snapshots"),
                Path::new("/.snapshots/12/x")
            ),
            Attribution::Scanned
        );
        // The same disk under a home of its own is one volume throughout,
        // and the root disk beside it is not.
        let separate = parse_mounts(
            "/dev/sda1 / ext4 rw 0 0\n/dev/sdb1 /home ext4 rw 0 0\n",
        );
        assert_eq!(
            attribution(
                Some(&separate),
                Path::new("/home/tobi"),
                Path::new("/home/tobi/x")
            ),
            Attribution::Scanned
        );
        assert_eq!(
            attribution(
                Some(&separate),
                Path::new("/home/tobi"),
                Path::new("/var/tmp/x")
            ),
            Attribution::Other
        );
    }

    /// openSUSE boots from a Snapper snapshot, so `/` itself is one; the
    /// scan still walks `/var` and `/home`, and so does the projection.
    #[test]
    fn a_root_booted_from_a_snapshot_keeps_its_subvolumes() {
        let mounts = parse_mounts(
            "/dev/vda2 / btrfs rw,subvol=/@/.snapshots/1/snapshot 0 0\n\
             /dev/vda2 /var btrfs rw,subvol=/@/var 0 0\n\
             /dev/vda2 /home btrfs rw,subvol=/@/home 0 0\n",
        );
        assert!(foreign_mounts(&mounts, Path::new("/")).is_empty());
        for path in ["/var/cache/x", "/home/me/x", "/usr/x"] {
            assert_eq!(
                attribution(Some(&mounts), Path::new("/"), Path::new(path)),
                Attribution::Scanned,
                "{path}"
            );
        }
    }

    #[test]
    fn a_table_that_does_not_place_a_path_claims_nothing() {
        let partial = parse_mounts("/dev/sdb1 /data ext4 rw 0 0\n");
        assert_eq!(
            attribution(
                Some(&partial),
                Path::new("/srv/scan"),
                Path::new("/srv/scan/x")
            ),
            Attribution::Unknown,
            "the root is not in the table"
        );
        assert_eq!(
            attribution(
                Some(&partial),
                Path::new("/data/scan"),
                Path::new("/srv/scan/x")
            ),
            Attribution::Unknown,
            "the marked path is not in it either"
        );
        assert_eq!(
            attribution(Some(&[]), Path::new("/"), Path::new("/x")),
            Attribution::Unknown,
            "an empty table places nothing"
        );
    }

    #[test]
    fn without_a_table_the_same_place_is_one_volume() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let marked = temp.path().join("marked");
        std::fs::write(&marked, b"x").expect("write");
        assert_eq!(
            attribution(None, temp.path(), &marked),
            Attribution::Scanned,
            "one place cannot be two volumes"
        );
    }

    #[test]
    #[cfg(not(any(target_os = "macos", windows)))]
    fn the_machine_table_places_a_path_on_this_volume() {
        let Some(mounts) = mount_table() else {
            return;
        };
        let temp = std::env::temp_dir();
        assert_eq!(
            attribution(Some(&mounts), &temp, &temp),
            Attribution::Scanned,
            "{:?}",
            mounts.iter().map(|mount| &mount.point).collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_device_is_the_longest_matching_mount() {
        let table = "\
/dev/nvme0n1p2 / btrfs rw 0 0
tmpfs /tmp tmpfs rw 0 0
/dev/sda1 /home/tobi/big\\040disk ext4 rw 0 0
";
        let device = |path: &str| device_in(table, Path::new(path));
        assert_eq!(device("/home/tobi").as_deref(), Some("/dev/nvme0n1p2"));
        assert_eq!(device("/tmp/x").as_deref(), Some("tmpfs"));
        assert_eq!(
            device("/home/tobi/big disk/a").as_deref(),
            Some("/dev/sda1"),
            "escaped spaces in mount points"
        );
    }

    #[test]
    fn macos_mount_points_keep_spaces_and_brackets() {
        let output = "\
/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)
devfs on /dev (devfs, local, nobrowse)
/dev/disk3s5 on /System/Volumes/Data (apfs, local, journaled, nobrowse)
map auto_home on /System/Volumes/Data/home (autofs, automounted, nobrowse)
/dev/disk5s1 on /Volumes/My Disk (2) (apfs, local, nodev, nosuid)
//tobi@nas/share on /Volumes/share on nas (smbfs, nodev, nosuid)
";
        let points: Vec<PathBuf> = [
            "/",
            "/dev",
            MACOS_DATA_VOLUME,
            "/System/Volumes/Data/home",
            "/Volumes/My Disk (2)",
            "/Volumes/share on nas",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(parse_macos_mounts(output), points);
    }

    /// What a Mac with an external disk, a Time Machine disk and one
    /// browsed backup prints; only the disks Finder shows are offered.
    #[test]
    fn macos_offers_the_disks_finder_shows() {
        let mounts = "\
/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)
devfs on /dev (devfs, local, nobrowse)
/dev/disk3s6 on /System/Volumes/VM (apfs, local, noexec, journaled, noatime, nobrowse)
/dev/disk3s2 on /System/Volumes/Preboot (apfs, local, journaled, nobrowse)
/dev/disk2s3 on /System/Volumes/Hardware (apfs, local, journaled, nobrowse)
/dev/disk3s5 on /System/Volumes/Data (apfs, local, journaled, nobrowse, protect, root data)
map auto_home on /System/Volumes/Data/home (autofs, automounted, nobrowse)
/dev/disk5s1 on /Library/Developer/CoreSimulator/Volumes/iOS_21A342 (apfs, local, nodev, nosuid, read-only, journaled, noatime, nobrowse)
/dev/disk7s1 on /Volumes/Archive (apfs, local, nodev, nosuid, journaled, noowners)
/dev/disk8s2 on /Volumes/Backups (apfs, local, nodev, nosuid, journaled, noowners)
/dev/disk8s3 on /Volumes/.timemachine/6F1C/2026-11-18-091500.backup (apfs, local, nodev, nosuid, read-only, journaled)
/dev/disk9s1 on /Volumes/My Disk (2) (apfs, local, nodev, nosuid, journaled, noowners)
//me@nas/share on /Volumes/share on nas (smbfs, nodev, nosuid, mounted by me)
";
        let destinations = "\
====================================================
Name          : Backups
Kind          : Local
Mount Point   : /Volumes/Backups
ID            : 4E9BB43D-E969-4085-AA43-62D321BA9037
";
        let offered: Vec<PathBuf> = [
            "/",
            "/Volumes/Archive",
            "/Volumes/My Disk (2)",
            "/Volumes/share on nas",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(macos_volume_roots_in(mounts, destinations), offered);
        // Without tmutil's answer the backup disk is offered, but its
        // snapshot mounts are still not.
        assert!(
            macos_volume_roots_in(mounts, "")
                .contains(&PathBuf::from("/Volumes/Backups"))
        );
        assert!(
            macos_volume_roots_in(mounts, "").iter().all(|point| {
                !point.starts_with(MACOS_TIME_MACHINE_SNAPSHOTS)
            })
        );
    }

    #[test]
    fn tmutil_names_only_mounted_destinations() {
        let output = "\
====================================================
Name          : Seagate
Kind          : Local
ID            : 4E9BB43D
====================================================
Name          : Backups: Office
Kind          : Local
Mount Point   : /Volumes/Backups: Office
";
        assert_eq!(
            parse_tmutil_destinations(output),
            vec![PathBuf::from("/Volumes/Backups: Office")]
        );
    }

    mod macos_roots {
        use proptest::prelude::*;

        use super::*;

        /// Points across what macOS mounts: the startup disk, devices,
        /// system volumes, snapshots, automounts and ordinary disks.
        fn point() -> impl Strategy<Value = String> {
            prop::sample::select(vec![
                "/",
                "/dev",
                MACOS_DATA_VOLUME,
                "/System/Volumes/VM",
                "/System/Volumes/Data/home",
                "/Volumes/.timemachine/6F1C/1.backup",
                "/Volumes/Archive",
                "/Volumes/Backups",
                "/Volumes/My Disk (2)",
                "/Volumes/share on nas",
            ])
            .prop_map(str::to_owned)
        }

        fn line() -> impl Strategy<Value = (String, String, Vec<String>)> {
            let fstype = prop::sample::select(vec![
                "apfs", "hfs", "smbfs", "devfs", "autofs",
            ]);
            let options = prop::sample::subsequence(
                vec!["local", "nobrowse", "automounted", "read-only"],
                0..=4,
            );
            (point(), fstype, options).prop_map(|(point, fstype, options)| {
                (
                    point,
                    fstype.to_owned(),
                    options.into_iter().map(str::to_owned).collect(),
                )
            })
        }

        /// A mount line Finder would show, judged from the line alone.
        fn browsable(
            point: &str,
            fstype: &str,
            options: &[String],
            backups: &[String],
        ) -> bool {
            point == "/"
                || (!options.iter().any(|option| {
                    option == "nobrowse" || option == "automounted"
                }) && fstype != "devfs"
                    && fstype != "autofs"
                    && point != MACOS_DATA_VOLUME
                    && !point.starts_with("/Volumes/.timemachine/")
                    && !backups.iter().any(|backup| backup == point))
        }

        proptest! {
            /// Every offered root has a line Finder would show, every
            /// point with such a line is offered once, and they keep
            /// `mount`'s order.
            #[test]
            fn offered_roots_are_exactly_the_browsable_mounts(
                lines in prop::collection::vec(line(), 0..12),
                backups in prop::collection::vec(point(), 0..3),
            ) {
                let table = lines
                    .iter()
                    .enumerate()
                    .map(|(n, (point, fstype, options))| {
                        let mut flags = vec![fstype.clone()];
                        flags.extend(options.iter().cloned());
                        format!("/dev/disk{n} on {point} ({})", flags.join(", "))
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let destinations = backups
                    .iter()
                    .map(|point| format!("Mount Point   : {point}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let offered = macos_volume_roots_in(&table, &destinations);
                let mut expected: Vec<PathBuf> = Vec::new();
                for (point, fstype, options) in &lines {
                    let point_path = PathBuf::from(point);
                    if browsable(point, fstype, options, &backups)
                        && !expected.contains(&point_path)
                    {
                        expected.push(point_path);
                    }
                }
                prop_assert_eq!(offered, expected);
            }
        }
    }

    #[test]
    fn macos_restricts_data_aliases_but_direct_data_scans_are_unrestricted() {
        let skipped = never_scanned(Path::new("/"), Path::new("/"));
        let below_system =
            never_scanned(Path::new("/System/"), Path::new("/System"));
        let inside =
            never_scanned(Path::new("/Users/tobi"), Path::new("/Users/tobi"));
        let itself = never_scanned(
            Path::new(MACOS_DATA_VOLUME),
            Path::new(MACOS_DATA_VOLUME),
        );
        if cfg!(target_os = "macos") {
            assert_eq!(skipped, vec![PathBuf::from("/Network")]);
            assert!(below_system.is_empty());
            assert_eq!(
                data_volume_below(Path::new("/spelling"), Path::new("/System")),
                Some(PathBuf::from("/spelling/Volumes/Data"))
            );
        } else {
            assert!(skipped.is_empty() && below_system.is_empty());
        }
        assert!(inside.is_empty());
        assert!(itself.is_empty(), "asking for it by name scans it");
        assert_eq!(
            data_volume_below(
                Path::new(MACOS_DATA_VOLUME),
                Path::new(MACOS_DATA_VOLUME)
            ),
            None
        );
        assert_eq!(
            data_volume_below(
                Path::new("/Users/tobi"),
                Path::new("/Users/tobi")
            ),
            None
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        // A disk meter partitions physical capacity. Space macOS might
        // reclaim and usage of just one APFS group cannot replace either
        // side of that partition.
        #[test]
        fn disk_meter_partitions_capacity_without_crediting_reclaimable_space(
            raw_free in 0_u64..1_000_000,
            reserve in 0_u64..1_000_000,
            purgeable in 1_u64..1_000_000,
            auxiliary in 1_u64..1_000_000,
            retained in 0_u64..1_000_000,
            removal in 0_u64..4_000_000,
        ) {
            let total = raw_free + reserve + purgeable + auxiliary + retained;
            let space = SpaceInfo {
                total, free: raw_free + reserve, available: raw_free,
                native: Some(NativeSpace {
                    used: Some(purgeable + retained),
                    available: Some(raw_free + purgeable),
                }),
            };
            for (sample, expected_free) in [
                (space, raw_free),
                (space.after_removing(removal),
                    (raw_free + removal).min(total)),
            ] {
                proptest::prop_assert_eq!(
                    sample.display_available(), expected_free
                );
                proptest::prop_assert_eq!(
                    sample.display_used() + sample.display_available(), total
                );
            }
        }

        // Exclusions must be exactly the destinations, including spaces
        // and nested paths, rather than their top-level parents.
        #[test]
        fn firmlink_exclusions_preserve_each_destination(
            destinations in proptest::collection::vec(
                proptest::collection::vec("[a-zA-Z ]{1,12}", 1..5),
                1..25,
            ),
        ) {
            let destinations: Vec<_> = destinations.into_iter()
                .map(|parts| parts.into_iter()
                    .map(|part| format!("entry-{part}-end"))
                    .collect::<Vec<_>>().join("/"))
                .collect();
            let table = destinations.iter().enumerate()
                .fold(String::new(), |mut table, (index, path)| {
                    use std::fmt::Write as _;
                    writeln!(table, "/source-{index}\t{path}").unwrap();
                    table
                });
            let expected: Vec<_> = destinations.iter()
                .map(PathBuf::from).collect();
            proptest::prop_assert_eq!(
                parse_macos_firmlinks(&table).unwrap(), expected
            );
        }
    }

    #[test]
    fn unusable_firmlink_maps_cannot_turn_into_empty_exclusions() {
        for table in [
            "",
            "# no destinations",
            "/Users",
            "/Users\t",
            "/Users\t/Users",
            "/Users\t../Users",
            "/Users\tUsers/../../x",
            "/Users\tUsers\textra",
            "Users\tUsers",
            "/Users\tUsers\nmalformed",
        ] {
            assert!(parse_macos_firmlinks(table).is_err(), "{table:?}");
        }
        assert_eq!(
            parse_macos_firmlinks(
                "# comment\n/Users\tUsers\n\n/System/Library/AssetsV2\tSystem/Library/AssetsV2\n"
            ).unwrap(),
            vec![PathBuf::from("Users"), PathBuf::from("System/Library/AssetsV2")]
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_home_disk_on_macos_is_the_root_and_has_a_device() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let home = home.expect("HOME is set");
        assert_eq!(volume_root_for(&home), Some(PathBuf::from("/")));
        let device = device_for(Path::new("/")).expect("a device");
        assert!(device.starts_with("/dev/disk"), "{device}");
    }

    #[test]
    fn a_real_volume_reports_plausible_numbers() {
        let temp = std::env::temp_dir();
        let space = space_info(&temp).expect("temp dir has a volume");
        assert!(space.total > 0, "{space:?}");
        assert!(space.free <= space.total, "{space:?}");
        assert!(space.available <= space.free, "{space:?}");
        assert!((0.0..=1.0).contains(&space.used_fraction()), "{space:?}");
    }

    #[test]
    fn a_missing_path_reports_the_io_error() {
        let error = space_info(Path::new("/definitely/not/here"))
            .expect_err("no volume");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn projecting_removal_cannot_exceed_the_volume() {
        let space = SpaceInfo {
            total: 1000,
            free: 100,
            available: 100,
            native: None,
        };
        let after = space.after_removing(50);
        assert_eq!(after.available, 150);
        assert_eq!(after.free, 150);
        assert_eq!(after.total, 1000);

        let capped = space.after_removing(10_000);
        assert_eq!(capped.available, 1000);
        assert_eq!(capped.used(), 0);
        assert!((capped.used_fraction() - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn native_group_usage_excludes_other_container_volumes() {
        // Minimal shrunk model: one purgeable byte and one auxiliary byte.
        let space = SpaceInfo {
            total: 2,
            free: 0,
            available: 0,
            native: Some(NativeSpace {
                used: Some(1),
                available: Some(1),
            }),
        };
        assert_eq!(space.used(), 2);
        assert_eq!(space.display_used(), 2);
        assert_eq!(space.display_available(), 0);
        assert_eq!(space.native_used(), Some(1));
        assert_eq!(space.reclaimable_available(), Some(1));
        assert_eq!(space.after_removing(1).display_available(), 1);
        assert_eq!(space.after_removing(2).display_available(), 2);
    }

    #[test]
    fn invalid_native_counters_fall_back_to_raw_measurements() {
        let raw = SpaceInfo {
            total: 100,
            free: 10,
            available: 8,
            native: None,
        };
        for available in [0, 7, 101, u64::MAX] {
            let space = SpaceInfo {
                native: Some(NativeSpace {
                    used: Some(101),
                    available: Some(available),
                }),
                ..raw
            };
            assert_eq!(space.display_used(), raw.total - raw.available);
            assert_eq!(space.display_available(), raw.available);
            assert_eq!(space.native_used(), None);
            assert_eq!(space.reclaimable_available(), None);
            assert_eq!(space.purgeable(), None);
            let after = space.after_removing(5);
            assert_eq!(after.display_used(), after.total - after.available);
            assert_eq!(after.display_available(), after.available);
        }
        let old: SpaceInfo =
            serde_json::from_str(r#"{"total":100,"free":10,"available":8}"#)
                .unwrap();
        assert_eq!(old, raw);
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        // OS volume/group use is an independent counter. Important-usage
        // availability already includes purgeable allocation once; marking
        // that same allocation cannot promise it a second time.
        #[test]
        fn native_display_and_projection_match_the_capacity_model(
            raw_free in 0_u64..1_000_000,
            purgeable in 1_u64..1_000_000,
            auxiliary in 1_u64..1_000_000,
            retained in 0_u64..1_000_000,
            removal in 0_u64..4_000_000,
        ) {
            let total = raw_free + purgeable + auxiliary + retained;
            let os_used = purgeable + retained;
            let os_available = raw_free + purgeable;
            let space = SpaceInfo {
                total, free: raw_free, available: raw_free,
                native: Some(NativeSpace {
                    used: Some(os_used), available: Some(os_available),
                }),
            };
            proptest::prop_assert_eq!(space.native_used(), Some(os_used));
            proptest::prop_assert_eq!(
                space.reclaimable_available(), Some(os_available)
            );
            let after = space.after_removing(removal);
            let expected = os_available.max(
                (raw_free + removal).min(total)
            );
            proptest::prop_assert_eq!(
                after.reclaimable_available(), Some(expected)
            );
            proptest::prop_assert_eq!(
                after.native_used(), Some(os_used.saturating_sub(removal))
            );
            // Raw counters remain the measurement used by removal guards
            // and before/after reports, unaffected by presentation policy.
            proptest::prop_assert_eq!(
                after.available, (raw_free + removal).min(total)
            );
            proptest::prop_assert_eq!(
                space.used(), purgeable + auxiliary + retained
            );
        }
    }

    #[test]
    fn used_fraction_handles_an_empty_volume_report() {
        let space = SpaceInfo::default();
        assert!((space.used_fraction() - 0.0).abs() < f32::EPSILON);
    }
}
