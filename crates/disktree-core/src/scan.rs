//! Parallel filesystem scanning.
//!
//! The shape follows dust, because that shape is the reason dust is fast:
//!
//! * one `rayon::scope` per root, so recursion depth is O(1) however deep the
//!   tree is,
//! * every directory is a `PendingDir` with an atomic completion counter and a
//!   `+1` sentinel, so a directory is only built once its own scan *and* all of
//!   its subdirectory tasks have finished,
//! * children are handed to the parent as finished nodes, appended to the
//!   tree's buffers (see [`crate::index`]), and sizes are aggregated
//!   bottom-up in one pass over the finished tree, which is also where
//!   hardlinks are de-duplicated.
//!
//! What is added on top of dust's approach: live progress counters the UI can
//! poll without locking, and cooperative cancellation so a re-scan can abandon
//! a walk of a large home directory instead of queueing behind it.

use std::borrow::Cow;
use std::ffi::OsStr;
#[cfg(not(any(windows, target_os = "macos")))]
use std::fs::DirEntry;
use std::fs::{self, Metadata};
use std::io;
use std::num::NonZeroU64;
#[cfg(target_os = "macos")]
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;

use rayon::Scope;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::scan_threads::{Admission, ControllerGuard, ScanThreads};
use crate::tree::{
    Builder, Built, Metric, NodeKind, PackedLeaves, Seen, SpillPolicy, Tree,
    aggregate, aggregate_deduped,
};

/// Errors kept verbatim before the list is truncated; the count keeps rising.
const MAX_ERROR_DETAIL: usize = 50;

/// How a scan measures and filters the tree.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ScanOptions {
    /// Measure apparent length instead of allocated blocks. Apparent size is
    /// what `ls -l` shows; blocks are what the volume actually spends, which is
    /// what a disk-space tool normally wants.
    pub apparent_size: bool,
    /// Read APFS clone hints and private sizes on macOS.
    #[serde(default = "clone_metadata_default")]
    pub apfs_clone_metadata: bool,
    /// Follow symlinks. Off by default: a home directory is full of links, and
    /// following them double-counts.
    pub follow_links: bool,
    /// Include dotfiles and dot-directories. On by default, like dust and `du`:
    /// `~/.cache` is frequently the largest directory in a home directory.
    pub include_hidden: bool,
    /// Stay on the root's volume: skip other disks, pseudo filesystems,
    /// network shares, bind mounts and subvolumes. Select those explicitly
    /// as another root. See [`crate::space::mount_boundaries`]. A disk
    /// tool measures a disk, and its free-space meter only means anything
    /// for one volume.
    pub one_filesystem: bool,
    /// Stop descending past this depth. Totals below that depth are then
    /// unknown, which makes an overview scan of a huge tree cheap.
    pub max_depth: Option<usize>,
    /// Count a hardlinked file once instead of once per link.
    pub dedup_hardlinks: bool,
    /// Whether children are ranked by bytes or by file count.
    pub metric: Metric,
    /// Directory admission for this scan; other scans have their own budget.
    #[serde(default)]
    pub threads: ScanThreads,
    /// Ephemeral bounded-write disk spilling for cold tree buffers.
    /// Enabled automatically by default: writes zero bytes while the tree fits
    /// comfortably in RAM, activates under OS memory pressure or high RAM
    /// watermark, and falls back transparently to RAM on a full disk.
    #[serde(default)]
    pub spill: SpillPolicy,
}

impl ScanOptions {
    /// Removal includes every descendant and unlinks symbolic links themselves.
    /// Keep the scan's size, hardlink, clone and scheduling parameters, while
    /// removing display filters that could hide files the operation will touch.
    #[must_use]
    pub fn for_removal(&self) -> Self {
        Self {
            follow_links: false,
            include_hidden: true,
            one_filesystem: true,
            max_depth: None,
            ..self.clone()
        }
    }
}

// Existing SSH requests predate this optional local-macOS scan hint.
const fn clone_metadata_default() -> bool {
    true
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            apparent_size: false,
            apfs_clone_metadata: clone_metadata_default(),
            follow_links: false,
            include_hidden: true,
            one_filesystem: true,
            max_depth: None,
            dedup_hardlinks: true,
            metric: Metric::Bytes,
            threads: ScanThreads::default(),
            spill: SpillPolicy::default(),
        }
    }
}

/// Counters a running scan publishes for the UI.
///
/// Plain relaxed atomics: this is a progress meter, not a synchronisation
/// point, and the UI reads a snapshot that is allowed to be a few entries
/// stale.
#[derive(Debug, Default)]
pub struct ScanProgress {
    files: AtomicU64,
    dirs: AtomicU64,
    bytes: AtomicU64,
    errors: AtomicU64,
    service_errors: AtomicU64,
    service_root: OnceLock<PathBuf>,
    finished: AtomicBool,
    finalizing: AtomicBool,
    volume_used: OnceLock<u64>,
    cancelled: AtomicBool,
    messages: Mutex<Vec<String>>,
    preview_root: OnceLock<PathBuf>,
    preview: Mutex<crate::scan_preview::Builder>,
    pub(crate) threads: AtomicUsize,
    pub(crate) threads_settled: AtomicBool,
    pub(crate) thread_tuning_complete: AtomicBool,
    pub(crate) system_cpu_limited: AtomicBool,
    pub(crate) worker_transitions: AtomicU64,
    #[cfg(test)]
    promote_scans: AtomicUsize,
}

/// A point-in-time view of [`ScanProgress`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanSnapshot {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub errors: u64,
    /// Service-store failures remain errors, but do not request disk access.
    pub service_errors: u64,
    pub finished: bool,
    /// Enumeration is over; totals, sharing and categories are being built.
    pub finalizing: bool,
    /// Used space at scan start, only when scanning a whole volume.
    pub volume_used: Option<u64>,
    pub cancelled: bool,
    /// Admitted directory jobs, not a machine-wide thread limit.
    pub threads: usize,
    pub threads_settled: bool,
    pub thread_tuning_complete: bool,
    pub system_cpu_limited: bool,
    pub worker_transitions: u64,
    /// Up to [`MAX_ERROR_DETAIL`] unreadable paths, most recent last.
    pub messages: Vec<String>,
}

enum PreviewBucket {
    Off,
    Root,
    Top(String),
}

impl ScanProgress {
    pub fn preview(&self) -> crate::scan_preview::Preview {
        lock(&self.preview).snapshot()
    }

    fn preview_add_bucket(
        &self,
        bucket: &PreviewBucket,
        path: &Path,
        bytes: u64,
        files: u64,
    ) {
        let top = match bucket {
            PreviewBucket::Off => return,
            PreviewBucket::Root => None,
            PreviewBucket::Top(name) => Some(name.as_str()),
        };
        if self.preview_root.get().is_none() {
            return;
        }
        let mut preview = lock(&self.preview);
        preview.add(top, bytes, files);
        preview.directory(path);
    }

    fn preview_bucket(&self, path: &Path) -> PreviewBucket {
        let Some(root) = self.preview_root.get() else {
            return PreviewBucket::Off;
        };
        let Ok(below) = path.strip_prefix(root) else {
            return PreviewBucket::Off;
        };
        match below.components().next() {
            Some(part) => PreviewBucket::Top(
                part.as_os_str().to_string_lossy().into_owned(),
            ),
            None => PreviewBucket::Root,
        }
    }

    fn preview_add(&self, path: &Path, bytes: u64, files: u64) {
        let Some(root) = self.preview_root.get() else {
            return;
        };
        let Ok(below) = path.strip_prefix(root) else {
            return;
        };
        let name = below
            .components()
            .next()
            .map(|part| part.as_os_str().to_string_lossy());
        let mut preview = lock(&self.preview);
        preview.add(name.as_deref(), bytes, files);
        preview.directory(path);
    }

    pub(crate) fn entries(&self) -> u64 {
        self.files.load(Ordering::Relaxed) + self.dirs.load(Ordering::Relaxed)
    }

    /// What a directory's listing found (see `Tally`), or what a reader
    /// that measures in bulk has come across so far.
    pub(crate) fn add(&self, files: u64, dirs: u64, bytes: u64) {
        self.files.fetch_add(files, Ordering::Relaxed);
        self.dirs.fetch_add(dirs, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// The totals of the finished tree, replacing a bulk reader's running
    /// count: it met the whole volume, and the tree may be less of it.
    #[cfg(windows)]
    pub(crate) fn settle(&self, files: u64, dirs: u64, bytes: u64) {
        self.files.store(files, Ordering::Relaxed);
        self.dirs.store(dirs, Ordering::Relaxed);
        self.bytes.store(bytes, Ordering::Relaxed);
    }

    fn record_error(&self, path: &Path, error: &io::Error) {
        if crate::macos_services::is_service_path(path)
            || self.service_root.get().is_some_and(|root| root == path)
        {
            // These optional measurements must not introduce an access nag.
            self.service_errors.fetch_add(1, Ordering::Relaxed);
        }
        self.errors.fetch_add(1, Ordering::Relaxed);
        // A scan without Full Disk Access can refuse thousands of paths;
        // only the ones that will be kept are worth formatting.
        let mut messages = lock(&self.messages);
        if messages.len() < MAX_ERROR_DETAIL {
            messages.push(format!("{}: {error}", path.display()));
        }
        drop(messages);
    }

    fn finish(&self) {
        self.finished.store(true, Ordering::Relaxed);
    }

    /// Ask the walk to stop at the next directory boundary.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Stop the walk now, without waiting for the worker thread.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn snapshot(&self) -> ScanSnapshot {
        ScanSnapshot {
            files: self.files.load(Ordering::Relaxed),
            dirs: self.dirs.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            service_errors: self.service_errors.load(Ordering::Relaxed),
            finished: self.finished.load(Ordering::Relaxed),
            finalizing: self.finalizing.load(Ordering::Relaxed),
            volume_used: self.volume_used.get().copied(),
            cancelled: self.is_cancelled(),
            threads: self.threads.load(Ordering::Relaxed),
            threads_settled: self.threads_settled.load(Ordering::Relaxed),
            thread_tuning_complete: self
                .thread_tuning_complete
                .load(Ordering::Relaxed),
            system_cpu_limited: self.system_cpu_limited.load(Ordering::Relaxed),
            worker_transitions: self.worker_transitions.load(Ordering::Relaxed),
            messages: lock(&self.messages).clone(),
        }
    }
}

/// A scan running on its own thread.
#[derive(Debug)]
pub struct ScanHandle {
    pub progress: Arc<ScanProgress>,
    result: Receiver<io::Result<Tree>>,
}

/// A subtree already measured, reused by a wider scan instead of walked
/// again: widening from `~` to `/` only reads what is outside `~`.
#[derive(Clone, Debug)]
pub struct Known {
    /// Where it is. Compared with the walk's own paths, so give it in the
    /// same form as the root (both canonical).
    pub path: PathBuf,
    pub tree: Arc<Tree>,
}

impl ScanHandle {
    /// Start walking `root` on a worker thread.
    pub fn spawn(root: PathBuf, options: ScanOptions) -> Self {
        Self::spawn_with(root, options, None)
    }

    /// Start walking `root`, reusing `known` where the walk reaches it.
    pub fn spawn_with(
        root: PathBuf,
        options: ScanOptions,
        known: Option<Known>,
    ) -> Self {
        let progress = Arc::new(ScanProgress::default());
        let context = Arc::new(WalkContext {
            known,
            options,
            progress: Arc::clone(&progress),
            root_device: Mutex::new(None),
            foreign_mounts: OnceLock::new(),
            never_scanned: OnceLock::new(),
            data_volume: OnceLock::new(),
            data_error: OnceLock::new(),
            data_device: OnceLock::new(),
            visited_dirs: Mutex::new(FxHashSet::default()),
            accounted: Arc::new(Seen::new()),
            require_complete: false,
            leaves: None,
            volume: OnceLock::new(),
            #[cfg(target_os = "macos")]
            clone_cache: crate::clone_cache::Cache::default(),
        });
        let (sender, result) = mpsc::channel();

        // The closure owns the sender, so a failed spawn drops it and the
        // receiver reports the failure. Record the real reason alongside it.
        let worker = thread::Builder::new().name("disktree-scan".into()).spawn(
            move || {
                let outcome = scan_blocking(&root, &context);
                context.progress.finish();
                let _ = sender.send(outcome);
            },
        );
        if let Err(error) = worker {
            progress.record_error(Path::new("scan worker"), &error);
            progress.finish();
        }

        Self { progress, result }
    }

    /// Take the finished tree, if the walk is done.
    pub fn poll(&self) -> Option<io::Result<Tree>> {
        match self.result.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(io::Error::other(
                "the scan worker stopped without a result",
            ))),
        }
    }

    /// Abandon the walk; the worker still finishes the directory it is in.
    pub fn cancel(&self) {
        self.progress.cancel();
    }
}

/// Walk `root` and return the aggregated tree. Blocking.
pub fn scan(root: &Path, options: ScanOptions) -> io::Result<Tree> {
    scan_accounted(root, options, Arc::new(Seen::new()), false, None)
}

/// The scanner and removal recheck share entry measurement, options and
/// aggregation. Only a selection's identity set outlives a single root.
pub(crate) struct SelectionScan {
    options: ScanOptions,
    accounted: Arc<Seen>,
    leaves: Arc<LeafListings>,
}

impl SelectionScan {
    pub(crate) fn new(
        options: ScanOptions,
        leaves: impl IntoIterator<Item = PathBuf>,
    ) -> Self {
        Self {
            options,
            accounted: Arc::new(Seen::new()),
            leaves: Arc::new(LeafListings::new(leaves)),
        }
    }

    pub(crate) fn scan(&self, path: &Path) -> io::Result<Tree> {
        scan_accounted(
            path,
            self.options.clone(),
            Arc::clone(&self.accounted),
            true,
            Some(Arc::clone(&self.leaves)),
        )
    }
}

fn scan_accounted(
    root: &Path,
    options: ScanOptions,
    accounted: Arc<Seen>,
    require_complete: bool,
    leaves: Option<Arc<LeafListings>>,
) -> io::Result<Tree> {
    let progress = Arc::new(ScanProgress::default());
    let context = Arc::new(WalkContext {
        known: None,
        options,
        progress: Arc::clone(&progress),
        root_device: Mutex::new(None),
        foreign_mounts: OnceLock::new(),
        never_scanned: OnceLock::new(),
        data_volume: OnceLock::new(),
        data_error: OnceLock::new(),
        data_device: OnceLock::new(),
        visited_dirs: Mutex::new(FxHashSet::default()),
        accounted,
        require_complete,
        leaves,
        volume: OnceLock::new(),
        #[cfg(target_os = "macos")]
        clone_cache: crate::clone_cache::Cache::default(),
    });
    let node = scan_blocking(root, &context)?;
    progress.finish();
    Ok(node)
}

struct WalkContext {
    /// A subtree to reuse rather than walk.
    known: Option<Known>,
    options: ScanOptions,
    progress: Arc<ScanProgress>,
    /// Device of the root, resolved once: the `one_filesystem` fallback
    /// when the mount table cannot be read.
    root_device: Mutex<Option<u64>>,
    /// Mount points `one_filesystem` keeps out, from the mount table. Unset
    /// when the table cannot be read, and devices are compared instead.
    foreign_mounts: OnceLock<FxHashSet<PathBuf>>,
    /// Directories no scan enters, on any volume setting: see
    /// [`crate::space::never_scanned`].
    never_scanned: OnceLock<FxHashSet<PathBuf>>,
    /// A second Data mount exposes its files except firmlink aliases.
    data_volume: OnceLock<PathBuf>,
    /// An unreadable firmlink map must not silently hide Data-only files.
    data_error: OnceLock<io::Error>,
    data_device: OnceLock<Option<u64>>,
    /// Directories already entered, so followed symlinks cannot loop.
    visited_dirs: Mutex<FxHashSet<(u64, u64)>>,
    /// Shared only for one complete selection, never across operations.
    accounted: Arc<Seen>,
    /// Incomplete rechecks must not consume identities from later targets.
    require_complete: bool,
    /// Raw metadata is cached only for this selection's explicit leaves.
    leaves: Option<Arc<LeafListings>>,
    /// Serial number of the root's volume, on Windows, for a walk that
    /// cannot leave it: every listing takes it instead of asking. See
    /// [`crate::windows::walk_volume`].
    volume: OnceLock<u64>,
    #[cfg(target_os = "macos")]
    clone_cache: crate::clone_cache::Cache,
}

impl WalkContext {
    fn root_device(&self, path: &Path) -> Option<u64> {
        let mut cached = lock(&self.root_device);
        if let Some(device) = *cached {
            return Some(device);
        }
        let device = fs::metadata(path).map(|meta| device_of(&meta)).ok();
        *cached = device;
        device
    }

    fn cancelled(&self) -> bool {
        self.progress.is_cancelled()
    }

    /// Decide what to do with an entry listed in `dir`.
    ///
    /// The entry's path is built only where it is used: most entries are
    /// files, and a disk has millions of them. For directories, `dir` is
    /// extended in place and popped before returning so ordinary directory
    /// checks perform zero heap allocations. The name is moved out of the
    /// entry last, so it is copied only once, into the tree's names.
    fn classify(
        &self,
        dir: &mut PathBuf,
        entry: &mut impl Listed,
        dir_fd: DirFd<'_>,
        descend: bool,
    ) -> Classified {
        let listing = match entry.listing() {
            Ok(listing) => listing,
            Err(error) => {
                self.progress.record_error(&entry.entry_path(dir), &error);
                return Classified::Unreadable;
            }
        };

        if !self.options.include_hidden
            && (entry.name().starts_with('.') || entry.hidden())
        {
            return Classified::Skipped;
        }

        let kind = match listing {
            Listing::Symlink => {
                // The listing can still measure a link whose full path is
                // too long for lstat. Never ask its destination for facts.
                #[cfg(unix)]
                if !self.options.follow_links {
                    return match entry.facts(
                        dir,
                        self.options.apparent_size,
                        self,
                        dir_fd,
                    ) {
                        Ok(facts) => self.leaf(
                            entry.take_name(),
                            NodeKind::Symlink,
                            facts,
                        ),
                        Err(error) => {
                            self.progress
                                .record_error(&entry.entry_path(dir), &error);
                            Classified::Unreadable
                        }
                    };
                }
                let exact_name = entry.exact_name();
                let path = entry.entry_path(dir);
                return self.classify_symlink(
                    &path,
                    entry.take_name(),
                    exact_name,
                    descend,
                );
            }
            Listing::Directory => {
                let exact_name = entry.exact_name();
                dir.push(&*entry.file_name());
                let result = self.classify_dir(entry, dir, exact_name);
                dir.pop();
                return result;
            }
            Listing::Leaf(kind) => kind,
        };
        match entry.facts(dir, self.options.apparent_size, self, dir_fd) {
            Ok(facts) => self.leaf(entry.take_name(), kind, facts),
            Err(error) => {
                self.progress.record_error(&entry.entry_path(dir), &error);
                Classified::Unreadable
            }
        }
    }

    fn classify_dir(
        &self,
        entry: &mut impl Listed,
        path: &Path,
        exact_name: Option<Box<OsStr>>,
    ) -> Classified {
        if self
            .never_scanned
            .get()
            .is_some_and(|never| never.contains(path))
        {
            return Classified::Skipped;
        }
        if self.data_volume.get().map(PathBuf::as_path) == Some(path) {
            // `/` presents the system volume beside Data. Exclude only
            // known firmlink destinations, retaining Data-only contents.
            if let Some(error) = self.data_error.get() {
                self.progress.record_error(path, error);
                return Classified::Unreadable;
            }
            return Classified::Subdirectory {
                name: entry.take_name(),
                exact_name,
                followed: false,
            };
        }
        if self.options.one_filesystem
            && let Some(foreign) = self.foreign_mounts.get()
        {
            // Checked by path before anything reads the directory, so an
            // automount point is never triggered.
            if foreign.contains(path) {
                return Classified::Skipped;
            }
        }
        // Read at most once per directory: macOS needs it for the dataless
        // flag, and the device check below when the mount table is unavailable.
        let directory_cell = std::cell::OnceCell::new();
        let directory = || directory_cell.get_or_init(|| entry.directory());
        if EVICTED_IS_KNOWN
            && directory()
                .as_ref()
                .is_ok_and(|directory| directory.evicted)
        {
            return Classified::Skipped;
        }
        // Widening can introduce exclusions below the cached root (for
        // example Data/usr/local). Walk again so those paths are filtered
        // before their nodes and allocation can enter the new tree.
        if let Some(known) = &self.known
            && known.path == path
            && self.never_scanned.get().is_none_or(|never| {
                !never.iter().any(|excluded| excluded.starts_with(path))
            })
        {
            return Classified::Known(entry.take_name());
        }
        if self.options.one_filesystem && self.foreign_mounts.get().is_none() {
            let device = if let Some(data) =
                self.data_volume.get().filter(|data| path.starts_with(data))
            {
                *self.data_device.get_or_init(|| {
                    fs::metadata(data).map(|meta| device_of(&meta)).ok()
                })
            } else {
                self.root_device(path)
            };
            match (directory(), device) {
                (Ok(directory), Some(root_device))
                    if directory.device != root_device =>
                {
                    return Classified::Skipped;
                }
                (Err(error), _) => {
                    self.progress.record_error(path, error);
                    return Classified::Unreadable;
                }
                _ => {}
            }
        }
        Classified::Subdirectory {
            name: entry.take_name(),
            exact_name,
            followed: false,
        }
    }

    fn classify_symlink(
        &self,
        path: &Path,
        name: Box<str>,
        exact_name: Option<Box<OsStr>>,
        descend: bool,
    ) -> Classified {
        if !self.options.follow_links {
            // Not followed: the link occupies only its target string, which
            // `du` reports as a handful of bytes or nothing at all.
            return match fs::symlink_metadata(path) {
                Ok(meta) => {
                    let facts = Facts::of(&meta, self.options.apparent_size);
                    Classified::Entry(leaf_node(
                        name,
                        NodeKind::Symlink,
                        facts,
                        facts.shared,
                    ))
                }
                Err(error) => {
                    self.progress.record_error(path, &error);
                    Classified::Unreadable
                }
            };
        }

        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(error) => {
                // A dangling link is normal, not an error worth counting.
                if error.kind() != io::ErrorKind::NotFound {
                    self.progress.record_error(path, &error);
                    return Classified::Unreadable;
                }
                return Classified::Skipped;
            }
        };

        if meta.is_dir() {
            // A link into an evicted cloud folder is left alone for the
            // same reason the folder itself is.
            if is_dataless(&meta) {
                return Classified::Skipped;
            }
            // A cutoff link cannot visit the target. Leave its identity
            // available for a shallower alias that can enter it.
            if descend
                && let Some(key) = identity_of(path, &meta)
                && !lock(&self.visited_dirs).insert(key)
            {
                return Classified::Skipped;
            }
            return Classified::Subdirectory {
                name,
                exact_name,
                followed: true,
            };
        }

        let mut facts = Facts::of(&meta, self.options.apparent_size);
        // What the link leads to, so a file that is also reached directly is
        // charged once.
        facts.identity = identity_of(path, &meta);
        #[cfg(target_os = "macos")]
        if self.options.apfs_clone_metadata && !self.options.apparent_size {
            facts.clone_info = fs::canonicalize(path)
                .ok()
                .and_then(|target| crate::macos::clone_info(&target, &meta));
        }
        facts.followed = true;
        self.leaf(name, kind_of(&meta, meta.file_type()), facts)
    }

    fn leaf(&self, name: Box<str>, kind: NodeKind, facts: Facts) -> Classified {
        // A followed link reaches a file a second way, whatever its link
        // count says.
        let track = self.options.follow_links || facts.shared;
        Classified::Entry(leaf_node(name, kind, facts, track))
    }
}

/// Borrowed open directory handle for relative follow-up syscalls on macOS.
#[cfg(target_os = "macos")]
type DirFd<'a> = Option<BorrowedFd<'a>>;
#[cfg(not(target_os = "macos"))]
type DirFd<'a> = ();

/// What the walk reads about one directory entry.
///
/// `std::fs::DirEntry` everywhere but Windows and macOS. On Windows the
/// standard listing has neither the allocated size nor a file id, so
/// measuring like `du` would cost an open per file; [`crate::windows`] lists
/// a directory with both instead. On macOS it would cost an `lstat` per
/// entry, and [`crate::macos`] lists a directory with everything a stat
/// says.
trait Listed {
    /// The entry's path inside `dir`, the directory it was listed from.
    fn entry_path(&self, dir: &Path) -> PathBuf;
    /// The entry's exact OS filename component.
    fn file_name(&self) -> Cow<'_, OsStr>;
    /// Non-UTF-8 exact OS filename when [`Self::name`] is lossy; `None` for
    /// valid UTF-8 names (avoiding any extra allocation).
    fn exact_name(&self) -> Option<Box<OsStr>> {
        let raw = self.file_name();
        (raw.as_encoded_bytes() != self.name().as_bytes())
            .then(|| raw.into_owned().into_boxed_os_str())
    }
    /// Non-UTF-8 names are lossy for display. The scan still measures them
    /// correctly; only the reported name is approximate.
    fn name(&self) -> &str;
    /// The name, moved out for the tree: after this `name` is empty, and
    /// `entry_path`, which must open the real file, is off limits.
    fn take_name(&mut self) -> Box<str>;
    fn listing(&self) -> io::Result<Listing>;
    /// Size, identity and age of a leaf.
    fn facts(
        &self,
        _dir: &Path,
        apparent_size: bool,
        _context: &WalkContext,
        _dir_fd: DirFd<'_>,
    ) -> io::Result<Facts>;
    /// What a directory is, read before the walk enters it.
    fn directory(&self) -> io::Result<Directory>;
    /// Hidden by an attribute rather than by a leading dot: on Windows,
    /// where the listing carries it, so `AppData` is hidden as Explorer
    /// hides it. Finder's `UF_HIDDEN` is not asked for: on macOS, hidden
    /// means a leading dot, as on Linux.
    fn hidden(&self) -> bool {
        false
    }
}

/// Whether [`Directory::evicted`] can ever be true here, so a platform that
/// cannot say never pays for asking.
const EVICTED_IS_KNOWN: bool = cfg!(any(target_os = "macos", windows));

/// What the walk needs to know about a directory before entering it.
struct Directory {
    /// The device it is on, for staying on one volume when the mount table
    /// cannot be read.
    device: u64,
    /// Its contents live only in the cloud (iCloud Drive or a File Provider
    /// on macOS, `OneDrive` or another cloud files provider on Windows).
    /// Listing it would make the provider fetch them, so a disk scan must
    /// not; it holds no local blocks, so skipping it loses nothing.
    evicted: bool,
}

/// What an entry is, as far as the walk is concerned.
enum Listing {
    Directory,
    Symlink,
    Leaf(NodeKind),
}

/// What a leaf contributes.
#[derive(Clone, Copy)]
struct Facts {
    size: u64,
    identity: Option<(u64, u64)>,
    modified: i64,
    /// The file may have another name the walk could meet: its identity is
    /// worth keeping for hardlink de-duplication.
    shared: bool,
    clone_info: Option<crate::sharing::CloneInfo>,
    /// True when a clone group was already present in `clone_cache` (a
    /// repeated copy rather than a first sighting).
    clone_cached: bool,
    links: u64,
    followed: bool,
}

impl Facts {
    fn of(meta: &Metadata, apparent_size: bool) -> Self {
        Self {
            size: measure(meta, apparent_size),
            identity: file_identity(meta),
            modified: modified_seconds(meta),
            shared: shares_inode(meta),
            clone_info: None,
            clone_cached: false,
            links: link_count(meta),
            followed: false,
        }
    }
}

#[cfg(unix)]
fn link_count(meta: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    meta.nlink()
}

#[cfg(not(unix))]
const fn link_count(_meta: &Metadata) -> u64 {
    1
}

/// A standard directory entry with its name decoded once, up front.
#[cfg(not(any(windows, target_os = "macos")))]
struct Named {
    entry: DirEntry,
    name: Box<str>,
}

#[cfg(not(any(windows, target_os = "macos")))]
impl Listed for Named {
    fn entry_path(&self, dir: &Path) -> PathBuf {
        // A Linux listing may have been opened through its descriptor;
        // display, boundary checks and tree paths keep the logical spelling.
        dir.join(self.entry.file_name())
    }

    fn file_name(&self) -> Cow<'_, OsStr> {
        Cow::Owned(self.entry.file_name())
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn take_name(&mut self) -> Box<str> {
        std::mem::take(&mut self.name)
    }

    fn listing(&self) -> io::Result<Listing> {
        let file_type = self.entry.file_type()?;
        Ok(if file_type.is_symlink() {
            Listing::Symlink
        } else if file_type.is_dir() {
            Listing::Directory
        } else if file_type.is_file() {
            Listing::Leaf(NodeKind::File)
        } else {
            Listing::Leaf(NodeKind::Other)
        })
    }

    fn facts(
        &self,
        _dir: &Path,
        apparent_size: bool,
        _context: &WalkContext,
        _dir_fd: DirFd<'_>,
    ) -> io::Result<Facts> {
        let meta = self.entry.metadata()?;
        Ok(Facts::of(&meta, apparent_size))
    }

    fn directory(&self) -> io::Result<Directory> {
        self.entry.metadata().map(|meta| Directory {
            device: device_of(&meta),
            evicted: is_dataless(&meta),
        })
    }
}

#[cfg(target_os = "macos")]
impl Listed for crate::macos::Entry {
    fn entry_path(&self, dir: &Path) -> PathBuf {
        self.path(dir)
    }

    fn file_name(&self) -> Cow<'_, OsStr> {
        Cow::Borrowed(self.file_name())
    }

    fn name(&self) -> &str {
        self.name()
    }

    fn take_name(&mut self) -> Box<str> {
        self.take_name()
    }

    fn listing(&self) -> io::Result<Listing> {
        Ok(match self.kind() {
            crate::macos::Kind::Link => Listing::Symlink,
            crate::macos::Kind::Directory => Listing::Directory,
            crate::macos::Kind::File => Listing::Leaf(NodeKind::File),
            crate::macos::Kind::Other => Listing::Leaf(NodeKind::Other),
        })
    }

    fn facts(
        &self,
        dir: &Path,
        apparent_size: bool,
        context: &WalkContext,
        dir_fd: DirFd<'_>,
    ) -> io::Result<Facts> {
        let (clone_info, clone_cached) = if apparent_size {
            (None, false)
        } else {
            self.clone_info_at(dir_fd, dir, &context.clone_cache)
        };
        Ok(Facts {
            size: if apparent_size {
                self.apparent()
            } else {
                self.allocated()
            },
            identity: Some(self.identity()),
            modified: self.modified(),
            shared: self.shared(),
            clone_info,
            clone_cached,
            links: self.links(),
            followed: false,
        })
    }

    fn directory(&self) -> io::Result<Directory> {
        Ok(Directory {
            device: self.device(),
            evicted: self.evicted(),
        })
    }
}

#[cfg(windows)]
impl Listed for crate::windows::Entry {
    fn entry_path(&self, dir: &Path) -> PathBuf {
        self.path(dir)
    }

    fn file_name(&self) -> Cow<'_, OsStr> {
        Cow::Borrowed(self.file_name())
    }

    fn name(&self) -> &str {
        self.name()
    }

    fn take_name(&mut self) -> Box<str> {
        self.take_name()
    }

    fn listing(&self) -> io::Result<Listing> {
        Ok(match self.kind() {
            crate::windows::Kind::Link => Listing::Symlink,
            crate::windows::Kind::Directory => Listing::Directory,
            crate::windows::Kind::File => Listing::Leaf(NodeKind::File),
        })
    }

    fn facts(
        &self,
        _dir: &Path,
        apparent_size: bool,
        _context: &WalkContext,
        _dir_fd: DirFd<'_>,
    ) -> io::Result<Facts> {
        Ok(Facts {
            size: if apparent_size {
                self.apparent()
            } else {
                self.allocated()
            },
            identity: self.identity(),
            modified: self.modified(),
            // The listing has no link count; a file id is free here, so
            // every file keeps one.
            shared: true,
            clone_info: None,
            clone_cached: false,
            links: 1,
            followed: false,
        })
    }

    /// The device is never consulted: see
    /// [`crate::space::foreign_mounts_for`]. The same answer as
    /// [`device_of`], so the two could only ever agree.
    fn directory(&self) -> io::Result<Directory> {
        Ok(Directory {
            device: 0,
            evicted: self.evicted(),
        })
    }

    fn hidden(&self) -> bool {
        self.hidden()
    }
}

/// Per-directory APFS clone listing policy, chosen from the parent's files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClonePolicy {
    /// Request `ATTR_CMNEXT_EXT_FLAGS` only (no `REFCNT`/`DATAALLOCSIZE`).
    /// Used for plain directories so non-cloned files pay no extra bulk work.
    Flags,
    /// Request `EXT_FLAGS` plus `REFCNT` and `DATAALLOCSIZE` in bulk.
    /// Used for clone-bearing directories with cold/unseen clones so full
    /// clones resolve in zero follow-up syscalls and seed `clone_cache`.
    FlagsBulk,
    /// Request only `(REALDEVID, CLONEID)` in bulk (no `EXT_FLAGS`).
    /// Used for clone-heavy directories whose clone groups are already warm
    /// in `clone_cache` (e.g., repeated worktrees).
    Ids,
}

/// List a directory the way [`Listed`] describes.
#[cfg(not(any(windows, target_os = "macos")))]
fn list(
    path: &Path,
    _volume: Option<u64>,
    _clones: bool,
    _clone_policy: ClonePolicy,
    _listed_dirs: bool,
) -> io::Result<impl Iterator<Item = io::Result<Named>> + use<>> {
    let entries = read_directory(path)?;
    Ok(entries.map(|entry| {
        entry.map(|entry| Named {
            name: entry.file_name().into_string().map_or_else(
                |raw| raw.to_string_lossy().into(),
                String::into_boxed_str,
            ),
            entry,
        })
    }))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn read_directory(path: &Path) -> io::Result<fs::ReadDir> {
    let result = fs::read_dir(path);
    #[cfg(target_os = "linux")]
    if result.as_ref().is_err_and(|error| {
        error.raw_os_error()
            == Some(rustix::io::Errno::NAMETOOLONG.raw_os_error())
    }) {
        use std::os::fd::AsRawFd as _;
        let dir = open_directory(path)?;
        // ReadDir owns the opened stream; its DirEntries retain that stream
        // and stat relative to it after this temporary descriptor is closed.
        return fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    }
    result
}

/// Keep ordinary listings to one open. Only paths beyond `PATH_MAX` need
/// component-relative opens; both scan and recheck use this same reader.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn open_directory(path: &Path) -> io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, open, openat};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    match open(path, flags, Mode::empty()) {
        Ok(dir) => Ok(dir),
        Err(rustix::io::Errno::NAMETOOLONG) => {
            let mut dir = None;
            for component in path.components() {
                dir = Some(if let Some(parent) = &dir {
                    openat(parent, component.as_os_str(), flags, Mode::empty())?
                } else {
                    open(component.as_os_str(), flags, Mode::empty())?
                });
            }
            dir.ok_or_else(|| io::Error::other("No directory components"))
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_os = "macos")]
const fn macos_clones(
    clones: bool,
    policy: ClonePolicy,
) -> crate::macos::Clones {
    use crate::macos::Clones;
    if !clones {
        return Clones::Off;
    }
    match policy {
        ClonePolicy::Flags => Clones::Flags,
        ClonePolicy::FlagsBulk => Clones::FlagsBulk,
        ClonePolicy::Ids => Clones::Ids,
    }
}

#[cfg(target_os = "macos")]
fn list(
    path: &Path,
    _volume: Option<u64>,
    clones: bool,
    clone_policy: ClonePolicy,
    listed_dirs: bool,
) -> io::Result<crate::macos::ReadDir> {
    let mut entries =
        crate::macos::read_dir(path, macos_clones(clones, clone_policy))?;
    if listed_dirs {
        entries.use_listed_directories();
    }
    Ok(entries)
}

#[cfg(windows)]
fn list(
    path: &Path,
    volume: Option<u64>,
    _clones: bool,
    _clone_policy: ClonePolicy,
    _listed_dirs: bool,
) -> io::Result<crate::windows::ReadDir> {
    crate::windows::read_dir(path, volume)
}

#[cfg(target_os = "macos")]
fn list_from_fd(
    path: &Path,
    fd: OwnedFd,
    clones: bool,
    clone_policy: ClonePolicy,
    listed_dirs: bool,
) -> crate::macos::ReadDir {
    let mode = macos_clones(clones, clone_policy);
    #[cfg(test)]
    if mode == crate::macos::Clones::Ids {
        crate::macos::note_without_flags(path);
    }
    let _ = path;
    let mut entries = crate::macos::read_dir_from(fd, mode);
    if listed_dirs {
        entries.use_listed_directories();
    }
    entries
}

#[cfg(target_os = "macos")]
fn open_child_directory(
    parent: BorrowedFd<'_>,
    name: &OsStr,
) -> Result<OwnedFd, rustix::io::Errno> {
    use rustix::fs::{Mode, OFlags, openat};
    let flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    openat(parent, name, flags, Mode::empty())
}

/// What a directory entry turned out to be.
enum Classified {
    /// Descend into this directory.
    Subdirectory {
        name: Box<str>,
        exact_name: Option<Box<OsStr>>,
        followed: bool,
    },
    /// A leaf that contributes size.
    Entry(Leaf),
    /// The directory [`Known`] holds, copied in under this name.
    Known(Box<str>),
    /// Filtered out, or a symlink we chose not to follow.
    Skipped,
    /// Collection failed, rather than an intentional filter.
    Unreadable,
}

/// One directory being walked, plus the counter that decides when it is done.
#[derive(Debug)]
struct PendingDir<'h> {
    path: PathBuf,
    parent: Option<Arc<Self>>,
    /// Starts at 1 for the directory itself; one more per subdirectory task.
    /// When it reaches zero the directory is complete.
    pending: AtomicUsize,
    /// The node so far, moved out whole once the directory is complete.
    partial: Mutex<Partial<'h>>,
    read_error: AtomicBool,
    depth: usize,
    followed: bool,
    /// APFS clone listing policy for this directory; see
    /// [`subdirectory_clone_policy`].
    clone_policy: ClonePolicy,
}

/// What a directory's node is made of before it is built: the name the
/// listing gave it, its already-packed direct leaves, and the finished
/// subdirectories handed back up.
#[derive(Debug, Default)]
struct Partial<'h> {
    name: Box<str>,
    packed_leaves: Option<PackedLeaves<'h>>,
    children: Vec<Built<'h>>,
}

impl<'h> PendingDir<'h> {
    const fn new(
        path: PathBuf,
        name: Box<str>,
        parent: Option<Arc<Self>>,
        depth: usize,
    ) -> Self {
        Self {
            path,
            parent,
            pending: AtomicUsize::new(1),
            partial: Mutex::new(Partial {
                name,
                packed_leaves: None,
                children: Vec::new(),
            }),
            read_error: AtomicBool::new(false),
            depth,
            followed: false,
            clone_policy: ClonePolicy::Flags,
        }
    }

    /// Release the listing's sentinel or one completed child's share.
    /// Only the last reporter takes ownership of the collected children.
    fn finish_task(&self) -> Option<CompletedDir<'h>> {
        if self.pending.fetch_sub(1, Ordering::AcqRel) != 1 {
            return None;
        }
        Some(CompletedDir {
            partial: std::mem::take(&mut *lock(&self.partial)),
            read_error: self.read_error.load(Ordering::Relaxed),
            followed: self.followed,
        })
    }
}

struct CompletedDir<'h> {
    partial: Partial<'h>,
    read_error: bool,
    followed: bool,
}

impl<'h> CompletedDir<'h> {
    /// The walk leaves directory totals at zero for the aggregation pass.
    fn build(self, builder: &'h Builder) -> Built<'h> {
        let partial = self.partial;
        let facts = crate::tree::Facts {
            unread: crate::tree::Unread::own(self.read_error),
            ..crate::tree::Facts::directory()
        };
        let allocation = self.followed.then_some(crate::sharing::Allocation {
            bytes: 0,
            identity: None,
            links: 1,
            followed: true,
            clone: None,
        });
        if let Some(packed) = partial.packed_leaves {
            builder.directory_packed(
                &partial.name,
                facts,
                allocation,
                packed,
                partial.children,
            )
        } else {
            builder.directory(
                &partial.name,
                facts,
                allocation,
                partial.children,
            )
        }
    }
}

/// Where the walk's finished nodes go: the tree they are made in, and
/// the root once the last directory completes.
struct Sink<'h> {
    builder: &'h Builder,
    /// Set by the root's `signal_done`, read after the scope joins.
    root: Mutex<Option<Built<'h>>>,
}

fn scan_blocking(root: &Path, context: &Arc<WalkContext>) -> io::Result<Tree> {
    let _ = context.progress.preview_root.set(root.to_path_buf());
    let owned = fixed_pool(context.options.threads)?;
    let pool = owned.as_ref().unwrap_or_else(|| &WALK_POOL);
    scan_on_pool(root, context, pool)
}

/// Explicit fixed budgets cover enumeration, the Windows file-table path and
/// tree finishing. A scan owns its pool so a new setting needs no global reset.
/// Default core callers and experimental adaptive scans retain the shared pool.
fn fixed_pool(threads: ScanThreads) -> io::Result<Option<rayon::ThreadPool>> {
    if threads.adaptive || threads.max_threads == usize::MAX {
        return Ok(None);
    }
    let cpus = thread::available_parallelism().map_or(1, usize::from);
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max_threads.clamp(1, cpus))
        .thread_name(|index| format!("disktree-scan-{index}"))
        .build()
        .map(Some)
        .map_err(io::Error::other)
}

fn scan_on_pool(
    root: &Path,
    context: &Arc<WalkContext>,
    pool: &rayon::ThreadPool,
) -> io::Result<Tree> {
    if context.require_complete && !fs::symlink_metadata(root)?.is_dir() {
        return scan_entry(root, context, pool);
    }
    let root_meta = fs::metadata(root)?;
    if !root_meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", root.display()),
        ));
    }
    let resolved = root.canonicalize().ok();
    let canonical = resolved.as_deref().unwrap_or(root);
    if let Some(used) = crate::space::scan_volume_used(
        canonical,
        crate::space::volume_root_for(canonical).as_deref(),
        crate::space::space_info(canonical).ok(),
        std::env::consts::OS,
    ) {
        let _ = context.progress.volume_used.set(used);
    }
    let mut never = crate::space::never_scanned(root, canonical);
    if let Some(data) = crate::space::data_volume_below(root, canonical) {
        match fs::read_to_string("/usr/share/firmlinks")
            .and_then(|table| crate::space::parse_macos_firmlinks(&table))
        {
            Ok(aliases) => {
                never.extend(aliases.iter().map(|alias| data.join(alias)));
            }
            Err(error) => {
                let _ = context.data_error.set(error);
            }
        }
        let _ = context.data_volume.set(data);
    }
    if let Some(data) = context.data_volume.get() {
        let _ = context.progress.service_root.set(data.clone());
    }
    // Hidden-entry and depth filters can leave an alias as the only route
    // to files. Keep every mount view when either filter is active.
    if context.options.include_hidden && context.options.max_depth.is_none() {
        never.extend(crate::space::repeated_mounts_for(
            root,
            canonical,
            context.options.one_filesystem,
        ));
    }
    let _ = context.never_scanned.set(never.into_iter().collect());
    if context.options.one_filesystem {
        *lock(&context.root_device) = Some(device_of(&root_meta));
        if let Some(foreign) = crate::space::mount_boundaries_for(canonical) {
            // The mount table names real paths, but entries retain the
            // chosen root's spelling. Translate once here so checking a
            // boundary needs no metadata that could trigger an automount.
            let foreign = foreign
                .iter()
                .filter_map(|path| path.strip_prefix(canonical).ok())
                .map(|below| root.join(below))
                .collect();
            let _ = context.foreign_mounts.set(foreign);
        }
    }
    // Reading the file table is far faster than any walk, where the
    // volume allows it. On the walk's pool too: see `WALK_POOL`.
    #[cfg(windows)]
    {
        let progress = &context.progress;
        let read = pool.install(|| {
            crate::mft::scan(root, canonical, &context.options, progress)
        });
        if let Some(node) = read {
            let node = node?;
            // Cancelled after the reader's last check: the rescan that
            // asked is waiting, and this tree is not wanted.
            if progress.is_cancelled() {
                return Err(crate::mft::cancelled());
            }
            progress.finalizing.store(true, Ordering::Relaxed);
            let node = finish_tree(node, canonical, context, pool)?;
            // The reader counted every file on the volume; the tree may
            // hold fewer.
            let root = node.root();
            progress.settle(root.files, u64::from(root.dirs), root.bytes);
            return Ok(node);
        }
        // The reader gave up, or never started: the walk counts from nothing.
        progress.settle(0, 0, 0);
        // Asking once instead of per directory; see `walk_volume` for
        // when a walk that does not follow links cannot leave the volume.
        // Only on a resolved root: a mapped share's letter kept as typed
        // looks like a local drive.
        if !context.options.follow_links
            && let Some(resolved) = &resolved
            && let Some(serial) = crate::windows::walk_volume(resolved)
        {
            let _ = context.volume.set(serial);
        }
    }
    if context.options.follow_links
        && let Some(key) = identity_of(root, &root_meta)
    {
        lock(&context.visited_dirs).insert(key);
    }

    let context: &WalkContext = context;
    // Building ends with parallel relayout too. Keep it on the selected
    // pool so fixed budgets and isolation from the UI cover that phase.
    let tree = pool.install(|| {
        Tree::try_build_with_spill(context.options.spill.clone(), |builder| {
            let sink = Sink {
                builder,
                root: Mutex::new(None),
            };
            walk_tree(root, context, pool, &sink)?;
            // Free walk-only sets before `Tree::finish` runs `relayout`,
            // `aggregate_deduped`, and `sharing::refresh`.
            *lock(&context.visited_dirs) = FxHashSet::default();
            #[cfg(target_os = "macos")]
            context.clone_cache.clear();
            let node = lock(&sink.root).take();
            node.ok_or_else(|| {
                io::Error::other(format!("{} produced no tree", root.display()))
            })
        })
    })?;
    context.progress.finalizing.store(true, Ordering::Relaxed);
    finish_tree(tree, canonical, context, pool)
}

#[cfg(all(test, unix))]
pub(crate) mod leaf_work {
    use std::cell::Cell;
    thread_local! {
        static WORK: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }
    pub fn reset() {
        WORK.set((0, 0));
    }
    pub fn opened() {
        WORK.set((WORK.get().0 + 1, WORK.get().1));
    }
    pub fn entry() {
        WORK.set((WORK.get().0, WORK.get().1 + 1));
    }
    pub fn snapshot() -> (usize, usize) {
        WORK.get()
    }
}

/// Only selected leaves are retained, regardless of how many unselected
/// siblings share their parents. This cache never survives an operation.
struct LeafListings {
    wanted: FxHashMap<PathBuf, FxHashSet<PathBuf>>,
    parents: Mutex<FxHashMap<PathBuf, io::Result<ParentLeaves>>>,
}

type ParentLeaves = FxHashMap<PathBuf, io::Result<Leaf>>;

impl LeafListings {
    fn new(paths: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut wanted = FxHashMap::<PathBuf, FxHashSet<PathBuf>>::default();
        for path in paths {
            if let Some(parent) = path.parent() {
                wanted.entry(parent.to_path_buf()).or_default().insert(path);
            }
        }
        Self {
            wanted,
            parents: Mutex::default(),
        }
    }

    fn leaf(&self, path: &Path, context: &WalkContext) -> io::Result<Leaf> {
        let parent =
            path.parent().ok_or_else(|| io::Error::other("No parent"))?;
        let wanted = self
            .wanted
            .get(parent)
            .ok_or_else(|| io::Error::other("Unregistered selected leaf"))?;
        let mut parents = lock(&self.parents);
        let listed = parents
            .entry(parent.to_path_buf())
            .or_insert_with(|| selected_leaves(parent, wanted, context));
        let result = match listed {
            Ok(leaves) => leaves.get(path).map_or_else(
                || {
                    Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "Selected entry disappeared",
                    ))
                },
                copy_leaf,
            ),
            Err(error) => Err(copy_error(error)),
        };
        drop(parents);
        result
    }
}

fn copy_error(error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), error.to_string())
}

fn copy_leaf(leaf: &io::Result<Leaf>) -> io::Result<Leaf> {
    leaf.as_ref().cloned().map_err(copy_error)
}

/// Read metadata through the walk's normal listing/classifier, once per
/// parent. Alias spellings need at most one more pass, indexed by identity.
fn selected_leaves(
    parent: &Path,
    wanted: &FxHashSet<PathBuf>,
    context: &WalkContext,
) -> io::Result<ParentLeaves> {
    let mut leaves = ParentLeaves::default();
    for entry in leaf_listing(parent, context)? {
        let mut entry = entry?;
        let path = entry.entry_path(parent);
        if wanted.contains(&path) {
            leaves.insert(path, selected_leaf(parent, &mut entry, context));
        }
    }
    let aliases: FxHashMap<_, _> = wanted
        .iter()
        .filter(|path| !leaves.contains_key(*path))
        .filter_map(|path| leaf_key(path).map(|key| (path, key)))
        .collect();
    if !aliases.is_empty() {
        let keys: FxHashSet<_> = aliases.values().collect();
        let mut found = FxHashMap::default();
        for entry in leaf_listing(parent, context)? {
            let mut entry = entry?;
            let Some(key) = leaf_key(&entry.entry_path(parent)) else {
                continue;
            };
            if keys.contains(&key) && !found.contains_key(&key) {
                found.insert(key, selected_leaf(parent, &mut entry, context));
                if found.len() == keys.len() {
                    break;
                }
            }
        }
        for (path, key) in aliases {
            if let Some(leaf) = found.get(&key) {
                leaves.insert(path.clone(), copy_leaf(leaf));
            }
        }
    }
    Ok(leaves)
}

fn leaf_listing(
    parent: &Path,
    context: &WalkContext,
) -> io::Result<impl Iterator<Item = io::Result<impl Listed>>> {
    let clones =
        context.options.apfs_clone_metadata && !context.options.apparent_size;
    #[cfg(all(test, unix))]
    leaf_work::opened();
    Ok(
        list(parent, None, clones, ClonePolicy::FlagsBulk, false)?.inspect(
            |_| {
                #[cfg(all(test, unix))]
                leaf_work::entry();
            },
        ),
    )
}

fn selected_leaf(
    parent: &Path,
    entry: &mut impl Listed,
    context: &WalkContext,
) -> io::Result<Leaf> {
    let mut dir = parent.to_path_buf();
    #[cfg(target_os = "macos")]
    let dir_fd = None;
    #[cfg(not(target_os = "macos"))]
    let dir_fd = ();
    match context.classify(&mut dir, entry, dir_fd, false) {
        Classified::Entry(leaf) => Ok(leaf),
        _ => Err(io::Error::other("Cannot measure selected entry")),
    }
}

/// Raw cached leaves acquire their hardlink charge only when accepted.
/// A refused target must never consume an identity from a later target.
fn scan_entry(
    path: &Path,
    context: &WalkContext,
    pool: &rayon::ThreadPool,
) -> io::Result<Tree> {
    let listings = context
        .leaves
        .as_ref()
        .ok_or_else(|| io::Error::other("Missing selected leaf listing"))?;
    let leaf = listings.leaf(path, context)?;
    let tree = Tree::build(|builder| {
        builder.leaf(
            &leaf.name,
            leaf.facts,
            leaf.allocation.as_deref().copied(),
        )
    });
    finish_tree(tree, path, context, pool)
}

#[cfg(unix)]
type LeafKey = (u64, u64);
#[cfg(not(unix))]
type LeafKey = PathBuf;

/// Alternate case/Unicode spellings name the same filesystem entry.
/// Never resolve a symlink's destination for this comparison.
#[cfg_attr(
    not(unix),
    allow(
        clippy::unnecessary_wraps,
        reason = "Unix identity lookup can fail; keep one cross-platform API"
    )
)]
fn leaf_key(path: &Path) -> Option<LeafKey> {
    #[cfg(unix)]
    {
        fs::symlink_metadata(path)
            .ok()
            .and_then(|meta| file_identity(&meta))
    }
    #[cfg(windows)]
    {
        Some(crate::windows::guard_key(path))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Some(path.to_path_buf())
    }
}

/// Walk from `root` on `pool`, leaving the finished root in `sink`.
fn walk_tree(
    root: &Path,
    context: &WalkContext,
    pool: &rayon::ThreadPool,
    sink: &Sink<'_>,
) -> io::Result<()> {
    let root_dir = Arc::new(PendingDir::new(
        root.to_path_buf(),
        file_name(root),
        None,
        0,
    ));
    pool.install(|| {
        let mut threads = context.options.threads.normalized();
        threads.max_threads =
            threads.max_threads.min(rayon::current_num_threads());
        context
            .progress
            .threads
            .store(threads.max_threads, Ordering::Relaxed);
        context
            .progress
            .threads_settled
            .store(true, Ordering::Relaxed);
        context
            .progress
            .thread_tuning_complete
            .store(!threads.adaptive, Ordering::Relaxed);
        if !threads.adaptive
            && threads.max_threads == rayon::current_num_threads()
        {
            // Pool-sized fixed scans need no admission lock or ready queue.
            // Workers walk locally in DFS order and only spawn surplus
            // subdirectories when in-flight tasks fall below the target.
            let fixed = FixedScan {
                inflight: AtomicUsize::new(0),
                spawn_target: if threads.max_threads <= 1 {
                    1
                } else {
                    threads.max_threads * 4
                },
                #[cfg(target_os = "macos")]
                fd_budget: FdBudget::for_workers(threads.max_threads),
            };
            rayon::scope(|scope| {
                let _guard = InflightGuard::acquire(&fixed.inflight);
                dispatch_fixed(
                    scope,
                    Arc::clone(&root_dir),
                    context,
                    sink,
                    &fixed,
                );
            });
        } else {
            let admission =
                Arc::new(Admission::new(root_dir, threads.max_threads));
            // The controller owns no Rayon worker and is joined before finishing
            // the tree, where entry throughput no longer describes useful work.
            thread::scope(|controller| {
                let _controller = ControllerGuard::spawn(
                    controller,
                    threads,
                    Arc::clone(&admission),
                    Arc::clone(&context.progress),
                )?;
                rayon::scope(|scope| {
                    dispatch(
                        scope,
                        admission.start(),
                        context,
                        &admission,
                        sink,
                    );
                });
                Ok::<(), io::Error>(())
            })?;
        }
        Ok(())
    })
}

/// The walk's workers, and the file table reader's. Listing directories
/// contends in the file system, and past some number of threads more of
/// them only queue: on Windows a home directory of 3.4 million files
/// walked in 6.5 s on 16 threads and 8.1 s on all 24. That cap was
/// measured on one 24-thread NTFS laptop; another disk or CPU may want
/// another. macOS uses its measured heterogeneous-core budget. A pool of
/// its own on every platform all the same: work the UI hands the global
/// pool, such as
/// re-ranking a tree, must not queue behind a scan's blocking reads.
static WALK_POOL: LazyLock<rayon::ThreadPool> = LazyLock::new(|| {
    let threads = if cfg!(windows) {
        rayon::current_num_threads().min(16)
    } else {
        rayon::current_num_threads()
    };
    #[cfg(target_os = "macos")]
    let threads = crate::macos::walk_threads(threads);
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|index| format!("disktree-walk-{index}"))
        .build()
        .expect("a thread pool")
});

/// Shared I/O walk pool, kept separate from Rayon's global compute pool.
pub(crate) fn walk_pool() -> &'static rayon::ThreadPool {
    &WALK_POOL
}

/// Entries counted before the shared progress counters are touched. Every
/// worker adding to the same counters per entry keeps one cache line
/// bouncing between cores; per directory, or per this many entries in a
/// wide one so the meter still moves, is invisible to a reader.
const TALLY_EVERY: u64 = 1024;

/// What one directory's listing has found so far, for the progress meter.
#[derive(Default)]
struct Tally {
    files: u64,
    dirs: u64,
    bytes: u64,
}

impl Tally {
    const fn add(&mut self, node: &crate::tree::Facts) {
        if node.kind.is_dir() {
            // A subtree taken whole from an earlier scan.
            self.files += node.files;
            self.dirs += node.dirs as u64;
        } else {
            // A link counts as a file on the meter, as it always has,
            // though the tree does not count it.
            self.files += 1;
        }
        self.bytes += node.bytes;
    }

    fn add_built(&mut self, node: &Built<'_>, builder: &Builder) {
        let (is_dir, bytes, files, dirs) = node.summary_facts(builder);
        if is_dir {
            self.files += files;
            self.dirs += u64::from(dirs);
        } else {
            self.files += 1;
        }
        self.bytes += bytes;
    }

    fn flush(&mut self, progress: &ScanProgress, path: &Path) {
        progress.preview_add(path, self.bytes, self.files);
        progress.add(self.files, self.dirs, self.bytes);
        *self = Self::default();
    }

    fn flush_bucket(
        &mut self,
        progress: &ScanProgress,
        bucket: &PreviewBucket,
        path: &Path,
    ) {
        progress.preview_add_bucket(bucket, path, self.bytes, self.files);
        progress.add(self.files, self.dirs, self.bytes);
        *self = Self::default();
    }
}

/// Per-worker cap on cached ancestor directory descriptors on macOS.
/// Combined with the scan-wide [`FdBudget`] derived from `RLIMIT_NOFILE`,
/// concurrent workers cannot exhaust the process soft FD limit.
#[cfg(target_os = "macos")]
const MAX_OPEN_FDS: usize = 24;

/// Maximum directories batched in one top-level preview bucket before
/// flushing progress counters and the preview lock.
const TALLY_DIRS_EVERY: usize = 64;

/// Compute the scan-wide cached ancestor-FD cap from the soft `RLIMIT_NOFILE`.
/// Leaves headroom for the rest of the process (GPUI/Metal/MCP/spill/stdio)
/// plus two live descriptors per worker (active `ReadDir` + in-flight `openat`).
#[cfg(any(target_os = "macos", test))]
fn scan_fd_budget(soft_limit: Option<u64>, workers: usize) -> usize {
    const PROCESS_FD_HEADROOM: usize = 96;
    const MAX_TOTAL_CACHED_FDS: usize = 192;
    let limit = soft_limit
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(256);
    let reserved =
        PROCESS_FD_HEADROOM.saturating_add(workers.saturating_mul(2));
    limit.saturating_sub(reserved).min(MAX_TOTAL_CACHED_FDS)
}

#[cfg(target_os = "macos")]
struct FdBudget {
    open: AtomicUsize,
    limit: usize,
    exhausted: AtomicBool,
}

#[cfg(target_os = "macos")]
impl FdBudget {
    fn for_workers(workers: usize) -> Self {
        let soft =
            rustix::process::getrlimit(rustix::process::Resource::Nofile)
                .current;
        Self::with_limit(scan_fd_budget(soft, workers))
    }

    const fn with_limit(limit: usize) -> Self {
        Self {
            open: AtomicUsize::new(0),
            limit,
            exhausted: AtomicBool::new(false),
        }
    }

    fn try_reserve(&self) -> bool {
        if self.limit == 0 || self.exhausted.load(Ordering::Relaxed) {
            return false;
        }
        self.open
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < self.limit).then_some(current + 1)
            })
            .is_ok()
    }

    fn trip(&self) {
        self.exhausted.store(true, Ordering::Relaxed);
    }

    fn is_exhausted(&self) -> bool {
        self.exhausted.load(Ordering::Relaxed)
    }

    fn open_count(&self) -> usize {
        self.open.load(Ordering::Acquire)
    }

    /// Wait briefly for other workers to release cached ancestor descriptors
    /// after `trip()`, returning `true` once all cached FDs have drained.
    fn wait_for_drain(&self, max_wait: std::time::Duration) -> bool {
        if self.open_count() == 0 {
            return true;
        }
        let deadline = std::time::Instant::now() + max_wait;
        for spin in 0..8_u8 {
            if self.open_count() == 0 {
                return true;
            }
            if spin < 4 {
                thread::yield_now();
            } else if std::time::Instant::now() >= deadline {
                break;
            } else {
                thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        while self.open_count() > 0 && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(1));
        }
        self.open_count() == 0
    }
}

/// RAII wrapper for a cached ancestor directory descriptor counted against
/// [`FdBudget`], guaranteeing release even on early returns or panics.
#[cfg(target_os = "macos")]
struct CachedFd<'a> {
    fd: OwnedFd,
    budget: &'a FdBudget,
}

#[cfg(target_os = "macos")]
impl std::os::fd::AsFd for CachedFd<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

#[cfg(target_os = "macos")]
impl Drop for CachedFd<'_> {
    fn drop(&mut self) {
        self.budget.open.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Shared coordination state for a fixed-pool scan.
struct FixedScan {
    inflight: AtomicUsize,
    spawn_target: usize,
    #[cfg(target_os = "macos")]
    fd_budget: FdBudget,
}

#[cfg(target_os = "macos")]
type OpenedDir = Option<Result<OwnedFd, rustix::io::Errno>>;
#[cfg(not(target_os = "macos"))]
type OpenedDir = ();

struct InflightGuard<'a>(&'a AtomicUsize);

impl<'a> InflightGuard<'a> {
    fn acquire(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct LocalSubdir {
    name: Box<str>,
    exact_name: Option<Box<OsStr>>,
    followed: bool,
}

impl LocalSubdir {
    fn os_name(&self) -> &OsStr {
        self.exact_name
            .as_deref()
            .unwrap_or_else(|| OsStr::new(&*self.name))
    }
}

#[cfg(target_os = "macos")]
struct LocalFrame<'scope, 'h> {
    name: Box<str>,
    depth: usize,
    followed: bool,
    read_error: bool,
    child_clone_policy: ClonePolicy,
    packed_leaves: Option<PackedLeaves<'h>>,
    children: Vec<Built<'h>>,
    subdirs: Vec<LocalSubdir>,
    /// Present for `stack[0]` and any ancestor lazily promoted when a branch
    /// spawns work onto Rayon. Its `pending` count retains `+1` for this
    /// local worker until the frame is popped.
    pending: Option<Arc<PendingDir<'h>>>,
    fd: Option<CachedFd<'scope>>,
}

#[cfg(not(target_os = "macos"))]
struct LocalFrame<'scope, 'h> {
    name: Box<str>,
    depth: usize,
    followed: bool,
    read_error: bool,
    child_clone_policy: ClonePolicy,
    packed_leaves: Option<PackedLeaves<'h>>,
    children: Vec<Built<'h>>,
    subdirs: Vec<LocalSubdir>,
    pending: Option<Arc<PendingDir<'h>>>,
    _scope: std::marker::PhantomData<&'scope ()>,
}

struct LocalWalk<'scope, 'h> {
    cur_path: PathBuf,
    bucket: PreviewBucket,
    tally: Tally,
    batched_dirs: usize,
    found_buf: Vec<Leaf>,
    stack: Vec<LocalFrame<'scope, 'h>>,
    /// Number of bottom stack frames already promoted to `PendingDir`
    /// (`stack[0]` is always promoted). Keeps `promote_stack` O(1) amortized
    /// instead of rescanning from index 1 on every spawn.
    promoted_len: usize,
    #[cfg(target_os = "macos")]
    open_fds: usize,
    fixed: &'scope FixedScan,
    context: &'scope WalkContext,
    sink: &'scope Sink<'h>,
}

impl<'scope, 'h: 'scope> LocalWalk<'scope, 'h> {
    fn flush_tally(&mut self) {
        self.tally.flush_bucket(
            &self.context.progress,
            &self.bucket,
            &self.cur_path,
        );
        self.batched_dirs = 0;
    }

    #[cfg(target_os = "macos")]
    fn close_stack_fds(&mut self) {
        for frame in &mut self.stack {
            if frame.fd.take().is_some() {
                self.open_fds -= 1;
                if self.open_fds == 0 {
                    break;
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn release_if_exhausted(&mut self) {
        if self.open_fds > 0 && self.fixed.fd_budget.is_exhausted() {
            self.close_stack_fds();
        }
    }

    #[cfg(target_os = "macos")]
    fn open_listing(
        &mut self,
        clones: bool,
        clone_policy: ClonePolicy,
        listed_dirs: bool,
        opened_fd: OpenedDir,
    ) -> io::Result<crate::macos::ReadDir> {
        match opened_fd {
            Some(Ok(fd)) => Ok(list_from_fd(
                &self.cur_path,
                fd,
                clones,
                clone_policy,
                listed_dirs,
            )),
            Some(Err(errno)) => Err(io::Error::from(errno)),
            None => {
                let result = list(
                    &self.cur_path,
                    self.context.volume.get().copied(),
                    clones,
                    clone_policy,
                    listed_dirs,
                );
                match result {
                    Err(err)
                        if err.raw_os_error().is_some_and(|code| {
                            code == rustix::io::Errno::MFILE.raw_os_error()
                                || code
                                    == rustix::io::Errno::NFILE.raw_os_error()
                        }) =>
                    {
                        let had_cached = self.open_fds > 0
                            || self.fixed.fd_budget.open_count() > 0;
                        self.fixed.fd_budget.trip();
                        self.close_stack_fds();
                        if !had_cached {
                            return Err(err);
                        }
                        self.fixed.fd_budget.wait_for_drain(
                            std::time::Duration::from_millis(25),
                        );
                        list(
                            &self.cur_path,
                            self.context.volume.get().copied(),
                            clones,
                            clone_policy,
                            listed_dirs,
                        )
                    }
                    other => other,
                }
            }
        }
    }

    #[cfg(windows)]
    fn open_listing(
        &self,
        clones: bool,
        clone_policy: ClonePolicy,
        listed_dirs: bool,
        _opened_fd: OpenedDir,
    ) -> io::Result<crate::windows::ReadDir> {
        list(
            &self.cur_path,
            self.context.volume.get().copied(),
            clones,
            clone_policy,
            listed_dirs,
        )
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn open_listing(
        &self,
        clones: bool,
        clone_policy: ClonePolicy,
        listed_dirs: bool,
        _opened_fd: OpenedDir,
    ) -> io::Result<impl Iterator<Item = io::Result<Named>> + use<>> {
        list(
            &self.cur_path,
            self.context.volume.get().copied(),
            clones,
            clone_policy,
            listed_dirs,
        )
    }

    fn list_dir(
        &mut self,
        name: Box<str>,
        depth: usize,
        followed: bool,
        clone_policy: ClonePolicy,
        pending: Option<Arc<PendingDir<'h>>>,
        opened_fd: OpenedDir,
    ) -> LocalFrame<'scope, 'h> {
        let mut subdirs = Vec::new();
        let mut leaves = Vec::new();
        let mut read_error = false;
        self.found_buf.clear();

        let clones = self.context.options.apfs_clone_metadata
            && !self.context.options.apparent_size;
        let listed_dirs = self.context.options.one_filesystem
            && self.context.foreign_mounts.get().is_some();
        let descend = self
            .context
            .options
            .max_depth
            .is_none_or(|max_depth| depth < max_depth);

        #[cfg(target_os = "macos")]
        self.release_if_exhausted();

        #[cfg(target_os = "macos")]
        let mut keep_fd = None;

        match self.open_listing(clones, clone_policy, listed_dirs, opened_fd) {
            Ok(mut entries) => {
                #[cfg_attr(
                    not(target_os = "macos"),
                    allow(
                        clippy::while_let_on_iterator,
                        reason = "macOS borrows entries.dir_fd() inside the loop and takes entries.into_fd() after"
                    )
                )]
                while let Some(entry) = entries.next() {
                    if self.context.cancelled() {
                        break;
                    }
                    match entry {
                        Ok(mut entry) => {
                            #[cfg(target_os = "macos")]
                            let dir_fd = Some(entries.dir_fd());
                            #[cfg(not(target_os = "macos"))]
                            let dir_fd = ();
                            match self.context.classify(
                                &mut self.cur_path,
                                &mut entry,
                                dir_fd,
                                descend,
                            ) {
                                Classified::Subdirectory {
                                    name,
                                    exact_name,
                                    followed,
                                } => {
                                    self.tally.dirs += 1;
                                    if descend {
                                        subdirs.push(LocalSubdir {
                                            name,
                                            exact_name,
                                            followed,
                                        });
                                    }
                                }
                                Classified::Entry(leaf) => {
                                    self.tally.add(&leaf.facts);
                                    self.found_buf.push(leaf);
                                }
                                Classified::Known(name) => {
                                    let known =
                                        self.context.known.as_ref().expect(
                                            "only a known path is reused",
                                        );
                                    let node = self
                                        .sink
                                        .builder
                                        .copy_named(known.tree.root(), &name);
                                    self.tally
                                        .add_built(&node, self.sink.builder);
                                    leaves.push(node);
                                }
                                Classified::Skipped => {}
                                Classified::Unreadable => {
                                    read_error = true;
                                }
                            }
                            if self.tally.files + self.tally.dirs >= TALLY_EVERY
                            {
                                self.flush_tally();
                                #[cfg(target_os = "macos")]
                                self.release_if_exhausted();
                            }
                        }
                        Err(error) => {
                            self.context
                                .progress
                                .record_error(&self.cur_path, &error);
                            read_error = true;
                        }
                    }
                }
                #[cfg(target_os = "macos")]
                if !self.context.cancelled()
                    && self.open_fds < MAX_OPEN_FDS
                    && subdirs.iter().any(|sub| !sub.followed)
                    && self.fixed.fd_budget.try_reserve()
                {
                    keep_fd = Some(CachedFd {
                        fd: entries.into_fd(),
                        budget: &self.fixed.fd_budget,
                    });
                    self.open_fds += 1;
                }
            }
            Err(error) => {
                self.context.progress.record_error(&self.cur_path, &error);
                read_error = true;
            }
        }

        let child_clone_policy = if !clones || always_flags() {
            ClonePolicy::Flags
        } else {
            subdirectory_clone_policy(clone_policy, &self.found_buf)
        };
        let packed_leaves = (!self.found_buf.is_empty()).then(|| {
            self.found_buf.sort_unstable_by(|left, right| {
                right
                    .facts
                    .bytes
                    .cmp(&left.facts.bytes)
                    .then_with(|| left.name.cmp(&right.name))
            });
            self.sink
                .builder
                .pack_leaves_sorted(self.found_buf.iter().map(|leaf| {
                    (&*leaf.name, leaf.facts, leaf.allocation.as_deref())
                }))
        });
        if self.found_buf.capacity() > 4096 {
            self.found_buf = Vec::new();
        } else {
            self.found_buf.clear();
        }

        LocalFrame {
            name,
            depth,
            followed,
            read_error,
            child_clone_policy,
            packed_leaves,
            children: leaves,
            subdirs,
            pending,
            #[cfg(target_os = "macos")]
            fd: keep_fd,
            #[cfg(not(target_os = "macos"))]
            _scope: std::marker::PhantomData,
        }
    }

    fn promote_stack(&mut self) {
        let start = self.promoted_len.max(1);
        for idx in start..self.stack.len() {
            #[cfg(test)]
            self.context
                .progress
                .promote_scans
                .fetch_add(1, Ordering::Relaxed);
            if self.stack[idx].pending.is_some() {
                continue;
            }
            let parent_pd = Arc::clone(
                self.stack[idx - 1]
                    .pending
                    .as_ref()
                    .expect("ancestor frames are always promoted first"),
            );
            parent_pd.pending.fetch_add(1, Ordering::AcqRel);
            let name = std::mem::take(&mut self.stack[idx].name);
            let mut pd = PendingDir::new(
                PathBuf::new(),
                name,
                Some(parent_pd),
                self.stack[idx].depth,
            );
            pd.followed = self.stack[idx].followed;
            pd.read_error
                .store(self.stack[idx].read_error, Ordering::Relaxed);
            self.stack[idx].pending = Some(Arc::new(pd));
        }
        self.promoted_len = self.stack.len();
    }

    fn spawn_surplus(&mut self, scope: &Scope<'scope>) {
        let top_idx = self.stack.len() - 1;
        let fixed = self.fixed;
        if self.stack[top_idx].subdirs.len() <= 1
            || fixed.inflight.load(Ordering::Relaxed) >= fixed.spawn_target
        {
            return;
        }
        self.promote_stack();
        let parent_pd = Arc::clone(
            self.stack[top_idx]
                .pending
                .as_ref()
                .expect("stack top was just promoted"),
        );
        let child_depth = self.stack[top_idx].depth + 1;
        let child_clone_policy = self.stack[top_idx].child_clone_policy;
        let context = self.context;
        let sink = self.sink;
        while self.stack[top_idx].subdirs.len() > 1
            && fixed.inflight.load(Ordering::Relaxed) < fixed.spawn_target
        {
            if context.cancelled() {
                break;
            }
            let subdir =
                self.stack[top_idx].subdirs.pop().expect("len > 1 checked");
            let child_path = self.cur_path.join(subdir.os_name());
            parent_pd.pending.fetch_add(1, Ordering::AcqRel);
            let mut child_pd = PendingDir::new(
                child_path,
                subdir.name,
                Some(Arc::clone(&parent_pd)),
                child_depth,
            );
            child_pd.followed = subdir.followed;
            child_pd.clone_policy = child_clone_policy;
            let child_pd = Arc::new(child_pd);
            let guard = InflightGuard::acquire(&fixed.inflight);
            scope.spawn(move |scope| {
                let _guard = guard;
                dispatch_fixed(scope, child_pd, context, sink, fixed);
            });
        }
    }

    fn pop_frame(&mut self, root_depth: usize) {
        #[cfg(target_os = "macos")]
        let mut frame = self.stack.pop().expect("non-empty stack");
        #[cfg(not(target_os = "macos"))]
        let frame = self.stack.pop().expect("non-empty stack");
        self.promoted_len = self.promoted_len.min(self.stack.len());
        #[cfg(target_os = "macos")]
        if frame.fd.take().is_some() {
            self.open_fds -= 1;
        }
        if frame.depth == 1 && root_depth == 0 {
            if self.batched_dirs > 0
                || self.tally.files > 0
                || self.tally.dirs > 0
                || self.tally.bytes > 0
            {
                self.flush_tally();
            }
            self.bucket = if self.context.progress.preview_root.get().is_some()
            {
                PreviewBucket::Root
            } else {
                PreviewBucket::Off
            };
        }
        if let Some(pd) = frame.pending {
            if frame.read_error {
                pd.read_error.store(true, Ordering::Relaxed);
            }
            if frame.packed_leaves.is_some() || !frame.children.is_empty() {
                let mut partial = lock(&pd.partial);
                if frame.packed_leaves.is_some() {
                    partial.packed_leaves = frame.packed_leaves;
                }
                partial.children.extend(frame.children);
            }
            signal_done(&pd, self.sink);
        } else {
            let completed = CompletedDir {
                partial: Partial {
                    name: frame.name,
                    packed_leaves: frame.packed_leaves,
                    children: frame.children,
                },
                read_error: frame.read_error,
                followed: frame.followed,
            };
            let node = completed.build(self.sink.builder);
            self.stack
                .last_mut()
                .expect("unpromoted frame always has a parent")
                .children
                .push(node);
        }
        if !self.stack.is_empty() {
            self.cur_path.pop();
        }
    }

    fn descend_next(&mut self, root_depth: usize) {
        let top_idx = self.stack.len() - 1;
        let subdir = self.stack[top_idx]
            .subdirs
            .pop()
            .expect("non-empty subdirs checked");
        let child_depth = self.stack[top_idx].depth + 1;
        let child_clone_policy = self.stack[top_idx].child_clone_policy;

        // Open relative to parent fd on macOS; release parent fd immediately
        // when popping its last remaining child (tail-fd-close).
        #[cfg(target_os = "macos")]
        let opened_fd = if subdir.followed {
            if self.stack[top_idx].subdirs.is_empty()
                && self.stack[top_idx].fd.take().is_some()
            {
                self.open_fds -= 1;
            }
            None
        } else {
            let is_last = self.stack[top_idx].subdirs.is_empty();
            let result = if is_last {
                if let Some(parent_fd) = self.stack[top_idx].fd.take() {
                    self.open_fds -= 1;
                    Some(open_child_directory(
                        parent_fd.as_fd(),
                        subdir.os_name(),
                    ))
                } else {
                    None
                }
            } else {
                self.stack[top_idx].fd.as_ref().map(|parent_fd| {
                    open_child_directory(parent_fd.as_fd(), subdir.os_name())
                })
            };
            match result {
                Some(Err(
                    rustix::io::Errno::MFILE | rustix::io::Errno::NFILE,
                )) => {
                    self.fixed.fd_budget.trip();
                    self.close_stack_fds();
                    None
                }
                other => other,
            }
        };
        #[cfg(not(target_os = "macos"))]
        let opened_fd = ();

        self.cur_path.push(subdir.os_name());
        if child_depth == 1 && root_depth == 0 {
            self.bucket = if self.context.progress.preview_root.get().is_some()
            {
                PreviewBucket::Top(subdir.name.to_string())
            } else {
                PreviewBucket::Off
            };
        }

        let child_frame = self.list_dir(
            subdir.name,
            child_depth,
            subdir.followed,
            child_clone_policy,
            None,
            opened_fd,
        );
        self.batched_dirs += 1;
        if self.batched_dirs >= TALLY_DIRS_EVERY
            || self.tally.files + self.tally.dirs >= TALLY_EVERY
        {
            self.flush_tally();
        }
        self.stack.push(child_frame);
    }
}

/// Walk a subtree locally with an explicit heap stack (O(1) Rust call stack),
/// lazily promoting frames to `PendingDir` and spawning surplus subdirectories
/// only when in-flight tasks fall below `spawn_target`.
fn dispatch_fixed<'scope, 'h: 'scope>(
    scope: &Scope<'scope>,
    task_root: Arc<PendingDir<'h>>,
    context: &'scope WalkContext,
    sink: &'scope Sink<'h>,
    fixed: &'scope FixedScan,
) {
    if context.cancelled() {
        signal_done(&task_root, sink);
        return;
    }

    let cur_path = task_root.path.clone();
    let bucket = context.progress.preview_bucket(&cur_path);
    let root_depth = task_root.depth;
    let root_followed = task_root.followed;
    let root_clone_policy = task_root.clone_policy;

    let mut local = LocalWalk {
        cur_path,
        bucket,
        tally: Tally::default(),
        batched_dirs: 0,
        found_buf: Vec::new(),
        stack: Vec::with_capacity(16),
        promoted_len: 1,
        #[cfg(target_os = "macos")]
        open_fds: 0,
        fixed,
        context,
        sink,
    };

    #[cfg(target_os = "macos")]
    let opened = None;
    #[cfg(not(target_os = "macos"))]
    let opened = ();
    let root_frame = local.list_dir(
        Box::default(),
        root_depth,
        root_followed,
        root_clone_policy,
        Some(task_root),
        opened,
    );
    local.batched_dirs += 1;
    if root_depth == 0 {
        // Flush depth-0 ("Files in root") before descending into top-level
        // subdirectories so each child bucket starts clean.
        local.flush_tally();
    }
    local.stack.push(root_frame);

    while let Some(top_idx) = local.stack.len().checked_sub(1) {
        #[cfg(target_os = "macos")]
        if local.open_fds > 0 && fixed.fd_budget.is_exhausted() {
            local.close_stack_fds();
        }
        if context.cancelled() || local.stack[top_idx].subdirs.is_empty() {
            local.pop_frame(root_depth);
            continue;
        }
        local.spawn_surplus(scope);
        if context.cancelled() {
            continue;
        }
        local.descend_next(root_depth);
    }

    if local.batched_dirs > 0
        || local.tally.files > 0
        || local.tally.dirs > 0
        || local.tally.bytes > 0
    {
        local.flush_tally();
    }
}

/// Read one directory, spawn a task per subdirectory, then report completion.
///
/// Flat tasks inside the scope: the worker stack never grows with tree depth.
fn dispatch<'scope, 'h: 'scope>(
    scope: &Scope<'scope>,
    jobs: Vec<Arc<PendingDir<'h>>>,
    context: &'scope WalkContext,
    admission: &Arc<Admission<Arc<PendingDir<'h>>>>,
    sink: &'scope Sink<'h>,
) {
    for dir in jobs {
        let admission = Arc::clone(admission);
        scope.spawn(move |scope| {
            let mut next = Some(dir);
            while let Some(dir) = next.take() {
                let children = walk(&dir, context, sink);
                let mut jobs = admission.complete(children);
                // Continue locally into one ready descendant; only surplus
                // jobs are offered to other workers. A running directory is
                // never split, and a retirement returns from this loop.
                next = jobs.pop();
                dispatch(scope, jobs, context, &admission, sink);
            }
        });
    }
}

fn walk<'h>(
    dir: &Arc<PendingDir<'h>>,
    context: &WalkContext,
    sink: &Sink<'h>,
) -> Vec<Arc<PendingDir<'h>>> {
    if context.cancelled() {
        // Queued jobs still own a pending token even when no I/O is needed.
        signal_done(dir, sink);
        return Vec::new();
    }
    let mut subdirs: Vec<PendingDir<'h>> = Vec::new();
    // Gathered first and added to the tree under one lock: every worker
    // appends to the same buffers.
    let mut found: Vec<Leaf> = Vec::new();
    let mut leaves: Vec<Built<'h>> = Vec::new();
    let mut tally = Tally::default();
    let mut dir_path = dir.path.clone();

    let clones =
        context.options.apfs_clone_metadata && !context.options.apparent_size;
    // A depth-limited scan still measures the directory's direct files.
    let descend = context
        .options
        .max_depth
        .is_none_or(|max_depth| dir.depth < max_depth);
    match list(
        &dir_path,
        context.volume.get().copied(),
        clones,
        dir.clone_policy,
        // The bulk listing describes the covered directory at a mount.
        // With boundaries checked by path, no mounted root reaches the
        // directory metadata checks and ordinary entries need no stat.
        context.options.one_filesystem
            && context.foreign_mounts.get().is_some(),
    ) {
        Ok(mut entries) =>
        {
            #[cfg_attr(
                not(target_os = "macos"),
                allow(
                    clippy::while_let_on_iterator,
                    reason = "macOS borrows entries.dir_fd() inside the loop"
                )
            )]
            while let Some(entry) = entries.next() {
                if context.cancelled() {
                    break;
                }
                match entry {
                    Ok(mut entry) => {
                        #[cfg(target_os = "macos")]
                        let dir_fd = Some(entries.dir_fd());
                        #[cfg(not(target_os = "macos"))]
                        let dir_fd = ();
                        match context.classify(
                            &mut dir_path,
                            &mut entry,
                            dir_fd,
                            descend,
                        ) {
                            Classified::Subdirectory {
                                name,
                                exact_name,
                                followed,
                            } => {
                                tally.dirs += 1;
                                let path = match exact_name.as_deref() {
                                    Some(raw) => dir_path.join(raw),
                                    None => dir_path.join(&*name),
                                };
                                let mut child = PendingDir::new(
                                    path,
                                    name,
                                    Some(Arc::clone(dir)),
                                    dir.depth + 1,
                                );
                                child.followed = followed;
                                subdirs.push(child);
                            }
                            Classified::Entry(leaf) => {
                                tally.add(&leaf.facts);
                                found.push(leaf);
                            }
                            Classified::Known(name) => {
                                let known = context
                                    .known
                                    .as_ref()
                                    .expect("only a known path is reused");
                                let node = sink
                                    .builder
                                    .copy_named(known.tree.root(), &name);
                                tally.add_built(&node, sink.builder);
                                leaves.push(node);
                            }
                            Classified::Skipped => {}
                            Classified::Unreadable => {
                                dir.read_error.store(true, Ordering::Relaxed);
                            }
                        }
                        if tally.files + tally.dirs >= TALLY_EVERY {
                            tally.flush(&context.progress, &dir_path);
                        }
                    }
                    Err(error) => {
                        context.progress.record_error(&dir_path, &error);
                        dir.read_error.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
        Err(error) => {
            context.progress.record_error(&dir_path, &error);
            dir.read_error.store(true, Ordering::Relaxed);
        }
    }
    tally.flush(&context.progress, &dir_path);
    let clone_policy = if !clones || always_flags() {
        ClonePolicy::Flags
    } else {
        subdirectory_clone_policy(dir.clone_policy, &found)
    };

    // Sort direct leaves in place by `(Metric::Bytes desc, name asc)` and pack
    // them straight into the tree's 4 MiB leaf chunks before publishing child
    // tasks, so pending directories retain only an 8-byte handle and packing
    // needs zero per-directory heap allocations.
    let packed =
        (!found.is_empty()).then(|| {
            found.sort_unstable_by(|left, right| {
                right
                    .facts
                    .bytes
                    .cmp(&left.facts.bytes)
                    .then_with(|| left.name.cmp(&right.name))
            });
            sink.builder.pack_leaves_sorted(found.iter().map(|leaf| {
                (&*leaf.name, leaf.facts, leaf.allocation.as_deref())
            }))
        });
    drop(found);
    let spawned = if descend { subdirs.len() } else { 0 };
    {
        let mut partial = lock(&dir.partial);
        partial.packed_leaves = packed;
        partial.children.reserve_exact(leaves.len() + spawned);
        partial.children.extend(leaves);
    }
    let mut children = Vec::new();
    if descend {
        for mut subdir in subdirs {
            if context.cancelled() {
                break;
            }
            dir.pending.fetch_add(1, Ordering::AcqRel);
            subdir.clone_policy = clone_policy;
            children.push(Arc::new(subdir));
        }
    }

    signal_done(dir, sink);
    children
}

/// Every listing asks for sharing flags while this is set, as before
/// listings could leave them out: what tests compare the listing policy
/// against. Only the cost differs, so other tests may run beside it.
#[cfg(test)]
pub(crate) static ALWAYS_FLAGS: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
fn always_flags() -> bool {
    ALWAYS_FLAGS.load(Ordering::Relaxed)
}

#[cfg(not(test))]
const fn always_flags() -> bool {
    false
}

/// Choose the APFS clone listing policy for subdirectories from the parent's
/// direct files:
///
/// - No files: inherit `own`.
/// - No clones (plain directory): [`ClonePolicy::Flags`] (`EXT_FLAGS` only,
///   avoiding `REFCNT`/`DATAALLOCSIZE` overhead on non-cloned files).
/// - Clone-heavy (`clones > 2 * plain`) AND mostly cache hits
///   (`hits >= 2 * misses`, e.g., repeated worktrees whose groups were already
///   seeded): [`ClonePolicy::Ids`] (skips `EXT_FLAGS` and resolves hits with
///   zero follow-up syscalls).
/// - Otherwise (cold/unseen or partial clones): [`ClonePolicy::FlagsBulk`]
///   (`EXT_FLAGS | REFCNT | DATAALLOCSIZE`, resolving full clones in zero
///   follow-up syscalls and seeding `clone_cache`).
fn subdirectory_clone_policy(own: ClonePolicy, found: &[Leaf]) -> ClonePolicy {
    let (mut hits, mut misses, mut plain) = (0_usize, 0_usize, 0_usize);
    for leaf in found
        .iter()
        .filter(|leaf| leaf.facts.kind == NodeKind::File)
    {
        if leaf
            .allocation
            .as_ref()
            .is_some_and(|allocation| allocation.clone.is_some())
        {
            if leaf.clone_cached {
                hits += 1;
            } else {
                misses += 1;
            }
        } else {
            plain += 1;
        }
    }
    let clones = hits + misses;
    if clones + plain == 0 {
        return own;
    }
    if clones == 0 {
        return ClonePolicy::Flags;
    }
    if clones > 2 * plain && hits >= 2 * misses {
        ClonePolicy::Ids
    } else {
        ClonePolicy::FlagsBulk
    }
}

/// Report that one task for `dir` is done: either its own scan, or one of its
/// children. The last one to report builds the node and bubbles up.
///
/// This is the whole reason for the `+1` sentinel: a directory is only built
/// once its own scan *and* every subdirectory task has finished, no matter
/// which of them lands last.
fn signal_done<'h>(dir: &Arc<PendingDir<'h>>, sink: &Sink<'h>) {
    let Some(completed) = dir.finish_task() else {
        return;
    };
    let node = completed.build(sink.builder);
    let Some(parent) = &dir.parent else {
        *lock(&sink.root) = Some(node);
        return;
    };
    lock(&parent.partial).children.push(node);
    signal_done(parent, sink);
}

/// Charge a hardlinked file once, derive every aggregate from the result,
/// then classify. On the walk's pool: the UI's own work on the global pool
/// must not queue behind a scan finishing.
fn finish_tree(
    mut tree: Tree,
    root: &Path,
    context: &WalkContext,
    pool: &rayon::ThreadPool,
) -> io::Result<Tree> {
    if context.require_complete && pool.install(|| tree.any_read_error()) {
        return Err(io::Error::other(
            "Cannot enforce removal limit: part of the selection is unreadable",
        ));
    }
    pool.install(|| {
        if context.options.dedup_hardlinks {
            aggregate_deduped(
                &mut tree,
                context.options.metric,
                &context.accounted,
            );
            // Release hardlink dedup hash tables before classification and
            // Stage 2 sealing when not shared with a multi-root `Session`.
            if Arc::strong_count(&context.accounted) == 1 {
                context.accounted.clear();
            }
        } else {
            aggregate(&mut tree, context.options.metric);
        }
        crate::classify::classify_at(
            &mut tree,
            root,
            crate::path_style::PathStyle::Native,
        );
        tree.seal_cold_buffers();
    });
    Ok(tree)
}

/// A leaf. Its identity is kept only when `track` says the walk could meet
/// the same file again: a hardlink de-duplication set of every file on a
/// disk is millions of entries, nearly all for files with one name.
fn leaf_node(
    name: Box<str>,
    kind: NodeKind,
    facts: Facts,
    track: bool,
) -> Leaf {
    let mut node = crate::tree::Facts::entry(kind, facts.size);
    if track {
        node.inode = facts
            .identity
            .and_then(|(device, file)| Some((device, NonZeroU64::new(file)?)));
    }
    node.modified = facts.modified;
    let allocation = (facts.clone_info.is_some()
        || facts.links > 1
        || facts.followed
        || (track && cfg!(unix)))
    .then(|| {
        Box::new(crate::sharing::Allocation {
            bytes: facts.size,
            identity: facts.identity,
            links: facts.links,
            followed: facts.followed,
            clone: facts.clone_info,
        })
    });
    Leaf {
        name,
        facts: node,
        allocation,
        clone_cached: facts.clone_cached,
    }
}

/// A leaf as the listing found it, before it goes into the tree.
#[derive(Clone)]
struct Leaf {
    name: Box<str>,
    facts: crate::tree::Facts,
    allocation: Option<Box<crate::sharing::Allocation>>,
    clone_cached: bool,
}

/// Last write time in Unix seconds, from the metadata the walk already has:
/// age costs no extra system call.
pub(crate) fn modified_seconds(meta: &Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

pub(crate) fn measure(meta: &Metadata, apparent_size: bool) -> u64 {
    if apparent_size {
        meta.len()
    } else {
        allocated_bytes(meta).unwrap_or(meta.len())
    }
}

/// Allocated bytes, `st_blocks * 512`: sparse files spend less than they claim,
/// and this is the number that matches `du`.
///
/// Returns `Option` because only Unix reports allocated blocks; elsewhere the
/// caller falls back to the apparent length.
#[allow(
    clippy::unnecessary_wraps,
    reason = "the Option is the non-Unix answer, where the caller falls back"
)]
#[cfg(unix)]
fn allocated_bytes(meta: &Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    Some(meta.blocks().saturating_mul(512))
}

#[cfg(not(unix))]
const fn allocated_bytes(_meta: &Metadata) -> Option<u64> {
    None
}

/// Whether a directory's contents are only in the cloud: an iCloud Drive or
/// File Provider folder macOS has evicted. Listing one makes macOS fetch its
/// entries from the server, so a disk scan must not; the folder holds no
/// local blocks, so skipping it loses nothing a scan measures.
///
/// A `stat` or `lstat` carries the flag without touching the contents.
#[cfg(target_os = "macos")]
fn is_dataless(meta: &Metadata) -> bool {
    use std::os::macos::fs::MetadataExt as _;
    // `SF_DATALESS` from <sys/stat.h>; the libc crate does not name it.
    const SF_DATALESS: u32 = 0x4000_0000;
    meta.st_flags() & SF_DATALESS != 0
}

#[cfg(not(target_os = "macos"))]
const fn is_dataless(_meta: &Metadata) -> bool {
    false
}

/// Whether the file has more than one name, so the walk can count it twice.
#[cfg(unix)]
fn shares_inode(meta: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    meta.nlink() > 1
}

#[cfg(not(unix))]
const fn shares_inode(_meta: &Metadata) -> bool {
    false
}

#[cfg(unix)]
fn device_of(meta: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    meta.dev()
}

#[cfg(not(unix))]
const fn device_of(_meta: &Metadata) -> u64 {
    0
}

/// `(device, inode)`, or `None` where the platform does not expose them.
/// Hardlink de-duplication and symlink loop detection both depend on this, so
/// they are simply unavailable rather than silently wrong elsewhere. Windows
/// has no file id in `Metadata` on stable Rust; its listing carries one
/// instead (see [`crate::windows`]).
#[allow(
    clippy::unnecessary_wraps,
    reason = "the Option is the non-Unix answer, so both arms must agree"
)]
#[cfg(unix)]
fn file_identity(meta: &Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
const fn file_identity(_meta: &Metadata) -> Option<(u64, u64)> {
    None
}

/// The identity of what `path` leads to, `meta` being its followed
/// metadata: how a walk that follows links recognizes a directory it has
/// entered before, and a file it has already charged.
#[cfg(not(windows))]
fn identity_of(_path: &Path, meta: &Metadata) -> Option<(u64, u64)> {
    file_identity(meta)
}

#[cfg(windows)]
fn identity_of(path: &Path, _meta: &Metadata) -> Option<(u64, u64)> {
    crate::windows::identity(path)
}

fn kind_of(meta: &Metadata, file_type: fs::FileType) -> NodeKind {
    if meta.is_dir() || file_type.is_dir() {
        NodeKind::Directory
    } else if meta.is_file() || file_type.is_file() {
        NodeKind::File
    } else if file_type.is_symlink() {
        NodeKind::Symlink
    } else {
        NodeKind::Other
    }
}

/// The display name of a scanned root: its final component, or the path itself
/// for `/`.
pub(crate) fn file_name(path: &Path) -> Box<str> {
    path.file_name()
        .map_or_else(
            || path.to_string_lossy().into_owned(),
            |name| name.to_string_lossy().into_owned(),
        )
        .into()
}

/// A poisoned lock means another task panicked; the data is still a valid tree
/// prefix, and refusing to read it would turn one panic into two.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(all(test, target_os = "macos"))]
mod path_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Metric, Node};
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn subdirectories_choose_clone_policy_from_hits_and_plain_ratio() {
        let leaf = |kind, clone: bool, clone_cached: bool| Leaf {
            name: "leaf".into(),
            facts: crate::tree::Facts::entry(kind, 4096),
            allocation: clone.then(|| {
                Box::new(crate::sharing::Allocation {
                    bytes: 4096,
                    identity: None,
                    links: 1,
                    followed: false,
                    clone: Some(crate::sharing::CloneInfo::default()),
                })
            }),
            clone_cached,
        };
        let files = |hits: usize, misses: usize, plain: usize| {
            let mut found: Vec<Leaf> = (0..hits)
                .map(|_| leaf(NodeKind::File, true, true))
                .chain((0..misses).map(|_| leaf(NodeKind::File, true, false)))
                .chain((0..plain).map(|_| leaf(NodeKind::File, false, false)))
                .collect();
            found.push(leaf(NodeKind::Symlink, false, false));
            found
        };
        // No files: inherit own policy.
        for own in
            [ClonePolicy::Flags, ClonePolicy::FlagsBulk, ClonePolicy::Ids]
        {
            assert_eq!(subdirectory_clone_policy(own, &files(0, 0, 0)), own);
        }
        // Plain-only directories avoid REFCNT/DATAALLOCSIZE bulk overhead.
        assert_eq!(
            subdirectory_clone_policy(ClonePolicy::Ids, &files(0, 0, 1)),
            ClonePolicy::Flags
        );
        // Cold/unseen clones use FlagsBulk to resolve full clones in 0 syscalls
        // and seed clone_cache.
        assert_eq!(
            subdirectory_clone_policy(ClonePolicy::Flags, &files(0, 5, 0)),
            ClonePolicy::FlagsBulk
        );
        assert_eq!(
            subdirectory_clone_policy(ClonePolicy::Flags, &files(2, 2, 0)),
            ClonePolicy::FlagsBulk
        );
        // Mixed plain + warm clones stay in FlagsBulk when plain >= clones/2.
        assert_eq!(
            subdirectory_clone_policy(ClonePolicy::Flags, &files(2, 0, 1)),
            ClonePolicy::FlagsBulk
        );
        // Warm clone-heavy directories switch to Ids (fastest bulk + 0 syscalls).
        assert_eq!(
            subdirectory_clone_policy(ClonePolicy::FlagsBulk, &files(3, 1, 1)),
            ClonePolicy::Ids
        );
        assert_eq!(
            subdirectory_clone_policy(ClonePolicy::Flags, &files(5, 0, 0)),
            ClonePolicy::Ids
        );
    }

    #[test]
    fn optional_service_failures_remain_errors_without_requesting_access() {
        let progress = ScanProgress::default();
        let data = PathBuf::from("/System/Volumes/Data");
        progress.service_root.set(data.clone()).unwrap();
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        for path in [
            data.clone(),
            data.join(".fseventsd"),
            data.join(".Spotlight-V100/Store-V2/index"),
        ] {
            progress.record_error(&path, &denied);
        }
        let snapshot = progress.snapshot();
        assert_eq!(snapshot.errors, 3);
        assert_eq!(snapshot.service_errors, 3);
        assert_eq!(snapshot.messages.len(), 3);
        progress.record_error(Path::new("/Users/me/Library/Mail"), &denied);
        let snapshot = progress.snapshot();
        assert_eq!(snapshot.errors, 4);
        assert_eq!(snapshot.service_errors, 3);
    }

    /// Apparent sizes, so the assertions are about the tree rather than about
    /// how the filesystem rounds a small file up to a block.
    fn options() -> ScanOptions {
        ScanOptions {
            apparent_size: true,
            ..ScanOptions::default()
        }
    }

    fn write(root: &Path, relative: &str, bytes: usize) -> PathBuf {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, vec![b'x'; bytes]).expect("write");
        path
    }

    #[test]
    fn scan_options_accept_requests_without_optional_clone_metadata() {
        let mut request = serde_json::to_value(ScanOptions::default())
            .expect("scan options JSON");
        let options = request.as_object_mut().expect("options object");
        options.remove("apfs_clone_metadata");
        let decoded: ScanOptions = serde_json::from_value(request.clone())
            .expect("existing SSH request without clone option");
        assert!(decoded.apfs_clone_metadata);
        request
            .as_object_mut()
            .expect("options object")
            .insert("apfs_clone_metadata".into(), false.into());
        let disabled: ScanOptions =
            serde_json::from_value(request).expect("explicit clone option");
        assert!(!disabled.apfs_clone_metadata);
    }

    #[test]
    fn default_scan_and_recheck_have_identical_parameters() {
        let options = ScanOptions::default();
        assert_eq!(
            serde_json::to_value(&options).expect("scan options"),
            serde_json::to_value(options.for_removal()).expect("recheck")
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        // Traversal must cover what removal touches. Every other parameter
        // is captured from the original scan, rather than silently defaulted.
        #[test]
        fn recheck_preserves_all_accounting_and_worker_parameters(
            apparent_size in proptest::bool::ANY,
            clones in proptest::bool::ANY,
            dedup in proptest::bool::ANY,
            hidden in proptest::bool::ANY,
            follow in proptest::bool::ANY,
            one_volume in proptest::bool::ANY,
            depth in proptest::option::of(0_usize..8),
            workers in 1_usize..8,
        ) {
            let options = ScanOptions {
                apparent_size, apfs_clone_metadata: clones,
                follow_links: follow, include_hidden: hidden,
                one_filesystem: one_volume, max_depth: depth,
                dedup_hardlinks: dedup,
                threads: ScanThreads { max_threads: workers,
                    ..ScanThreads::default() },
                ..ScanOptions::default()
            };
            let complete = options.for_removal();
            proptest::prop_assert!(!complete.follow_links);
            proptest::prop_assert!(complete.include_hidden);
            proptest::prop_assert!(complete.one_filesystem);
            proptest::prop_assert_eq!(complete.max_depth, None);
            let mut original = serde_json::to_value(options).expect("options");
            let mut recheck = serde_json::to_value(complete).expect("recheck");
            for key in ["follow_links", "include_hidden", "one_filesystem",
                "max_depth"] {
                original.as_object_mut().expect("options").remove(key);
                recheck.as_object_mut().expect("recheck").remove(key);
            }
            proptest::prop_assert_eq!(original, recheck);
        }
    }

    fn scan_dir(root: &Path, options: &ScanOptions) -> Tree {
        scan(root, options.clone()).expect("scan")
    }

    fn child<'a>(node: Node<'a>, name: &str) -> Node<'a> {
        node.children()
            .iter()
            .find(|child| child.name() == name)
            .unwrap_or_else(|| {
                panic!("no child named {name} in {:?}", node.name())
            })
    }

    #[cfg(unix)]
    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            cases: 24,
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        // The second Data namespace must retain every non-firmlink file,
        // including new names and private siblings of nested firmlinks.
        // stat supplies the allocation oracle; aliases and mounts stay out.
        #[test]
        fn data_only_files_match_the_allocation_oracle(
            sizes in proptest::collection::vec(1_usize..20_000, 4),
            name in "[a-z]{1,12}",
        ) {
            let temp = TempDir::new().expect("fixture");
            let root = temp.path();
            let data = root.join("Data");
            let user = write(root, "Users/me/file", 1234);
            let aliases = ["Users", "System/Library/AssetsV2"];
            let asset = write(root, "System/Library/AssetsV2/file", 4321);
            for (alias, original) in aliases.iter().zip([&user, &asset]) {
                let to = data.join(alias).join("file");
                fs::create_dir_all(to.parent().unwrap()).unwrap();
                fs::hard_link(original, to).unwrap();
            }
            let mut measured = vec![user, asset];
            for (path, size) in [
                format!("Data/.{name}/file"),
                format!("Data/{name}/file"),
                "Data/System/Library/private-store/file".into(),
                "Data/top-level-file".into(),
            ].iter().zip(sizes) {
                measured.push(write(root, path, size));
            }
            write(root, "Data/nested-mount/file", 9999);
            let context = Arc::new(WalkContext {
                known: None,
                options: ScanOptions { dedup_hardlinks: false, ..ScanOptions::default() },
                progress: Arc::new(ScanProgress::default()),
                root_device: Mutex::new(None),
                foreign_mounts: OnceLock::from(FxHashSet::from_iter([
                    data.clone(), data.join("nested-mount"),
                ])),
                never_scanned: OnceLock::from(aliases.iter()
                    .map(|alias| data.join(alias)).collect::<FxHashSet<_>>()),
                data_volume: OnceLock::from(data),
                data_error: OnceLock::new(),
                data_device: OnceLock::new(),
                visited_dirs: Mutex::new(FxHashSet::default()),
                accounted: Arc::new(Seen::new()),
                require_complete: false,
                leaves: None,
                volume: OnceLock::new(),
                #[cfg(target_os = "macos")]
                clone_cache: crate::clone_cache::Cache::default(),
            });
            let tree = scan_blocking(root, &context).expect("scan");
            let expected: u64 = measured.iter().map(|path| {
                allocated_bytes(&fs::metadata(path).unwrap()).unwrap()
            }).sum();
            proptest::prop_assert_eq!(tree.root().bytes, expected);
            let data = child(tree.root(), "Data");
            proptest::prop_assert!(data.child_named("Users").is_none());
            proptest::prop_assert!(
                data.child_named("nested-mount").is_none()
            );
            proptest::prop_assert!(child(child(data, "System"), "Library")
                .child_named("AssetsV2").is_none());
        }
    }

    #[cfg(unix)]
    fn cached_scan_snapshot(
        node: Node<'_>,
        path: &Path,
    ) -> std::collections::BTreeMap<PathBuf, (u64, u64, u32)> {
        let mut result = std::collections::BTreeMap::from([(
            path.to_path_buf(),
            (node.bytes, node.files, node.dirs),
        )]);
        for child in node.children() {
            result
                .extend(cached_scan_snapshot(child, &path.join(child.name())));
        }
        result
    }

    #[cfg(unix)]
    fn assert_cached_firmlink_widening_matches_cold_scan(
        name: &str,
        depth: usize,
        bytes: usize,
        dedup: bool,
    ) {
        let temp = TempDir::new().expect("fixture");
        let root = temp.path().canonicalize().expect("canonical root");
        let data = root.join("Data");
        let cached = data.join("usr");
        let mut alias = PathBuf::from("usr");
        for _ in 0..depth {
            alias.push("nested");
        }
        alias.push(name);
        let ordinary =
            write(&root, &alias.join("file").to_string_lossy(), bytes);
        let duplicate = data.join(&alias).join("file");
        fs::create_dir_all(duplicate.parent().unwrap()).unwrap();
        fs::hard_link(ordinary, duplicate).unwrap();
        // Excluding `local` must retain `local-copy` and private siblings.
        write(
            &root,
            &format!(
                "Data/{}/private",
                alias.with_file_name(format!("{name}-copy")).display()
            ),
            bytes,
        );
        write(&cached, "share/private", bytes);
        let options = ScanOptions {
            dedup_hardlinks: dedup,
            apfs_clone_metadata: false,
            ..ScanOptions::default()
        };
        // A direct scan sees the alias legitimately. Only widening to the
        // System/Data namespace introduces the new exclusion beneath it.
        let known =
            Arc::new(scan(&cached, options.clone()).expect("narrow scan"));
        let wide = |known| {
            let context = Arc::new(WalkContext {
                known,
                options: options.clone(),
                progress: Arc::new(ScanProgress::default()),
                root_device: Mutex::new(None),
                foreign_mounts: OnceLock::from(FxHashSet::from_iter([
                    data.clone()
                ])),
                never_scanned: OnceLock::from(FxHashSet::from_iter([
                    data.join(&alias)
                ])),
                data_volume: OnceLock::from(data.clone()),
                data_error: OnceLock::new(),
                data_device: OnceLock::new(),
                visited_dirs: Mutex::new(FxHashSet::default()),
                accounted: Arc::new(Seen::new()),
                require_complete: false,
                leaves: None,
                volume: OnceLock::new(),
                #[cfg(target_os = "macos")]
                clone_cache: crate::clone_cache::Cache::default(),
            });
            scan_blocking(&root, &context).expect("wide scan")
        };
        let cold = wide(None);
        let reused = wide(Some(Known {
            path: cached,
            tree: known,
        }));

        // Compare every path and aggregate, since hardlink deduplication
        // could otherwise hide duplicate tiles by zeroing their bytes.
        let cold = cached_scan_snapshot(cold.root(), &root);
        assert!(!cold.contains_key(&data.join(alias)));
        assert_eq!(cached_scan_snapshot(reused.root(), &root), cold);
    }

    #[cfg(unix)]
    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            cases: 32,
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        #[test]
        fn cached_firmlink_widening_matches_the_cold_scan_oracle(
            name in "[a-z]{1,8}",
            depth in 0_usize..4,
            bytes in 1_usize..8192,
            dedup in proptest::bool::ANY,
        ) {
            assert_cached_firmlink_widening_matches_cold_scan(
                &name, depth, bytes, dedup);
        }
    }

    #[cfg(unix)]
    #[test]
    fn cached_data_usr_cannot_restore_an_excluded_descendant() {
        // The shrunk oracle failure, then the reported usr/local shape.
        for name in ["a", "local"] {
            assert_cached_firmlink_widening_matches_cold_scan(
                name, 0, 1, false,
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_second_data_mount_keeps_data_only_files_without_its_user_aliases() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        let ordinary = write(root, "Users/me/document", 100);
        let data = root.join("Data");
        fs::create_dir_all(data.join("Users/me")).expect("mkdir");
        fs::hard_link(&ordinary, data.join("Users/me/document"))
            .expect("an alias for the same file");
        let history = write(root, "Data/.fseventsd/events", 1234);
        let index = write(root, "Data/.Spotlight-V100/index", 4567);
        let duplicate = data.join(".Spotlight-V100/another-name");
        fs::hard_link(&index, &duplicate).expect("hardlink inside a store");
        let other = write(root, "Data/not-a-private-store/blob", 9999);
        let context = Arc::new(WalkContext {
            known: None,
            options: ScanOptions::default(),
            progress: Arc::new(ScanProgress::default()),
            root_device: Mutex::new(None),
            // The Data mount is an explicit boundary on modern macOS;
            // its firmlink aliases are excluded, not its other contents.
            foreign_mounts: OnceLock::from(FxHashSet::from_iter(
                [data.clone()],
            )),
            never_scanned: OnceLock::from(FxHashSet::from_iter([
                data.join("Users")
            ])),
            data_volume: OnceLock::from(data),
            data_error: OnceLock::new(),
            data_device: OnceLock::new(),
            visited_dirs: Mutex::new(FxHashSet::default()),
            accounted: Arc::new(Seen::new()),
            require_complete: false,
            leaves: None,
            volume: OnceLock::new(),
            #[cfg(target_os = "macos")]
            clone_cache: crate::clone_cache::Cache::default(),
        });
        let tree = scan_blocking(root, &context).expect("scan");
        let tree = tree.root();
        let size = |path: &Path| {
            allocated_bytes(&fs::metadata(path).expect("metadata"))
                .expect("Unix allocation")
        };
        assert_eq!(
            tree.bytes,
            size(&ordinary) + size(&history) + size(&index) + size(&other)
        );
        let data = child(tree, "Data");
        assert_eq!(data.children().len(), 3);
        assert_eq!(child(data, ".fseventsd").bytes, size(&history));
        assert_eq!(child(data, ".Spotlight-V100").bytes, size(&index));
        assert_eq!(context.progress.snapshot().errors, 0);
    }

    #[test]
    fn an_unknown_firmlink_map_reports_incomplete_instead_of_empty_data() {
        let temp = TempDir::new().unwrap();
        write(temp.path(), "Data/private/file", 1234);
        let context = Arc::new(WalkContext {
            known: None,
            options: ScanOptions::default(),
            progress: Arc::new(ScanProgress::default()),
            root_device: Mutex::new(None),
            foreign_mounts: OnceLock::new(),
            never_scanned: OnceLock::new(),
            data_volume: OnceLock::from(temp.path().join("Data")),
            data_error: OnceLock::from(io::Error::new(
                io::ErrorKind::InvalidData,
                "Firmlink map is unavailable",
            )),
            data_device: OnceLock::new(),
            visited_dirs: Mutex::new(FxHashSet::default()),
            accounted: Arc::new(Seen::new()),
            require_complete: false,
            leaves: None,
            volume: OnceLock::new(),
            #[cfg(target_os = "macos")]
            clone_cache: crate::clone_cache::Cache::default(),
        });
        let tree = scan_blocking(temp.path(), &context).unwrap();
        assert!(tree.root().read_error());
        assert_eq!(context.progress.snapshot().errors, 1);
        assert!(
            context.progress.snapshot().messages[0]
                .contains("Firmlink map is unavailable")
        );
    }

    #[test]
    fn fixed_worker_pools_change_size_without_reinitializing_rayon() {
        let cpus = thread::available_parallelism().map_or(1, usize::from);
        // Two live pools have independent limits; constructing the first must
        // not freeze the choice for a later scan or the global UI pool.
        let make = |count| {
            fixed_pool(ScanThreads {
                max_threads: count,
                ..ScanThreads::default()
            })
            .expect("pool")
            .expect("explicit fixed pool")
        };
        let small = make(1);
        let large = make(4);
        assert_eq!(small.install(rayon::current_num_threads), 1);
        assert_eq!(large.install(rayon::current_num_threads), 4.min(cpus));
        assert!(
            fixed_pool(ScanThreads::default())
                .expect("default")
                .is_none()
        );
        assert!(
            fixed_pool(ScanThreads {
                adaptive: true,
                max_threads: 4,
                ..ScanThreads::default()
            })
            .expect("adaptive")
            .is_none()
        );
    }

    #[test]
    fn fixed_worker_pools_preserve_a_wide_deep_tree() {
        let temp = TempDir::new().expect("tempdir");
        for index in 0..96 {
            write(temp.path(), &format!("d{index}/nested/file"), index + 1);
        }
        for threads in [1, 2, 4, 8, usize::MAX] {
            let mut settings = options();
            settings.threads.max_threads = threads;
            let tree = scan_dir(temp.path(), &settings);
            let tree = tree.root();
            assert_eq!(tree.files, 96);
            assert_eq!(tree.dirs, 193);
            assert_eq!(tree.bytes, (1..=96).sum::<u64>());
        }
    }

    /// An occupied global pool must not delay a scan with its own budget.
    /// A child process isolates the blocked pool from other parallel tests.
    #[test]
    fn fixed_scan_finishes_while_the_global_pool_is_busy() {
        const CHILD: &str = "DISKTREE_TEST_BUSY_GLOBAL_POOL";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(
                std::env::current_exe().expect("test executable"),
            )
            .args([
                "--exact",
                "scan::tests::fixed_scan_finishes_while_the_global_pool_is_busy",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("RAYON_NUM_THREADS", "1")
            .output()
            .expect("isolated test");
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let temp = TempDir::new().expect("tempdir");
        // Above relayout's sequential cutoff, so it must schedule work.
        let files = 16 * 1024;
        for index in 0..files {
            fs::File::create(temp.path().join(format!("f{index}")))
                .expect("file");
        }
        let (ready, started) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        rayon::spawn(move || {
            let _ = ready.send(());
            let _ = blocked.recv();
        });
        started.recv().expect("global worker blocked");
        let root = temp.path().to_path_buf();
        let (finished, result) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut settings = options();
            settings.threads.max_threads = 1;
            let _ = finished.send(scan(&root, settings));
        });
        let scanned = result.recv_timeout(std::time::Duration::from_secs(10));
        // Release before asserting, including the failing pre-fix case.
        drop(release);
        worker.join().expect("scan worker");
        let tree = scanned
            .expect("a fixed scan must not wait for the global pool")
            .expect("scan");
        assert_eq!(tree.root().files, files);
    }

    #[test]
    fn cancelled_queued_jobs_release_parent_completion_tokens() {
        let temp = TempDir::new().expect("tempdir");
        for index in 0..128 {
            write(temp.path(), &format!("d{index}/file"), 1);
        }
        let progress = Arc::new(ScanProgress::default());
        let context = Arc::new(WalkContext {
            known: None,
            options: options(),
            progress: Arc::clone(&progress),
            root_device: Mutex::new(None),
            foreign_mounts: OnceLock::new(),
            never_scanned: OnceLock::new(),
            data_volume: OnceLock::new(),
            data_error: OnceLock::new(),
            data_device: OnceLock::new(),
            visited_dirs: Mutex::new(FxHashSet::default()),
            accounted: Arc::new(Seen::new()),
            require_complete: false,
            leaves: None,
            volume: OnceLock::new(),
            #[cfg(target_os = "macos")]
            clone_cache: crate::clone_cache::Cache::default(),
        });
        let tree = Tree::build(|builder| {
            let sink = Sink {
                builder,
                root: Mutex::new(None),
            };
            let root = Arc::new(PendingDir::new(
                temp.path().to_path_buf(),
                file_name(temp.path()),
                None,
                0,
            ));
            let queued = walk(&root, &context, &sink);
            assert_eq!(queued.len(), 128);
            assert!(lock(&sink.root).is_none());
            progress.cancel();
            let total = queued.len();
            for (index, dir) in queued.into_iter().enumerate() {
                assert!(walk(&dir, &context, &sink).is_empty());
                assert_eq!(
                    lock(&sink.root).is_some(),
                    index + 1 == total,
                    "each cancelled child releases exactly its own share"
                );
            }
            let root = lock(&sink.root).take();
            root.expect("root completed")
        });
        let tree = tree.root();
        assert_eq!(tree.children().len(), 128);
        assert!(
            tree.children()
                .iter()
                .all(|child| child.children().is_empty())
        );
    }

    #[test]
    fn totals_are_summed_bottom_up() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        write(root, "a/one.bin", 1000);
        write(root, "a/nested/two.bin", 2000);
        write(root, "b/three.bin", 500);

        let tree = scan_dir(root, &options());
        let tree = tree.root();
        assert_eq!(tree.bytes, 3500);
        assert_eq!(tree.files, 3);
        assert_eq!(tree.dirs, 4, "root, a, a/nested, b");
        assert_eq!(child(tree, "a").bytes, 3000);
        assert_eq!(child(child(tree, "a"), "nested").bytes, 2000);
        assert_eq!(child(tree, "b").bytes, 500);
    }

    #[test]
    fn children_are_ranked_largest_first() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        write(root, "small.bin", 10);
        write(root, "large.bin", 1000);
        write(root, "medium.bin", 100);

        let tree = scan_dir(root, &options());
        let tree = tree.root();
        let names: Vec<&str> = tree.children().iter().map(Node::name).collect();
        assert_eq!(names, vec!["large.bin", "medium.bin", "small.bin"]);
    }

    #[test]
    fn a_directory_reports_its_own_bytes_separately() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        write(root, "direct.bin", 700);
        write(root, "sub/deep.bin", 300);

        let tree = scan_dir(root, &options());
        let tree = tree.root();
        assert_eq!(tree.own_bytes(), 700);
        assert_eq!(tree.own_files(), 1);
        assert_eq!(tree.bytes, 1000);
        assert_eq!(tree.files, 2);
    }

    #[test]
    fn hardlinks_are_charged_once_by_default() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        let original = write(root, "original.bin", 4096);
        fs::hard_link(&original, root.join("link.bin")).expect("hard link");

        let deduped = scan_dir(root, &options());
        let deduped = deduped.root();
        assert_eq!(deduped.bytes, 4096);
        assert_eq!(deduped.files, 2, "both names still exist");

        let counted = scan_dir(
            root,
            &ScanOptions {
                dedup_hardlinks: false,
                ..options()
            },
        );
        assert_eq!(counted.root().bytes, 8192);
    }

    #[test]
    fn hidden_entries_are_included_by_default_and_excluded_on_request() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        write(root, ".cache/blob.bin", 900);
        write(root, "visible.bin", 100);

        let default = scan_dir(root, &options());
        let default = default.root();
        assert_eq!(default.bytes, 1000);
        assert_eq!(child(default, ".cache").bytes, 900);

        let without = scan_dir(
            root,
            &ScanOptions {
                include_hidden: false,
                ..options()
            },
        );
        assert_eq!(without.root().bytes, 100);
    }

    /// Explorer's hidden attribute counts as hidden, as `AppData` has it.
    #[cfg(windows)]
    #[test]
    fn the_hidden_attribute_hides_an_entry_on_windows() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        write(root, "AppData/blob.bin", 900);
        write(root, "visible.bin", 100);
        let marked = std::process::Command::new("attrib")
            .arg("+h")
            .arg(root.join("AppData"))
            .status()
            .is_ok_and(|status| status.success());
        assert!(marked, "attrib +h");

        let without = scan_dir(
            root,
            &ScanOptions {
                include_hidden: false,
                ..options()
            },
        );
        assert_eq!(without.root().bytes, 100);
    }

    /// A link to a directory: a symbolic link on Unix, a junction on
    /// Windows, which needs no privilege to make. `false` if it could not be
    /// made.
    fn link_dir(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            crate::windows::make_junction(link, target)
        }
    }

    #[test]
    fn symlinks_are_not_followed_by_default() {
        let temp = TempDir::new().expect("tempdir");
        let outside = TempDir::new().expect("tempdir");
        write(outside.path(), "elsewhere.bin", 5000);
        let root = temp.path();
        write(root, "real.bin", 100);
        assert!(link_dir(outside.path(), &root.join("link")), "a link");

        let tree = scan_dir(root, &options());
        let tree = tree.root();
        // Only the real file's bytes; the link itself holds just its target
        // string, and its 5000-byte destination is outside this tree.
        assert!(tree.bytes < 200, "{}", tree.bytes);
        let link = child(tree, "link");
        assert_eq!(link.kind, NodeKind::Symlink);
        assert!(link.bytes < 100, "a link holds only its target string");
    }

    #[test]
    fn followed_symlink_loops_do_not_hang_the_scan() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        write(root, "sub/leaf.bin", 42);
        assert!(link_dir(root, &root.join("sub/loop")), "a link");

        let tree = scan_dir(
            root,
            &ScanOptions {
                follow_links: true,
                ..options()
            },
        );
        assert_eq!(tree.root().bytes, 42);
    }

    /// Disk usage is what the volume allocated, not the length: whole
    /// blocks, so it covers the data and ends on a block boundary.
    #[test]
    fn disk_usage_is_whole_allocation_units() {
        let temp = TempDir::new().expect("tempdir");
        // Noise, so a compressing filesystem cannot store it in less.
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let noise: Vec<u8> = (0..100_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect();
        // Flush and sync before scanning: on CoW filesystems with delayed
        // allocation (such as OpenZFS), asynchronous writes remain buffered
        // in transaction groups and report st_blocks = 1 until synced.
        let mut file =
            fs::File::create(temp.path().join("data.bin")).expect("create");
        std::io::Write::write_all(&mut file, &noise).expect("write");
        file.sync_all().expect("sync");
        drop(file);
        let tree = scan_dir(temp.path(), &ScanOptions::default());
        let tree = tree.root();
        assert!(tree.bytes >= 100_000, "{}", tree.bytes);
        assert_eq!(tree.bytes % 512, 0, "{}", tree.bytes);
        let apparent = scan_dir(temp.path(), &options());
        assert_eq!(apparent.root().bytes, 100_000);
    }

    #[test]
    fn max_depth_stops_descending_but_keeps_direct_files() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        write(root, "here.bin", 10);
        write(root, "a/there.bin", 20);
        write(root, "a/b/far.bin", 30);

        let tree = scan_dir(
            root,
            &ScanOptions {
                max_depth: Some(1),
                ..options()
            },
        );
        let tree = tree.root();
        assert_eq!(tree.own_bytes(), 10);
        let a = child(tree, "a");
        assert_eq!(
            a.bytes, 20,
            "direct files at the cut-off depth still count"
        );
        assert!(
            a.children().iter().all(|child| !child.is_dir()),
            "descending stopped at depth 1"
        );
        assert_eq!(a.files, 1);
    }

    #[test]
    fn cutoff_symlinks_do_not_hide_reachable_directory_aliases() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path().join("scan");
        let a = root.join("a");
        let z = root.join("z");
        fs::create_dir_all(a.join("inner")).expect("mkdir a/inner");
        fs::create_dir_all(z.join("inner")).expect("mkdir z/inner");

        // Each branch has a cutoff link to the other branch's shallow
        // target, so either traversal order exercises the same rule.
        let outside = temp.path().join("outside");
        for (branch, other, target, size) in
            [(&a, &z, "first", 310), (&z, &a, "second", 590)]
        {
            let target = outside.join(target);
            write(&target, "file", size);
            assert!(link_dir(&target, &branch.join("link")), "shallow link");
            assert!(
                link_dir(&target, &other.join("inner/link")),
                "cutoff link"
            );
        }

        let opts = ScanOptions {
            follow_links: true,
            max_depth: Some(2),
            ..options()
        };
        let expected = (900, 2, 7, false);
        for threads in [fixed_threads(1), fixed_threads(4), adaptive_threads(4)]
        {
            let tree = scan(
                &root,
                ScanOptions {
                    threads,
                    ..opts.clone()
                },
            )
            .expect("scan");
            let r = tree.root();
            assert_eq!(
                (r.bytes, r.files, r.dirs, r.read_error()),
                expected,
                "both shallow links must be scanned with {threads:?}"
            );
        }
        #[cfg(unix)]
        {
            let report = slow_fs_oracle_report(&root, &opts);
            assert_eq!(report.totals, expected);
            assert!(!report.depth_alias_ambiguity);
        }
    }

    #[test]
    fn followed_directory_aliases_match_oracle_regardless_of_claiming_branch() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path().join("scan");
        let branch_a = root.join("branch_a");
        let branch_b = root.join("branch_b");
        write(&branch_a, "own.bin", 110);
        write(&branch_b, "own.bin", 220);

        // Two sibling branches link to the same external directory. Parallel
        // walks may claim its identity under either branch, while root totals
        // and preview bytes must still match the oracle.
        let shared = temp.path().join("outside/shared");
        write(&shared, "a.bin", 300);
        write(&shared, "sub/b.bin", 700);
        assert!(link_dir(&shared, &branch_a.join("alias")), "branch_a alias");
        assert!(link_dir(&shared, &branch_b.join("alias")), "branch_b alias");

        let opts = ScanOptions {
            follow_links: true,
            ..options()
        };
        let expected = (1330, 4, 5, false);
        #[cfg(unix)]
        {
            let report = slow_fs_oracle_report(&root, &opts);
            assert_eq!(report.totals, expected);
            assert!(!report.depth_alias_ambiguity);
        }

        for threads in [fixed_threads(1), fixed_threads(4), adaptive_threads(4)]
        {
            let handle = ScanHandle::spawn(
                root.clone(),
                ScanOptions {
                    threads,
                    ..opts.clone()
                },
            );
            let tree = loop {
                if let Some(outcome) = handle.poll() {
                    break outcome.expect("scan");
                }
                thread::sleep(std::time::Duration::from_millis(1));
            };
            let r = tree.root();
            assert_eq!(
                (r.bytes, r.files, r.dirs, r.read_error()),
                expected,
                "oracle mismatch for {threads:?}"
            );

            let a = child(r, "branch_a");
            let b = child(r, "branch_b");
            let a_claimed = a.child_named("alias").is_some();
            let b_claimed = b.child_named("alias").is_some();
            assert_ne!(
                a_claimed, b_claimed,
                "exactly one branch must claim the shared alias for {threads:?}"
            );
            if a_claimed {
                assert_eq!((a.bytes, a.files, a.dirs), (1110, 3, 3));
                assert_eq!((b.bytes, b.files, b.dirs), (220, 1, 1));
            } else {
                assert_eq!((a.bytes, a.files, a.dirs), (110, 1, 1));
                assert_eq!((b.bytes, b.files, b.dirs), (1220, 3, 3));
            }

            let preview_bytes: u64 = handle
                .progress
                .preview()
                .entries
                .iter()
                .map(|e| e.bytes)
                .sum();
            assert_eq!(
                preview_bytes, expected.0,
                "preview bytes mismatch for {threads:?}"
            );
        }
    }

    #[test]
    fn followed_directory_aliases_at_different_depths_flag_depth_ambiguity() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path().join("scan");
        let sub = root.join("sub");
        write(&sub, "own.bin", 100);

        // With `max_depth = Some(2)`, `root/shallow` (depth 0) enters `shared`
        // at depth 1 (descending into `nested`), while `root/sub/deep` (depth
        // 1) enters `shared` at depth 2 (stopping at `direct.bin`).
        let shared = temp.path().join("outside/shared");
        write(&shared, "direct.bin", 250);
        write(&shared, "nested/deep.bin", 400);
        assert!(link_dir(&shared, &root.join("shallow")), "shallow alias");
        assert!(link_dir(&shared, &sub.join("deep")), "deep alias");

        let opts = ScanOptions {
            follow_links: true,
            max_depth: Some(2),
            ..options()
        };
        let shallow_outcome = (750, 3, 4, false);
        let deep_outcome = (350, 2, 3, false);

        #[cfg(unix)]
        {
            let report = slow_fs_oracle_report(&root, &opts);
            assert!(
                report.depth_alias_ambiguity,
                "multi-depth descendable aliases must be flagged"
            );
            assert!(
                report.totals == shallow_outcome
                    || report.totals == deep_outcome,
                "unexpected oracle totals: {:?}",
                report.totals
            );
        }

        for threads in [fixed_threads(1), fixed_threads(4), adaptive_threads(4)]
        {
            let handle = ScanHandle::spawn(
                root.clone(),
                ScanOptions {
                    threads,
                    ..opts.clone()
                },
            );
            let tree = loop {
                if let Some(outcome) = handle.poll() {
                    break outcome.expect("scan");
                }
                thread::sleep(std::time::Duration::from_millis(1));
            };
            let r = tree.root();
            let actual = (r.bytes, r.files, r.dirs, r.read_error());
            assert!(
                actual == shallow_outcome || actual == deep_outcome,
                "unexpected totals {actual:?} for {threads:?}"
            );
            let preview_bytes: u64 = handle
                .progress
                .preview()
                .entries
                .iter()
                .map(|e| e.bytes)
                .sum();
            assert_eq!(
                preview_bytes, r.bytes,
                "preview bytes mismatch for {threads:?}"
            );
        }
    }

    #[test]
    fn file_count_metric_ranks_by_entries() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        for index in 0..5 {
            write(root, &format!("many/f{index}.bin"), 1);
        }
        write(root, "one/huge.bin", 100_000);

        let tree = scan_dir(root, &options());
        let tree = tree.root();
        assert_eq!(child(tree, "one").bytes, 100_000);
        assert_eq!(tree.children().at(0).name(), "one");

        let by_files = scan_dir(
            root,
            &ScanOptions {
                metric: Metric::Files,
                ..options()
            },
        );
        let by_files = by_files.root().children().at(0);
        assert_eq!(by_files.name(), "many");
        assert_eq!(by_files.files, 5);
    }

    #[test]
    fn strict_scan_refuses_a_subtree_renamed_after_enumeration() {
        let temp = TempDir::new().expect("fixture");
        let root = temp.path();
        write(root, "old/payload", 42);
        let context = WalkContext {
            known: None,
            options: options().for_removal(),
            progress: Arc::new(ScanProgress::default()),
            root_device: Mutex::new(None),
            foreign_mounts: OnceLock::new(),
            never_scanned: OnceLock::new(),
            data_volume: OnceLock::new(),
            data_error: OnceLock::new(),
            data_device: OnceLock::new(),
            visited_dirs: Mutex::new(FxHashSet::default()),
            accounted: Arc::new(Seen::new()),
            require_complete: true,
            leaves: None,
            volume: OnceLock::new(),
            #[cfg(target_os = "macos")]
            clone_cache: crate::clone_cache::Cache::default(),
        };
        let tree = Tree::try_build(|builder| {
            let sink = Sink {
                builder,
                root: Mutex::new(None),
            };
            let pending = Arc::new(PendingDir::new(
                root.to_owned(),
                "root".into(),
                None,
                0,
            ));
            let children = walk(&pending, &context, &sink);
            assert_eq!(children.len(), 1);
            fs::rename(root.join("old"), root.join("new")).expect("rename");
            assert!(walk(&children[0], &context, &sink).is_empty());
            Ok::<_, io::Error>(lock(&sink.root).take().expect("finished root"))
        })
        .expect("tree");
        assert!(root.join("new/payload").is_file(), "still inside selection");
        let error = finish_tree(tree, root, &context, &WALK_POOL)
            .expect_err("the queued walk missed the renamed payload");
        assert!(error.to_string().contains("Cannot enforce removal limit"));
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_directory_is_recorded_not_fatal() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        write(root, "readable.bin", 11);
        let locked = root.join("locked");
        fs::create_dir_all(&locked).expect("mkdir");
        write(&locked, "hidden.bin", 22);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))
            .expect("chmod");

        // Running as root would bypass the permission bits entirely.
        let readable = fs::read_dir(&locked).map(|mut it| it.next().is_some());
        let progress = Arc::new(ScanProgress::default());
        let context = Arc::new(WalkContext {
            known: None,
            options: options(),
            progress: Arc::clone(&progress),
            root_device: Mutex::new(None),
            foreign_mounts: OnceLock::new(),
            never_scanned: OnceLock::new(),
            data_volume: OnceLock::new(),
            data_error: OnceLock::new(),
            data_device: OnceLock::new(),
            visited_dirs: Mutex::new(FxHashSet::default()),
            accounted: Arc::new(Seen::new()),
            require_complete: false,
            leaves: None,
            volume: OnceLock::new(),
            #[cfg(target_os = "macos")]
            clone_cache: crate::clone_cache::Cache::default(),
        });
        let tree = scan_blocking(root, &context).expect("scan still succeeds");
        let tree = tree.root();
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));

        assert_eq!(tree.bytes, if readable.is_err() { 11 } else { 33 });
        let node = child(tree, "locked");
        if readable.is_err() {
            assert_eq!(node.unread, crate::tree::Unread::Own);
            assert_eq!(
                tree.unread,
                crate::tree::Unread::Below,
                "unknown contents affect ancestor totals, as theirs"
            );
            assert!(progress.snapshot().errors >= 1);
            assert!(!progress.snapshot().messages.is_empty());
            assert_eq!(
                crate::macos_services::usage(
                    root,
                    tree,
                    &context.options,
                    &locked
                ),
                crate::macos_services::Usage::Unavailable
            );
        }
    }

    #[test]
    fn a_file_root_is_rejected() {
        let temp = TempDir::new().expect("tempdir");
        let path = write(temp.path(), "file.bin", 1);
        let error = scan(&path, options()).expect_err("a file is not a tree");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_spawned_scan_reports_progress_and_a_result() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        write(root, "a/one.bin", 1024);
        write(root, "b/two.bin", 2048);

        let handle = ScanHandle::spawn(root.to_path_buf(), options());
        let mut outcome = None;
        for _ in 0..2000 {
            if let Some(result) = handle.poll() {
                outcome = Some(result);
                break;
            }
            thread::sleep(std::time::Duration::from_millis(1));
        }
        let tree = outcome.expect("the scan finished").expect("a tree");
        let tree = tree.root();
        assert_eq!(tree.bytes, 3072);

        let snapshot = handle.progress.snapshot();
        assert!(snapshot.finished);
        assert!(snapshot.finalizing);
        assert_eq!(snapshot.volume_used, None, "a folder has no known total");
        assert_eq!(snapshot.files, 2);
        assert_eq!(snapshot.errors, 0);
        let preview = handle.progress.preview();
        assert!(
            preview
                .entries
                .iter()
                .any(|e| e.name == "a" && e.bytes == 1024)
        );
        assert!(
            preview
                .entries
                .iter()
                .any(|e| e.name == "b" && e.bytes == 2048)
        );
        assert_eq!(
            preview.entries.iter().map(|e| e.bytes).sum::<u64>(),
            tree.bytes
        );
    }

    #[test]
    fn a_wider_scan_reuses_the_subtree_it_already_knows() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical");
        let inner = root.join("inner");
        fs::create_dir_all(inner.join("deep")).expect("mkdir");
        fs::write(inner.join("deep/a.bin"), vec![0_u8; 4096]).expect("write");
        fs::write(root.join("outside.bin"), vec![0_u8; 8192]).expect("write");
        let known = scan(&inner, options()).expect("inner scan");

        // Changed on disk after the inner scan: a memoized subtree must not
        // see it, which is how this test knows the walk skipped it.
        fs::write(inner.join("deep/b.bin"), vec![0_u8; 4096]).expect("write");

        let handle = ScanHandle::spawn_with(
            root,
            options(),
            Some(Known {
                path: inner,
                tree: Arc::new(known.clone()),
            }),
        );
        let tree = loop {
            if let Some(outcome) = handle.poll() {
                break outcome.expect("wide scan");
            }
            thread::sleep(std::time::Duration::from_millis(2));
        };
        let tree = tree.root();
        let reused = tree.child_named("inner").expect("inner is in the tree");
        assert_eq!(reused.files, known.root().files, "b.bin was never read");
        assert_eq!(reused.bytes, known.root().bytes);
        assert!(
            tree.child_named("outside.bin").is_some(),
            "the rest was walked"
        );
        assert_eq!(tree.files, known.root().files + 1);
    }

    fn tree_signature(
        node: crate::tree::Node<'_>,
    ) -> Vec<(String, u64, u64, u32)> {
        fn visit(
            prefix: &str,
            node: crate::tree::Node<'_>,
            out: &mut Vec<(String, u64, u64, u32)>,
        ) {
            let label = if prefix.is_empty() {
                node.name().to_owned()
            } else {
                format!("{prefix}/{}", node.name())
            };
            out.push((label.clone(), node.bytes, node.files, node.dirs));
            for child in node.children() {
                visit(&label, child, out);
            }
        }
        let mut out = Vec::new();
        visit("", node, &mut out);
        out
    }

    fn fixed_threads(max_threads: usize) -> ScanThreads {
        ScanThreads {
            max_threads,
            adaptive: false,
            ..ScanThreads::default()
        }
    }

    fn adaptive_threads(max_threads: usize) -> ScanThreads {
        ScanThreads {
            max_threads,
            adaptive: true,
            ..ScanThreads::default()
        }
    }

    #[test]
    fn deep_branching_tree_exceeding_fd_cap_matches_across_workers_and_depth() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        let mut cur = root.to_path_buf();
        let mut expected_bytes = 0_u64;
        let mut expected_files = 0_u64;
        for level in 0..36_usize {
            let size = (level + 1) * 17;
            // Side branch at every level ensures parent fds stay live past
            // MAX_OPEN_FDS (24), exercising both openat and the fd cap fallback.
            let side = cur.join(format!("side-{level}"));
            fs::create_dir(&side).expect("mkdir side");
            fs::write(side.join("leaf.bin"), vec![b's'; size]).expect("write");
            expected_bytes += size as u64;
            expected_files += 1;

            cur = cur.join(format!("d{level}"));
            fs::create_dir(&cur).expect("mkdir deep");
            fs::write(cur.join("payload.bin"), vec![b'd'; size + 3])
                .expect("write");
            expected_bytes += (size + 3) as u64;
            expected_files += 1;
        }

        let single = scan(
            root,
            ScanOptions {
                threads: fixed_threads(1),
                ..options()
            },
        )
        .expect("single-thread scan");
        assert_eq!(single.root().bytes, expected_bytes);
        assert_eq!(single.root().files, expected_files);
        let expected_sig = tree_signature(single.root());

        for threads in [fixed_threads(2), fixed_threads(4), adaptive_threads(4)]
        {
            let actual = scan(
                root,
                ScanOptions {
                    threads,
                    ..options()
                },
            )
            .expect("worker scan");
            assert_eq!(
                tree_signature(actual.root()),
                expected_sig,
                "parity mismatch for {threads:?}"
            );
        }

        let capped = scan(
            root,
            ScanOptions {
                max_depth: Some(10),
                threads: fixed_threads(4),
                ..options()
            },
        )
        .expect("depth-capped scan");
        let capped_single = scan(
            root,
            ScanOptions {
                max_depth: Some(10),
                threads: fixed_threads(1),
                ..options()
            },
        )
        .expect("depth-capped single");
        assert_eq!(
            tree_signature(capped.root()),
            tree_signature(capped_single.root())
        );
    }

    #[test]
    fn lazy_promotion_matches_oracle_across_workers_and_preview_totals() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        write(root, "root.bin", 123);
        for wide in 0..40_usize {
            write(root, &format!("wide/w{wide:02}/f.bin"), 100 + wide);
            fs::create_dir_all(root.join(format!("wide/w{wide:02}/empty")))
                .expect("empty");
        }
        for i in 0..12_usize {
            write(
                root,
                &format!(
                    "chain/{}/f.bin",
                    (0..=i)
                        .map(|n| format!("c{n}"))
                        .collect::<Vec<_>>()
                        .join("/")
                ),
                50 + i,
            );
        }
        let linked = write(root, "hardlinks/a.bin", 512);
        fs::hard_link(&linked, root.join("hardlinks/b.bin")).expect("link");

        let baseline = scan(
            root,
            ScanOptions {
                threads: fixed_threads(1),
                ..options()
            },
        )
        .expect("baseline");
        let expected_sig = tree_signature(baseline.root());

        for threads in [
            fixed_threads(1),
            fixed_threads(2),
            fixed_threads(4),
            fixed_threads(8),
            adaptive_threads(4),
        ] {
            let handle = ScanHandle::spawn(
                root.to_path_buf(),
                ScanOptions {
                    threads,
                    ..options()
                },
            );
            let tree = loop {
                if let Some(outcome) = handle.poll() {
                    break outcome.expect("scan");
                }
                thread::sleep(std::time::Duration::from_millis(1));
            };
            assert_eq!(
                tree_signature(tree.root()),
                expected_sig,
                "tree mismatch for {threads:?}"
            );
            let preview = handle.progress.preview();
            let preview_bytes: u64 =
                preview.entries.iter().map(|entry| entry.bytes).sum();
            // Preview counts every visited leaf before hardlink deduplication
            // (`a.bin` and `b.bin` are both reported while walking).
            assert_eq!(
                preview_bytes,
                tree.root().bytes + 512,
                "preview mismatch for {threads:?}"
            );
        }
    }

    #[test]
    fn scan_fd_budget_preserves_process_and_worker_headroom() {
        // Default macOS soft RLIMIT_NOFILE = 256: even Aggressive (8) and
        // DrainMyBattery (18, 24, 64) leave >= 96 process FDs + 2 per worker.
        for workers in [1_usize, 4, 8, 12, 18, 24, 64, 128] {
            for soft in [64_u64, 128, 256, 512, 1024, 10_240] {
                let budget = scan_fd_budget(Some(soft), workers);
                assert!(budget <= 192);
                let reserved = 96 + workers * 2;
                if soft as usize <= reserved {
                    assert_eq!(budget, 0, "soft={soft} workers={workers}");
                } else {
                    assert!(
                        budget + reserved <= soft as usize,
                        "soft={soft} workers={workers} budget={budget}"
                    );
                }
            }
        }
        // Unknown limit falls back conservatively to 256.
        assert_eq!(scan_fd_budget(None, 18), scan_fd_budget(Some(256), 18));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn fd_budget_enforces_shared_cap_raii_drop_and_trip() {
        let temp = TempDir::new().expect("tempdir");
        let budget = FdBudget::with_limit(2);
        assert!(budget.try_reserve());
        let fd1 = CachedFd {
            fd: open_directory(temp.path()).expect("open 1"),
            budget: &budget,
        };
        assert!(budget.try_reserve());
        let fd2 = CachedFd {
            fd: open_directory(temp.path()).expect("open 2"),
            budget: &budget,
        };
        assert_eq!(budget.open_count(), 2);
        assert!(!budget.try_reserve(), "cap must block third reservation");

        drop(fd1);
        assert_eq!(budget.open_count(), 1);
        assert!(budget.try_reserve());
        let fd3 = CachedFd {
            fd: open_directory(temp.path()).expect("open 3"),
            budget: &budget,
        };
        assert_eq!(budget.open_count(), 2);

        // Tripping disables all future reservations even after FDs drop.
        budget.trip();
        assert!(budget.is_exhausted());
        drop(fd2);
        drop(fd3);
        assert_eq!(budget.open_count(), 0);
        assert!(!budget.try_reserve());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn fd_budget_wait_for_drain_waits_for_other_worker_release() {
        let temp = TempDir::new().expect("tempdir");
        let budget = Arc::new(FdBudget::with_limit(2));
        assert!(budget.try_reserve());
        let fd = open_directory(temp.path()).expect("open");
        let holder = Arc::clone(&budget);
        let worker = thread::spawn(move || {
            let cached = CachedFd {
                fd,
                budget: &holder,
            };
            while !holder.is_exhausted() {
                thread::yield_now();
            }
            thread::sleep(std::time::Duration::from_millis(3));
            drop(cached);
        });
        budget.trip();
        assert!(
            budget.wait_for_drain(std::time::Duration::from_millis(200)),
            "wait_for_drain must observe concurrent worker FD release"
        );
        assert_eq!(budget.open_count(), 0);
        worker.join().expect("worker");
    }

    #[test]
    fn promote_stack_work_scales_linearly_with_depth() {
        let mut counts = Vec::new();
        for depth in [48_usize, 96, 192] {
            let temp = TempDir::new().expect("tempdir");
            let root = temp.path();
            let mut cur = root.to_path_buf();
            let mut expected_files = 0_u64;
            for _ in 0..depth {
                let side = cur.join("b");
                fs::create_dir(&side).expect("mkdir side");
                fs::write(side.join("f"), b"x").expect("write");
                expected_files += 1;
                cur = cur.join("a");
                fs::create_dir(&cur).expect("mkdir deep");
            }
            let oracle = scan(
                root,
                ScanOptions {
                    threads: fixed_threads(1),
                    ..options()
                },
            )
            .expect("oracle");
            assert_eq!(oracle.root().files, expected_files);
            let expected_sig = tree_signature(oracle.root());

            let handle = ScanHandle::spawn(
                root.to_path_buf(),
                ScanOptions {
                    threads: fixed_threads(4),
                    ..options()
                },
            );
            let actual = loop {
                if let Some(outcome) = handle.poll() {
                    break outcome.expect("parallel scan");
                }
                thread::sleep(std::time::Duration::from_millis(1));
            };
            let scans = handle.progress.promote_scans.load(Ordering::SeqCst);
            assert_eq!(tree_signature(actual.root()), expected_sig);
            counts.push((depth, scans));
        }
        // Every frame on a worker's stack may be promoted at most once, so
        // total stack-slot inspections across the walk stay O(depth), never
        // O(depth^2).
        for &(depth, scans) in &counts {
            assert!(
                scans <= depth,
                "quadratic promote_stack scans: depth={depth} scans={scans} series={counts:?}"
            );
        }
    }

    #[cfg(unix)]
    struct OracleReport {
        totals: (u64, u64, u32, bool),
        /// True when `max_depth` is active and a non-root symlink target was
        /// encountered at two different descendable depths, so traversal order
        /// chooses the remaining depth budget under that target.
        depth_alias_ambiguity: bool,
    }

    #[cfg(unix)]
    fn slow_fs_oracle_report(root: &Path, opts: &ScanOptions) -> OracleReport {
        use std::collections::hash_map::Entry;
        use std::os::unix::fs::MetadataExt as _;

        #[derive(Default)]
        struct OracleState {
            seen_inodes: FxHashSet<(u64, u64)>,
            /// `None` for the pre-seeded scan root (never races), `Some(depth)`
            /// for a directory claimed through a followed symlink at `depth`.
            seen_dirs: FxHashMap<(u64, u64), Option<usize>>,
            depth_alias_ambiguity: bool,
            bytes: u64,
            files: u64,
            dirs: u32,
            unread: bool,
        }

        fn walk_oracle(
            dir: &Path,
            depth: usize,
            opts: &ScanOptions,
            state: &mut OracleState,
        ) {
            state.dirs += 1;
            let Ok(entries) = fs::read_dir(dir) else {
                state.unread = true;
                return;
            };
            let descend = opts.max_depth.is_none_or(|m| depth < m);
            for entry in entries {
                let Ok(entry) = entry else {
                    state.unread = true;
                    continue;
                };
                let name = entry.file_name();
                if !opts.include_hidden
                    && name.to_string_lossy().starts_with('.')
                {
                    continue;
                }
                let path = entry.path();
                let Ok(lmeta) = fs::symlink_metadata(&path) else {
                    state.unread = true;
                    continue;
                };
                let ft = lmeta.file_type();
                if ft.is_symlink() {
                    if !opts.follow_links {
                        let size = measure(&lmeta, opts.apparent_size);
                        let key = (lmeta.dev(), lmeta.ino());
                        let charge = !opts.dedup_hardlinks
                            || lmeta.nlink() <= 1
                            || state.seen_inodes.insert(key);
                        if charge {
                            state.bytes += size;
                        }
                        continue;
                    }
                    let meta = match fs::metadata(&path) {
                        Ok(meta) => meta,
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {
                            continue;
                        }
                        Err(_) => {
                            state.unread = true;
                            continue;
                        }
                    };
                    if meta.is_dir() {
                        if descend {
                            let key = (meta.dev(), meta.ino());
                            match state.seen_dirs.entry(key) {
                                Entry::Vacant(slot) => {
                                    slot.insert(Some(depth));
                                    walk_oracle(&path, depth + 1, opts, state);
                                }
                                Entry::Occupied(slot) => {
                                    if opts.max_depth.is_some()
                                        && slot.get().is_some_and(|claimed| {
                                            claimed != depth
                                        })
                                    {
                                        state.depth_alias_ambiguity = true;
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    let size = measure(&meta, opts.apparent_size);
                    state.files += 1;
                    let key = (meta.dev(), meta.ino());
                    if !opts.dedup_hardlinks || state.seen_inodes.insert(key) {
                        state.bytes += size;
                    }
                } else if ft.is_dir() {
                    if descend {
                        walk_oracle(&path, depth + 1, opts, state);
                    }
                } else {
                    let size = measure(&lmeta, opts.apparent_size);
                    if ft.is_file() {
                        state.files += 1;
                    }
                    let key = (lmeta.dev(), lmeta.ino());
                    let track = opts.follow_links || lmeta.nlink() > 1;
                    let charge = !opts.dedup_hardlinks
                        || !track
                        || state.seen_inodes.insert(key);
                    if charge {
                        state.bytes += size;
                    }
                }
            }
        }

        let mut state = OracleState::default();
        if opts.follow_links
            && let Ok(meta) = fs::metadata(root)
        {
            state.seen_dirs.insert((meta.dev(), meta.ino()), None);
        }
        walk_oracle(root, 0, opts, &mut state);
        OracleReport {
            totals: (state.bytes, state.files, state.dirs, state.unread),
            depth_alias_ambiguity: state.depth_alias_ambiguity,
        }
    }

    #[cfg(unix)]
    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            cases: 32,
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        #[test]
        fn fixed_and_adaptive_scans_match_filesystem_oracle_across_shapes(
            ops in proptest::collection::vec(
                (0_u8..7, 0_usize..8, 0_usize..6, 0_usize..4096),
                1..40,
            ),
            include_hidden in proptest::bool::ANY,
            dedup_hardlinks in proptest::bool::ANY,
            follow_links in proptest::bool::ANY,
            apparent_size in proptest::bool::ANY,
            max_depth in proptest::option::of(0_usize..4),
            lock_a_dir in proptest::bool::ANY,
        ) {
            use std::os::unix::fs::PermissionsExt as _;

            let temp = TempDir::new().expect("tempdir");
            let outside = TempDir::new().expect("outside");
            let outside_file = write(outside.path(), "ext.bin", 1337);
            let root = temp.path();

            let mut created_dirs = vec![root.to_path_buf()];
            let mut created_files = Vec::new();
            let mut locked_dir: Option<PathBuf> = None;

            for (idx, (kind, parent_idx, name_idx, size)) in
                ops.into_iter().enumerate()
            {
                let parent = &created_dirs[parent_idx % created_dirs.len()];
                let prefix = if name_idx == 0 { ".h" } else { "e" };
                let path = parent.join(format!("{prefix}{idx}"));
                match kind {
                    0 | 1 => {
                        if fs::create_dir(&path).is_ok() {
                            created_dirs.push(path);
                        }
                    }
                    2 | 3 => {
                        if fs::write(&path, vec![(idx % 251) as u8; size])
                            .is_ok()
                        {
                            created_files.push(path);
                        }
                    }
                    4 => {
                        // Hardlink to an existing in-tree file or outside file.
                        let target = if created_files.is_empty() || idx % 3 == 0
                        {
                            &outside_file
                        } else {
                            &created_files[idx % created_files.len()]
                        };
                        let _ = fs::hard_link(target, &path);
                    }
                    5 => {
                        // Symlink to file, directory, root (loop), or dangling.
                        let target: PathBuf = match name_idx % 4 {
                            0 if !created_files.is_empty() => {
                                created_files[idx % created_files.len()].clone()
                            }
                            1 => created_dirs[idx % created_dirs.len()].clone(),
                            2 => root.to_path_buf(),
                            _ => root.join("does-not-exist"),
                        };
                        let _ = std::os::unix::fs::symlink(target, &path);
                    }
                    _ => {
                        // Empty directory or zero-byte file.
                        if idx % 2 == 0 {
                            let _ = fs::create_dir(&path);
                        } else {
                            let _ = fs::File::create(&path);
                        }
                    }
                }
            }

            if lock_a_dir && created_dirs.len() > 1 {
                let target = created_dirs[1].clone();
                if fs::set_permissions(
                    &target,
                    fs::Permissions::from_mode(0o000),
                )
                .is_ok()
                {
                    locked_dir = Some(target);
                }
            }

            let base_opts = ScanOptions {
                apparent_size,
                apfs_clone_metadata: false,
                follow_links,
                include_hidden,
                one_filesystem: true,
                max_depth,
                dedup_hardlinks,
                ..ScanOptions::default()
            };

            let oracle = slow_fs_oracle_report(root, &base_opts);
            let (exp_bytes, exp_files, exp_dirs, exp_unread) = oracle.totals;

            let mut results = Vec::new();
            for threads in [fixed_threads(1), fixed_threads(4), adaptive_threads(4)] {
                let opts = ScanOptions {
                    threads,
                    ..base_opts.clone()
                };
                let handle = ScanHandle::spawn(root.to_path_buf(), opts);
                let tree = loop {
                    if let Some(outcome) = handle.poll() {
                        break outcome.expect("scan");
                    }
                    thread::sleep(std::time::Duration::from_millis(1));
                };
                results.push((threads, tree, handle.progress.preview()));
            }

            if let Some(target) = locked_dir {
                let _ = fs::set_permissions(
                    &target,
                    fs::Permissions::from_mode(0o700),
                );
            }

            let first_sig = tree_signature(results[0].1.root());
            for (threads, tree, preview) in &results {
                let r = tree.root();
                // With `follow_links` and `max_depth`, a directory reachable
                // through symlinks at two different descendable depths gets a
                // different remaining depth budget depending on traversal
                // order, so root totals depend on which alias claims it first.
                if !oracle.depth_alias_ambiguity {
                    proptest::prop_assert_eq!(
                        (r.bytes, r.files, r.dirs, r.read_error()),
                        (exp_bytes, exp_files, exp_dirs, exp_unread),
                        "oracle mismatch for {:?}",
                        threads
                    );
                }
                // Without hardlink dedup or follow_links alias races, every
                // directory's exact totals and structure must agree across all
                // worker budgets and dispatchers.
                if !dedup_hardlinks && !follow_links {
                    proptest::prop_assert_eq!(
                        tree_signature(r),
                        first_sig.clone(),
                        "tree mismatch for {:?}",
                        threads
                    );
                }
                let preview_bytes: u64 =
                    preview.entries.iter().map(|e| e.bytes).sum();
                if dedup_hardlinks {
                    proptest::prop_assert!(
                        preview_bytes >= r.bytes,
                        "preview_bytes={preview_bytes} < root_bytes={}",
                        r.bytes
                    );
                } else {
                    proptest::prop_assert_eq!(
                        preview_bytes,
                        r.bytes,
                        "preview bytes mismatch for {:?}",
                        threads
                    );
                }
            }
        }
    }

    /// A real whole-disk scan, run by hand: `cargo test -p disktree-core
    /// -- --ignored --nocapture whole_disk`. Prints what it found, so the
    /// volume rules can be checked against this machine's mounts.
    #[test]
    #[ignore = "walks the whole disk"]
    fn whole_disk_smoke() {
        let home = std::env::home_dir().expect("a home directory");
        let root = crate::space::volume_root_for(&home).expect("a volume root");
        let started = std::time::Instant::now();
        let tree = scan(&root, ScanOptions::default()).expect("scan");
        let tree = tree.root();
        println!("root {} in {:.1?}", root.display(), started.elapsed());
        println!(
            "total {} files {}",
            crate::size::human_bytes(tree.bytes),
            tree.files
        );
        for child in tree.children().iter().take(14) {
            println!(
                "  {:>10}  {}",
                crate::size::human_bytes(child.bytes),
                child.name()
            );
        }
        let skipped =
            crate::space::foreign_mounts_for(&root).unwrap_or_default();
        println!("left out: {skipped:?}");
        for needle in ["c", "cache", "node_modules", "zzzz"] {
            let started = std::time::Instant::now();
            let found =
                crate::filter::filter(tree, &[], needle).expect("needle");
            println!(
                "filter {needle:?}: {} matches, {} in {:.1?}",
                found.count,
                crate::size::human_bytes(found.bytes),
                started.elapsed()
            );
        }
    }
}
