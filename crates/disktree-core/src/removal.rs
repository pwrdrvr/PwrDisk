//! Turning marked paths into deletions, safely.
//!
//! Three things matter here, in this order: never remove something the user did
//! not point at, never descend into a different filesystem, and always be able
//! to say what happened.
//!
//! Two mechanisms are offered:
//!
//! * [`RemovalMode::Permanent`] — `rm -rf --one-file-system` semantics,
//!   implemented here rather than by shelling out, so no path ever reaches a
//!   shell and no filename can be misread as an option.
//! * [`RemovalMode::Trash`] — move to the desktop trash. On macOS that is
//!   always the system Trash, through `NSFileManager`, and on Windows the
//!   Recycle Bin. Elsewhere it is `trash-put`, then `gio trash`, then a
//!   built-in XDG implementation. The backend is detected once and named in
//!   the UI so the user knows what actually happens.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;

mod walk;
#[cfg(all(test, unix))]
pub(crate) use walk::inspect_in_current_pool;
pub(crate) use walk::{Budget as WalkBudget, WalkError, WalkMetrics};
#[cfg(any(not(unix), test))]
pub(crate) use walk::{DirStep, DirectoryWalk, ListingProgress, walk_bounded};
#[cfg(unix)]
pub(crate) use walk::{Visitor as WalkVisitor, inspect};

#[cfg(test)]
thread_local! {
    static NESTING_WORK: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

mod approval;
pub use approval::ApprovalScope;

/// One path the user asked to remove.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub path: PathBuf,
    /// Bytes measured when the path was marked; used for the projection.
    pub bytes: u64,
    pub is_dir: bool,
    pub hidden: bool,
}

/// How a removal should be carried out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemovalMode {
    /// Delete now. Not recoverable.
    #[default]
    Permanent,
    /// Move to the desktop trash so the removal can be undone.
    Trash,
    /// Execute an allowlisted owner command for its explicitly previewed scope.
    OwnerCleanup,
}

impl RemovalMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Permanent => "Delete permanently",
            Self::Trash => "Move to trash",
            Self::OwnerCleanup => "Owner cleanup",
        }
    }

    pub const fn detail(self) -> &'static str {
        match self {
            Self::Permanent => "rm -rf: unrecoverable",
            Self::Trash => "recoverable until the trash is emptied",
            Self::OwnerCleanup => "owner-managed; no Trash recovery",
        }
    }
}

/// A target that will not be touched, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocked {
    pub path: PathBuf,
    pub reason: String,
}

/// The work a [`RemovalMode`] will actually do.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    /// Targets to act on, with any target contained in another removed first.
    pub targets: Vec<Target>,
    /// Marked paths covered by a target above; reported, not acted on.
    pub covered: Vec<Target>,
    /// Marked paths that must not be touched.
    pub blocked: Vec<Blocked>,
    /// The scanned root the targets were judged against.
    pub root: PathBuf,
    /// The scan's captured measurement configuration. The worker retains
    /// its accounting parameters and completes any filtered traversal.
    pub scan_options: crate::scan::ScanOptions,
    /// Where the worker looks for cache owners instead of PATH, so it asks
    /// the ones Review asked. Fixtures keep a machine's real tools out.
    pub owner_path: Option<String>,
    /// Bytes the targets free on `root`'s volume; see [`Self::reclaim`].
    reclaim: u64,
    /// Bytes the targets free on other volumes; see [`Self::foreign`].
    foreign: u64,
    /// Attribution from the same mount-table read that judged the guards.
    attribution: Vec<crate::space::Attribution>,
    /// Clone estimates are separate from listed allocation and its volumes.
    reclaimable_bytes: Option<u64>,
    reclaim_estimate: Option<u64>,
    possible_bytes: Option<u64>,
    estimate_partial: bool,
    /// Present only for a human-approved MCP operation.
    approval_scope: Option<ApprovalScope>,
}

impl Plan {
    /// Carry the preview's identity binding through to the removal worker.
    pub fn bind_approval(
        &mut self,
        scope: ApprovalScope,
    ) -> Result<(), String> {
        scope.check(self)?;
        self.approval_scope = Some(scope);
        Ok(())
    }

    fn check_approval(&self) -> Result<(), String> {
        self.approval_scope
            .as_ref()
            .map_or(Ok(()), |scope| scope.check(self))
    }

    /// Keep absent marks visible in Review without charging them to a disk
    /// or promoting any covered marks into the action list.
    fn omit_missing(&mut self) {
        let mut attribution = self.attribution.iter().copied();
        let mut kept = Vec::with_capacity(self.targets.len());
        let mut gone = BTreeSet::new();
        self.targets.retain(|target| {
            let volume = attribution
                .next()
                .unwrap_or(crate::space::Attribution::Unknown);
            if !is_missing(&target.path) {
                kept.push(volume);
                return true;
            }
            match volume {
                crate::space::Attribution::Scanned => {
                    self.reclaim -= target.bytes;
                }
                crate::space::Attribution::Other => {
                    self.foreign -= target.bytes;
                }
                crate::space::Attribution::Unknown => {}
            }
            gone.insert(guard_key(&target.path));
            self.blocked.push(Blocked {
                path: target.path.clone(),
                reason: "Already gone".into(),
            });
            false
        });
        self.attribution = kept;
        if !gone.is_empty() {
            self.covered.retain(|target| {
                if guard_key(&target.path)
                    .ancestors()
                    .any(|parent| gone.contains(parent))
                {
                    self.blocked.push(Blocked {
                        path: target.path.clone(),
                        reason: "Parent already gone".into(),
                    });
                    false
                } else {
                    true
                }
            });
        }
    }

    pub fn bytes(&self) -> u64 {
        self.targets.iter().map(|target| target.bytes).sum()
    }

    /// Bytes the targets free on the volume `root` is on: the only ones the
    /// free space meter may add to that volume's projection.
    ///
    /// [`Self::bytes`] counts every target, which is what a delete list
    /// wants. A mark on another volume — `-X` crosses filesystems, and a
    /// disk mounted under the root can be marked — gives its space back
    /// there, so projecting it here would lend one disk another's bytes.
    pub const fn reclaim(&self) -> u64 {
        match self.reclaim_estimate {
            Some(bytes) => bytes,
            None => self.reclaim,
        }
    }

    /// Estimated savings across all targets, independent of the volume meter.
    pub fn reclaimable_bytes(&self) -> u64 {
        self.reclaimable_bytes.unwrap_or_else(|| self.bytes())
    }

    pub fn possible_bytes(&self) -> u64 {
        self.possible_bytes
            .unwrap_or_else(|| self.reclaimable_bytes())
    }

    pub const fn estimate_partial(&self) -> bool {
        self.estimate_partial
    }

    /// Evaluate the accepted set together, preserving the guard's volume
    /// attribution. An external volume can never inflate this volume's meter.
    pub fn estimate_selection(
        &mut self,
        mut estimate: impl FnMut(&[&Target]) -> crate::sharing::Estimate,
    ) {
        let all: Vec<_> = self.targets.iter().collect();
        let total = if all.is_empty() {
            crate::sharing::Estimate::default()
        } else {
            estimate(&all)
        };
        let scanned: Vec<_> = self
            .targets
            .iter()
            .zip(&self.attribution)
            .filter_map(|(target, attribution)| {
                (*attribution == crate::space::Attribution::Scanned)
                    .then_some(target)
            })
            .collect();
        let local = if scanned.is_empty() {
            crate::sharing::Estimate::default()
        } else if scanned.len() == all.len() {
            total
        } else {
            estimate(&scanned)
        };
        self.reclaimable_bytes = Some(total.lower);
        self.possible_bytes = Some(total.upper);
        self.reclaim_estimate = Some(local.lower);
        self.estimate_partial = total.partial || local.partial;
    }

    /// Target-root attribution from the same mount read as the guards.
    pub fn attributed_targets(
        &self,
    ) -> impl Iterator<Item = (&Target, crate::space::Attribution)> {
        self.targets.iter().zip(self.attribution.iter().copied())
    }

    /// Bytes the targets free on other volumes, which the meter leaves out.
    pub const fn foreign(&self) -> u64 {
        self.foreign
    }

    /// Bytes whose volume could not be told: no saving is claimed for them
    /// either, since a projection the meter cannot stand behind is worse
    /// than a smaller one.
    pub fn unattributed(&self) -> u64 {
        self.bytes().saturating_sub(self.reclaim + self.foreign)
    }

    pub const fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }
}

fn is_missing(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// Build the plan for `targets`, which must all live under `root`.
///
/// Paths outside `root` are blocked rather than removed: the tree the user was
/// looking at is the only thing they consented to act on.
pub fn plan(targets: &[Target], root: &Path) -> Plan {
    plan_against(targets, root, &mount_points())
}

/// Review keeps the mark for an absent path, but excludes it from the batch.
pub fn plan_for_review(targets: &[Target], root: &Path) -> Plan {
    let mut reviewed = plan(targets, root);
    reviewed.omit_missing();
    reviewed
}

/// [`plan`] against a given read of the mount table, for testing.
///
/// One read answers both what may be removed and which volume each target's
/// bytes belong to, so the projection cannot be built from a state of the
/// machine the guards never saw.
fn plan_against(targets: &[Target], root: &Path, mounts: &MountTable) -> Plan {
    let root = normalize(root);
    let mut plan = Plan {
        root: root.clone(),
        ..Plan::default()
    };
    let mut accepted: Vec<(PathBuf, Target)> = Vec::new();

    if targets.is_empty() {
        return plan;
    }
    // Once per plan, not per target: the review screen plans every frame.
    let home = std::env::home_dir().map(|home| Home::of(&home));
    let real_root = fs::canonicalize(&root).ok();

    for target in targets {
        let path = normalize(&target.path);
        let reason =
            judge(&path, &root, real_root.as_deref(), home.as_ref(), mounts);
        if let Some(reason) = reason {
            plan.blocked.push(Blocked {
                path: target.path.clone(),
                reason,
            });
            continue;
        }
        accepted.push((
            guard_key(&path),
            Target {
                path,
                ..target.clone()
            },
        ));
    }

    // Descendants are contiguous only when sorted by the same keys the
    // guards compare (including case and macOS Data-volume aliases). Once
    // sorted, only the last retained outer path can cover the next one.
    accepted.sort_by(|left, right| {
        #[cfg(test)]
        NESTING_WORK.set(NESTING_WORK.get() + 1);
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.path.cmp(&right.1.path))
    });
    let mut outer: Option<PathBuf> = None;
    for (key, target) in accepted {
        #[cfg(test)]
        NESTING_WORK.set(NESTING_WORK.get() + 1);
        if outer.as_ref().is_some_and(|parent| key.starts_with(parent)) {
            plan.covered.push(target);
        } else {
            outer = Some(key);
            plan.targets.push(target);
        }
    }
    // Preserve the review list's original path ordering, independently of
    // the guard-key ordering used to establish nesting.
    for targets in [&mut plan.targets, &mut plan.covered] {
        targets.sort_by(|left, right| {
            #[cfg(test)]
            NESTING_WORK.set(NESTING_WORK.get() + 1);
            left.path.cmp(&right.path)
        });
    }

    // Which volume each target's bytes come back to. Only what comes back to
    // the scanned volume may be shown against its free space.
    {
        let table = mounts.mounts.as_deref();
        let indexed = (plan.targets.len() > 1)
            .then(|| crate::space::attribution_for(table, &plan.root));
        for target in &plan.targets {
            let bytes = target.bytes;
            let attribution = indexed.as_ref().map_or_else(
                || crate::space::attribution(table, &plan.root, &target.path),
                |attribute| attribute(&target.path),
            );
            plan.attribution.push(attribution);
            match attribution {
                crate::space::Attribution::Scanned => plan.reclaim += bytes,
                crate::space::Attribution::Other => plan.foreign += bytes,
                crate::space::Attribution::Unknown => {}
            }
        }
    }
    plan
}

/// Why the guards would keep `path` back from a removal under `root`.
///
/// `None` when they would let it through. The same judgement [`plan`]
/// makes for each target, for one path, so the window can refuse a mark
/// up front instead of offering one that Review would only keep back.
pub fn refusal(path: &Path, root: &Path) -> Option<String> {
    let root = normalize(root);
    let home = std::env::home_dir().map(|home| Home::of(&home));
    let real_root = fs::canonicalize(&root).ok();
    judge(
        &normalize(path),
        &root,
        real_root.as_deref(),
        home.as_ref(),
        &mount_points(),
    )
}

/// One target against every guard: by spelling, then by where links lead.
fn judge(
    path: &Path,
    root: &Path,
    real_root: Option<&Path>,
    home: Option<&Home>,
    mounts: &MountTable,
) -> Option<String> {
    refuse(path, root, home, &mounts.points, &mounts.media)
        .or_else(|| linked(path, root, real_root, home))
        .or_else(|| {
            // A root chosen through a link is legitimate, but must not
            // disguise protected paths or mounts. Resolve parents only: a
            // symlink is removed itself, never its destination.
            let real = fs::canonicalize(path.parent()?)
                .ok()?
                .join(path.file_name()?);
            if guard_key(&real) == guard_key(path) {
                return None;
            }
            let real_home = home.map(|home| Home {
                key: home.real.as_ref().unwrap_or(&home.key).clone(),
                real: home.real.clone(),
                id: home.id,
            });
            refuse(
                &real,
                real_root?,
                real_home.as_ref(),
                &mounts.points,
                &mounts.media,
            )
        })
}

fn resolved_entry(path: &Path) -> Option<PathBuf> {
    Some(
        fs::canonicalize(path.parent()?)
            .ok()?
            .join(path.file_name()?),
    )
}

/// Trees the operating system owns. A whole-disk scan shows them, because
/// they are part of what fills the disk, but files there belong to packages
/// and removing them by hand breaks the system; pacman, paccache,
/// `journalctl --vacuum` or `brew cleanup` are the right tools. Refused even
/// where permissions would allow it, and even inside them, except for the
/// scratch space in [`SCRATCH_TREES`].
///
/// One list for every platform: a macOS tree never exists on Linux, and the
/// other way round, so the extra entries cost nothing. On macOS `/etc`,
/// `/var` and `/tmp` are links into `/private`, which a whole-disk scan
/// reaches by its real name. `/Applications` is a protected container
/// instead: moving an individual third-party app to the Trash is how macOS
/// uninstalls it, but removing the folder would take every app with it.
#[cfg(not(windows))]
const SYSTEM_TREES: [&str; 29] = [
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/lib",
    "/lib64",
    "/lib32",
    "/libx32",
    "/nix/store",
    "/gnu/store",
    "/proc",
    "/run",
    "/sbin",
    "/sys",
    "/usr",
    "/var/lib",
    "/var/db",
    "/var/spool",
    "/var/mail",
    "/var/run",
    "/var/lock",
    "/efi",
    // Homebrew on Linux, where it lives outside every user's home.
    "/home/linuxbrew/.linuxbrew",
    // macOS.
    "/System",
    "/Library",
    "/private",
    "/cores",
    "/opt/homebrew",
    "/Network",
];

/// Shared containers must survive a cleanup, even when empty. Children
/// are judged by their own guards, so this does not ban individual apps,
/// temporary files, logs or data on removable media.
#[cfg(not(windows))]
const SYSTEM_CONTAINERS: [&str; 21] = [
    "/Applications",
    "/Applications/Utilities",
    "/Volumes",
    "/tmp",
    "/private/tmp",
    "/private/var/tmp",
    "/var",
    "/var/tmp",
    "/var/cache",
    "/var/log",
    "/var/backups",
    "/var/local",
    "/var/opt",
    "/opt",
    "/srv",
    // The root account's home is not a profile directly inside /home.
    "/root",
    "/mnt",
    "/media",
    "/lost+found",
    "/nix",
    "/gnu",
];

#[cfg(not(windows))]
fn system_container(key: &Path) -> Option<&'static str> {
    static KEYS: std::sync::LazyLock<Vec<(&str, PathBuf)>> =
        std::sync::LazyLock::new(|| {
            SYSTEM_CONTAINERS
                .iter()
                .flat_map(|name| {
                    let key = guard_key(Path::new(name));
                    // /tmp and /var/log may themselves be links. A scan
                    // of their real parent must protect the same folder.
                    let real = fs::canonicalize(name)
                        .ok()
                        .map(|real| (*name, guard_key(&real)));
                    std::iter::once((*name, key)).chain(real)
                })
                .collect()
        });
    KEYS.iter()
        .find(|(_, folder)| key == folder)
        .map(|(name, _)| *name)
}

#[cfg(windows)]
const fn system_container(_key: &Path) -> Option<&'static str> {
    None
}

fn container_refusal(key: &Path) -> Option<String> {
    system_container(key).map(|folder| format!(
        "{folder} is a protected system folder; select individual items inside it"
    ))
}

/// Scratch space inside a system tree. On macOS `/tmp` and `/var/tmp` are
/// `/private/tmp` and `/private/var/tmp`, so the `/private` entry above would
/// refuse what any user leaves there, though Linux leaves the same folders
/// removable. What is inside them may be removed; the folders themselves
/// stay refused under `/private`. The sticky bit still keeps one user from
/// removing another's files. `/private/var/folders` stays refused: each
/// user's `$TMPDIR` and caches there hold running apps' live state.
#[cfg(not(windows))]
const SCRATCH_TREES: [&str; 2] = ["/private/tmp", "/private/var/tmp"];

/// How the guards compare paths: lexically normalized, and where the
/// platform has more than one spelling for a place, in one of them.
///
/// macOS reaches the same directory under two names — `/Users/x` and
/// `/System/Volumes/Data/Users/x` — and its disks ignore case by default, so
/// `/library/caches` is `/Library/Caches`. Windows ignores case too, and
/// `\\?\C:\` is `C:\`. A guard that compared the spelling would be passed by
/// the other one. Only for judging: what is removed is always the path as
/// marked.
fn guard_key(path: &Path) -> PathBuf {
    if cfg!(windows) {
        return windows_key(&normalize(path));
    }
    guard_key_for(path, cfg!(target_os = "macos"))
}

fn guard_key_for(path: &Path, macos: bool) -> PathBuf {
    let path = normalize(path);
    if !macos {
        return path;
    }
    // The Data volume's own root stays as it is: it is under /System.
    let path = match path.strip_prefix(crate::space::MACOS_DATA_VOLUME) {
        Ok(rest) if !rest.as_os_str().is_empty() => Path::new("/").join(rest),
        _ => path,
    };
    PathBuf::from(path.to_string_lossy().to_lowercase())
}

#[cfg(windows)]
fn windows_key(path: &Path) -> PathBuf {
    crate::windows::guard_key(path)
}

#[cfg(not(windows))]
fn windows_key(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// The system trees with their guard keys, computed once: the review screen
/// plans on every frame, for every mark.
fn system_tree_keys() -> &'static [(String, PathBuf)] {
    static KEYS: std::sync::LazyLock<Vec<(String, PathBuf)>> =
        std::sync::LazyLock::new(|| {
            let trees = system_trees();
            let mut keys: Vec<_> = trees
                .iter()
                .map(|tree| (tree.display().to_string(), guard_key(tree)))
                .collect();
            // Preserve the original reason when a configured tree already
            // covers the path; resolved aliases add protection elsewhere.
            keys.extend(trees.iter().filter_map(|tree| {
                fs::canonicalize(tree)
                    .ok()
                    .map(|real| (tree.display().to_string(), guard_key(&real)))
            }));
            keys
        });
    &KEYS
}

#[cfg(not(windows))]
fn system_trees() -> Vec<PathBuf> {
    SYSTEM_TREES.iter().map(PathBuf::from).collect()
}

/// [`SCRATCH_TREES`] by guard key, computed once like the system trees.
#[cfg(not(windows))]
fn scratch_tree_keys() -> &'static [PathBuf] {
    static KEYS: std::sync::LazyLock<Vec<PathBuf>> =
        std::sync::LazyLock::new(|| {
            SCRATCH_TREES
                .iter()
                .map(|tree| guard_key(Path::new(tree)))
                .collect()
        });
    &KEYS
}

/// Windows' system trees have no scratch space inside them.
#[cfg(windows)]
const fn scratch_tree_keys() -> &'static [PathBuf] {
    &[]
}

/// [`SYSTEM_TREES`] on Windows: Windows itself, installed programs and
/// their machine-wide data, and what Windows keeps at the top of its drive
/// for restore points, recovery and booting. Taken from the environment, so
/// a system elsewhere is still recognized, and the usual places on the
/// system drive besides.
#[cfg(windows)]
fn system_trees() -> Vec<PathBuf> {
    let drive = system_drive();
    let mut trees: Vec<PathBuf> = [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .map(PathBuf::from)
    // An empty or relative value would match too much or nothing at all.
    .filter(|tree| tree.is_absolute())
    .collect();
    trees.extend(crate::windows::system_dirs());
    trees.extend(
        [
            "Windows",
            "Program Files",
            "Program Files (x86)",
            "ProgramData",
            "System Volume Information",
            "$Recycle.Bin",
            "Recovery",
            "Boot",
            "EFI",
            "Config.Msi",
            "bootmgr",
            // Windows' memory: turned off in Settings (`powercfg /h off` for
            // hibernation), never deleted by hand.
            "pagefile.sys",
            "hiberfil.sys",
            "swapfile.sys",
        ]
        .map(|name| drive.join(name)),
    );
    trees
}

/// The root of the drive Windows runs from, such as `C:\`.
#[cfg(windows)]
fn system_drive() -> PathBuf {
    let mut drive =
        std::env::var_os("SystemDrive").unwrap_or_else(|| "C:".into());
    // `C:` alone is the current directory on C:, not its root.
    drive.push(r"\");
    PathBuf::from(drive)
}

/// What to use instead, said when a system tree is refused.
#[cfg(not(windows))]
const SYSTEM_TOOLS: &str = "remove it with the tool that installed it";

#[cfg(windows)]
const SYSTEM_TOOLS: &str = "use Settings, or the program's own uninstaller";

/// The system tree the path keyed `key` is in, if any. The home directory is
/// never system, wherever it lives, and neither is what is inside the
/// scratch space of [`SCRATCH_TREES`].
fn system_tree(key: &Path, home: Option<&Path>) -> Option<&'static str> {
    // These belong to every Windows drive, including data drives. Test
    // them before the home exception: a profile may be at a drive's root.
    if let Some(tree) = volume_system_tree(key) {
        return Some(tree);
    }
    if home.is_some_and(|home| key.starts_with(home)) {
        return None;
    }
    if scratch_tree_keys()
        .iter()
        .any(|scratch| key != scratch && key.starts_with(scratch))
    {
        return None;
    }
    system_tree_keys()
        .iter()
        .find(|(_, tree)| key.starts_with(tree))
        .map(|(name, _)| name.as_str())
}

#[cfg(windows)]
fn volume_system_tree(key: &Path) -> Option<&'static str> {
    let mut parts = key.components();
    if !matches!(parts.next(), Some(Component::Prefix(prefix))
        if is_volume_drive(prefix.kind()))
        || parts.next() != Some(Component::RootDir)
    {
        return None;
    }
    let Component::Normal(name) = parts.next()? else {
        return None;
    };
    match name.to_str()? {
        "system volume information" => Some("System Volume Information"),
        "$recycle.bin" => Some("$Recycle.Bin"),
        "recovery" => Some("Recovery"),
        "boot" => Some("Boot"),
        "efi" => Some("EFI"),
        "config.msi" => Some("Config.Msi"),
        "bootmgr" => Some("bootmgr"),
        "pagefile.sys" => Some("pagefile.sys"),
        "hiberfil.sys" => Some("hiberfil.sys"),
        "swapfile.sys" => Some("swapfile.sys"),
        _ => None,
    }
}

#[cfg(any(windows, test))]
const fn is_volume_drive(prefix: std::path::Prefix<'_>) -> bool {
    // A UNC share can expose any directory, not necessarily a volume root.
    matches!(
        prefix,
        std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
    )
}

#[cfg(not(windows))]
const fn volume_system_tree(_key: &Path) -> Option<&'static str> {
    None
}

/// A system tree strictly inside the path keyed `key`: removing `/opt` takes
/// `/opt/homebrew` with it, and `/var` takes `/var/lib`.
fn system_tree_below(key: &Path) -> Option<&'static str> {
    system_tree_keys()
        .iter()
        .find(|(_, tree)| tree != key && tree.starts_with(key))
        .map(|(name, _)| name.as_str())
}

/// The home directory, as the guards compare it: by key, and by identity.
#[derive(Debug)]
struct Home {
    key: PathBuf,
    /// The key of the path with every link resolved: `/home` may be a link
    /// to `/data/home`, and a scan of `/data` then shows home under a
    /// spelling [`Self::key`] does not match.
    real: Option<PathBuf>,
    /// Device and inode (volume and file id on Windows), so a spelling
    /// [`guard_key`] cannot fold still matches.
    id: Option<(u64, u64)>,
}

impl Home {
    fn of(path: &Path) -> Self {
        Self {
            key: guard_key(path),
            real: fs::canonicalize(path).ok().map(|real| guard_key(&real)),
            id: identity(path, true),
        }
    }
}

fn refuse(
    path: &Path,
    root: &Path,
    home: Option<&Home>,
    mounts: &[PathBuf],
    media: &[PathBuf],
) -> Option<String> {
    let key = guard_key(path);
    let root_key = guard_key(root);
    let home_key = home.map(|home| {
        home.real
            .as_deref()
            .filter(|real| key.starts_with(real))
            .unwrap_or(&home.key)
    });
    if path.parent().is_none() {
        return Some("the filesystem root cannot be removed".into());
    }
    if key == root_key {
        return Some("the scanned root cannot be removed".into());
    }
    if crate::macos_services::is_service_path(path) {
        return Some(
            "macOS manages this history or index; use Apple's service tools"
                .into(),
        );
    }
    if let Some(reason) = windows_spelling_refusal(path) {
        return Some(reason);
    }
    if home_key.is_some_and(|home| key == home)
        || home
            .and_then(|home| home.id)
            .is_some_and(|id| identity(path, false) == Some(id))
    {
        return Some("the home directory cannot be removed".into());
    }
    // On Linux `/home` is often a mount point of its own and refused as
    // one, though not always; on macOS `/Users` is on the same volume as `/`, and removing it
    // would empty the home directory before failing on `/Users` itself.
    if home_key.is_some_and(|home| home.starts_with(&key)) {
        return Some("it contains the home directory".into());
    }
    // macOS keeps every account's home in /Users, on the same volume as
    // the system, and nothing marks another account's home as special: a
    // whole-disk scan shows /Users/guest or /Users/Shared as just a folder.
    // So /Users and each folder in it are refused there, as on Windows.
    //
    // Elevated through another account's credentials, home is that admin's,
    // and the user's own profile is just another folder; elevation opens
    // every other profile too. So on Windows each directory in the profiles
    // folder (`C:\Users\tobi`, `Public`, `Default`) is refused, taken from
    // Windows and not from home, whose parent could be anything. What is
    // inside a profile stays removable, as under one's own home.
    //
    // Linux keeps them in /home, which is often a volume of its own and so
    // refused as a mount point, but just as often a folder on `/`, where
    // another account's home is a folder like any other.
    if let Some(reason) = profile_refusal(path, &key, profiles_keys()) {
        return Some(reason);
    }
    // By spelling too: the Data volume's root keeps its name as a key, while
    // everything under it is keyed as under `/`.
    if !key.starts_with(&root_key) && !path.starts_with(root) {
        return Some("outside the scanned root".into());
    }
    if let Some(system) = system_tree(&key, home_key)
        && !(system == "/run"
            && on_media(&key, mounts, media)
            && fs::canonicalize(path).is_ok_and(|real| real == path))
    {
        return Some(format!(
            "part of the system under {system}: {SYSTEM_TOOLS}"
        ));
    }
    if let Some(system) = system_tree_below(&key) {
        return Some(format!(
            "it contains {system}, which is part of the system"
        ));
    }
    if let Some(reason) = container_refusal(&key) {
        return Some(reason);
    }
    if mounts.contains(&key) || is_mount_point(path) {
        return Some(
            "a mount point: removing it would cross onto another filesystem"
                .into(),
        );
    }
    if let Some(mount) = mount_below(&key, mounts) {
        return Some(format!(
            "{} is mounted inside it: removing it would reach into another \
             filesystem",
            mount.display()
        ));
    }
    None
}

/// A name Win32 reads as some other one. It strips trailing dots and
/// spaces, so `C:\Users.` opens `C:\Users`; it reads `NUL` or `COM1` in
/// any directory as a device; and after a colon comes a stream of another
/// file. NTFS keeps such names when they arrive through `\\?\` or WSL,
/// and the scan lists them as stored, but the trash and the removal open
/// them through Win32.
fn misread_by_win32(name: &str) -> bool {
    const DEVICES: [&str; 4] = ["con", "prn", "aux", "nul"];
    if name.ends_with(['.', ' ']) || name.contains(':') {
        return true;
    }
    // `nul.txt` was a device too, before Windows 11: refused either way.
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_lowercase();
    let numbered = ["com", "lpt"].iter().any(|device| {
        stem.strip_prefix(device).is_some_and(|number| {
            matches!(number, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8")
                || matches!(number, "9" | "\u{b9}" | "\u{b2}" | "\u{b3}")
        })
    });
    numbered || DEVICES.contains(&stem.as_str())
}

/// Resolve only after checking the original spelling: Win32 may strip a
/// trailing dot or space from an ancestor while canonicalizing it.
fn windows_spelling_refusal(path: &Path) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let name = path.components().find_map(|part| match part {
        Component::Normal(name) => {
            misread_by_win32(&name.to_string_lossy()).then_some(name)
        }
        _ => None,
    })?;
    Some(format!(
        "Windows would read {} as a different name, and remove that",
        name.display()
    ))
}

/// Why `path`, inside `root` as spelled, is somewhere else in fact, if it
/// is. The guards compare spellings, and a link or junction on the way
/// down makes a spelling inside the root name something outside it: the
/// trash, and removal on Windows, follow it. Links above the root are the
/// user's own choice of root, so the real path is compared with the real
/// root. Ownership and mount guards then judge the resolved entry in
/// [`judge`]. The home directory is looked for again by real path, too.
///
/// Anything that cannot be resolved passes: the removal of a path that is
/// gone fails on its own.
fn linked(
    path: &Path,
    root: &Path,
    real_root: Option<&Path>,
    home: Option<&Home>,
) -> Option<String> {
    linked_entry(path, root, real_root, home, &resolved_entry(path)?)
}

fn linked_entry(
    path: &Path,
    root: &Path,
    real_root: Option<&Path>,
    home: Option<&Home>,
    real: &Path,
) -> Option<String> {
    let real = guard_key(real);
    if let (Some(real_root), Ok(rest)) = (real_root, path.strip_prefix(root))
        && real != guard_key(&real_root.join(rest))
    {
        return Some(format!(
            "reached through a link: it is really {}",
            real.display()
        ));
    }
    if home
        .and_then(|home| home.real.as_ref())
        .is_some_and(|home| home.starts_with(&real))
    {
        return Some("it contains the home directory".into());
    }
    None
}

/// `(device, inode)`: what makes two spellings one directory entry.
/// `follow` decides whether a symlink at `path` answers for itself or for
/// what it points to.
#[cfg(unix)]
fn identity(path: &Path, follow: bool) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = if follow {
        fs::metadata(path)
    } else {
        fs::symlink_metadata(path)
    };
    meta.ok().map(|meta| (meta.dev(), meta.ino()))
}

/// `(volume serial, file id)`. Always what a link leads to: a junction to
/// the home directory is refused as the home directory, which is only ever
/// too careful.
#[cfg(windows)]
fn identity(path: &Path, _follow: bool) -> Option<(u64, u64)> {
    crate::windows::identity(path)
}

#[cfg(not(any(unix, windows)))]
const fn identity(_path: &Path, _follow: bool) -> Option<(u64, u64)> {
    None
}

/// How long a read of the mount table is used before it is read again. A
/// disk plugged in is noticed within this, and the removal itself stops at a
/// mount boundary whatever the table said.
const MOUNTS_FRESH: std::time::Duration = std::time::Duration::from_secs(2);

/// Paths and safe media exceptions must come from the same snapshot.
#[derive(Default)]
struct MountTable {
    points: Vec<PathBuf>,
    media: Vec<PathBuf>,
    /// The table itself where the platform keeps one, which tells the
    /// scanned volume from another for the meter's projection. `None` where
    /// there is none to read, and the platform's own device test answers.
    mounts: Option<Vec<crate::space::Mount>>,
}

fn read_mount_table() -> MountTable {
    // The same table the scan reads for its volume, so a projection is
    // judged by the rule the tree itself was built under.
    let mounts = crate::space::mount_table();
    if let Ok(table) = fs::read_to_string("/proc/self/mountinfo") {
        let views = crate::space::parse_mountinfo(&table);
        return MountTable {
            points: views.iter().map(|mount| guard_key(&mount.point)).collect(),
            media: media_roots(&views),
            mounts,
        };
    }
    MountTable {
        points: read_mount_points(),
        media: Vec::new(),
        mounts,
    }
}

/// Only real disks mounted by the desktop under /run/media qualify. A
/// directory with that spelling, a bind of a system tree, and virtual
/// filesystems retain the /run guard. Missing information fails closed.
fn media_roots(mounts: &[crate::space::MountView]) -> Vec<PathBuf> {
    mounts
        .iter()
        .filter(|mount| {
            mount.point.starts_with("/run/media")
                && mount.point != Path::new("/run/media")
                // An overmounted disk can remain in mountinfo. Ambiguous
                // stacked views must never grant a deletion exception.
                && mounts.iter().filter(|other| other.point == mount.point).count() == 1
                && mount.fs_root == Path::new("/")
                && mount.source.starts_with("/dev/")
                && matches!(
                    mount.fstype.as_str(),
                    "ext2"
                        | "ext3"
                        | "ext4"
                        | "btrfs"
                        | "xfs"
                        | "f2fs"
                        | "vfat"
                        | "exfat"
                        | "ntfs"
                        | "ntfs3"
                        | "fuseblk"
                        | "fuse.ntfs-3g"
                )
                && !mounts.iter().any(|other| {
                    !other.point.starts_with("/run/media")
                        && (other.point == Path::new("/")
                            || system_tree(&other.point, None).is_some())
                        && (other.device == mount.device
                            || other.source == mount.source)
                })
        })
        .map(|mount| mount.point.clone())
        .collect()
}

fn on_media(key: &Path, mounts: &[PathBuf], media: &[PathBuf]) -> bool {
    // Nested mounts do not inherit their parent's exception.
    mounts
        .iter()
        .filter(|point| key.starts_with(point))
        .max_by_key(|point| point.components().count())
        .is_some_and(|point| key != point && media.contains(point))
}

/// The last read of the mount table, and whether a read is under way.
struct MountCache {
    read: Option<std::time::Instant>,
    mounts: Option<Arc<MountTable>>,
    refreshing: bool,
}

static MOUNTS: std::sync::Mutex<MountCache> =
    std::sync::Mutex::new(MountCache {
        read: None,
        mounts: None,
        refreshing: false,
    });

/// Every mount point on this machine, as guard keys, as last read.
///
/// Never blocks on the read: the review screen plans on every frame, and on
/// macOS the table comes from running `mount`. A stale table starts a read on
/// its own thread and is used meanwhile; before the first read lands it is
/// empty, which is why the app primes it at start with
/// [`prime_mount_points`].
fn mount_points() -> Arc<MountTable> {
    cached_mount_points(&MOUNTS, std::time::Instant::now, read_mount_table)
}

// Explicit dependencies let tests change snapshots and time independently
// of the host's mounts, without sharing the production cache.
fn cached_mount_points(
    cache: &'static std::sync::Mutex<MountCache>,
    now: impl FnOnce() -> std::time::Instant,
    read_mounts: impl FnOnce() -> MountTable + Send + 'static,
) -> Arc<MountTable> {
    let mut cached = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = now();
    let fresh = cached
        .read
        .is_some_and(|read| now.saturating_duration_since(read) < MOUNTS_FRESH);
    if !fresh && !cached.refreshing {
        cached.refreshing = true;
        let spawned = thread::Builder::new()
            .name("disktree-mounts".into())
            .spawn(move || {
                let mounts = Arc::new(read_mounts());
                let mut cache = cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cache.mounts = Some(mounts);
                cache.read = Some(std::time::Instant::now());
                cache.refreshing = false;
            });
        if spawned.is_err() {
            cached.refreshing = false;
        }
    }
    cached.mounts.clone().unwrap_or_default()
}

/// Start reading the mount table, so it is there by the time anything is
/// marked.
pub fn prime_mount_points() {
    let _ = mount_points();
}

/// Read the mount points now: from `/proc/self/mounts`, on macOS from
/// `mount`, which has no `/proc`, and on Windows from the volume list.
/// Empty where none can be read.
fn read_mount_points() -> Vec<PathBuf> {
    let points: Vec<PathBuf> = if cfg!(windows) {
        windows_mount_points()
    } else if let Ok(table) = fs::read_to_string("/proc/self/mounts") {
        crate::space::parse_mounts(&table)
            .into_iter()
            .map(|mount| mount.point)
            .collect()
    } else if cfg!(target_os = "macos") {
        Command::new("/sbin/mount")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map_or_default(|output| {
                crate::space::parse_macos_mounts(&String::from_utf8_lossy(
                    &output.stdout,
                ))
            })
    } else {
        Vec::new()
    };
    points.iter().map(|point| guard_key(point)).collect()
}

#[cfg(windows)]
fn windows_mount_points() -> Vec<PathBuf> {
    crate::windows::mount_points()
}

#[cfg(not(windows))]
const fn windows_mount_points() -> Vec<PathBuf> {
    Vec::new()
}

/// The key of the folder every user profile is in, `C:\Users` as
/// installed; asked of Windows once, since it does not move while running.
#[cfg(windows)]
fn profiles_keys() -> &'static [PathBuf] {
    static PROFILES: std::sync::LazyLock<Vec<PathBuf>> =
        std::sync::LazyLock::new(|| {
            crate::windows::user_profiles_dir()
                .map_or_default(|dir| profiles_folder_keys(&dir))
        });
    &PROFILES
}

/// `/Users`, by key. Fixed on macOS: the system and its installer put
/// every account's home there, and a different home location is still a
/// home only for its own account.
#[cfg(target_os = "macos")]
fn profiles_keys() -> &'static [PathBuf] {
    static PROFILES: std::sync::LazyLock<Vec<PathBuf>> =
        std::sync::LazyLock::new(|| profiles_folder_keys(Path::new("/Users")));
    PROFILES.as_slice()
}

/// `/home`, and where it really is when it is a link: Fedora's atomic
/// editions link it to `/var/home`, and a scan from either spelling shows
/// the homes as folders directly in it. Taken from the filesystem layout
/// rather than `/etc/passwd`, which lists service accounts whose homes are
/// `/`, `/var/lib/...` or `/nonexistent`, misses accounts from LDAP or
/// SSSD, and forgets a removed account whose files are still there.
#[cfg(target_os = "linux")]
fn profiles_keys() -> &'static [PathBuf] {
    static PROFILES: std::sync::LazyLock<Vec<PathBuf>> =
        std::sync::LazyLock::new(|| profiles_folder_keys(Path::new("/home")));
    &PROFILES
}

/// The keys of `home` as spelled and, if a link leads elsewhere, as it
/// really is.
#[cfg(any(windows, target_os = "macos", target_os = "linux", all(test, unix)))]
fn profiles_folder_keys(home: &Path) -> Vec<PathBuf> {
    let mut keys = vec![guard_key(home)];
    if let Ok(real) = fs::canonicalize(home) {
        let real = guard_key(&real);
        if !keys.contains(&real) {
            keys.push(real);
        }
    }
    keys
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
const fn profiles_keys() -> &'static [PathBuf] {
    &[]
}

/// What one folder in the profiles folder is called where it is refused.
#[cfg(windows)]
const PROFILE: &str = "user profile";
#[cfg(any(target_os = "macos", target_os = "linux"))]
const PROFILE: &str = "user's home folder";
/// Nowhere else has a profiles folder; never shown.
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
const PROFILE: &str = "";

/// Why `path`, keyed `key`, is refused as a profiles folder or a profile
/// in one, judged against every name the folder has.
fn profile_refusal(
    path: &Path,
    key: &Path,
    profiles: &[PathBuf],
) -> Option<String> {
    for profiles in profiles {
        // The folder itself holds every account's home, the operator's
        // included, wherever this process's own home happens to be.
        if key == profiles {
            return Some(format!("it holds every {PROFILE}"));
        }
        if is_profile(path, key, profiles) {
            return Some(format!("a {PROFILE} cannot be removed"));
        }
    }
    None
}

/// Whether `path`, keyed `key`, is a profile: a directory directly in
/// `profiles`. A file or a link there is no profile and stays removable.
fn is_profile(path: &Path, key: &Path, profiles: &Path) -> bool {
    key.parent() == Some(profiles)
        && fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// A mount point strictly inside the path keyed `key`, if there is one. A
/// scan that stays on one filesystem never shows what is mounted there, so
/// the user cannot have meant to remove it.
fn mount_below<'a>(key: &Path, mounts: &'a [PathBuf]) -> Option<&'a Path> {
    mounts
        .iter()
        .find(|mount| mount.as_path() != key && mount.starts_with(key))
        .map(PathBuf::as_path)
}

/// Whether `path` sits on a different device than its parent, i.e. is a
/// mount point. Descending into one would delete data the user never marked.
#[cfg(unix)]
pub fn is_mount_point(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    let Some(parent) = path.parent() else {
        return true;
    };
    // Ancestor links are followed when looking up the entry. Compare its
    // device with that actual parent, not an alias inode on another disk.
    // The entry itself stays lstat'ed: removing a link never mounts its target.
    match fs::metadata(parent) {
        Ok(parent_meta) => parent_meta.dev() != meta.dev(),
        // A directory whose parent cannot be stat'ed is not worth the risk.
        Err(_) => true,
    }
}

/// Whether `path` is a folder another volume is mounted on.
#[cfg(windows)]
pub fn is_mount_point(path: &Path) -> bool {
    crate::windows::is_mount_point(path)
}

#[cfg(not(any(unix, windows)))]
pub fn is_mount_point(_path: &Path) -> bool {
    false
}

/// Lexically normalize a path: resolve `.` and `..` without touching the
/// filesystem, so a symlink can never redirect a guard.
///
/// A `..` at the root has nowhere to go, so `/..` is `/` rather than the empty
/// path. A leading `..` on a relative path is preserved.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    out.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    out.pop();
                } else if !out.has_root() && out.as_os_str().is_empty() {
                    out.push("..");
                }
            }
            Component::Prefix(_)
            | Component::RootDir
            | Component::Normal(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    out
}

/// Which tool, if any, moves files to the desktop trash.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrashBackend {
    /// The macOS Trash, through `NSFileManager`: the same move as Finder's
    /// Move to Trash, into the Trash of the volume the item is on.
    MacOs,
    /// `trash-put` from trash-cli.
    TrashPut,
    /// `gio trash`, present anywhere `GLib` is installed.
    Gio,
    /// The XDG trash directory, implemented here.
    XdgHome,
    /// The Windows Recycle Bin, through the shell's own file operation.
    RecycleBin,
    /// No way to move files to a trash on this machine.
    #[default]
    Unavailable,
}

impl TrashBackend {
    pub const fn is_available(self) -> bool {
        match self {
            Self::MacOs
            | Self::TrashPut
            | Self::Gio
            | Self::XdgHome
            | Self::RecycleBin => true,
            Self::Unavailable => false,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::MacOs => "the Trash",
            Self::TrashPut => "trash-put",
            Self::Gio => "gio trash",
            Self::XdgHome => "XDG trash",
            Self::RecycleBin => "the Recycle Bin",
            Self::Unavailable => "no trash tool found",
        }
    }

    pub const fn detail(self) -> &'static str {
        match self {
            Self::MacOs => "the same Trash as Finder, on the item's own disk",
            Self::TrashPut => {
                "uses trash-cli, the same trash as your file manager"
            }
            Self::Gio => "uses GLib, the same trash as your file manager",
            Self::XdgHome => {
                "moves into ~/.local/share/Trash on the same volume"
            }
            Self::RecycleBin => "the same Recycle Bin as File Explorer",
            Self::Unavailable => {
                "install trash-cli or keep deleting permanently"
            }
        }
    }
}

/// Detect the best available trash backend for this machine. Windows
/// always has its Recycle Bin.
#[cfg(windows)]
pub const fn detect_trash_backend() -> TrashBackend {
    TrashBackend::RecycleBin
}

/// Detect the best available trash backend for this machine.
///
/// On macOS the system Trash is always there, and the Linux tools are not
/// a substitute: Homebrew's `trash-put` writes the XDG layout, which Finder
/// never shows, so their files would look recoverable and not be.
#[cfg(target_os = "macos")]
pub const fn detect_trash_backend() -> TrashBackend {
    TrashBackend::MacOs
}

/// Detect the best available trash backend for this machine.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn detect_trash_backend() -> TrashBackend {
    if which("trash-put") {
        TrashBackend::TrashPut
    } else if which("gio") {
        TrashBackend::Gio
    } else if home_trash_dir().is_some() {
        TrashBackend::XdgHome
    } else {
        TrashBackend::Unavailable
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn which(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(program);
        fs::metadata(candidate).is_ok_and(|meta| meta.is_file())
    })
}

fn home_trash_dir() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME").map_or_else(
        || {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".local/share"))
        },
        |value| Some(PathBuf::from(value)),
    )?;
    Some(data.join("Trash"))
}

/// What a running removal reports.
#[derive(Clone, Debug)]
pub enum RemovalEvent {
    Cleanup(crate::cleanup::Report),
    /// Batch preflight passed; the worker is starting target dispatch.
    Start {
        total: usize,
    },
    /// Entries, files and directories alike, permanently removed so far
    /// from the target in hand. Sent at most every [`PROGRESS_EVERY`], and
    /// never after that target's `Item`.
    Progress {
        entries: u64,
    },
    Item {
        path: PathBuf,
        bytes: u64,
        outcome: Result<(), String>,
    },
    Done {
        removed: u64,
        bytes: u64,
        failed: usize,
    },
}

impl Plan {
    /// Threads a permanent removal empties a directory with: the Power
    /// Efficiency preset's workers, as the scan it came from was given.
    const fn sweep_threads(&self) -> usize {
        self.scan_options.threads.max_threads
    }
}

/// How often the worker reports a target's progress: about as often as
/// the window polls, and no more.
pub const PROGRESS_EVERY: std::time::Duration =
    std::time::Duration::from_millis(100);

/// A target's progress: what [`remove_permanently_counting`] reports
/// each batch removed to. Sends the target's count at most every
/// [`PROGRESS_EVERY`]; a thread that finds the clock busy skips its report
/// and the next batch sends the total.
struct Progress<'s> {
    removed: std::sync::atomic::AtomicU64,
    last: std::sync::Mutex<Option<std::time::Instant>>,
    sender: &'s mpsc::Sender<RemovalEvent>,
    every: std::time::Duration,
}

impl<'s> Progress<'s> {
    const fn new(
        sender: &'s mpsc::Sender<RemovalEvent>,
        every: std::time::Duration,
    ) -> Self {
        Self {
            removed: std::sync::atomic::AtomicU64::new(0),
            last: std::sync::Mutex::new(None),
            sender,
            every,
        }
    }

    fn batch(&self, count: u64) {
        self.add(count);
        self.report();
    }

    fn add(&self, count: u64) {
        self.removed.fetch_add(count, Ordering::Relaxed);
    }

    /// Send the total as it is now, read under the lock. Never a total
    /// counted before it: a thread held up between its batch and the lock
    /// would send an older total after a newer one, and the bar would go
    /// back.
    fn report(&self) {
        if let Ok(mut last) = self.last.try_lock()
            && last.is_none_or(|last| last.elapsed() >= self.every)
        {
            *last = Some(std::time::Instant::now());
            let entries = self.removed.load(Ordering::Relaxed);
            let _ = self.sender.send(RemovalEvent::Progress { entries });
        }
    }
}

/// A removal running on its own thread.
#[derive(Debug)]
pub struct RemovalHandle {
    events: Receiver<RemovalEvent>,
    cancel: Arc<AtomicBool>,
}

impl RemovalHandle {
    /// Take the next event, if one has arrived.
    pub fn poll(&self) -> Option<RemovalEvent> {
        // Empty and Disconnected mean the same thing to the caller: there is
        // nothing more to do this tick.
        self.events.try_recv().ok()
    }

    /// Stop before the next target starts.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// App removals use the same limit for UI and MCP, each volume against its
/// own ceiling. Preflight completes before the worker removes any target,
/// so a rejected batch does no work.
pub fn spawn_limited(
    plan: Plan,
    mode: RemovalMode,
    limit: crate::removal_limit::Ceilings,
) -> RemovalHandle {
    spawn_checked(plan, mode, Some(limit))
}

/// Start removing the plan's targets on a worker thread.
pub fn spawn(plan: Plan, mode: RemovalMode) -> RemovalHandle {
    spawn_checked(plan, mode, None)
}

fn spawn_checked(
    plan: Plan,
    mode: RemovalMode,
    limit: Option<crate::removal_limit::Ceilings>,
) -> RemovalHandle {
    start(plan, mode, limit, None, |work| {
        thread::Builder::new()
            .name("disktree-remove".into())
            .spawn(work)
            .map(drop)
    })
}

/// The confirmed cleanup decisions travel intact to the removal worker,
/// which runs each step on its own and reports each one.
pub fn spawn_cleanup(
    approved: crate::cleanup::Approved,
    limit: crate::removal_limit::Ceilings,
) -> RemovalHandle {
    start(
        approved.plan.clone(),
        RemovalMode::OwnerCleanup,
        Some(limit),
        Some(approved),
        |work| {
            thread::Builder::new()
                .name("disktree-cleanup".into())
                .spawn(work)
                .map(drop)
        },
    )
}

/// Trash is looked for only when something will go there: a Trash run, or
/// a cache cleanup where the person chose to delete files by Trash.
pub(crate) fn backend_for(
    mode: RemovalMode,
    cleanup: Option<&crate::cleanup::Approved>,
) -> TrashBackend {
    let trash_steps = cleanup.is_some_and(|approved| {
        approved.steps.iter().any(|step| {
            matches!(
                step,
                crate::cleanup::Step::Files {
                    action: crate::cleanup::Action::Trash,
                    ..
                }
            )
        })
    });
    if mode == RemovalMode::Trash || trash_steps {
        detect_trash_backend()
    } else {
        TrashBackend::Unavailable
    }
}

/// The work a removal thread runs, boxed so a test can hand it to a
/// spawner that refuses it.
type Work = Box<dyn FnOnce() + Send + 'static>;

/// [`spawn_checked`] with the thread's start passed in, so a test can make
/// it fail as a process out of threads would.
fn start(
    plan: Plan,
    mode: RemovalMode,
    limit: Option<crate::removal_limit::Ceilings>,
    cleanup: Option<crate::cleanup::Approved>,
    spawn: impl FnOnce(Work) -> io::Result<()>,
) -> RemovalHandle {
    let (sender, events) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let backend = backend_for(mode, cleanup.as_ref());
    // Shared, not moved: a spawn that fails drops the work unrun, and the
    // targets are still needed to report that each one failed.
    let plan = Arc::new(plan);

    let worker = spawn(Box::new({
        let plan = Arc::clone(&plan);
        let sender = sender.clone();
        move || {
            // Every path has a result, the skipped ones included.
            if let Some(approved) = &cleanup {
                for report in &approved.skipped {
                    let _ = sender.send(RemovalEvent::Cleanup(report.clone()));
                }
            }
            // A cleanup admits each step on its own measurement; only the
            // capacity ceiling refuses the whole run.
            let scope = plan.check_approval();
            let scope_failed = scope.is_err();
            let mut missing = BTreeSet::new();
            let checked = scope.and_then(|()| {
                if mode == RemovalMode::OwnerCleanup {
                    cleanup
                        .as_ref()
                        .ok_or_else(|| {
                            "Cache cleanup requires approved decisions"
                                .to_string()
                        })
                        .and_then(|approved| {
                            let default =
                                crate::removal_limit::Ceilings::default();
                            approved.admit(limit.as_ref().unwrap_or(&default))
                        })
                } else {
                    missing =
                        preflight_raw(&plan, limit.as_ref(), &worker_cancel)?;
                    Ok(Vec::new())
                }
            });
            if mode != RemovalMode::OwnerCleanup
                && worker_cancel.load(Ordering::Relaxed)
            {
                let _ = sender.send(RemovalEvent::Done {
                    removed: 0,
                    bytes: 0,
                    failed: 0,
                });
                return;
            }
            let refusals = match checked {
                Ok(refusals) => refusals,
                Err(reason) => {
                    if let Some(approved) = &cleanup {
                        let issue = crate::cleanup::Issue::new(
                            if scope_failed {
                                crate::cleanup::Problem::Refused
                            } else {
                                crate::cleanup::Problem::OverLimit
                            },
                            reason.clone(),
                        );
                        for index in 0..plan.targets.len() {
                            let _ = sender.send(RemovalEvent::Cleanup(
                                approved.report(index, None, None, Err(&issue)),
                            ));
                        }
                    }
                    fail_all(&plan.targets, &reason, &sender);
                    return;
                }
            };
            run(
                &plan,
                mode,
                backend,
                cleanup
                    .as_ref()
                    .map(|approved| (approved, refusals.as_slice())),
                &missing,
                &worker_cancel,
                &sender,
            );
        }
    }));
    // Without `Done` the app would wait on the Removing screen for good:
    // the dropped sender reads the same as a worker with nothing new.
    if let Err(error) = worker {
        fail_all(
            &plan.targets,
            &format!("could not start the removal worker: {error}"),
            &sender,
        );
    }

    RemovalHandle { events, cancel }
}

/// Measure the same surviving selection that will be dispatched. Once
/// absent, an entry stays out of this run even if its path is recreated.
fn preflight_raw(
    plan: &Plan,
    limit: Option<&crate::removal_limit::Ceilings>,
    cancel: &AtomicBool,
) -> Result<BTreeSet<usize>, String> {
    let stopped = || {
        if cancel.load(Ordering::Relaxed) {
            Err(WalkError::Cancelled.into_message())
        } else {
            Ok(())
        }
    };
    stopped()?;
    let mut missing = BTreeSet::new();
    let find_missing = |missing: &mut BTreeSet<usize>| {
        let before = missing.len();
        if plan.approval_scope.is_none() {
            missing.extend(
                plan.targets
                    .iter()
                    .enumerate()
                    .take_while(|_| !cancel.load(Ordering::Relaxed))
                    .filter_map(|(index, target)| {
                        is_missing(&target.path).then_some(index)
                    }),
            );
        }
        missing.len() != before
    };
    find_missing(&mut missing);
    loop {
        stopped()?;
        let targets: Vec<_> = plan
            .targets
            .iter()
            .enumerate()
            .filter(|(index, _)| !missing.contains(index))
            .map(|(_, target)| target.clone())
            .collect();
        let inspected = crate::cleanup::check_raw_cancellable(
            &targets,
            plan.owner_path.as_deref(),
            cancel,
        );
        let result = inspected.and_then(|()| {
            stopped()?;
            if let Some(limit) = limit {
                let fresh = self::plan(&targets, &plan.root);
                if !fresh.blocked.is_empty() {
                    return Err("Removal guards changed before preflight; nothing was removed".into());
                }
                stopped()?;
                limit.check_fresh(&targets, &plan.scan_options)?;
            }
            Ok(())
        });
        stopped()?;
        // Retry only when a newly absent mark shrinks the selection.
        if result.is_ok() || !find_missing(&mut missing) {
            return result.map(|()| missing);
        }
    }
}

/// A whole run that removed nothing: every target failed for `reason`,
/// then the end, so the run finishes and reads as failed, item by item.
fn fail_all(
    targets: &[Target],
    reason: &str,
    sender: &mpsc::Sender<RemovalEvent>,
) {
    for target in targets {
        let _ = sender.send(RemovalEvent::Item {
            path: target.path.clone(),
            bytes: 0,
            outcome: Err(reason.to_owned()),
        });
    }
    let _ = sender.send(RemovalEvent::Done {
        removed: 0,
        bytes: 0,
        failed: targets.len(),
    });
}

fn run(
    plan: &Plan,
    mode: RemovalMode,
    backend: TrashBackend,
    cleanup: Option<(
        &crate::cleanup::Approved,
        &[Option<crate::cleanup::Issue>],
    )>,
    missing: &BTreeSet<usize>,
    cancel: &AtomicBool,
    sender: &mpsc::Sender<RemovalEvent>,
) {
    use crate::cleanup::{Action, Issue, Problem};
    let _ = sender.send(RemovalEvent::Start {
        total: plan.targets.len(),
    });
    let mut removed = 0_u64;
    let mut bytes = 0_u64;
    let mut failed = 0_usize;
    // The plan was judged against a mount table up to `MOUNTS_FRESH` old,
    // or, right after start, not read yet. Judged again against a fresh
    // read, here on the worker, before anything is touched.
    let mounts = read_mount_table();
    // Links too: one put on the way down since the plan was made would lead
    // the trash out of the root. Permanent removal on Unix refuses that by
    // itself; see [`open_parent`].
    let home = std::env::home_dir().map(|home| Home::of(&home));
    let real_root = fs::canonicalize(&plan.root).ok();
    let pool = SweepPool::new(plan.sweep_threads());

    for (index, target) in plan.targets.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            // Stopped: what was not started says so, step by step.
            if let Some((approved, _)) = cleanup {
                for rest in index..plan.targets.len() {
                    let _ = sender.send(RemovalEvent::Cleanup(
                        approved.not_reached(rest),
                    ));
                }
            }
            break;
        }
        if missing.contains(&index) {
            failed += 1;
            let _ = sender.send(RemovalEvent::Item {
                path: target.path.clone(),
                bytes: 0,
                outcome: Err("Already gone".into()),
            });
            continue;
        }
        // The /run/media exception must still hold when removal starts;
        // a disk may have been unmounted since the review was displayed.
        let reason = judge(
            &target.path,
            &plan.root,
            real_root.as_deref(),
            home.as_ref(),
            &mounts,
        )
        .or_else(|| mounted(&target.path, &mounts.points))
        .or_else(|| {
            plan.approval_scope
                .as_ref()
                .and_then(|scope| scope.check_target(index, target).err())
        });
        // Sample the scope's own volume, including when it differs from
        // the scan's meter. Its parent remains after a cache root is cleared.
        let sample = || {
            target
                .path
                .parent()
                .and_then(|path| crate::space::space_info(path).ok())
                .map(|space| space.available)
        };
        let before = (mode == RemovalMode::OwnerCleanup).then(sample).flatten();
        let progress = Progress::new(sender, PROGRESS_EVERY);
        let outcome = if let Some(reason) = reason {
            Err(io::Error::other(reason))
        } else {
            match mode {
                RemovalMode::Permanent => remove_permanently_counting(
                    &target.path,
                    &plan.root,
                    &pool,
                    &|count| progress.batch(count),
                ),
                RemovalMode::Trash => move_to_trash(&target.path, backend),
                RemovalMode::OwnerCleanup => Ok(()),
            }
        };
        // A cleanup step: its own refusal, checks and action, with a typed
        // reason. One step's failure never stops or changes the next.
        let outcome = if let Some((approved, refusals)) = cleanup {
            let step = outcome
                .map_err(|error| {
                    Issue::new(Problem::Refused, error.to_string())
                })
                .and_then(|()| {
                    refusals.get(index).cloned().flatten().map_or(Ok(()), Err)
                })
                .and_then(|()| approved.preflight(index))
                .and_then(|()| match approved.steps.get(index) {
                    Some(crate::cleanup::Step::Owner(operation)) => {
                        approved.prepared.execute(*operation, cancel)
                    }
                    Some(crate::cleanup::Step::Files { action, .. }) => {
                        match action {
                            Action::Trash => {
                                move_to_trash(&target.path, backend)
                            }
                            _ => remove_permanently_counting(
                                &target.path,
                                &plan.root,
                                &pool,
                                &|count| progress.batch(count),
                            ),
                        }
                        .map_err(|error| {
                            Issue::new(
                                Problem::RemovalFailed,
                                error.to_string(),
                            )
                        })
                    }
                    None => Err(Issue::new(
                        Problem::Changed,
                        "Missing cleanup step",
                    )),
                });
            let _ = sender.send(RemovalEvent::Cleanup(approved.report(
                index,
                before,
                sample(),
                step.as_ref().copied(),
            )));
            step.map_err(|issue| io::Error::other(issue.description()))
        } else {
            outcome
        };
        if outcome.is_ok() {
            removed += 1;
            bytes += target.bytes;
        } else {
            failed += 1;
        }
        let _ = sender.send(RemovalEvent::Item {
            path: target.path.clone(),
            bytes: target.bytes,
            outcome: outcome.map_err(|error| error.to_string()),
        });
    }

    // NTFS writes the file table's records lazily, and the elevated rescan
    // of a whole drive reads that table from disk, past the cache:
    // unflushed, the removed entries would still show. Only then; a folder
    // is walked. Failing only lets the table lag again.
    #[cfg(windows)]
    if removed > 0
        && plan.root.parent().is_none()
        && crate::access::administrator() == Some(true)
    {
        let _ = crate::windows::flush_volume(&plan.root);
    }

    let _ = sender.send(RemovalEvent::Done {
        removed,
        bytes,
        failed,
    });
}

/// Why `path` would reach into another filesystem, if it would: the
/// mount-point rules of [`refuse`], asked again at removal time.
fn mounted(path: &Path, mounts: &[PathBuf]) -> Option<String> {
    if is_mount_point(path) {
        return Some("it became a mount point since it was marked".into());
    }
    let real = resolved_entry(path);
    mount_below(&guard_key(real.as_deref().unwrap_or(path)), mounts).map(
        |mount| {
            format!(
                "{} is mounted inside it: removing it would reach into another \
             filesystem",
                mount.display()
            )
        },
    )
}

/// `rm -rf --one-file-system` semantics: a symlink is unlinked, never
/// followed, and nothing on another filesystem is touched.
///
/// `fs::remove_dir_all` would descend into anything mounted inside `path` and
/// empty it before failing on the mount point itself, so the walk is done here
/// instead: every directory is opened relative to its parent with
/// `O_NOFOLLOW`, and one on a different device or mount stops the removal.
/// (From tobi/disktree#10.)
///
/// The same goes for the way down to `path` from `root`, the scanned root:
/// see [`open_parent`].
#[cfg(unix)]
pub fn remove_permanently(path: &Path, root: &Path) -> io::Result<()> {
    remove_permanently_counting(
        path,
        root,
        &SweepPool::new(DEFAULT_SWEEP_THREADS),
        &|_| {},
    )
}

/// [`remove_permanently`], calling `removed` with how many more entries,
/// files and directories alike, are gone: the removal's progress, against
/// the files and directories the scan counted.
///
/// Subdirectories are emptied side by side on `pool`'s threads, each
/// opened and checked exactly as the one-thread walk did. The first error
/// stops every thread before its next entry, as it stopped that walk.
#[cfg(unix)]
pub(crate) fn remove_permanently_counting(
    path: &Path,
    root: &Path,
    pool: &SweepPool,
    removed: &(dyn Fn(u64) + Sync),
) -> io::Result<()> {
    use rustix::fs::{AtFlags, FileType, statat, unlinkat};

    let (parent, name) = open_parent(path, root)?;
    let stat = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        unlinkat(&parent, name, AtFlags::empty())?;
        removed(1);
        return Ok(());
    }
    let dir = open_dir(&parent, name)?;
    let sweep = Sweep::new(Volume::of(&dir)?, pool.budget, removed);
    sweep.run(pool, || remove_contents(&dir, &sweep, path, false))?;
    drop(dir);
    unlinkat(&parent, name, AtFlags::REMOVEDIR)?;
    removed(1);
    Ok(())
}

/// Threads emptying one marked directory where no preset says: Balanced's.
/// On APFS, 100,000 8 KiB files in 400 directories took about 3.9 s on one
/// thread, 2.4 to 2.8 s on three or four, 3.4 s on eight and 5.5 s on
/// sixteen: past a few, the volume's own locks cost more than threads gain.
#[cfg(unix)]
const DEFAULT_SWEEP_THREADS: usize = 4;

/// The threads a run's permanent removals share: the Power Efficiency
/// preset's workers, started with the first directory that needs them and
/// kept for the rest of the run, not started again for every target.
#[cfg_attr(
    not(unix),
    expect(dead_code, reason = "only the Unix sweep removes in parallel")
)]
pub(crate) struct SweepPool {
    threads: usize,
    /// Directory handles the threads may hold open together; see
    /// [`handle_budget`].
    budget: usize,
    /// `None` once building failed: the global pool walks instead.
    pool: std::sync::OnceLock<Option<rayon::ThreadPool>>,
}

impl SweepPool {
    /// `threads` as a preset gives it, or `usize::MAX` for one thread per
    /// CPU, as the scan reads it.
    pub(crate) fn new(threads: usize) -> Self {
        let threads = threads.clamp(1, crate::power::cpu_threads());
        #[cfg(unix)]
        let budget = handle_budget(threads);
        #[cfg(not(unix))]
        let budget = 0;
        Self::with_budget(threads, budget)
    }

    pub(crate) const fn with_budget(threads: usize, budget: usize) -> Self {
        Self {
            threads,
            budget,
            pool: std::sync::OnceLock::new(),
        }
    }

    #[cfg(unix)]
    fn install(
        &self,
        walk: impl FnOnce() -> io::Result<()> + Send,
    ) -> io::Result<()> {
        // Eight MiB, as a main thread has: each level of the tree nests
        // the walk's frames and the pool's on the same stack.
        const STACK: usize = 8 << 20;
        let pool = self.pool.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(self.threads.max(1))
                .stack_size(STACK)
                .thread_name(|index| format!("pwrdisk-remove-{index}"))
                .build()
                .ok()
        });
        match pool {
            Some(pool) => pool.install(walk),
            None => walk(),
        }
    }
}

/// Directory handles a sweep's threads may hold open together: what the
/// soft open-file limit leaves after the rest of the process and two per
/// thread, and no more than the scan's own cap. A GUI app on macOS starts
/// at 256. Each thread holds its way down open, so threads times depth can
/// pass the limit where one thread's depth would not; past the budget the
/// walk goes one thread at a time (see [`Sweep::lane`]).
#[cfg(unix)]
fn handle_budget(threads: usize) -> usize {
    // As the scan's `scan_fd_budget`: headroom for GPUI, Metal, the link,
    // spill files and stdio, and at most 192 cached handles.
    const PROCESS_HEADROOM: usize = 96;
    const MOST: usize = 192;
    // `None` is no limit at all, which leaves the cap.
    let soft = rustix::process::getrlimit(rustix::process::Resource::Nofile)
        .current
        .map_or(usize::MAX, |soft| {
            usize::try_from(soft).unwrap_or(usize::MAX)
        });
    soft.saturating_sub(PROCESS_HEADROOM + threads.saturating_mul(2))
        .min(MOST)
}

/// Files unlinked between progress reports: one report per file would make
/// every thread meet on the counter.
#[cfg(unix)]
const SWEEP_REPORT_EVERY: u64 = 256;

/// One permanent removal's walk, shared by its threads.
#[cfg(unix)]
struct Sweep<'a> {
    top: Volume,
    /// The first error any thread met: what the removal reports.
    error: std::sync::Mutex<Option<io::Error>>,
    /// Set with `error`: no thread starts another entry after it.
    stopped: AtomicBool,
    removed: &'a (dyn Fn(u64) + Sync),
    /// Directories held open below the top, now and at most: each thread
    /// keeps its way down open, and tests bound the total.
    open: std::sync::atomic::AtomicUsize,
    peak_open: std::sync::atomic::AtomicUsize,
    /// Handles the threads may hold open together before the walk goes
    /// one thread at a time.
    budget: usize,
    /// Taken by the one thread that goes on past the budget, for a whole
    /// subtree, walked alone: it waits on no other thread, so the others
    /// waiting on it cannot deadlock. Past the budget the walk holds no
    /// more than the one-thread walk would.
    lane: std::sync::Mutex<()>,
}

/// One directory the sweep holds open; see [`Sweep::hold`].
#[cfg(unix)]
struct Held<'s, 'a>(&'s Sweep<'a>);

#[cfg(unix)]
impl Drop for Held<'_, '_> {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(unix)]
impl<'a> Sweep<'a> {
    fn new(
        top: Volume,
        budget: usize,
        removed: &'a (dyn Fn(u64) + Sync),
    ) -> Self {
        Self {
            budget,
            lane: std::sync::Mutex::new(()),
            top,
            error: std::sync::Mutex::new(None),
            stopped: AtomicBool::new(false),
            removed,
            open: std::sync::atomic::AtomicUsize::new(0),
            peak_open: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// The lane, when this thread is not in it and the threads hold the
    /// whole budget: then it walks the next subtree alone.
    fn lane(&self, in_lane: bool) -> Option<std::sync::MutexGuard<'_, ()>> {
        (!in_lane && self.open.load(Ordering::Relaxed) >= self.budget).then(
            || {
                self.lane
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            },
        )
    }

    /// Count a directory handle while it lives.
    fn hold(&self) -> Held<'_, 'a> {
        let open = self.open.fetch_add(1, Ordering::Relaxed) + 1;
        self.peak_open.fetch_max(open, Ordering::Relaxed);
        Held(self)
    }

    /// Run `walk` on the run's own threads, not the scan's or the global
    /// pool, and report the first error any of them met.
    fn run(
        &self,
        pool: &SweepPool,
        walk: impl FnOnce() -> io::Result<()> + Send,
    ) -> io::Result<()> {
        let result = pool.install(walk);
        let first = self
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        first.map_or(result, Err)
    }

    /// Keep `error` if it is the first, and stop the other threads. What
    /// comes back only unwinds the walk: [`Self::run`] reports the first.
    fn fail(&self, error: io::Error) -> io::Error {
        self.error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert(error);
        self.stopped.store(true, Ordering::Relaxed);
        Self::stop()
    }

    fn stop() -> io::Error {
        io::Error::other("stopped after another entry failed")
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }
}

/// The directory holding `path`, and `path`'s own name in it.
///
/// Opened one component at a time from `root`, none of them followed if it
/// is a symlink. The scan does not follow links, so no marked path has one
/// between the root and itself; one that does now was put there after the
/// scan, and following it would remove whatever it points to — a directory
/// swapped for a link to `~` would take `~/x` in place of the `/tmp/d/x`
/// that was marked. `rm -rf` has the same race; this closes it. Links above
/// the root are followed: they are how the user named it, and on macOS
/// `/tmp` and `/var` are links themselves.
#[cfg(unix)]
fn open_parent<'a>(
    path: &'a Path,
    root: &Path,
) -> io::Result<(std::os::fd::OwnedFd, &'a std::ffi::OsStr)> {
    use rustix::io::Errno;

    let not_marked = || {
        io::Error::other(format!(
            "{} is not an absolute, normalized path",
            path.display()
        ))
    };
    let name = path.file_name().ok_or_else(not_marked)?;
    let below = path
        .parent()
        .and_then(|parent| parent.strip_prefix(root).ok())
        .ok_or_else(|| {
            io::Error::other(format!(
                "{} is not inside the scanned root {}",
                path.display(),
                root.display()
            ))
        })?;
    let mut dir = open_root(root)?;
    for component in below.components() {
        match component {
            Component::Normal(part) => {
                dir = open_step(&dir, part).map_err(|error| match error {
                    Errno::LOOP | Errno::NOTDIR => io::Error::other(format!(
                        "{} changed since the scan: {} is no longer a \
                         directory, so nothing was removed",
                        path.display(),
                        part.display()
                    )),
                    error => error.into(),
                })?;
            }
            _ => return Err(not_marked()),
        }
    }
    Ok((dir, name))
}

/// Open the scanned root, following links: see [`open_parent`].
#[cfg(unix)]
fn open_root(root: &Path) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, open};
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let access = OFlags::PATH;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let access = OFlags::RDONLY;
    open(
        root,
        access | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Open a directory on the way down to a target, not following a symlink.
/// Only a handle to walk through: on Linux `O_PATH`, which needs no read
/// permission, just as a path lookup does not.
#[cfg(unix)]
fn open_step<P: rustix::path::Arg>(
    parent: impl std::os::fd::AsFd,
    name: P,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, openat};
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let access = OFlags::PATH;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let access = OFlags::RDONLY;
    openat(
        parent,
        name,
        access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// No count here: the standard library removes the tree in one call.
#[cfg(not(unix))]
pub(crate) fn remove_permanently_counting(
    path: &Path,
    root: &Path,
    _pool: &SweepPool,
    _removed: &(dyn Fn(u64) + Sync),
) -> io::Result<()> {
    remove_permanently(path, root)
}

#[cfg(not(unix))]
pub fn remove_permanently(path: &Path, _root: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else if is_dir_link(&meta) {
        // Windows removes a link to a directory, a junction or a directory
        // symlink, as a directory: `RemoveDirectoryW` takes the link and
        // leaves its target alone.
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

/// Where a directory lives, as far as crossing into another filesystem goes.
#[cfg(unix)]
struct Volume {
    device: rustix::fs::Stat,
    /// The mount the directory belongs to, where the kernel reports it (Linux,
    /// `statx`). See [`Self::contains`].
    mount: Option<u64>,
}

#[cfg(unix)]
impl Volume {
    fn of(dir: &std::os::fd::OwnedFd) -> io::Result<Self> {
        Ok(Self {
            device: rustix::fs::fstat(dir)?,
            mount: mount_id(dir),
        })
    }

    /// Whether `other` is on the same mount. Where the kernel names mounts,
    /// that decides: a btrfs subvolume that is not mounted has its own
    /// `st_dev` but is the same mount, and the scan showed it as part of the
    /// volume, so it goes with the directory it is in; a bind mount keeps
    /// `st_dev` but is a mount of its own, and stops the removal. Without
    /// mount IDs (macOS) the device decides.
    const fn contains(&self, other: &Self) -> bool {
        match (self.mount, other.mount) {
            (Some(one), Some(two)) => one == two,
            _ => self.device.st_dev == other.device.st_dev,
        }
    }
}

#[cfg(target_os = "linux")]
fn mount_id(dir: &std::os::fd::OwnedFd) -> Option<u64> {
    use rustix::fs::{AtFlags, StatxFlags, statx};
    statx(dir, c"", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)
        .ok()
        .filter(|stat| stat.stx_mask & StatxFlags::MNT_ID.bits() != 0)
        .map(|stat| stat.stx_mnt_id)
}

#[cfg(all(unix, not(target_os = "linux")))]
const fn mount_id(_dir: &std::os::fd::OwnedFd) -> Option<u64> {
    None
}

#[cfg(unix)]
fn open_dir<P: rustix::path::Arg>(
    parent: impl std::os::fd::AsFd,
    name: P,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, openat};
    openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Empty the directory open at `dir`, staying on the sweep's volume.
#[cfg(unix)]
fn remove_contents(
    dir: &std::os::fd::OwnedFd,
    sweep: &Sweep<'_>,
    path: &Path,
    in_lane: bool,
) -> io::Result<()> {
    use rustix::fs::Dir;

    // Names first, then removal: unlinking while a directory stream is open
    // on the same directory may skip entries.
    let mut entries = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            entries.push((name.to_owned(), entry.file_type()));
        }
    }

    remove_listed_children(dir, sweep, path, entries, in_lane)
}

/// Files first, on this thread, then each subdirectory as its own task, or
/// one after another in the lane.
#[cfg(unix)]
fn remove_listed_children(
    dir: &std::os::fd::OwnedFd,
    sweep: &Sweep<'_>,
    path: &Path,
    entries: Vec<(std::ffi::CString, rustix::fs::FileType)>,
    in_lane: bool,
) -> io::Result<()> {
    use rayon::iter::{IntoParallelIterator as _, ParallelIterator as _};
    use rustix::fs::{AtFlags, FileType};

    let (dirs, files): (Vec<_>, Vec<_>) =
        entries.into_iter().partition(|(_, kind)| {
            matches!(kind, FileType::Directory | FileType::Unknown)
        });
    let mut unreported = 0;
    for (name, _) in files {
        if sweep.stopped() {
            return Err(Sweep::stop());
        }
        unlink_child(dir, &name, AtFlags::empty())
            .map_err(|error| sweep.fail(error))?;
        unreported += 1;
        if unreported == SWEEP_REPORT_EVERY {
            (sweep.removed)(std::mem::take(&mut unreported));
        }
    }
    if unreported > 0 {
        (sweep.removed)(unreported);
    }
    let each = |(name, _): (std::ffi::CString, FileType)| {
        if sweep.stopped() {
            return Err(Sweep::stop());
        }
        remove_child_directory(dir, sweep, path, &name, in_lane)
            .map_err(|error| sweep.fail(error))
    };
    if in_lane {
        dirs.into_iter().try_for_each(each)
    } else {
        dirs.into_par_iter().try_for_each(each)
    }
}

/// One listed child that may be a directory: emptied and removed, or
/// unlinked if it turns out not to be one.
#[cfg(unix)]
fn remove_child_directory(
    dir: &std::os::fd::OwnedFd,
    sweep: &Sweep<'_>,
    path: &Path,
    name: &std::ffi::CStr,
    in_lane: bool,
) -> io::Result<()> {
    use rustix::fs::AtFlags;
    use rustix::io::Errno;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let lane = sweep.lane(in_lane);
    // Another thread may have failed while this one waited for the lane.
    if lane.is_some() && sweep.stopped() {
        return Err(Sweep::stop());
    }
    let in_lane = in_lane || lane.is_some();
    let child = match open_dir(dir, name) {
        Ok(child) => child,
        // Not a directory after all: a symlink, or a file on a
        // filesystem that does not report types.
        Err(Errno::NOTDIR | Errno::LOOP) => {
            unlink_child(dir, name, AtFlags::empty())?;
            (sweep.removed)(1);
            return Ok(());
        }
        Err(Errno::NOENT) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let held = sweep.hold();
    // Only directories need their path, for the message below.
    let child_path = path.join(OsStr::from_bytes(name.to_bytes()));
    if !sweep.top.contains(&Volume::of(&child)?) {
        return Err(io::Error::other(format!(
            "stopped at {}: another filesystem is mounted there, and \
             nothing on it was touched",
            child_path.display()
        )));
    }
    remove_contents(&child, sweep, &child_path, in_lane)?;
    drop(child);
    drop(held);
    drop(lane);
    unlink_child(dir, name, AtFlags::REMOVEDIR)?;
    (sweep.removed)(1);
    Ok(())
}

/// A concurrent cleanup can unlink a listed child first.
#[cfg(unix)]
fn unlink_child(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::CStr,
    flags: rustix::fs::AtFlags,
) -> io::Result<()> {
    match rustix::fs::unlinkat(dir, name, flags) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
fn is_dir_link(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::FileTypeExt as _;
    meta.file_type().is_symlink_dir()
}

#[cfg(not(any(unix, windows)))]
const fn is_dir_link(_meta: &fs::Metadata) -> bool {
    false
}

/// Move one path to the desktop trash.
pub fn move_to_trash(path: &Path, backend: TrashBackend) -> io::Result<()> {
    match backend {
        TrashBackend::TrashPut => run_tool(Path::new("trash-put"), &[], path),
        TrashBackend::Gio => run_tool(Path::new("gio"), &["trash"], path),
        TrashBackend::XdgHome => trash_via_xdg(path),
        TrashBackend::MacOs => trash_via_macos(path),
        TrashBackend::RecycleBin => recycle(path),
        TrashBackend::Unavailable => Err(io::Error::other(
            "no trash tool is installed; use permanent deletion instead",
        )),
    }
}

/// Move one path to the macOS Trash.
///
/// The `trash` crate resolves the parent directory and keeps the final name,
/// so a symlink is trashed itself and its target is left alone. A name that is
/// not UTF-8 is refused rather than handed over: the crate would
/// percent-encode it into a different path.
#[cfg(target_os = "macos")]
fn trash_via_macos(path: &Path) -> io::Result<()> {
    use trash::macos::{DeleteMethod, TrashContextExtMacos as _};

    if path.to_str().is_none() {
        return Err(io::Error::other(
            "the name is not UTF-8, which the Trash cannot take; \
             use permanent deletion",
        ));
    }
    let mut context = trash::TrashContext::default();
    // Finder's method asks for permission to control Finder and plays a
    // sound per call; NSFileManager does neither.
    context.set_delete_method(DeleteMethod::NsFileManager);
    context.delete(path).map_err(|error| {
        io::Error::other(format!(
            "could not move to the Trash ({error}); network and read-only \
             disks have none, so use permanent deletion there"
        ))
    })
}

#[cfg(not(target_os = "macos"))]
fn trash_via_macos(_path: &Path) -> io::Result<()> {
    Err(io::Error::other("the macOS Trash only exists on macOS"))
}

/// Hand `path` to the Recycle Bin. `trash` asks the shell to warn before it
/// destroys anything rather than recycling it (`FOF_WANTNUKEWARNING`), so
/// the reversible path cannot turn into a permanent one silently.
#[cfg(windows)]
fn recycle(path: &Path) -> io::Result<()> {
    trash::delete(path).map_err(io::Error::other)
}

#[cfg(not(windows))]
fn recycle(_path: &Path) -> io::Result<()> {
    Err(io::Error::other("the Recycle Bin is only on Windows"))
}

/// Run one trash tool on one path.
///
/// `--` is passed before the path so that a file named `-rf` is read as a path
/// and never as an option. Splitting this out is also what makes the argument
/// order testable without writing to anybody's real trash.
fn run_tool(program: &Path, arguments: &[&str], path: &Path) -> io::Result<()> {
    let output = Command::new(program)
        .args(arguments)
        .arg("--")
        .arg(path)
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(io::Error::other(format!(
            "{} failed: {}",
            program.display(),
            stderr.trim()
        )))
    }
}

/// The XDG trash layout, implemented directly so the app still has a trash on
/// machines without `trash-cli` or `GLib`.
///
/// Only same-volume paths can be trashed this way: the specification forbids
/// copying a file into a trash directory on another filesystem.
fn trash_via_xdg(path: &Path) -> io::Result<()> {
    let trash = home_trash_dir().ok_or_else(|| {
        io::Error::other("neither XDG_DATA_HOME nor HOME is set")
    })?;
    trash_into(path, &trash)
}

/// Move `path` into the trash directory at `trash`.
#[cfg(unix)]
pub fn trash_into(path: &Path, trash: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let files = trash.join("files");
    let info = trash.join("info");
    fs::create_dir_all(&files)?;
    fs::create_dir_all(&info)?;

    let source = fs::symlink_metadata(path)?;
    let trash_meta = fs::metadata(&files)?;
    if source.dev() != trash_meta.dev() {
        return Err(io::Error::other(
            "on a different filesystem than the trash; use permanent deletion",
        ));
    }

    let name = path
        .file_name()
        .ok_or_else(|| {
            io::Error::other("refusing to trash a path without a name")
        })?
        .to_string_lossy()
        .into_owned();
    let (candidate, trashed_name) = unique_name(&files, &name);
    fs::rename(path, &candidate)?;

    let info_path = info.join(format!("{trashed_name}.trashinfo"));
    let contents = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode(&path.to_string_lossy()),
        deletion_date()
    );
    if let Err(error) = fs::write(&info_path, contents) {
        // Put it back rather than leaving an entry the trash UI cannot restore.
        let _ = fs::rename(&candidate, path);
        return Err(error);
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn trash_into(_path: &Path, _trash: &Path) -> io::Result<()> {
    Err(io::Error::other(
        "the XDG trash is only implemented on Unix",
    ))
}

/// `name`, or `name.1`, `name.2`, … until the name is free in `dir`.
#[cfg(unix)]
fn unique_name(dir: &Path, name: &str) -> (PathBuf, String) {
    let first = dir.join(name);
    if !first.exists() {
        return (first, name.to_string());
    }
    for index in 1..10_000 {
        let candidate = format!("{name}.{index}");
        let path = dir.join(&candidate);
        if !path.exists() {
            return (path, candidate);
        }
    }
    (dir.join(name), name.to_string())
}

/// Percent-encode a path for a `.trashinfo` file: everything outside the
/// unreserved set is escaped, so spaces and newlines survive.
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(unix)]
fn deletion_date() -> String {
    // The specification wants ISO 8601 in local time; chrono is already in the
    // dependency graph, so use it rather than approximating the offset.
    chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
}

#[cfg(all(test, unix))]
mod path_oracle;

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use tempfile::TempDir;

    /// Stop before the worker enters preflight produces only the terminal
    /// event, even if the fresh cache guard would otherwise refuse the plan.
    #[test]
    fn stopped_raw_preflight_does_not_announce_dispatch_or_refusal() {
        for (mode, cache) in [
            (RemovalMode::Permanent, false),
            (RemovalMode::Trash, false),
            (RemovalMode::Permanent, true),
        ] {
            let temp = removable_tempdir();
            let selected = temp.path().join("selected");
            let contents =
                selected.join(if cache { "_cacache" } else { "build" });
            fs::create_dir_all(&contents).expect("fixture");
            let planned = plan(&[target(&selected, 1)], temp.path());
            assert_eq!(planned.targets.len(), 1);
            let mut worker = None;
            let handle = start(planned, mode, None, None, |work| {
                worker = Some(work);
                Ok(())
            });
            handle.cancel();
            worker.expect("worker")();
            let events: Vec<_> = std::iter::from_fn(|| handle.poll()).collect();
            assert!(
                matches!(
                    &events[..],
                    [RemovalEvent::Done {
                        removed: 0,
                        bytes: 0,
                        failed: 0
                    }]
                ),
                "{mode:?}, cache: {cache}: {events:?}"
            );
            assert!(contents.is_dir());
        }
    }

    #[cfg(unix)]
    #[test]
    fn limited_worker_removes_descendants_beyond_path_max() {
        let tree = crate::test_tree::DeepTree::new();
        let root = tree.selected.parent().expect("root");
        let planned = plan(
            &[Target {
                path: tree.selected.clone(),
                bytes: 1,
                is_dir: true,
                hidden: false,
            }],
            root,
        );
        assert!(planned.blocked.is_empty(), "{:?}", planned.blocked);
        let handle = spawn_limited(
            planned,
            RemovalMode::Permanent,
            crate::removal_limit::Ceilings::default(),
        );
        loop {
            match handle
                .events
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("worker completes")
            {
                RemovalEvent::Item { outcome, .. } => {
                    outcome.expect("deep tree removed");
                }
                RemovalEvent::Done {
                    removed, failed, ..
                } => {
                    assert_eq!((removed, failed), (1, 0));
                    break;
                }
                _ => {}
            }
        }
        assert!(!tree.selected.exists());
        assert_eq!(
            fs::read(root.join("keep")).expect("unmarked sibling"),
            b"unmarked"
        );
    }

    #[cfg(unix)]
    fn scratch() -> TempDir {
        // The macOS default lives in /private/var/folders, whose live
        // per-user state is protected even through the /var alias.
        #[cfg(target_os = "macos")]
        return tempfile::tempdir_in("/private/tmp").expect("scratch fixture");
        #[cfg(not(target_os = "macos"))]
        TempDir::new().expect("scratch fixture")
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// Shared infrastructure folders survive even when empty. Their
        /// contents are judged separately, never by a string prefix.
        #[test]
        #[cfg(not(windows))]
        fn system_containers_cannot_be_marked(
            folder in proptest::sample::select(vec![
                "/Applications", "/Applications/Utilities", "/Volumes",
                "/tmp", "/var/tmp", "/var/cache", "/var/log", "/srv",
                "/mnt", "/media", "/opt", "/var", "/var/backups",
                "/var/local", "/var/opt", "/lost+found", "/nix", "/gnu",
                "/root",
            ]),
            trailing_slash in any::<bool>(),
        ) {
            let path = PathBuf::from(format!("{folder}{}",
                if trailing_slash { "/./" } else { "" }));
            prop_assert!(refuse(&normalize(&path), Path::new("/"), None,
                &[], &[]).is_some(), "{}", path.display());
        }

        #[test]
        #[cfg(not(windows))]
        fn protecting_containers_does_not_protect_every_child(
            folder in proptest::sample::select(vec![
                "/Applications", "/Applications/Utilities", "/tmp",
                "/var/tmp", "/srv", "/mnt", "/media", "/Volumes",
            ]),
            name in "[a-z]{1,20}\\.app",
        ) {
            let path = Path::new(folder).join(name);
            prop_assert_eq!(refuse(&path, Path::new("/"), None, &[], &[]), None);
        }

        /// The on-disk directory, not the configured spelling, decides
        /// which entry an alias exposes. /var/log may resolve below
        /// /private, and /tmp may resolve to /private/tmp.
        #[test]
        #[cfg(unix)]
        fn container_aliases_match_the_filesystem_identity(
            folder in proptest::sample::select(vec![
                "/Applications", "/tmp", "/var/tmp", "/var/log",
                "/var/cache", "/srv", "/mnt", "/media",
            ]),
        ) {
            prop_assume!(Path::new(folder).is_dir());
            let real = fs::canonicalize(folder).expect("real folder");
            let parent = real.parent().expect("parent");
            let temp = scratch();
            let root = temp.path().join("root");
            std::os::unix::fs::symlink(parent, &root).expect("alias");
            let path = root.join(real.file_name().expect("name"));
            prop_assert_eq!(identity(&path, true), identity(Path::new(folder), true));
            prop_assert!(judge(&path, &root, Some(parent), None,
                &MountTable::default()).is_some(), "{}", path.display());
        }

        /// An explicit linked scan root changes spelling, not ownership.
        /// The real directory's identity is the oracle for system trees
        /// and profile folders. No system entry is created or removed.
        #[test]
        #[cfg(unix)]
        fn recursive_guards_follow_directory_identity(
            folder in proptest::sample::select(vec![
                "/etc", "/usr", "/var/lib", "/System", "/Library",
                "/private/var/folders", "/Users/Shared",
            ]),
        ) {
            prop_assume!(Path::new(folder).is_dir());
            let real = fs::canonicalize(folder).expect("real folder");
            let parent = real.parent().expect("parent");
            let temp = scratch();
            let root = temp.path().join("root");
            std::os::unix::fs::symlink(parent, &root).expect("alias");
            let path = root.join(real.file_name().expect("name"));
            prop_assert_eq!(identity(&path, true), identity(&real, true));
            let mounts = MountTable::default();
            prop_assert!(judge(&real, parent, Some(parent), None, &mounts).is_some());
            prop_assert!(judge(&path, &root, Some(parent), None, &mounts).is_some(),
                "{} exposes {}", path.display(), real.display());
        }

        #[test]
        #[cfg(unix)]
        fn mounts_inside_a_linked_scan_root_keep_their_guards(
            name in "[a-z]{1,12}",
            select_mount in any::<bool>(),
        ) {
            let temp = tempfile::tempdir_in("/tmp").expect("fixture");
            let real = fs::canonicalize(temp.path()).expect("real root");
            let parent = real.join(&name);
            let mount = parent.join("disk");
            fs::create_dir_all(&mount).expect("mount fixture");
            let root = real.join("alias");
            std::os::unix::fs::symlink(&real, &root).expect("alias");
            let selected = if select_mount { mount.clone() } else { parent };
            let path = root.join(selected.strip_prefix(&real).expect("inside"));
            let mounts = MountTable {
                points: vec![guard_key(&mount)],
                ..MountTable::default()
            };
            prop_assert_eq!(identity(&path, true), identity(&selected, true));
            prop_assert!(judge(&selected, &real, Some(&real), None, &mounts).is_some());
            prop_assert!(judge(&path, &root, Some(&real), None, &mounts).is_some(),
                "{}", path.display());
        }

        /// Volume-owned data is protected on every drive, regardless of
        /// case or the verbatim prefix, but similarly named user folders
        /// and copies below a user folder are not reserved.
        #[test]
        #[cfg(windows)]
        fn windows_volume_metadata_is_protected_on_every_drive(
            drive in b'A'..=b'Z',
            folder in proptest::sample::select(vec![
                "System Volume Information", "$Recycle.Bin", "Recovery",
                "Boot", "EFI", "Config.Msi", "bootmgr", "pagefile.sys",
                "hiberfil.sys", "swapfile.sys",
            ]),
            upper in any::<bool>(),
            verbatim in any::<bool>(),
            child in proptest::option::of("[a-z]{1,12}"),
        ) {
            let folder = if upper { folder.to_uppercase() } else { folder.to_owned() };
            let root = PathBuf::from(format!("{}{}:\\",
                if verbatim { r"\\?\" } else { "" }, char::from(drive)));
            let mut path = root.join(&folder);
            if let Some(child) = child { path.push(child); }
            prop_assert!(system_tree(&guard_key(&path), None).is_some());
            prop_assert_eq!(volume_system_tree(&guard_key(
                &root.join(format!("{folder}-backup")))), None);
            prop_assert_eq!(volume_system_tree(&guard_key(
                &root.join("Documents").join(&folder))), None);
        }

        /// A share exposes an arbitrary directory. Only a drive prefix
        /// establishes the root where volume metadata names are reserved.
        #[test]
        fn volume_metadata_requires_a_drive_prefix(
            drive in any::<bool>(),
            verbatim in any::<bool>(),
            letter in b'A'..=b'Z',
            server in "[a-z]{1,16}",
            share in "[a-z]{1,16}",
        ) {
            use std::ffi::OsStr;
            use std::path::Prefix;
            let prefix = match (drive, verbatim) {
                (true, false) => Prefix::Disk(letter),
                (true, true) => Prefix::VerbatimDisk(letter),
                (false, false) => Prefix::UNC(OsStr::new(&server), OsStr::new(&share)),
                (false, true) => Prefix::VerbatimUNC(OsStr::new(&server), OsStr::new(&share)),
            };
            prop_assert_eq!(is_volume_drive(prefix), drive);
        }

        #[test]
        #[cfg(windows)]
        fn windows_share_contents_are_not_volume_metadata(
            server in "[a-z]{1,16}",
            share in "[a-z]{1,16}",
            folder in proptest::sample::select(vec![
                "System Volume Information", "$Recycle.Bin", "Recovery",
                "Boot", "EFI", "Config.Msi", "bootmgr", "pagefile.sys",
                "hiberfil.sys", "swapfile.sys",
            ]),
            upper in any::<bool>(),
            verbatim in any::<bool>(),
            child in proptest::option::of("[a-z]{1,12}"),
        ) {
            let root = PathBuf::from(if verbatim {
                format!(r"\\?\UNC\{server}\{share}\")
            } else { format!(r"\\{server}\{share}\") });
            let mut path = root.join(if upper { folder.to_uppercase() } else { folder.to_owned() });
            if let Some(child) = child { path.push(child); }
            prop_assert_eq!(volume_system_tree(&guard_key(&path)), None);
        }

        /// Filesystem identity is the oracle: a scan through a symlink
        /// to / must protect the same Applications directory as a direct
        /// scan. Only links inside the fixture are created.
        #[test]
        #[cfg(target_os = "macos")]
        fn applications_protection_follows_directory_identity(
            via_link in any::<bool>(),
            data_volume in any::<bool>(),
            uppercase in any::<bool>(),
            trailing_slash in any::<bool>(),
        ) {
            let temp = scratch();
            let alias = temp.path().join("root");
            std::os::unix::fs::symlink("/", &alias).expect("root alias");
            let root = if via_link { alias.as_path() } else { Path::new("/") };
            let folder = if uppercase { "APPLICATIONS" } else { "Applications" };
            let path = root.join(if data_volume {
                format!("System/Volumes/Data/{folder}")
            } else { folder.to_owned() });
            let path = if trailing_slash { path.join(".") } else { path };
            // A case-sensitive startup volume need not have this spelling.
            prop_assume!(identity(&path, true) == identity(Path::new("/Applications"), true));
            let reason = judge(&normalize(&path), root,
                fs::canonicalize(root).ok().as_deref(), None,
                &MountTable::default());
            prop_assert!(reason.is_some(), "{}", path.display());
        }

        /// A configured profiles folder can be a junction on Windows.
        /// Resolving a scan root must protect the same directory entries.
        #[test]
        #[cfg(any(unix, windows))]
        fn profile_aliases_preserve_directory_identity(
            name in "user-[a-z]{1,12}",
            depth in 0_usize..5,
        ) {
            check_profile_aliases(&name, depth);
        }
    }

    #[test]
    fn a_backup_share_does_not_establish_a_volume_root() {
        use std::ffi::OsStr;
        use std::path::Prefix;
        let server = OsStr::new("nas");
        let share = OsStr::new("backups");
        assert!(!is_volume_drive(Prefix::UNC(server, share)));
        assert!(!is_volume_drive(Prefix::VerbatimUNC(server, share)));
    }

    #[test]
    #[cfg(windows)]
    fn unc_backup_folders_are_not_volume_metadata() {
        for root in [r"\\nas\backups", r"\\?\UNC\nas\backups"] {
            for path in [r"Recovery", r"BOOT", r"Recovery\archive", r"Boot\old"]
            {
                assert_eq!(
                    volume_system_tree(&guard_key(&Path::new(root).join(path))),
                    None,
                    "{root}\\{path}",
                );
            }
        }
    }

    #[test]
    #[cfg(not(windows))]
    fn applications_folder_is_protected_and_individual_apps_are_removable() {
        let root = Path::new("/");
        assert!(
            refuse(Path::new("/Applications"), root, None, &[], &[]).is_some()
        );
        let planned = plan_against(
            &[target(Path::new("/Applications"), 1)],
            root,
            &MountTable::default(),
        );
        assert!(planned.targets.is_empty());
        assert_eq!(planned.blocked.len(), 1);
        for path in [
            "/Applications/PwrDisk.app",
            "/Applications/Utilities/ThirdParty.app",
            "/Applications-extra/PwrDisk.app",
        ] {
            assert_eq!(
                refuse(Path::new(path), root, None, &[], &[]),
                None,
                "{path}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_linked_scan_root_does_not_make_etc_removable() {
        let temp = scratch();
        let real = fs::canonicalize("/etc").expect("system config");
        let root = temp.path().join("root");
        std::os::unix::fs::symlink(real.parent().expect("parent"), &root)
            .expect("root alias");
        let selected = root.join(real.file_name().expect("name"));
        assert_eq!(identity(&selected, true), identity(&real, true));
        let planned = plan_against(
            &[target(&selected, 1)],
            &root,
            &MountTable::default(),
        );
        assert!(planned.targets.is_empty());
        assert!(planned.blocked[0].reason.contains("part of the system"));
    }

    fn target(path: &Path, bytes: u64) -> Target {
        Target {
            path: path.to_path_buf(),
            bytes,
            is_dir: path.is_dir(),
            hidden: false,
        }
    }

    /// [`system_tree`] for plain paths, keyed the way [`refuse`] keys them.
    #[cfg(not(windows))]
    fn tree_of(path: &Path, home: &Path) -> Option<&'static str> {
        system_tree(&guard_key(path), Some(&guard_key(home)))
    }

    fn removable_tempdir() -> TempDir {
        tempfile::tempdir_in(std::env::current_dir().expect("cwd"))
            .expect("removable fixture")
    }

    fn tree() -> TempDir {
        // The default macOS TMPDIR is protected system state. These tests
        // need removable entries under every spelling of the root.
        let temp = tempfile::tempdir_in(std::env::current_dir().expect("cwd"))
            .expect("tempdir");
        fs::create_dir_all(temp.path().join("a/b")).expect("mkdir");
        fs::write(temp.path().join("a/one.bin"), vec![b'x'; 10])
            .expect("write");
        fs::write(temp.path().join("a/c.bin"), vec![b'x'; 20]).expect("write");
        fs::create_dir_all(temp.path().join("other")).expect("mkdir");
        temp
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_media_exception_requires_an_independent_disk() {
        let views = crate::space::parse_mountinfo(
            "1 0 8:1 / / rw - ext4 /dev/root rw\n\
             2 1 0:20 / /run rw - tmpfs tmpfs rw\n\
             3 2 8:2 / /run/media/user/Games rw - ext4 /dev/sdb rw\n\
             4 2 8:1 / /run/media/user/System rw - ext4 /dev/root rw\n\
             5 2 8:2 /folder /run/media/user/Bind rw - ext4 /dev/sdb rw\n\
             6 2 0:21 / /run/media/user/Virtual rw - tmpfs tmpfs rw\n\
             7 3 8:1 /etc /run/media/user/Games/nested rw - ext4 /dev/root rw\n",
        );
        let media = media_roots(&views);
        assert_eq!(media, [PathBuf::from("/run/media/user/Games")]);
        let points: Vec<_> =
            views.iter().map(|view| view.point.clone()).collect();
        assert!(on_media(
            Path::new("/run/media/user/Games/game"),
            &points,
            &media
        ));
        for path in [
            "/run/media/user/Games",
            "/run/media/user/Games/nested/file",
            "/run/media/user/System/etc",
            "/run/media/user/Bind/file",
            "/run/media/user/Virtual/file",
            "/run/media/user/NotMounted/file",
            "/run/user/1000/file",
        ] {
            assert!(!on_media(Path::new(path), &points, &media), "{path}");
        }
        let mut stacked = views.clone();
        let mut covering = views[3].clone();
        covering.point = PathBuf::from("/run/media/user/Games");
        stacked.push(covering);
        assert!(media_roots(&stacked).is_empty(), "overmounted disk");
        assert!(media_roots(&[]).is_empty());
    }

    /// Run in a private mount namespace with the fixture described in
    /// scripts/test-linux-mounts.sh. Never changes the host's mount table.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires the isolated mount fixture"]
    fn mounted_media_and_repeated_views() {
        let table =
            fs::read_to_string("/proc/self/mountinfo").expect("mountinfo");
        assert!(
            crate::space::parse_mountinfo(&table)
                .iter()
                .any(|mount| mount.point == Path::new("/run")
                    && mount.source == "disktree-test-run")
        );
        let root = Path::new("/run/media/disktree-test");
        let mounts = read_mount_points();
        // User namespaces cannot mount a block device. Supply the media
        // classification separately; the table-policy test above covers it.
        let media = vec![root.to_path_buf()];
        let file = root.join("game");
        fs::write(&file, b"game").expect("fixture");
        assert_eq!(refuse(&file, root, None, &mounts, &media), None);
        assert!(refuse(root, Path::new("/"), None, &mounts, &media).is_some());
        assert!(refuse(&file, root, None, &mounts, &[]).is_some());
        std::os::unix::fs::symlink("/etc", root.join("link")).expect("link");
        assert!(
            refuse(
                &root.join("link/passwd"),
                &root.join("link"),
                None,
                &mounts,
                &media
            )
            .is_some()
        );
        fs::write(root.join("nested/keep"), b"keep").expect("nested");
        assert!(
            refuse(&root.join("nested/keep"), root, None, &mounts, &media)
                .is_some()
        );
        remove_permanently(&file, root).expect("delete marked game");
        assert!(!file.exists());
        assert!(root.join("nested/keep").exists());

        let scan_root = Path::new("/run/disktree-scan");
        let options = crate::scan::ScanOptions {
            apparent_size: true,
            one_filesystem: false,
            ..crate::scan::ScanOptions::default()
        };
        let tree = crate::scan::scan(scan_root, options.clone()).expect("scan");
        let tree = tree.root();
        for name in ["one", "two", "original"] {
            assert!(
                tree.children().iter().any(|child| child.name() == name),
                "{name}"
            );
        }
        assert!(!tree.children().iter().any(|child| child.name() == "alias"));
        assert_eq!(tree.files, 3);
        assert_eq!(tree.bytes, 12);
        assert!(
            std::process::Command::new("mount")
                .args([
                    "-t",
                    "tmpfs",
                    "tmpfs",
                    "/run/disktree-scan/alias/nested"
                ])
                .status()
                .expect("nested mount")
                .success()
        );
        fs::write(scan_root.join("alias/nested/unique"), b"unique")
            .expect("unique");
        let tree = crate::scan::scan(scan_root, options).expect("rescan");
        let alias = tree
            .root()
            .children()
            .iter()
            .find(|child| child.name() == "alias")
            .expect("alias retained");
        assert!(
            alias
                .children()
                .iter()
                .any(|child| child.name() == "nested" && child.files == 1)
        );
    }

    #[test]
    fn removal_nesting_budget() {
        let temp = removable_tempdir();
        let measure = |count| {
            let targets: Vec<_> = (0..count)
                .map(|index| (index * 73) % count)
                .map(|index| Target {
                    path: temp.path().join(format!("item-{index:05}")),
                    bytes: 1,
                    is_dir: false,
                    hidden: false,
                })
                .collect();
            NESTING_WORK.set(0);
            let start = std::time::Instant::now();
            let plan =
                plan_against(&targets, temp.path(), &MountTable::default());
            let elapsed = start.elapsed();
            let operations = NESTING_WORK.get();
            assert_eq!(plan.targets.len(), count);
            eprintln!("plan M={count} work={operations} wall={elapsed:?}");
            operations
        };
        let small = measure(128);
        let large = measure(1024);
        assert!(large <= small * 16, "8x marks: {small} -> {large}");
        assert!(large <= 1024 * 32, "absolute work cap: {large}");
    }

    #[test]
    fn nesting_keeps_component_boundaries_duplicates_and_output_order() {
        let temp = removable_tempdir();
        let targets: Vec<_> =
            ["z", "ab", "a/deep", "a", "a", "ab/inner", "a/deeper/file"]
                .map(|name| target(&temp.path().join(name), 1))
                .into();
        let result =
            plan_against(&targets, temp.path(), &MountTable::default());
        let paths = |targets: &[Target]| -> Vec<_> {
            targets
                .iter()
                .map(|item| {
                    item.path
                        .strip_prefix(temp.path())
                        .expect("under root")
                        .to_path_buf()
                })
                .collect()
        };
        assert_eq!(paths(&result.targets), ["a", "ab", "z"].map(PathBuf::from));
        assert_eq!(
            paths(&result.covered),
            ["a", "a/deep", "a/deeper/file", "ab/inner"].map(PathBuf::from)
        );
        assert!(result.blocked.is_empty());
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn nesting_uses_guard_case_order_even_when_the_child_sorts_first() {
        let temp = removable_tempdir();
        let parent = target(&temp.path().join("alpha"), 3);
        let child = target(&temp.path().join("ALPHA/child"), 1);
        let result = plan_against(
            &[child.clone(), parent.clone()],
            temp.path(),
            &MountTable::default(),
        );
        assert_eq!(result.targets, [parent]);
        assert_eq!(result.covered, [child]);
    }

    #[test]
    fn a_plan_keeps_only_the_outermost_targets() {
        let temp = tree();
        let root = temp.path();
        let inner = target(&root.join("a/b"), 5);
        let outer = target(&root.join("a"), 30);
        let separate = target(&root.join("other"), 0);

        let plan =
            plan(&[inner.clone(), outer.clone(), separate.clone()], root);
        assert_eq!(plan.targets.len(), 2);
        assert!(plan.targets.contains(&outer));
        assert!(plan.targets.contains(&separate));
        assert_eq!(plan.covered.len(), 1);
        assert_eq!(plan.covered[0].path, inner.path);
        assert_eq!(plan.bytes(), 30);
    }

    #[test]
    fn projection_does_not_rescan_the_mount_table_for_each_mark() {
        use crate::space::{ATTRIBUTION_WORK, Mount};

        let temp = removable_tempdir();
        let root = fs::canonicalize(temp.path()).expect("native root");
        let mount = |point, local| Mount {
            point,
            source: if local { "root-disk" } else { "other-disk" }.into(),
            fstype: "ext4".into(),
            options: "rw".into(),
        };
        let mut table = vec![mount(root.clone(), true)];
        let mut marks = Vec::new();
        for index in 0..128 {
            let point = root.join(format!("volume-{index}"));
            fs::create_dir(&point).expect("mount fixture");
            let path = point.join("file");
            fs::write(&path, b"x").expect("mark fixture");
            table.push(mount(point, index % 2 == 0));
            marks.push(target(&path, 1));
        }
        let measurements = [(32, 32), (32, 128), (64, 64), (128, 128)].map(
            |(marked, volumes)| {
                let table = &table[..=volumes];
                let mounts = MountTable {
                    points: table
                        .iter()
                        .map(|mount| guard_key(&mount.point))
                        .collect(),
                    mounts: Some(table.to_vec()),
                    ..MountTable::default()
                };
                ATTRIBUTION_WORK.set(0);
                let plan = plan_against(&marks[..marked], &root, &mounts);
                let work = ATTRIBUTION_WORK.get();
                assert!(plan.blocked.is_empty());
                assert_eq!(plan.reclaim(), (marked / 2) as u64);
                assert_eq!(plan.foreign(), (marked / 2) as u64);
                assert_eq!(plan.unattributed(), 0);
                // A Windows drive prefix and root are separate lookup
                // components even though they share one ancestor.
                let budget = table.len()
                    + plan.root.components().count()
                    + plan
                        .targets
                        .iter()
                        .map(|target| target.path.components().count())
                        .sum::<usize>();
                (work, budget)
            },
        );
        eprintln!(
            "projection mount work (observed, budget) at (marks, volumes) 32/32, 32/128, 64/64, and 128/128: {measurements:?}"
        );
        assert!(
            measurements
                .into_iter()
                .all(|(work, budget)| work <= budget),
            "projection exceeded its component budget: {measurements:?}"
        );
    }

    /// Marks may sit on another volume — `-X` crosses filesystems, and a
    /// disk mounted under the root can be marked — but the meter measures
    /// the scanned volume, so only the marks whose bytes come back to it may
    /// be projected onto its free space.
    #[test]
    fn only_the_scanned_volumes_marks_are_projected() {
        // The table models volume identities, but removal still needs real,
        // native absolute paths: `/home` is root-relative on Windows.
        let temp = removable_tempdir();
        let root = fs::canonicalize(temp.path()).expect("native root");
        assert!(root.is_absolute());
        let home = root.join("home");
        let data = root.join("data");
        let snapshots = root.join(".snapshots");
        let junk = home.join("tobi/junk");
        fs::create_dir_all(junk.join("deeper")).expect("nested tree");
        fs::create_dir(&data).expect("other volume");
        fs::create_dir_all(snapshots.join("7")).expect("snapshot");
        fs::write(junk.join("own"), [b'x'; 40]).expect("own bytes");
        fs::write(junk.join("deeper/file"), [b'x'; 60]).expect("nested bytes");
        fs::write(data.join("junk"), [b'x'; 200]).expect("other bytes");
        fs::write(snapshots.join("7/junk"), [b'x'; 400])
            .expect("snapshot bytes");
        let mount = |point, source: &str, fstype: &str, options: &str| {
            crate::space::Mount {
                point,
                source: source.into(),
                fstype: fstype.into(),
                options: options.into(),
            }
        };
        let other = mount(data.clone(), "other-disk", "ext4", "rw");
        let table = vec![
            mount(root.clone(), "root-disk", "btrfs", "rw,subvol=/@"),
            mount(home, "root-disk", "btrfs", "rw,subvol=/@home"),
            mount(
                snapshots.clone(),
                "root-disk",
                "btrfs",
                "rw,subvol=/@snapshots",
            ),
            other.clone(),
        ];
        let mounts = MountTable {
            points: table.iter().map(|mount| guard_key(&mount.point)).collect(),
            media: Vec::new(),
            mounts: Some(table),
        };
        let marked = [
            target(&junk, 100),
            target(&data.join("junk"), 200),
            target(&snapshots.join("7/junk"), 400),
        ];
        let plan = plan_against(&marked, &root, &mounts);
        assert!(
            plan.blocked.is_empty(),
            "a mark inside another volume is legal: {:?}",
            plan.blocked
        );
        assert_eq!(plan.bytes(), 700);
        assert_eq!(plan.reclaim(), 100, "the Btrfs subvolume is this disk");
        assert_eq!(plan.foreign(), 600, "another disk, and a snapshot");
        assert_eq!(plan.unattributed(), 0);
        let mut estimated = plan;
        estimated.estimate_selection(|targets| {
            let bytes = targets.iter().map(|target| target.bytes / 2).sum();
            crate::sharing::Estimate {
                lower: bytes,
                upper: bytes,
                partial: false,
            }
        });
        assert_eq!(estimated.reclaimable_bytes(), 350);
        assert_eq!(estimated.reclaim(), 50, "only this volume's estimate");
        assert_eq!(estimated.foreign(), 600, "listed foreign allocation");
        assert_eq!(
            estimated.unattributed(),
            0,
            "sharing is not an unknown volume"
        );

        // A mark inside another is removed with it, so its bytes are counted
        // once here as they are in the total.
        let nested = [target(&junk, 100), target(&junk.join("deeper"), 60)];
        let plan = plan_against(&nested, &root, &mounts);
        assert_eq!(plan.covered.len(), 1);
        assert_eq!(plan.bytes(), 100);
        assert_eq!(plan.reclaim(), 100);

        // Where the table cannot place the paths, nothing is claimed: a
        // projection the meter cannot stand behind is worse than none.
        let partial = MountTable {
            mounts: Some(vec![other]),
            ..MountTable::default()
        };
        let untabled = root.join("untabled");
        fs::create_dir(&untabled).expect("unplaced root");
        fs::write(untabled.join("junk"), [b'x'; 50]).expect("unplaced bytes");
        let plan = plan_against(
            &[target(&untabled.join("junk"), 50)],
            &untabled,
            &partial,
        );
        assert_eq!(plan.bytes(), 50);
        assert_eq!(plan.reclaim(), 0);
        assert_eq!(plan.foreign(), 0);
        assert_eq!(plan.unattributed(), 50, "no saving may be claimed");
        let mut estimated = plan;
        estimated.estimate_selection(|_| crate::sharing::Estimate {
            lower: 25,
            upper: 50,
            partial: false,
        });
        assert_eq!(estimated.reclaimable_bytes(), 25);
        assert_eq!(
            estimated.reclaim(),
            0,
            "unplaced estimates stay off the meter"
        );
        assert_eq!(estimated.unattributed(), 50);
    }

    #[test]
    fn the_root_and_home_are_refused() {
        let temp = tree();
        let root = temp.path();
        let home = std::env::home_dir();
        let mut targets = vec![target(Path::new("/"), 0), target(root, 0)];
        if let Some(home) = &home {
            targets.push(target(home, 0));
        }

        let plan = plan(&targets, root);
        assert!(plan.is_empty());
        assert_eq!(plan.blocked.len(), targets.len());
        assert!(
            plan.blocked
                .iter()
                .any(|blocked| blocked.reason.contains("home directory"))
                || home.is_none()
        );
    }

    // The filesystem decides what is a profile: a real directory whose
    // parent is the profiles folder. A nonexistent example misses the rule.
    fn check_profile_directory(name: &str, directory: bool, depth: usize) {
        let temp = TempDir::new().expect("tempdir");
        let profiles = temp.path().join("profiles");
        fs::create_dir(&profiles).expect("profiles");
        let mut path = profiles.clone();
        for _ in 0..depth {
            path.push(name);
        }
        fs::create_dir_all(path.parent().expect("parent")).expect("parents");
        if directory {
            fs::create_dir(&path).expect("profile");
        } else {
            fs::write(&path, b"file").expect("file");
        }
        let direct = identity(path.parent().expect("parent"), true)
            == identity(&profiles, true);
        let refused =
            profile_refusal(&path, &guard_key(&path), &[guard_key(&profiles)]);
        assert_eq!(refused.is_some(), directory && direct);
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            cases: 32,
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]
        #[test]
        fn every_existing_profile_is_refused(
            name in "[a-z]{1,12}", directory in proptest::bool::ANY,
            depth in 1_usize..4,
        ) {
            check_profile_directory(&name, directory, depth);
        }
    }

    /// Removing a directory takes what is inside it, so the directories
    /// above home are refused too: in a whole-disk scan, `C:\Users` is an
    /// ordinary directory, and so is `/home` without a separate volume.
    #[test]
    fn the_directories_above_home_are_refused() {
        let home = Home::of(Path::new("/home/disktree-test-user"));
        let reason =
            refuse(Path::new("/home"), Path::new("/"), Some(&home), &[], &[]);
        assert!(
            reason.is_some_and(|reason| reason.contains("home directory")),
            "the home directory is inside it"
        );
        check_profile_directory("other", true, 1);
    }

    #[test]
    fn macos_service_stores_and_their_contents_are_never_raw_deleted() {
        for volume in ["/", "/System/Volumes/Data", "/Volumes/External"] {
            for store in [".fseventsd", ".Spotlight-V100", ".SPOTLIGHT-V100"] {
                let path = Path::new(volume).join(store);
                for path in [path.clone(), path.join("index/blob")] {
                    let reason =
                        refuse(&path, Path::new(volume), None, &[], &[])
                            .expect("service-owned contents must be kept");
                    assert!(
                        reason.contains("Apple's service tools"),
                        "{reason}"
                    );
                }
            }
        }
    }

    #[test]
    fn paths_outside_the_root_are_refused() {
        let temp = tree();
        let plan = plan(&[target(Path::new("/etc/passwd"), 1)], temp.path());
        assert!(plan.is_empty());
        assert_eq!(plan.blocked[0].reason, "outside the scanned root");
    }

    #[test]
    fn sibling_prefixes_are_not_treated_as_containment() {
        let temp = tree();
        let root = temp.path();
        fs::create_dir_all(root.join("a-real")).expect("mkdir");
        let plan = plan(
            &[target(&root.join("a"), 1), target(&root.join("a-real"), 1)],
            root,
        );
        assert_eq!(plan.targets.len(), 2, "a-real is not inside a");
        assert!(plan.covered.is_empty());
    }

    #[test]
    fn normalize_resolves_dots_without_the_filesystem() {
        assert_eq!(
            normalize(Path::new("/home/tobi/./src/../src/")),
            PathBuf::from("/home/tobi/src")
        );
        assert_eq!(normalize(Path::new("a/../b")), PathBuf::from("b"));
        assert_eq!(normalize(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(normalize(Path::new("../x")), PathBuf::from("../x"));
    }

    #[test]
    fn mount_points_are_recognized() {
        let temp = tree();
        assert!(!is_mount_point(temp.path()));
        // /proc is a mount point everywhere Linux runs this test.
        if Path::new("/proc/self").exists() {
            assert!(is_mount_point(Path::new("/proc")));
        }
    }

    #[test]
    fn a_directory_holding_the_home_directory_is_refused() {
        // /Users in a whole-disk scan on macOS: the same volume as /, so no
        // mount point, and removing it would empty home first.
        let home = Path::new("/Users/tobi");
        let reason = refuse(
            Path::new("/Users"),
            Path::new("/"),
            Some(&Home::of(home)),
            &[],
            &[],
        )
        .expect("refused");
        assert!(reason.contains("home directory"), "{reason}");
        assert!(
            refuse(
                Path::new("/Users/tobi/src"),
                Path::new("/"),
                Some(&Home::of(home)),
                &[],
                &[]
            )
            .is_none(),
            "inside home is the user's"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn a_directory_holding_a_system_tree_is_refused() {
        let home = Path::new("/Users/tobi");
        for (path, inside) in [("/opt", "/opt/homebrew"), ("/var", "/var/lib")]
        {
            let reason = refuse(
                Path::new(path),
                Path::new("/"),
                Some(&Home::of(home)),
                &[],
                &[],
            )
            .expect("refused");
            assert!(reason.contains(inside), "{path}: {reason}");
        }
        assert!(
            refuse(
                Path::new("/opt/local"),
                Path::new("/"),
                Some(&Home::of(home)),
                &[],
                &[]
            )
            .is_none(),
            "a sibling of a system tree is not its parent"
        );
    }

    #[test]
    fn a_target_with_a_mount_inside_is_refused() {
        let temp = tree();
        let root = temp.path();
        let mounts =
            vec![guard_key(&root.join("a/b")), guard_key(&root.join("other"))];
        assert_eq!(
            mount_below(&guard_key(&root.join("a")), &mounts),
            Some(guard_key(&root.join("a/b")).as_path())
        );
        assert_eq!(
            mount_below(&guard_key(&root.join("a/b")), &mounts),
            None,
            "itself"
        );
        let reason =
            refuse(&root.join("a"), root, None, &mounts, &[]).expect("refused");
        assert!(reason.contains("mounted inside"), "{reason}");
        assert_eq!(
            refuse(&root.join("a/one.bin"), root, None, &mounts, &[]),
            None
        );
    }

    #[test]
    fn nothing_is_mounted_below_a_temp_dir() {
        let temp = tree();
        assert_eq!(
            mount_below(&guard_key(temp.path()), &read_mount_points()),
            None
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn this_macs_mount_table_is_read_without_proc() {
        let mounts = read_mount_points();
        assert!(mounts.contains(&guard_key(Path::new("/"))), "{mounts:?}");
        // Asked of `mount_below` itself: `refuse` would turn /System/Volumes
        // away as a system tree before it looked at the mounts.
        assert!(
            mount_below(&guard_key(Path::new("/System/Volumes")), &mounts)
                .is_some(),
            "the Data volume is mounted there"
        );
    }

    #[test]
    fn the_mount_table_is_read_off_the_calling_thread_and_then_kept() {
        use std::sync::{Mutex, mpsc};
        use std::time::{Duration, Instant};

        // Other tests and processes can change the host's mounts. Exercise
        // the real cache with an isolated, controlled source instead.
        static CACHE: Mutex<MountCache> = Mutex::new(MountCache {
            read: None,
            mounts: None,
            refreshing: false,
        });
        const WAIT: Duration = Duration::from_secs(5);

        let points = Arc::new(Mutex::new(vec![PathBuf::from("root")]));
        let read_snapshot = {
            let points = Arc::clone(&points);
            move || MountTable {
                points: points.lock().expect("source").clone(),
                ..MountTable::default()
            }
        };
        let (started, reading) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let reader = read_snapshot.clone();
        let pending = cached_mount_points(&CACHE, Instant::now, move || {
            started.send(thread::current().id()).expect("started");
            blocked.recv_timeout(WAIT).expect("release reader");
            reader()
        });
        assert!(pending.points.is_empty(), "the first read is still blocked");
        assert_ne!(
            reading.recv_timeout(WAIT).expect("reader started"),
            thread::current().id(),
            "the caller never reads the mount table"
        );
        release.send(()).expect("release reader");

        let deadline = Instant::now() + WAIT;
        let (mounts, read) = loop {
            let cache = CACHE.lock().expect("cache");
            if let (Some(mounts), Some(read)) = (&cache.mounts, cache.read) {
                assert!(!cache.refreshing, "the snapshot is fully published");
                break (Arc::clone(mounts), read);
            }
            drop(cache);
            assert!(Instant::now() < deadline, "the read must finish");
            thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(
            mounts.points,
            vec![PathBuf::from("root")],
            "the background read published its snapshot"
        );
        points
            .lock()
            .expect("source")
            .push("temporary-image".into());
        assert_ne!(
            mounts.points,
            read_snapshot().points,
            "a new mount must not invalidate an earlier snapshot"
        );

        let (reread, unexpected) = mpsc::channel();
        // Freeze request time at publication: scheduler delays must not
        // turn this check of a fresh cache into an expiry test.
        let kept = cached_mount_points(
            &CACHE,
            || read,
            move || {
                reread.send(()).expect("unexpected read");
                read_snapshot()
            },
        );
        assert!(Arc::ptr_eq(&mounts, &kept), "reuse the published snapshot");
        assert_eq!(
            unexpected.try_recv(),
            Err(mpsc::TryRecvError::Disconnected),
            "a fresh cache drops the reader without starting it"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_volume_is_judged_by_its_mount_where_the_kernel_names_one() {
        let temp = tree();
        let dir = open_dir(rustix::fs::CWD, temp.path()).expect("open");
        let here = Volume::of(&dir).expect("volume");
        let mut other = Volume::of(&dir).expect("volume");
        assert!(here.contains(&other));
        // A btrfs subvolume: another device, the same mount.
        other.device.st_dev = other.device.st_dev.wrapping_add(1);
        other.mount = Some(7);
        let mount = Volume {
            device: here.device,
            mount: Some(7),
        };
        assert!(mount.contains(&other), "same mount, other device");
        // A bind mount: the same device, another mount.
        let bind = Volume {
            device: here.device,
            mount: Some(8),
        };
        assert!(!mount.contains(&bind));
        // No mount IDs, as on macOS: the device decides.
        let (mut plain, mut moved) = (
            Volume::of(&dir).expect("volume"),
            Volume::of(&dir).expect("volume"),
        );
        plain.mount = None;
        moved.mount = None;
        moved.device.st_dev = moved.device.st_dev.wrapping_add(1);
        assert!(!plain.contains(&moved));
    }

    #[test]
    fn macos_guard_keys_fold_the_data_volume_and_case() {
        let key = |path: &str| guard_key_for(Path::new(path), true);
        assert_eq!(
            key("/System/Volumes/Data/Users/Tobi/src"),
            PathBuf::from("/users/tobi/src")
        );
        assert_eq!(key("/Library/./Caches"), PathBuf::from("/library/caches"));
        assert_eq!(
            key("/System/Volumes/Data"),
            PathBuf::from("/system/volumes/data"),
            "the Data volume itself stays under /System"
        );
        assert_eq!(
            guard_key_for(Path::new("/Library/X"), false),
            PathBuf::from("/Library/X"),
            "Linux paths are compared as spelled"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_guards_see_through_other_spellings() {
        let home = Path::new("/Users/tobi");
        let data = Path::new(crate::space::MACOS_DATA_VOLUME);
        assert!(
            refuse(
                &data.join("Users/tobi/src"),
                data,
                Some(&Home::of(home)),
                &[],
                &[]
            )
            .is_none(),
            "home under the Data volume's name is still home"
        );
        let reason = refuse(
            Path::new("/library/caches"),
            Path::new("/"),
            Some(&Home::of(home)),
            &[],
            &[],
        )
        .expect("refused");
        assert!(reason.contains("/Library"), "{reason}");
    }

    /// Build a tree from `shape`: each level's directory holds `files`
    /// files and `dirs` directories built from the next level. Returns the
    /// entries made, files and directories, the top one included.
    #[cfg(unix)]
    fn build_shape(at: &Path, shape: &[(u8, u8)]) -> u64 {
        fs::create_dir(at).expect("mkdir");
        let Some(&(files, dirs)) = shape.first() else {
            return 1;
        };
        for file in 0..files {
            fs::write(at.join(format!("f{file}")), b"x").expect("write");
        }
        1 + u64::from(files)
            + (0..dirs)
                .map(|dir| {
                    build_shape(&at.join(format!("d{dir}")), &shape[1..])
                })
                .sum::<u64>()
    }

    /// What a generated tree holds: links point out of it, to
    /// `outside/dir` and `outside/file`, which removal must not touch.
    #[cfg(unix)]
    #[derive(Clone, Debug)]
    enum Entry {
        File,
        Dir(Vec<Self>),
        LinkToDir,
        LinkToFile,
    }

    #[cfg(unix)]
    fn entry() -> impl Strategy<Value = Entry> {
        let leaf = prop_oneof![
            6 => Just(Entry::File),
            1 => Just(Entry::LinkToDir),
            1 => Just(Entry::LinkToFile),
        ];
        leaf.prop_recursive(6, 96, 5, |inner| {
            prop_oneof![
                inner.clone(),
                proptest::collection::vec(inner, 0..5).prop_map(Entry::Dir),
            ]
        })
    }

    /// Make `entries` in the existing `at`; returns how many were made.
    #[cfg(unix)]
    fn build(at: &Path, entries: &[Entry], outside: &Path) -> u64 {
        use std::os::unix::fs::symlink;
        let mut made = 0;
        for (index, entry) in entries.iter().enumerate() {
            let path = at.join(format!("e{index}"));
            made += match entry {
                Entry::File => {
                    fs::write(&path, b"x").expect("file");
                    1
                }
                Entry::LinkToDir => {
                    symlink(outside.join("dir"), &path).expect("link");
                    1
                }
                Entry::LinkToFile => {
                    symlink(outside.join("file"), &path).expect("link");
                    1
                }
                Entry::Dir(children) => {
                    fs::create_dir(&path).expect("dir");
                    1 + build(&path, children, outside)
                }
            };
        }
        made
    }

    #[cfg(unix)]
    fn depth(entries: &[Entry]) -> usize {
        entries
            .iter()
            .map(|entry| match entry {
                Entry::Dir(children) => 1 + depth(children),
                _ => 0,
            })
            .max()
            .unwrap_or(0)
    }

    /// Every path below `at` with its bytes, links read, not followed.
    #[cfg(unix)]
    fn snapshot(at: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut found = Vec::new();
        let mut stack = vec![at.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).expect("listing") {
                let path = entry.expect("entry").path();
                let meta = fs::symlink_metadata(&path).expect("metadata");
                let bytes = if meta.is_dir() {
                    stack.push(path.clone());
                    Vec::new()
                } else {
                    fs::read(&path).expect("bytes")
                };
                found.push((path, bytes));
            }
        }
        found.sort();
        found
    }

    /// Run the sweep over `doomed`'s contents as a permanent removal
    /// does, and return what it counted and the most handles it held.
    #[cfg(unix)]
    fn sweep_contents(
        doomed: &Path,
        root: &Path,
        threads: usize,
        budget: usize,
    ) -> (u64, usize) {
        let counted = std::sync::atomic::AtomicU64::new(0);
        let count = |entries| {
            counted.fetch_add(entries, Ordering::Relaxed);
        };
        let pool = SweepPool::with_budget(threads, budget);
        let (parent, name) = open_parent(doomed, root).expect("parent");
        let dir = open_dir(&parent, name).expect("target");
        let sweep =
            Sweep::new(Volume::of(&dir).expect("volume"), budget, &count);
        sweep
            .run(&pool, || remove_contents(&dir, &sweep, doomed, false))
            .expect("remove contents");
        let peak = sweep.peak_open.load(Ordering::Relaxed);
        drop(dir);
        fs::remove_dir(doomed).expect("empty target");
        (counted.into_inner() + 1, peak)
    }

    #[cfg(unix)]
    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 48,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// Against the tree as it was made: the sweep takes every entry,
        /// counts each once, leaves alone what links point to and stays
        /// within its handle budget, however the tree is shaped, however
        /// many threads walk it and however small the budget.
        #[test]
        fn the_sweep_takes_each_entry_once_and_nothing_else(
            entries in proptest::collection::vec(entry(), 0..6),
            threads in 1_usize..6,
            budget in 0_usize..6,
        ) {
            let temp = tree();
            let outside = removable_tempdir();
            fs::create_dir(outside.path().join("dir")).expect("dir");
            fs::write(outside.path().join("dir/kept"), b"kept").expect("file");
            fs::write(outside.path().join("file"), b"kept").expect("file");
            let before = snapshot(outside.path());
            let doomed = temp.path().join("doomed");
            fs::create_dir(&doomed).expect("target");
            let made = 1 + build(&doomed, &entries, outside.path());

            let (counted, peak) =
                sweep_contents(&doomed, temp.path(), threads, budget);

            prop_assert!(!doomed.exists());
            prop_assert!(temp.path().join("other").exists());
            prop_assert_eq!(snapshot(outside.path()), before);
            prop_assert_eq!(counted, made);
            // Up to every thread can pass the budget check at once, and
            // the lane goes on down one subtree alone.
            prop_assert!(
                peak <= budget + threads + depth(&entries),
                "peak {peak} budget {budget} threads {threads}"
            );
        }
    }

    /// The broken rule: each thread held its own way down open, so eight
    /// threads in eight deep chains held eight chains of handles, where a
    /// GUI app on macOS may open 256 files in all. Past the budget one
    /// thread goes on at a time.
    #[cfg(unix)]
    #[test]
    fn deep_chains_side_by_side_stay_within_the_handle_budget() {
        const THREADS: usize = 8;
        const BUDGET: usize = 4;
        const DEPTH: usize = 12;
        let temp = tree();
        let doomed = temp.path().join("doomed");
        fs::create_dir(&doomed).expect("target");
        for chain in 0..THREADS {
            let mut at = doomed.join(format!("c{chain}"));
            for _ in 0..DEPTH {
                fs::create_dir(&at).expect("link of the chain");
                fs::write(at.join("f"), b"x").expect("file");
                at.push("d");
            }
        }
        let (counted, peak) =
            sweep_contents(&doomed, temp.path(), THREADS, BUDGET);
        assert_eq!(counted, 1 + (THREADS * DEPTH * 2) as u64);
        assert!(peak <= BUDGET + THREADS + DEPTH, "peak {peak}");
    }

    /// The losing order, replayed: one thread counts a batch, another
    /// counts and reports, then the first reports late. What it sends is
    /// the total now, never the total it saw, so the bar never goes back.
    #[test]
    fn a_late_report_sends_the_newest_total() {
        let (sender, receiver) = mpsc::channel();
        {
            let progress = Progress::new(&sender, std::time::Duration::ZERO);
            progress.add(1); // the first thread's batch
            progress.batch(1); // the second's batch and report
            progress.report(); // the first thread, late
        }
        drop(sender);
        let sent: Vec<u64> = receiver
            .iter()
            .map(|event| match event {
                RemovalEvent::Progress { entries } => entries,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(sent, [2, 2]);
    }

    /// Many threads, unthrottled: each count sent is at least the one
    /// before, and the last is everything removed.
    #[test]
    fn progress_reports_never_go_back() {
        const THREADS: u64 = 8;
        const BATCHES: u64 = 2_000;
        let (sender, receiver) = mpsc::channel();
        {
            let progress = Progress::new(&sender, std::time::Duration::ZERO);
            std::thread::scope(|scope| {
                for _ in 0..THREADS {
                    scope.spawn(|| {
                        for _ in 0..BATCHES {
                            progress.batch(1);
                        }
                    });
                }
            });
            progress.report();
        }
        drop(sender);
        let sent: Vec<u64> = receiver
            .iter()
            .map(|event| match event {
                RemovalEvent::Progress { entries } => entries,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert!(
            sent.windows(2).all(|pair| pair[0] <= pair[1]),
            "a count went back"
        );
        assert_eq!(sent.last(), Some(&(THREADS * BATCHES)));
    }

    /// One directory that cannot be emptied stops the sweep, and the error
    /// reported is that directory's own, not the stop it sent the other
    /// threads.
    #[cfg(unix)]
    #[test]
    fn permanent_removal_reports_the_first_real_error() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tree();
        let doomed = temp.path().join("doomed");
        build_shape(&doomed, &[(4, 12), (200, 0)]);
        let locked = doomed.join("d5");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500))
            .expect("lock");
        let result = remove_permanently(&doomed, temp.path());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700))
            .expect("unlock");
        // Root may unlink regardless; nothing then to assert.
        if let Err(error) = result {
            assert_eq!(
                error.kind(),
                io::ErrorKind::PermissionDenied,
                "{error}"
            );
            assert!(locked.exists());
        }
    }

    #[test]
    fn permanent_removal_takes_nested_trees_and_hidden_files() {
        let temp = tree();
        let doomed = temp.path().join("a");
        fs::create_dir_all(doomed.join("b/c/d")).expect("mkdir");
        fs::write(doomed.join("b/c/d/.hidden"), "x").expect("write");
        fs::write(doomed.join("b/c/f"), "x").expect("write");
        remove_permanently(&doomed, temp.path()).expect("remove tree");
        assert!(!doomed.exists());
        assert!(temp.path().join("other").exists());
    }

    #[test]
    fn permanent_removal_unlinks_nested_symlinks_without_following_them() {
        let temp = tree();
        let outside = removable_tempdir();
        fs::write(outside.path().join("keep"), "x").expect("write");
        link_dir(outside.path(), &temp.path().join("a/link"));
        remove_permanently(&temp.path().join("a"), temp.path())
            .expect("remove tree");
        assert!(outside.path().join("keep").exists());
    }

    #[test]
    fn permanent_removal_takes_directories_and_leaves_siblings() {
        let temp = tree();
        let doomed = temp.path().join("a/b");
        remove_permanently(&doomed, temp.path()).expect("remove dir");
        assert!(!doomed.exists());
        assert!(temp.path().join("a/c.bin").exists());
    }

    /// A link to a directory: a symbolic link on Unix, a junction on
    /// Windows, which needs no privilege to make.
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("symlink");
        #[cfg(windows)]
        assert!(crate::windows::make_junction(link, target), "junction");
    }

    #[test]
    fn permanent_removal_unlinks_a_symlink_instead_of_following_it() {
        let temp = tree();
        let keep = removable_tempdir();
        fs::write(keep.path().join("precious.bin"), b"data").expect("write");
        let link = temp.path().join("link");
        link_dir(keep.path(), &link);

        remove_permanently(&link, temp.path()).expect("remove link");
        assert!(fs::symlink_metadata(&link).is_err(), "the link is gone");
        assert!(keep.path().join("precious.bin").exists());
    }

    /// Marked as `a/b/x`, then `a/b` swapped for a link to somewhere else
    /// holding an `x`: that other `x` must survive.
    #[test]
    #[cfg(unix)]
    fn permanent_removal_does_not_follow_a_link_put_on_the_way_down() {
        let temp = tree();
        let keep = removable_tempdir();
        fs::create_dir(keep.path().join("x")).expect("mkdir");
        fs::write(keep.path().join("x/precious.bin"), b"data").expect("write");
        let marked = temp.path().join("a/b/x");
        fs::remove_dir_all(temp.path().join("a/b")).expect("clear");
        link_dir(keep.path(), &temp.path().join("a/b"));

        let error =
            remove_permanently(&marked, temp.path()).expect_err("refused");
        assert!(error.to_string().contains("changed since"), "{error}");
        assert!(keep.path().join("x/precious.bin").exists());
    }

    #[test]
    fn a_target_reached_through_a_link_is_refused() {
        let temp = tree();
        let keep = removable_tempdir();
        fs::write(keep.path().join("precious.bin"), b"data").expect("write");
        link_dir(keep.path(), &temp.path().join("link"));

        let plan = plan(
            &[target(&temp.path().join("link/precious.bin"), 4)],
            temp.path(),
        );
        assert!(plan.is_empty());
        assert!(
            plan.blocked[0].reason.contains("through a link"),
            "{}",
            plan.blocked[0].reason
        );
    }

    /// The trash follows links on the way down, so the worker asks again,
    /// whatever the mode.
    #[test]
    fn a_link_put_on_the_way_down_after_planning_stops_the_worker() {
        let temp = tree();
        let keep = removable_tempdir();
        fs::create_dir(keep.path().join("x")).expect("mkdir");
        fs::write(keep.path().join("x/precious.bin"), b"data").expect("write");
        fs::create_dir(temp.path().join("a/b/x")).expect("mkdir");
        let plan = plan(&[target(&temp.path().join("a/b/x"), 0)], temp.path());
        assert_eq!(plan.targets.len(), 1);
        fs::remove_dir_all(temp.path().join("a/b")).expect("clear");
        link_dir(keep.path(), &temp.path().join("a/b"));

        let handle = spawn(plan, RemovalMode::Permanent);
        let mut outcome = None;
        for _ in 0..2000 {
            while let Some(event) = handle.poll() {
                if let RemovalEvent::Item { outcome: item, .. } = event {
                    outcome = Some(item);
                }
            }
            if outcome.is_some() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(1));
        }
        let error = outcome.expect("an item").expect_err("refused");
        assert!(error.contains("through a link"), "{error}");
        assert!(keep.path().join("x/precious.bin").exists());
    }

    #[test]
    fn home_is_found_by_its_real_path_too() {
        let temp = tree();
        let real = temp.path().join("data");
        fs::create_dir_all(real.join("home/user")).expect("mkdir");
        let spelled = removable_tempdir();
        link_dir(&real.join("home"), &spelled.path().join("home"));
        let home = Home::of(&spelled.path().join("home/user"));
        let root = fs::canonicalize(temp.path()).expect("real root");

        let reason =
            linked(&root.join("data"), &root, Some(&root), Some(&home))
                .expect("refused");
        assert!(reason.contains("home directory"), "{reason}");
        assert_eq!(
            linked(&root.join("other"), &root, Some(&root), Some(&home)),
            None
        );
    }

    #[test]
    fn names_win32_would_misread_are_recognized() {
        for name in [
            "Users.",
            "Users ",
            "a. .",
            "NUL",
            "nul.txt",
            "Com1",
            "LPT9.log",
            "con ",
            "file:stream",
            "COM\u{b9}",
        ] {
            assert!(misread_by_win32(name), "{name:?}");
        }
        for name in ["Users", ".git", "..hidden", "console", "COM0", "LPT10"] {
            assert!(!misread_by_win32(name), "{name:?}");
        }
    }

    /// On macOS the temporary directory is under `/var`, itself a link to
    /// `/private/var`: a link above the scanned root is how it was named.
    #[test]
    fn permanent_removal_follows_links_above_the_root() {
        let temp = tree();
        let spelled = removable_tempdir();
        let root = spelled.path().join("root");
        link_dir(temp.path(), &root);

        remove_permanently(&root.join("a/b"), &root).expect("removed");
        assert!(!temp.path().join("a/b").exists());
        assert!(temp.path().join("a/one.bin").exists());
    }

    #[test]
    fn a_mount_below_a_target_is_caught_again_at_removal_time() {
        let temp = tree();
        let root = temp.path();
        let mounts = vec![guard_key(&root.join("a/b"))];
        let reason = mounted(&root.join("a"), &mounts).expect("caught");
        assert!(reason.contains("mounted inside"), "{reason}");
        assert_eq!(mounted(&root.join("other"), &mounts), None);
    }

    /// Git keeps its objects read-only, which on Windows stops a plain
    /// delete; clearing an old checkout must still work.
    #[test]
    fn read_only_files_are_removed_too() {
        let temp = tree();
        let objects = temp.path().join("a/b/objects");
        fs::create_dir_all(&objects).expect("mkdir");
        let object = objects.join("pack.idx");
        fs::write(&object, b"x").expect("write");
        let mut permissions =
            fs::metadata(&object).expect("stat").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&object, permissions).expect("read-only");
        let lone = temp.path().join("a/lone.idx");
        fs::write(&lone, b"x").expect("write");
        let mut permissions = fs::metadata(&lone).expect("stat").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&lone, permissions).expect("read-only");

        remove_permanently(&lone, temp.path()).expect("a read-only file");
        remove_permanently(&temp.path().join("a/b"), temp.path())
            .expect("a directory");
        assert!(!lone.exists());
        assert!(!temp.path().join("a/b").exists());
        assert!(temp.path().join("a/c.bin").exists());
    }

    #[test]
    fn a_missing_target_reports_not_found() {
        let temp = tree();
        let error =
            remove_permanently(&temp.path().join("absent"), temp.path())
                .expect_err("missing");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn percent_encoding_escapes_what_the_spec_requires() {
        assert_eq!(percent_encode("/home/tobi/a b"), "/home/tobi/a%20b");
        assert_eq!(percent_encode("/a/b-c.d_e~f"), "/a/b-c.d_e~f");
        assert_eq!(percent_encode("/a/néw"), "/a/n%C3%A9w");
        assert_eq!(percent_encode("/a\nb"), "/a%0Ab");
    }

    #[cfg(unix)]
    #[test]
    fn trash_names_avoid_collisions() {
        let temp = removable_tempdir();
        let (first, first_name) = unique_name(temp.path(), "notes");
        assert_eq!(first_name, "notes");
        fs::write(&first, b"x").expect("write");

        let (second, second_name) = unique_name(temp.path(), "notes");
        assert_eq!(second_name, "notes.1");
        assert_ne!(first, second);
    }

    #[cfg(unix)]
    #[test]
    fn the_xdg_trash_moves_a_file_and_records_where_it_came_from() {
        // A private trash directory keeps the test out of the real trash can.
        let trash = removable_tempdir();
        let work = removable_tempdir();
        let file = work.path().join("doomed.bin");
        fs::write(&file, b"payload").expect("write");

        trash_into(&file, trash.path()).expect("trashed");

        assert!(!file.exists());
        let moved = trash.path().join("files/doomed.bin");
        assert!(moved.exists(), "moved into the trash");
        assert_eq!(fs::read(&moved).expect("read"), b"payload");
        let info =
            fs::read_to_string(trash.path().join("info/doomed.bin.trashinfo"))
                .expect("info file");
        assert!(info.starts_with("[Trash Info]\nPath="), "{info}");
        assert!(info.contains("doomed.bin"));
        assert!(info.contains("DeletionDate="));
    }

    #[cfg(unix)]
    #[test]
    fn a_trash_info_path_is_restorable() {
        let trash = removable_tempdir();
        let work = removable_tempdir();
        let file = work.path().join("with space.bin");
        fs::write(&file, b"x").expect("write");
        trash_into(&file, trash.path()).expect("trashed");

        let info = fs::read_to_string(
            trash.path().join("info/with space.bin.trashinfo"),
        )
        .expect("info file");
        let recorded = info
            .lines()
            .find_map(|line| line.strip_prefix("Path="))
            .expect("a path");
        assert_eq!(recorded, percent_encode(&file.to_string_lossy()));
        assert!(recorded.ends_with("with%20space.bin"));
    }

    #[test]
    fn a_removal_run_reports_every_item_and_a_total() {
        let temp = tree();
        let root = temp.path();
        let plan = plan(
            &[
                target(&root.join("a/b"), 0),
                target(&root.join("a/c.bin"), 20),
                target(&root.join("absent"), 0),
            ],
            root,
        );
        assert_eq!(plan.targets.len(), 3);

        let handle = spawn(plan, RemovalMode::Permanent);
        let mut events = Vec::new();
        for _ in 0..2000 {
            while let Some(event) = handle.poll() {
                events.push(event);
            }
            if matches!(events.last(), Some(RemovalEvent::Done { .. })) {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(1));
        }

        assert!(matches!(events[0], RemovalEvent::Start { total: 3 }));
        let items = events
            .iter()
            .filter(|event| matches!(event, RemovalEvent::Item { .. }))
            .count();
        assert_eq!(items, 3);
        match events.last() {
            Some(RemovalEvent::Done {
                removed,
                bytes,
                failed,
            }) => {
                assert_eq!(*removed, 2);
                assert_eq!(*failed, 1);
                assert_eq!(*bytes, 20);
            }
            other => panic!("expected Done, got {other:?}"),
        }
        assert!(!root.join("a/b").exists());
        assert!(root.join("a/one.bin").exists());
    }

    #[test]
    fn a_worker_that_cannot_start_ends_the_run_as_failed() {
        let temp = tree();
        let root = temp.path();
        let plan = plan(
            &[
                target(&root.join("a/b"), 0),
                target(&root.join("a/c.bin"), 20),
            ],
            root,
        );
        let paths: Vec<PathBuf> = plan
            .targets
            .iter()
            .map(|target| target.path.clone())
            .collect();
        assert_eq!(paths.len(), 2);

        // The spawner refuses the work as a process out of threads would,
        // so every event below was sent before `start` returned.
        let handle = start(plan, RemovalMode::Permanent, None, None, |_work| {
            Err(io::Error::other("out of threads"))
        });
        let events: Vec<_> = std::iter::from_fn(|| handle.poll()).collect();

        // No Start: dispatch never began. One failure per target and
        // Done still let the window finish the attempt.
        assert_eq!(events.len(), paths.len() + 1, "{events:?}");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, RemovalEvent::Start { .. }))
        );
        for (event, expected) in events[..paths.len()].iter().zip(&paths) {
            match event {
                RemovalEvent::Item {
                    path,
                    bytes: 0,
                    outcome: Err(reason),
                } => {
                    assert_eq!(path, expected);
                    assert!(reason.contains("out of threads"), "{reason}");
                }
                other => panic!("expected a failed item, got {other:?}"),
            }
        }
        assert!(matches!(
            events.last(),
            Some(RemovalEvent::Done {
                removed: 0,
                bytes: 0,
                failed: 2,
            })
        ));
        assert!(root.join("a/b").exists());
        assert!(root.join("a/c.bin").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_trash_tool_is_called_with_the_path_after_a_separator() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = removable_tempdir();
        let recording = temp.path().join("argv");
        let script = temp.path().join("fake-trash-put");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n",
                recording.display()
            ),
        )
        .expect("write the script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
            .expect("chmod");

        // A path that would be an option if the separator were missing.
        let doomed = temp.path().join("-rf");
        fs::write(&doomed, b"not this time").expect("write");
        run_tool(&script, &[], &doomed).expect("the tool ran");

        let recorded = fs::read_to_string(&recording).expect("the argv");
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines, vec!["--", doomed.to_string_lossy().as_ref()]);
        assert!(doomed.exists(), "the real tool would have moved it");
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_trash_tool_reports_its_stderr() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = removable_tempdir();
        let script = temp.path().join("angry-trash-put");
        fs::write(&script, "#!/bin/sh\necho 'no trash here' >&2\nexit 3\n")
            .expect("write");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
            .expect("chmod");

        let error = run_tool(&script, &[], temp.path()).expect_err("it failed");
        assert!(error.to_string().contains("no trash here"), "{error}");
    }

    #[cfg(not(windows))]
    #[test]
    #[cfg(not(any(target_os = "macos", windows)))]
    fn detection_prefers_a_tool_this_machine_has() {
        let backend = detect_trash_backend();
        if which("trash-put") {
            assert_eq!(backend, TrashBackend::TrashPut);
        }
        assert!(backend.is_available());
    }

    #[cfg(windows)]
    #[test]
    fn windows_trashes_into_the_recycle_bin() {
        let backend = detect_trash_backend();
        assert_eq!(backend, TrashBackend::RecycleBin);
        assert!(backend.is_available());
    }

    #[cfg(windows)]
    #[test]
    fn windows_system_trees_are_refused_in_a_whole_disk_scan() {
        let drive = system_drive();
        let home = drive.join(r"Users\tobi");
        let system = |relative: &str| {
            system_tree(
                &guard_key(&drive.join(relative)),
                Some(&guard_key(&home)),
            )
            .map(str::to_lowercase)
        };
        let windows = drive.join("Windows").display().to_string();
        assert!(
            system(r"WINDOWS\System32\drivers\etc\hosts").is_some(),
            "without regard to case"
        );
        assert!(system(r"Program Files\App\app.exe").is_some());
        assert!(system(r"Program Files (x86)\App").is_some());
        assert!(system(r"ProgramData\Vendor\state.db").is_some());
        assert!(system("System Volume Information").is_some());
        assert!(system("pagefile.sys").is_some());
        assert!(system("HIBERFIL.SYS").is_some());
        assert_eq!(system("Windows.old"), None, "components, not prefixes");
        assert_eq!(system(r"Users\tobi\AppData\Local\Temp"), None);
        assert_eq!(system("Games"), None);
        let reason = refuse(
            &drive.join(r"Windows\Temp"),
            &drive,
            Some(&Home::of(&home)),
            &[],
            &[],
        );
        assert!(
            reason.is_some_and(|reason| reason
                .to_lowercase()
                .contains(&windows.to_lowercase())),
            "refused as part of {windows}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_home_folders_are_refused() {
        let root = Path::new("/");
        let refused = |path: &str, root: &Path| {
            refuse(Path::new(path), root, None, &[], &[])
        };
        // Whatever this process's home is, /Users holds every account's.
        assert!(
            refused("/Users", root)
                .is_some_and(|reason| reason.contains("every user"))
        );
        // Shared ships with macOS, so it is there to be judged as a folder.
        for spelling in ["/Users/Shared", "/users/shared"] {
            assert!(
                refused(spelling, root)
                    .is_some_and(|reason| reason.contains("home folder")),
                "{spelling} is an account's folder"
            );
        }
        // The Data volume's spelling is judged as the same place.
        let data = Path::new(crate::space::MACOS_DATA_VOLUME);
        assert!(
            refused("/System/Volumes/Data/Users/Shared", data)
                .is_some_and(|reason| reason.contains("home folder"))
        );
        // Inside a home folder stays removable, as under one's own home.
        assert_eq!(refused("/Users/Shared/old-installer.pkg", root), None);
        assert_eq!(refused("/Users/nobody-is-here", root), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_home_folders_are_refused() {
        let root = Path::new("/");
        let refused = |path: &Path| refuse(path, root, None, &[], &[]);
        // Whatever this process's home is, /home holds every account's,
        // however it is spelled.
        for spelling in ["/home", "/home/", "/home/.", "/usr/../home"] {
            assert!(
                refused(Path::new(spelling))
                    .is_some_and(|reason| reason.contains("every user")),
                "{spelling} holds every home"
            );
        }
        // Each directory there is an account's, whoever's it is; a bare
        // container may have none.
        let homes = fs::read_dir("/home").into_iter().flatten().flatten();
        let dirs = homes
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()));
        for entry in dirs {
            let home = entry.path();
            assert!(
                refused(&home)
                    .is_some_and(|reason| reason.contains("home folder")),
                "{} is an account's folder",
                home.display()
            );
            // Inside a home folder stays removable, as under one's own.
            assert_eq!(refused(&home.join("old-installer.tar")), None);
        }
        // Nothing there is no home folder.
        assert_eq!(refused(Path::new("/home/nobody-is-here")), None);
    }

    /// Whole profiles are protected by identity, while directories inside
    /// them and regular files in the container are judged separately.
    #[cfg(any(unix, windows))]
    fn check_profile_aliases(name: &str, depth: usize) {
        let temp = removable_tempdir();
        let temp = fs::canonicalize(temp.path()).expect("canonical");
        let real = temp.join("Profiles");
        let nested = (0..depth)
            .fold(Path::new(name).join("Downloads"), |path, _| {
                path.join("nested")
            });
        fs::create_dir_all(real.join(&nested)).expect("profile contents");
        fs::write(real.join("notes.txt"), b"shared file").expect("file");
        let link = temp.join("Users");
        link_dir(&real, &link);
        let keys = profiles_folder_keys(&link);
        let profiles_id = identity(&real, true).expect("profiles identity");
        assert_eq!(identity(&link, true), Some(profiles_id));
        for folder in [&link, &real] {
            for relative in [
                Path::new(""),
                Path::new(name),
                nested.as_path(),
                Path::new("notes.txt"),
            ] {
                let path = folder.join(relative);
                let resolved = resolved_entry(&path).expect("real parent");
                for path in [path, resolved] {
                    let meta = fs::symlink_metadata(&path).expect("entry");
                    let expected = identity(&path, true) == Some(profiles_id)
                        || (meta.is_dir()
                            && path
                                .parent()
                                .and_then(|parent| identity(parent, true))
                                == Some(profiles_id));
                    assert_eq!(
                        profile_refusal(&path, &guard_key(&path), &keys)
                            .is_some(),
                        expected,
                        "{}: {keys:?}",
                        path.display()
                    );
                }
            }
        }
        // A real folder has one name.
        assert_eq!(profiles_folder_keys(&real).len(), 1);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn junctioned_profiles_are_protected_after_parent_resolution() {
        check_profile_aliases("user-a", 0);
    }

    #[test]
    fn a_single_path_is_judged_as_a_plan_would() {
        let temp = removable_tempdir();
        let root = temp.path();
        let inside = root.join("cache");
        fs::create_dir(&inside).expect("mkdir");
        assert_eq!(refusal(&inside, root), None);
        assert!(
            refusal(root, root)
                .is_some_and(|reason| reason.contains("scanned root"))
        );
        let elsewhere = removable_tempdir();
        assert!(
            refusal(elsewhere.path(), root)
                .is_some_and(|reason| reason.contains("outside"))
        );
        let planned = plan(
            &[Target {
                path: root.to_path_buf(),
                bytes: 0,
                is_dir: true,
                hidden: false,
            }],
            root,
        );
        assert_eq!(
            Some(planned.blocked[0].reason.clone()),
            refusal(root, root),
            "one judgement, two callers"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_profiles_are_refused() {
        let temp = removable_tempdir();
        let profiles = temp.path();
        fs::create_dir_all(profiles.join(r"tobi\Downloads")).expect("mkdir");
        fs::write(profiles.join("notes.txt"), b"x").expect("write");
        let profile = |relative: &str| {
            let path = profiles.join(relative);
            is_profile(&path, &guard_key(&path), &guard_key(profiles))
        };
        assert!(profile("tobi"));
        assert!(profile("TOBI"), "compared as Windows compares names");
        assert!(!profile("notes.txt"), "a file there is no profile");
        assert!(!profile(r"tobi\Downloads"), "inside a profile is not one");
        assert!(!profile("gone"), "nothing there is no profile");

        // The rule itself, against the profiles folder Windows reports.
        let public = crate::windows::user_profiles_dir()
            .expect("profiles folder")
            .join("Public");
        let reason = refuse(&public, &system_drive(), None, &[], &[]);
        assert!(reason.is_some_and(|reason| reason.contains("profile")));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_always_uses_the_system_trash() {
        // Whatever Homebrew put on PATH: its trash tools write a trash
        // Finder never shows.
        assert_eq!(detect_trash_backend(), TrashBackend::MacOs);
        assert!(TrashBackend::MacOs.is_available());
    }

    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "puts a file in this Mac's real Trash"]
    fn the_macos_trash_takes_a_file_and_leaves_a_linked_target() {
        let temp = removable_tempdir();
        let file = temp.path().join("disktree-trash-check.txt");
        fs::write(&file, b"x").expect("write");
        let keep = temp.path().join("keep.txt");
        fs::write(&keep, b"kept").expect("write");
        let link = temp.path().join("disktree-trash-check-link");
        std::os::unix::fs::symlink(&keep, &link).expect("symlink");

        move_to_trash(&file, TrashBackend::MacOs).expect("trashed");
        move_to_trash(&link, TrashBackend::MacOs).expect("trashed");

        assert!(!file.exists());
        assert!(fs::symlink_metadata(&link).is_err(), "the link went");
        assert_eq!(fs::read(&keep).expect("read"), b"kept", "not its target");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_name_that_is_not_utf8_is_refused_before_the_trash_sees_it() {
        use std::os::unix::ffi::OsStrExt as _;
        let temp = removable_tempdir();
        let odd = temp
            .path()
            .join(std::ffi::OsStr::from_bytes(b"not-\xff-utf8"));
        let error = trash_via_macos(&odd).expect_err("refused");
        assert!(error.to_string().contains("UTF-8"), "{error}");
    }

    #[test]
    #[cfg(not(windows))]
    fn system_trees_are_refused_in_a_whole_disk_scan() {
        let home = Path::new("/home/tobi");
        assert_eq!(
            tree_of(Path::new("/usr/lib/libfoo.so"), home),
            Some("/usr")
        );
        assert_eq!(
            tree_of(Path::new("/var/lib/pacman"), home),
            Some("/var/lib")
        );
        assert_eq!(tree_of(Path::new("/var/cache/pacman/pkg"), home), None);
        assert_eq!(tree_of(Path::new("/opt/thing"), home), None);
        assert_eq!(
            tree_of(Path::new("/home/linuxbrew/.linuxbrew/Cellar"), home),
            Some("/home/linuxbrew/.linuxbrew")
        );
        assert_eq!(
            tree_of(Path::new("/gnu/store/abc-hello"), home),
            Some("/gnu/store")
        );
        assert_eq!(
            tree_of(Path::new("/usrlocal"), home),
            None,
            "components, not prefixes"
        );
        let odd_home = Path::new("/usr/home/tobi");
        assert_eq!(tree_of(Path::new("/usr/home/tobi/.cache"), odd_home), None);
        let reason = refuse(
            Path::new("/etc/hosts"),
            Path::new("/"),
            Some(&Home::of(home)),
            &[],
            &[],
        );
        assert!(reason.is_some_and(|reason| reason.contains("/etc")));
    }

    #[test]
    #[cfg(not(windows))]
    fn macos_system_trees_are_refused_but_apps_are_not() {
        let home = Path::new("/Users/tobi");
        for (path, tree) in [
            ("/System/Library/Fonts", "/System"),
            ("/Library/Caches/com.apple.x", "/Library"),
            ("/private/etc/hosts", "/private"),
            ("/private/var/folders/xy", "/private"),
            ("/opt/homebrew/Cellar/git", "/opt/homebrew"),
        ] {
            assert_eq!(tree_of(Path::new(path), home), Some(tree));
        }
        // An app is uninstalled by moving it to the Trash, and a user's own
        // Library is theirs.
        for path in ["/Applications/Xcode.app", "/Users/tobi/Library/Caches"] {
            assert_eq!(tree_of(Path::new(path), home), None, "{path}");
        }
    }

    /// `/tmp` on macOS is `/private/tmp`: what a user leaves there is theirs
    /// to remove, as on Linux, but the folder itself is the system's.
    #[test]
    #[cfg(not(windows))]
    fn macos_scratch_space_is_removable_but_not_the_folders_themselves() {
        let home = Path::new("/Users/tobi");
        let macos = |path: &str| {
            system_tree(
                &guard_key_for(Path::new(path), true),
                Some(&guard_key_for(home, true)),
            )
        };
        for path in [
            "/private/tmp/pwrdisk-review.kW8Ry1",
            "/private/tmp/build/target/debug",
            "/private/var/tmp/cache.bin",
            // The same places by the Data volume's spelling, and by case.
            "/System/Volumes/Data/private/tmp/pwrdisk-review",
            "/PRIVATE/TMP/Build",
        ] {
            assert_eq!(macos(path), None, "{path}");
        }
        for path in [
            "/private/tmp",
            "/private/var/tmp",
            "/System/Volumes/Data/private/tmp",
            // A neighbour that only shares the spelling's start.
            "/private/tmpfoo/x",
            // Every user's `$TMPDIR` and caches stay refused.
            "/private/var/folders/xy/T/item",
            "/private/var/db/receipts",
        ] {
            assert_eq!(macos(path), Some("/private"), "{path}");
        }
    }

    /// The whole guard, not only the tree lookup: in a whole-disk scan a
    /// folder in `/private/tmp` is accepted and `/private/tmp` refused.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_whole_disk_scan_may_remove_what_is_in_private_tmp() {
        let home = Home::of(Path::new("/Users/tobi"));
        let root = Path::new("/");
        assert_eq!(
            refuse(
                Path::new("/private/tmp/pwrdisk-guard-fixture"),
                root,
                Some(&home),
                &[],
                &[],
            ),
            None
        );
        let reason =
            refuse(Path::new("/private/tmp"), root, Some(&home), &[], &[]);
        assert!(
            reason
                .as_deref()
                .is_some_and(|reason| reason
                    .contains("part of the system under /private")),
            "{reason:?}"
        );
    }

    /// The whole plan, on a real entry: the link and mount checks pass a
    /// folder in `/private/tmp` too, so a whole-disk scan may remove it.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_whole_disk_plan_accepts_a_real_entry_in_private_tmp() {
        let temp =
            tempfile::tempdir_in("/private/tmp").expect("scratch fixture");
        let planned = plan(&[target(temp.path(), 1)], Path::new("/"));
        assert!(planned.blocked.is_empty(), "{:?}", planned.blocked);
        assert_eq!(planned.targets.len(), 1);

        let planned =
            plan(&[target(Path::new("/private/tmp"), 1)], Path::new("/"));
        assert!(planned.targets.is_empty());
    }

    /// Feed the remover the listing it captured before a concurrent
    /// cleanup, then compare the directory to the empty-tree oracle.
    #[cfg(unix)]
    #[test]
    fn listed_children_can_vanish_before_they_are_unlinked() {
        use rustix::fs::FileType;

        let temp = removable_tempdir();
        for kind in [
            FileType::RegularFile,
            FileType::Directory,
            FileType::Unknown,
        ] {
            let path = temp.path().join("target");
            fs::create_dir(&path).expect("target");
            fs::write(path.join("still-here"), b"present").expect("child");
            let dir = open_root(&path).expect("directory handle");
            let sweep = Sweep::new(
                Volume::of(&dir).expect("fixture volume"),
                8,
                &|_| {},
            );
            let entries = vec![
                (c"already-gone".to_owned(), kind),
                (c"still-here".to_owned(), FileType::RegularFile),
            ];
            sweep
                .run(&SweepPool::new(2), || {
                    remove_listed_children(&dir, &sweep, &path, entries, false)
                })
                .expect("missing child has already been removed");
            assert!(fs::read_dir(&path).expect("target").next().is_none());
            fs::remove_dir(path).expect("remove the empty fixture");
        }
    }

    #[test]
    fn limited_worker_refuses_the_entire_batch_before_removing_anything() {
        let temp = tree();
        let paths = [temp.path().join("a/b"), temp.path().join("a/c.bin")];
        let planned = plan(
            &[
                target(&paths[0], u64::MAX / 4),
                target(&paths[1], u64::MAX / 4),
            ],
            temp.path(),
        );
        let handle = spawn_limited(
            planned,
            RemovalMode::Permanent,
            crate::removal_limit::Limit::default().into(),
        );
        let mut done = None;
        for _ in 0..2000 {
            while let Some(event) = handle.poll() {
                if let RemovalEvent::Done {
                    removed, failed, ..
                } = event
                {
                    done = Some((removed, failed));
                }
            }
            if done.is_some() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(done, Some((0, 2)));
        for path in paths {
            assert!(path.exists());
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            cases: 32, failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        // Relative to the filesystem at dispatch, absent marks cannot
        // add to the limit or authorize touching a replacement.
        #[test]
        fn absent_marks_do_not_block_present_siblings(
            gone in 0_usize..3, over_limit in proptest::bool::ANY,
        ) {
            let temp = removable_tempdir();
            let paths = ["a", "b", "c"].map(|name| temp.path().join(name));
            let targets: Vec<_> = paths.iter().enumerate().map(|(index, path)| {
                fs::create_dir(path).expect("fixture");
                target(path, if over_limit || index == gone { u64::MAX / 4 } else { 0 })
            }).collect();
            let keep = temp.path().join("unmarked");
            fs::write(&keep, b"keep").expect("unmarked file");
            let mut targets = targets;
            let covered = paths[gone].join("nested");
            fs::create_dir(&covered).expect("covered directory");
            targets.push(target(&covered, 0));
            let planned = plan(&targets, temp.path());
            fs::remove_dir_all(&paths[gone]).expect("external removal");

            let reviewed = plan_for_review(&targets, temp.path());
            proptest::prop_assert_eq!(reviewed.targets.len(), 2);
            proptest::prop_assert!(reviewed.covered.is_empty());
            proptest::prop_assert_eq!(reviewed.blocked.len(), 2);

            let handle = start(planned, RemovalMode::Permanent,
                Some(crate::removal_limit::Ceilings::default()), None, |work| {
                    work();
                    Ok(())
                });
            let events: Vec<_> = std::iter::from_fn(|| handle.poll()).collect();
            proptest::prop_assert!(matches!(
                events.last(),
                Some(RemovalEvent::Done { removed, .. })
                    if *removed == if over_limit { 0 } else { 2 }
            ), "{:?}", events);
            for (index, path) in paths.iter().enumerate() {
                proptest::prop_assert_eq!(path.exists(), over_limit && index != gone);
            }
            proptest::prop_assert_eq!(fs::read(keep).expect("unmarked"), b"keep");
        }

        // The lifecycle may reach dispatch only after batch admission.
        // Either refusal path must end with one failure per target, no
        // Start, and byte-identical files according to the filesystem.
        #[test]
        fn a_refused_attempt_never_announces_target_dispatch(
            contents in proptest::collection::vec(1_usize..8192, 1..6),
            cannot_spawn in proptest::bool::ANY,
        ) {
            let temp = removable_tempdir();
            let targets: Vec<_> = contents.iter().enumerate().map(|(i, &size)| {
                let path = temp.path().join(format!("artifact-{i}"));
                fs::write(&path, vec![b'x'; size]).expect("fixture");
                Target { path, bytes: u64::MAX / 8,
                    is_dir: false, hidden: false }
            }).collect();
            let planned = plan(&targets, temp.path());
            proptest::prop_assert_eq!(planned.targets.len(), targets.len());
            let handle = start(planned, RemovalMode::Permanent,
                Some(crate::removal_limit::Ceilings::default()), None, |work| {
                    if cannot_spawn {
                        Err(io::Error::other("fixture spawn refusal"))
                    } else { work(); Ok(()) }
                });
            let events: Vec<_> = std::iter::from_fn(|| handle.poll()).collect();
            proptest::prop_assert!(!events.iter().any(|event|
                matches!(event, RemovalEvent::Start { .. })),
                "dispatch never started");
            proptest::prop_assert_eq!(events.len(), targets.len() + 1);
            for (target, &size) in targets.iter().zip(&contents) {
                proptest::prop_assert_eq!(
                    fs::read(&target.path).expect("untouched"),
                    vec![b'x'; size]);
                proptest::prop_assert!(events.iter().any(|event|
                    matches!(event, RemovalEvent::Item {
                        path, outcome: Err(_), ..
                    } if path == &target.path)), "each target failed");
            }
            proptest::prop_assert!(matches!(events.last(),
                Some(RemovalEvent::Done { removed: 0, bytes: 0, failed })
                    if *failed == targets.len()),
                "terminal counts match refusal");
        }
    }
}
