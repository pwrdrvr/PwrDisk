//! Read-only removal preflight using the remover's directory boundaries.

#[cfg(unix)]
use std::ffi::{CStr, CString, OsStr};
#[cfg(unix)]
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt as _;
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(unix)]
use std::sync::{Arc, OnceLock};

#[cfg(unix)]
use rustix::fs::{AtFlags, CWD, Dir, FileType, Stat, statat};

#[cfg(unix)]
use super::{Volume, open_dir};

/// Entries batched before updating the shared selection budget, avoiding
/// cache-line contention across workers while still stopping wide directories
/// near `maximum`.
const BUDGET_BATCH: usize = 256;

const BOUND_ERROR: &str =
    "Raw removal inspection exceeded its bound; inspect a smaller selection";

/// Why a bounded preflight walk stopped before finishing a target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WalkError {
    /// The caller's visitor stopped the walk (e.g. a cleanable cache found).
    Visitor(String),
    /// A filesystem, permission, or mount-boundary error prevented inspection.
    Io(String),
    /// The shared selection entry budget was exhausted.
    Bound(String),
    /// The caller cancelled the inspection.
    Cancelled,
}

impl WalkError {
    pub fn into_message(self) -> String {
        match self {
            Self::Visitor(message)
            | Self::Io(message)
            | Self::Bound(message) => message,
            Self::Cancelled => "Cache inspection was cancelled".into(),
        }
    }
}

/// Per-invocation operation counters for deterministic performance tests.
/// Isolated per call so concurrent tests never pollute one another and every
/// Rayon worker's calls are accounted for.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct WalkMetrics {
    dir_listings: AtomicUsize,
    entry_stats: AtomicUsize,
    shape_stats: AtomicUsize,
    entries_read: AtomicUsize,
    ancestor_reads: AtomicUsize,
    #[cfg(unix)]
    open_dirs: AtomicUsize,
    #[cfg(unix)]
    peak_open_dirs: AtomicUsize,
}

#[cfg(test)]
impl WalkMetrics {
    pub const fn new() -> Self {
        Self {
            dir_listings: AtomicUsize::new(0),
            entry_stats: AtomicUsize::new(0),
            shape_stats: AtomicUsize::new(0),
            entries_read: AtomicUsize::new(0),
            ancestor_reads: AtomicUsize::new(0),
            #[cfg(unix)]
            open_dirs: AtomicUsize::new(0),
            #[cfg(unix)]
            peak_open_dirs: AtomicUsize::new(0),
        }
    }

    pub fn record_dir_listing(&self) {
        self.dir_listings.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_entry_stat(&self) {
        self.entry_stats.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_shape_stat(&self) {
        self.shape_stats.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_entry_read(&self) {
        self.entries_read.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_ancestor_read(&self) {
        self.ancestor_reads.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(unix)]
    pub fn record_open_dir(&self) {
        let open = self.open_dirs.fetch_add(1, Ordering::Relaxed) + 1;
        self.peak_open_dirs.fetch_max(open, Ordering::Relaxed);
    }

    #[cfg(unix)]
    pub fn record_close_dir(&self) {
        self.open_dirs.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn dir_listings(&self) -> usize {
        self.dir_listings.load(Ordering::Relaxed)
    }

    pub fn entry_stats(&self) -> usize {
        self.entry_stats.load(Ordering::Relaxed)
    }

    pub fn shape_stats(&self) -> usize {
        self.shape_stats.load(Ordering::Relaxed)
    }

    pub fn entries_read(&self) -> usize {
        self.entries_read.load(Ordering::Relaxed)
    }

    pub fn ancestor_reads(&self) -> usize {
        self.ancestor_reads.load(Ordering::Relaxed)
    }

    #[cfg(unix)]
    pub fn open_dirs(&self) -> usize {
        self.open_dirs.load(Ordering::Relaxed)
    }

    #[cfg(unix)]
    pub fn peak_open_dirs(&self) -> usize {
        self.peak_open_dirs.load(Ordering::Relaxed)
    }
}

#[cfg(not(test))]
#[derive(Debug)]
pub struct WalkMetrics;

#[cfg(not(test))]
#[allow(
    clippy::unused_self,
    reason = "No-op instrumentation hooks outside tests keep call sites identical"
)]
impl WalkMetrics {
    pub const fn new() -> Self {
        Self
    }

    pub const fn record_dir_listing(&self) {}

    pub const fn record_entry_stat(&self) {}

    pub const fn record_shape_stat(&self) {}

    pub const fn record_entry_read(&self) {}

    pub const fn record_ancestor_read(&self) {}

    #[cfg(unix)]
    pub const fn record_open_dir(&self) {}

    #[cfg(unix)]
    pub const fn record_close_dir(&self) {}
}

/// An open directory descriptor counted against [`WalkMetrics`] until closed
/// or transferred into a [`TrackedDir`] stream.
#[cfg(unix)]
struct DirFd<'m> {
    fd: Option<OwnedFd>,
    metrics: &'m WalkMetrics,
}

#[cfg(unix)]
impl<'m> DirFd<'m> {
    fn open(
        parent: impl std::os::fd::AsFd,
        name: impl rustix::path::Arg,
        metrics: &'m WalkMetrics,
    ) -> rustix::io::Result<Self> {
        let fd = open_dir(parent, name)?;
        metrics.record_open_dir();
        Ok(Self {
            fd: Some(fd),
            metrics,
        })
    }

    fn dup(
        fd: BorrowedFd<'_>,
        metrics: &'m WalkMetrics,
    ) -> rustix::io::Result<Self> {
        let duplicated = rustix::io::fcntl_dupfd_cloexec(fd, 0)?;
        metrics.record_open_dir();
        Ok(Self {
            fd: Some(duplicated),
            metrics,
        })
    }

    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_ref().expect("open directory").as_fd()
    }

    const fn owned(&self) -> &OwnedFd {
        self.fd.as_ref().expect("open directory")
    }

    fn into_listing(mut self) -> std::io::Result<TrackedDir<'m>> {
        let fd = self.fd.take().expect("open directory");
        self.metrics.record_dir_listing();
        match Dir::new(fd) {
            Ok(dir) => Ok(TrackedDir {
                dir,
                metrics: self.metrics,
            }),
            Err(error) => {
                // `Dir::new` consumes and closes `fd` on error.
                self.metrics.record_close_dir();
                Err(error.into())
            }
        }
    }
}

#[cfg(unix)]
impl Drop for DirFd<'_> {
    fn drop(&mut self) {
        if self.fd.is_some() {
            self.metrics.record_close_dir();
        }
    }
}

#[cfg(unix)]
struct TrackedDir<'m> {
    dir: Dir,
    metrics: &'m WalkMetrics,
}

#[cfg(unix)]
impl Drop for TrackedDir<'_> {
    fn drop(&mut self) {
        self.metrics.record_close_dir();
    }
}

/// Shared selection entry budget and per-target early cancellation flag.
///
/// `visited` is shared across all planned marks in a selection; `stop` cancels
/// only sibling workers of the current target so Review can still inspect
/// subsequent marks after one mark is refused for holding a cache. An optional
/// `external_cancel` flag lets the UI abort an abandoned inspection across all
/// workers and marks.
#[derive(Debug)]
pub struct Budget<'a> {
    visited: &'a AtomicUsize,
    maximum: usize,
    stop: AtomicBool,
    external_cancel: Option<&'a AtomicBool>,
}

impl<'a> Budget<'a> {
    #[cfg(all(test, unix))]
    pub const fn new(visited: &'a AtomicUsize, maximum: usize) -> Self {
        Self {
            visited,
            maximum,
            stop: AtomicBool::new(false),
            external_cancel: None,
        }
    }

    pub const fn with_cancel(
        visited: &'a AtomicUsize,
        maximum: usize,
        cancel: &'a AtomicBool,
    ) -> Self {
        Self {
            visited,
            maximum,
            stop: AtomicBool::new(false),
            external_cancel: Some(cancel),
        }
    }

    pub fn externally_cancelled(&self) -> bool {
        self.external_cancel
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.externally_cancelled()
    }

    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Batch size for the next listing chunk: `BUDGET_BATCH` when plenty of
    /// budget remains, shrinking to `remaining + 1` near the cap so wide
    /// directories stop reading right when the bound is crossed.
    pub fn batch_limit(&self) -> usize {
        let seen = self.visited.load(Ordering::Relaxed);
        self.maximum
            .saturating_sub(seen)
            .saturating_add(1)
            .min(BUDGET_BATCH)
    }

    pub fn claim(&self, count: usize) -> Result<(), WalkError> {
        if self.externally_cancelled() {
            return Err(WalkError::Cancelled);
        }
        if count == 0 || self.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let previous = self.visited.fetch_add(count, Ordering::Relaxed);
        if previous.saturating_add(count) > self.maximum {
            self.cancel();
            return Err(WalkError::Bound(BOUND_ERROR.into()));
        }
        Ok(())
    }
}

/// Single-pass directory observer driven by [`inspect`].
#[cfg(unix)]
pub trait Visitor: Sync {
    type DirState;

    fn visit_non_dir(&self, _path: &Path) -> Result<(), String> {
        Ok(())
    }

    fn enter_dir(&self, path: &Path) -> Result<Self::DirState, String>;

    fn see_child(
        &self,
        state: &mut Self::DirState,
        dir_path: &Path,
        name: &OsStr,
        kind: FileType,
    );

    fn finish_dir(
        &self,
        path: &Path,
        dir: BorrowedFd<'_>,
        state: Self::DirState,
        metrics: &WalkMetrics,
    ) -> Result<(), String>;
}

#[cfg(unix)]
fn entry_stat(
    parent: impl std::os::fd::AsFd,
    name: impl rustix::path::Arg,
    metrics: &WalkMetrics,
) -> rustix::io::Result<Stat> {
    metrics.record_entry_stat();
    statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
}

#[cfg(unix)]
fn open_child<'m>(
    parent: BorrowedFd<'_>,
    name: &CStr,
    child_path: &Path,
    top: &Volume,
    metrics: &'m WalkMetrics,
) -> Result<DirFd<'m>, WalkError> {
    let dir = DirFd::open(parent, name, metrics).map_err(|error| {
        WalkError::Io(format!("Cannot open {}: {error}", child_path.display()))
    })?;
    let volume = Volume::of(dir.owned()).map_err(|error| {
        WalkError::Io(format!(
            "Cannot inspect {}: {error}",
            child_path.display()
        ))
    })?;
    if !top.contains(&volume) {
        return Err(WalkError::Io(format!(
            "Cannot inspect {}: another filesystem is mounted there",
            child_path.display()
        )));
    }
    Ok(dir)
}

#[cfg(unix)]
fn record_error(
    budget: &Budget<'_>,
    first_error: &OnceLock<WalkError>,
    error: WalkError,
) {
    let _ = first_error.set(error);
    budget.cancel();
}

/// Inspect every entry without giving descendant paths to the kernel.
///
/// Full paths can exceed `PATH_MAX` even though each component is legal.
/// Each directory is listed once via `d_type`, falling back to `statat` only
/// when the filesystem reports `FileType::Unknown`. Single-child chains loop
/// in place with one descriptor, and branching directories spawn children onto
/// `rayon::scope` with one shared `Arc<DirFd>` parent descriptor so neither
/// worker call stacks nor open descriptors grow with directory width or
/// branching depth.
#[cfg(unix)]
pub fn inspect<V: Visitor>(
    path: &Path,
    budget: &Budget<'_>,
    visitor: &V,
    metrics: &WalkMetrics,
) -> Result<(), WalkError> {
    crate::scan::walk_pool()
        .install(|| inspect_in_current_pool(path, budget, visitor, metrics))
}

/// Same traversal as [`inspect`], using whichever Rayon pool the caller is
/// installed on (for deterministic single-worker and differential tests).
#[cfg(unix)]
pub fn inspect_in_current_pool<V: Visitor>(
    path: &Path,
    budget: &Budget<'_>,
    visitor: &V,
    metrics: &WalkMetrics,
) -> Result<(), WalkError> {
    if budget.externally_cancelled() {
        return Err(WalkError::Cancelled);
    }
    if budget.stopped() {
        return Ok(());
    }
    let failure = |error| {
        WalkError::Io(format!("Cannot inspect {}: {error}", path.display()))
    };
    let stat = entry_stat(CWD, path, metrics).map_err(failure)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        budget.claim(1)?;
        return visitor.visit_non_dir(path).map_err(WalkError::Visitor);
    }
    let dir = DirFd::open(CWD, path, metrics).map_err(failure)?;
    let top = Volume::of(dir.owned()).map_err(|error| {
        WalkError::Io(format!("Cannot inspect {}: {error}", path.display()))
    })?;
    budget.claim(1)?;
    let first_error = OnceLock::new();
    rayon::scope(|scope| {
        walk_dir(
            scope,
            dir,
            path.to_owned(),
            &top,
            budget,
            visitor,
            metrics,
            &first_error,
        );
    });
    if let Some(error) = first_error.into_inner() {
        return Err(error);
    }
    if budget.externally_cancelled() {
        return Err(WalkError::Cancelled);
    }
    Ok(())
}

#[cfg(unix)]
#[allow(
    clippy::too_many_arguments,
    reason = "Scoped worker references stay flat instead of boxing a context"
)]
fn walk_dir<'scope, V: Visitor>(
    scope: &rayon::Scope<'scope>,
    mut dir: DirFd<'scope>,
    mut current: PathBuf,
    top: &'scope Volume,
    budget: &'scope Budget<'scope>,
    visitor: &'scope V,
    metrics: &'scope WalkMetrics,
    first_error: &'scope OnceLock<WalkError>,
) {
    loop {
        if budget.stopped() {
            return;
        }
        let mut state = match visitor.enter_dir(&current) {
            Ok(state) => state,
            Err(error) => {
                record_error(budget, first_error, WalkError::Visitor(error));
                return;
            }
        };
        let mut listing = match dir.into_listing() {
            Ok(listing) => listing,
            Err(error) => {
                record_error(
                    budget,
                    first_error,
                    WalkError::Io(format!(
                        "Cannot list {}: {error}",
                        current.display()
                    )),
                );
                return;
            }
        };
        let mut subdirs: Vec<CString> = Vec::new();
        let mut pending_entries = 0_usize;
        let mut flush_at = budget.batch_limit();
        let mut bound_error: Option<WalkError> = None;

        while let Some(entry) = listing.dir.next() {
            if budget.stopped() {
                return;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    record_error(
                        budget,
                        first_error,
                        WalkError::Io(format!(
                            "Cannot list {}: {error}",
                            current.display()
                        )),
                    );
                    return;
                }
            };
            let name = entry.file_name();
            if name == c"." || name == c".." {
                continue;
            }
            metrics.record_entry_read();
            let mut kind = entry.file_type();
            if kind == FileType::Unknown {
                let parent = match listing.dir.fd() {
                    Ok(fd) => fd,
                    Err(error) => {
                        record_error(
                            budget,
                            first_error,
                            WalkError::Io(format!(
                                "Cannot inspect {}: {error}",
                                current.display()
                            )),
                        );
                        return;
                    }
                };
                let stat = match entry_stat(parent, name, metrics) {
                    Ok(stat) => stat,
                    Err(error) => {
                        let entry_path =
                            current.join(OsStr::from_bytes(name.to_bytes()));
                        record_error(
                            budget,
                            first_error,
                            WalkError::Io(format!(
                                "Cannot inspect {}: {error}",
                                entry_path.display()
                            )),
                        );
                        return;
                    }
                };
                kind = FileType::from_raw_mode(stat.st_mode);
            }
            let os_name = OsStr::from_bytes(name.to_bytes());
            visitor.see_child(&mut state, &current, os_name, kind);
            if kind == FileType::Directory {
                subdirs.push(name.to_owned());
            }
            // Reserve both files and subdirectories against the selection
            // budget during listing so a wide tree of subdirectories cannot
            // drain an unbounded directory stream or grow `subdirs` past the
            // cap. Each child directory is therefore already accounted for
            // before its own `walk_dir` begins.
            pending_entries += 1;
            if pending_entries >= flush_at {
                if let Err(error) = budget.claim(pending_entries) {
                    bound_error = Some(error);
                    break;
                }
                pending_entries = 0;
                flush_at = budget.batch_limit();
            }
        }

        let dir_fd = match listing.dir.fd() {
            Ok(fd) => fd,
            Err(error) => {
                record_error(
                    budget,
                    first_error,
                    WalkError::Io(format!(
                        "Cannot inspect {}: {error}",
                        current.display()
                    )),
                );
                return;
            }
        };
        // Check this directory's own shape before failing on children's budget
        // so a relocated cache root is still recognized even if it holds more
        // entries than the selection bound.
        if let Err(error) = visitor.finish_dir(&current, dir_fd, state, metrics)
        {
            record_error(budget, first_error, WalkError::Visitor(error));
            return;
        }
        if let Some(error) = bound_error {
            record_error(budget, first_error, error);
            return;
        }
        if pending_entries > 0
            && let Err(error) = budget.claim(pending_entries)
        {
            record_error(budget, first_error, error);
            return;
        }
        if budget.stopped() {
            return;
        }

        match subdirs.len() {
            0 => return,
            1 => {
                let child_name = &subdirs[0];
                let child_path =
                    current.join(OsStr::from_bytes(child_name.as_bytes()));
                let child_dir = match open_child(
                    dir_fd,
                    child_name,
                    &child_path,
                    top,
                    metrics,
                ) {
                    Ok(fd) => fd,
                    Err(error) => {
                        record_error(budget, first_error, error);
                        return;
                    }
                };
                drop(listing);
                dir = child_dir;
                current = child_path;
            }
            _ => {
                // Keep one shared parent fd while dropping `Dir` (`!Sync`),
                // then spawn each child onto `scope` so branching trees never
                // recurse on the worker stack and release `parent_fd` as soon
                // as their direct children are opened.
                let parent_fd = match DirFd::dup(dir_fd, metrics) {
                    Ok(fd) => Arc::new(fd),
                    Err(error) => {
                        record_error(
                            budget,
                            first_error,
                            WalkError::Io(format!(
                                "Cannot inspect {}: {error}",
                                current.display()
                            )),
                        );
                        return;
                    }
                };
                drop(listing);
                let parent_path = Arc::new(current);
                for child_name in subdirs {
                    if budget.stopped() {
                        break;
                    }
                    let parent_fd = Arc::clone(&parent_fd);
                    let parent_path = Arc::clone(&parent_path);
                    scope.spawn(move |scope| {
                        if budget.stopped() {
                            return;
                        }
                        let child_path = parent_path
                            .join(OsStr::from_bytes(child_name.as_bytes()));
                        let child_dir = match open_child(
                            parent_fd.as_fd(),
                            &child_name,
                            &child_path,
                            top,
                            metrics,
                        ) {
                            Ok(fd) => fd,
                            Err(error) => {
                                record_error(budget, first_error, error);
                                return;
                            }
                        };
                        drop(parent_fd);
                        drop(parent_path);
                        walk_dir(
                            scope,
                            child_dir,
                            child_path,
                            top,
                            budget,
                            visitor,
                            metrics,
                            first_error,
                        );
                    });
                }
                return;
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use proptest::prelude::*;

    use super::*;

    fn pool(threads: usize) -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .expect("pool")
    }

    struct Recorder {
        found: Mutex<BTreeMap<PathBuf, bool>>,
    }

    impl Recorder {
        const fn new() -> Self {
            Self {
                found: Mutex::new(BTreeMap::new()),
            }
        }

        fn into_map(self) -> BTreeMap<PathBuf, bool> {
            self.found.into_inner().expect("recorder")
        }
    }

    impl Visitor for Recorder {
        type DirState = ();

        fn visit_non_dir(&self, path: &Path) -> Result<(), String> {
            self.found
                .lock()
                .expect("recorder")
                .insert(path.to_owned(), false);
            Ok(())
        }

        fn enter_dir(&self, path: &Path) -> Result<(), String> {
            self.found
                .lock()
                .expect("recorder")
                .insert(path.to_owned(), true);
            Ok(())
        }

        fn see_child(
            &self,
            (): &mut (),
            dir_path: &Path,
            name: &OsStr,
            kind: FileType,
        ) {
            if kind != FileType::Directory {
                self.found
                    .lock()
                    .expect("recorder")
                    .insert(dir_path.join(name), false);
            }
        }

        fn finish_dir(
            &self,
            _: &Path,
            _: BorrowedFd<'_>,
            (): (),
            _: &WalkMetrics,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bulk_inspection_refuses_a_real_nested_mount_before_visiting_it() {
        use std::os::unix::fs::MetadataExt as _;

        let temp = tempfile::tempdir_in("/tmp").expect("fixture");
        let root = temp.path().canonicalize().expect("root");
        let mounted = root.join("mounted");
        let _image = crate::test_paths::DiskImage::mount_at(&mounted);
        let foreign = mounted.join("keep");
        std::fs::write(&foreign, b"outside the root volume").expect("file");
        assert_ne!(
            std::fs::metadata(&root).expect("root device").dev(),
            std::fs::metadata(&mounted).expect("mounted device").dev()
        );
        let recorder = Recorder::new();
        let visited = AtomicUsize::new(0);
        let budget = Budget::new(&visited, usize::MAX);
        let metrics = WalkMetrics::default();
        let reason = inspect(&root, &budget, &recorder, &metrics)
            .expect_err("foreign volume");
        assert!(
            matches!(&reason, WalkError::Io(message) if message.contains("another filesystem")),
            "{reason:?}"
        );
        assert_eq!(metrics.open_dirs(), 0);
        let seen = recorder.into_map();
        assert!(!seen.keys().any(|path| path.starts_with(&mounted)));
        assert_eq!(
            std::fs::read(&foreign).expect("untouched"),
            b"outside the root volume"
        );
    }

    #[test]
    fn bulk_inspection_refuses_a_directory_renamed_after_listing() {
        struct RenameSibling {
            root: PathBuf,
            renamed: AtomicBool,
        }

        impl Visitor for RenameSibling {
            type DirState = ();

            fn enter_dir(&self, path: &Path) -> Result<(), String> {
                if path != self.root
                    && !self.renamed.swap(true, Ordering::SeqCst)
                {
                    let other = if path.ends_with("a") { "b" } else { "a" };
                    std::fs::rename(
                        self.root.join(other),
                        self.root.join("new"),
                    )
                    .expect("rename listed sibling");
                }
                Ok(())
            }

            fn see_child(&self, (): &mut (), _: &Path, _: &OsStr, _: FileType) {
            }

            fn finish_dir(
                &self,
                _: &Path,
                _: BorrowedFd<'_>,
                (): (),
                _: &WalkMetrics,
            ) -> Result<(), String> {
                Ok(())
            }
        }

        let temp = tempfile::tempdir_in("/tmp").expect("fixture");
        let root = temp.path().canonicalize().expect("root");
        for name in ["a", "b"] {
            let dir = root.join(name);
            std::fs::create_dir(&dir).expect("directory");
            std::fs::write(dir.join("payload"), b"still selected")
                .expect("file");
        }
        let visitor = RenameSibling {
            root: root.clone(),
            renamed: AtomicBool::new(false),
        };
        let visited = AtomicUsize::new(0);
        let budget = Budget::new(&visited, usize::MAX);
        let metrics = WalkMetrics::default();
        let error = pool(1)
            .install(|| {
                inspect_in_current_pool(&root, &budget, &visitor, &metrics)
            })
            .expect_err("inspection missed the renamed directory");
        assert!(
            matches!(&error, WalkError::Io(message) if message.contains("Cannot open")),
            "{error:?}"
        );
        assert_eq!(metrics.open_dirs(), 0);
        assert!(root.join("new/payload").is_file());
    }

    /// Branching directories must actually fan out across workers instead of
    /// serializing on one thread. Two sibling branches synchronize on a timed
    /// condvar: parallel execution finishes immediately, while a sequential
    /// walk never reaches two concurrent branches.
    #[test]
    fn inspection_fans_out_across_parallel_workers() {
        struct Rendezvous {
            root: PathBuf,
            state: Mutex<usize>,
            ready: Condvar,
        }

        impl Visitor for Rendezvous {
            type DirState = ();

            #[allow(
                clippy::significant_drop_tightening,
                reason = "Condvar::wait_timeout_while consumes the MutexGuard"
            )]
            fn enter_dir(&self, path: &Path) -> Result<(), String> {
                if path == self.root {
                    return Ok(());
                }
                let reached = {
                    let mut active = self.state.lock().expect("state");
                    *active += 1;
                    if *active >= 2 {
                        drop(active);
                        self.ready.notify_all();
                        true
                    } else {
                        let (guard, _) = self
                            .ready
                            .wait_timeout_while(
                                active,
                                Duration::from_secs(2),
                                |count| *count < 2,
                            )
                            .expect("wait");
                        *guard >= 2
                    }
                };
                if !reached {
                    return Err(
                        "sibling branches did not run in parallel".into()
                    );
                }
                Ok(())
            }

            fn see_child(&self, (): &mut (), _: &Path, _: &OsStr, _: FileType) {
            }

            fn finish_dir(
                &self,
                _: &Path,
                _: BorrowedFd<'_>,
                (): (),
                _: &WalkMetrics,
            ) -> Result<(), String> {
                Ok(())
            }
        }

        let temp = tempfile::tempdir_in("/tmp").expect("fixture");
        let root = temp.path().canonicalize().expect("root");
        std::fs::create_dir(root.join("branch-a")).expect("branch-a");
        std::fs::create_dir(root.join("branch-b")).expect("branch-b");
        let visitor = Rendezvous {
            root: root.clone(),
            state: Mutex::new(0),
            ready: Condvar::new(),
        };
        let visited = AtomicUsize::new(0);
        let budget = Budget::new(&visited, usize::MAX);
        let metrics = WalkMetrics::default();
        pool(2)
            .install(|| {
                inspect_in_current_pool(&root, &budget, &visitor, &metrics)
            })
            .expect("branches ran concurrently");
        assert_eq!(metrics.dir_listings(), 3);
        assert_eq!(metrics.open_dirs(), 0);
    }

    /// A wide directory with hundreds of subdirectories must keep concurrent
    /// open directory descriptors bounded by O(workers * depth), never
    /// O(width). Tracking peak open descriptors falsifies eager sibling opens
    /// even when the OS `RLIMIT_NOFILE` is high.
    #[test]
    fn inspection_handles_wide_directories_without_exhausting_descriptors() {
        let temp = tempfile::tempdir_in("/tmp").expect("fixture");
        let root = temp.path().canonicalize().expect("root");
        let width = 400_usize;
        let workers = 8_usize;
        for index in 0..width {
            let child = root.join(format!("dir-{index:03}"));
            std::fs::create_dir(&child).expect("child");
            std::fs::write(child.join("leaf"), b"x").expect("leaf");
        }
        let recorder = Recorder::new();
        let visited = AtomicUsize::new(0);
        let budget = Budget::new(&visited, usize::MAX);
        let metrics = WalkMetrics::default();
        pool(workers)
            .install(|| {
                inspect_in_current_pool(&root, &budget, &recorder, &metrics)
            })
            .expect("wide directory");
        assert_eq!(visited.load(Ordering::Relaxed), 1 + width * 2);
        assert_eq!(metrics.dir_listings(), 1 + width);
        assert!(metrics.entry_stats() <= 1);
        assert_eq!(metrics.open_dirs(), 0);
        // At most the shared parent fd (plus brief dup overlap) and one active
        // child fd per worker; never proportional to `width` (400).
        let bound = workers + 2;
        assert!(
            metrics.peak_open_dirs() <= bound,
            "peak open descriptors {} exceeded O(workers) bound {bound} for width {width}",
            metrics.peak_open_dirs()
        );
    }

    /// Deep trees must not recurse on the worker call stack: single-child
    /// chains tail-loop in O(1) descriptors (`<= 2`), and deep branching comb
    /// trees (2 subdirectories per level) run on a small worker stack while
    /// keeping descriptors bounded by `O(depth + workers)` regardless of
    /// filesystem `readdir` order.
    #[test]
    fn inspection_walks_deep_branching_comb_without_stack_or_fd_growth() {
        use rustix::fs::{Mode, mkdirat};

        let depth = 300_usize;

        // 1. Single-child chain: tail-loop drops each parent before descending.
        let chain_temp = tempfile::tempdir_in("/tmp").expect("chain fixture");
        let chain_root = chain_temp.path().canonicalize().expect("chain root");
        let mut dir = open_dir(CWD, &chain_root).expect("open chain root");
        for _ in 0..depth {
            mkdirat(&dir, "n", Mode::RWXU).expect("next");
            dir = open_dir(&dir, "n").expect("descend");
        }
        drop(dir);

        let visited = AtomicUsize::new(0);
        let budget = Budget::new(&visited, usize::MAX);
        let metrics = WalkMetrics::default();
        let recorder = Recorder::new();
        pool(2)
            .install(|| {
                inspect_in_current_pool(
                    &chain_root,
                    &budget,
                    &recorder,
                    &metrics,
                )
            })
            .expect("deep chain");
        assert_eq!(visited.load(Ordering::Relaxed), 1 + depth);
        assert_eq!(metrics.dir_listings(), 1 + depth);
        assert_eq!(metrics.open_dirs(), 0);
        assert!(
            metrics.peak_open_dirs() <= 2,
            "single-child chain should hold at most 2 FDs, peaked at {}",
            metrics.peak_open_dirs()
        );

        // 2. Branching comb (2 subdirs per level) on a small explicit thread
        //    stack (512 KiB) so recursive per-level Rayon frames would
        //    overflow while `scope.spawn` runs in O(1) stack depth.
        //    Depending on filesystem `readdir` order, LIFO scheduling may
        //    descend `"n"` before visiting sibling `"l"`, legitimately keeping
        //    up to one shared `parent_fd` per unfinished level (`O(depth)`),
        //    never `O(total_dirs)`.
        let temp = tempfile::tempdir_in("/tmp").expect("fixture");
        let root = temp.path().canonicalize().expect("root");
        let mut dir = open_dir(CWD, &root).expect("open root");
        for _ in 0..depth {
            mkdirat(&dir, "l", Mode::RWXU).expect("leaf");
            mkdirat(&dir, "n", Mode::RWXU).expect("next");
            dir = open_dir(&dir, "n").expect("descend");
        }
        drop(dir);

        let visited = AtomicUsize::new(0);
        let budget = Budget::new(&visited, usize::MAX);
        let metrics = WalkMetrics::default();
        let recorder = Recorder::new();
        let num_workers = 2_usize;
        let workers = rayon::ThreadPoolBuilder::new()
            .num_threads(num_workers)
            .stack_size(512 * 1024)
            .build()
            .expect("small-stack pool");
        workers
            .install(|| {
                inspect_in_current_pool(&root, &budget, &recorder, &metrics)
            })
            .expect("deep comb");
        assert_eq!(visited.load(Ordering::Relaxed), 1 + depth * 2);
        assert_eq!(metrics.dir_listings(), 1 + depth * 2);
        assert_eq!(metrics.open_dirs(), 0);
        let fd_bound = depth + num_workers * 2;
        assert!(
            metrics.peak_open_dirs() <= fd_bound,
            "peak open descriptors {} exceeded O(depth + workers) bound {fd_bound} for depth {depth}",
            metrics.peak_open_dirs()
        );
    }

    /// A wide directory of files OR subdirectories must stop reading entries
    /// once the selection budget is crossed, rather than draining the entire
    /// directory stream or queuing unbounded subdirectory names.
    #[test]
    fn listing_stops_at_selection_bound_for_both_files_and_subdirectories() {
        for subdirs in [false, true] {
            let temp = tempfile::tempdir_in("/tmp").expect("fixture");
            let root = temp.path().canonicalize().expect("root");
            let total_children = BUDGET_BATCH * 3;
            for index in 0..total_children {
                let path = root.join(format!("e-{index:04}"));
                if subdirs {
                    std::fs::create_dir(&path).expect("subdir");
                } else {
                    std::fs::write(&path, b"x").expect("file");
                }
            }
            for maximum in [1_usize, 10, BUDGET_BATCH + 40] {
                let recorder = Recorder::new();
                let visited = AtomicUsize::new(0);
                let budget = Budget::new(&visited, maximum);
                let metrics = WalkMetrics::default();
                let error = pool(4)
                    .install(|| {
                        inspect_in_current_pool(
                            &root, &budget, &recorder, &metrics,
                        )
                    })
                    .expect_err("must refuse past bound");
                assert!(
                    matches!(&error, WalkError::Bound(message) if message.contains("exceeded its bound")),
                    "subdirs={subdirs}, maximum={maximum}: {error:?}"
                );
                assert_eq!(metrics.open_dirs(), 0);
                assert_eq!(
                    metrics.dir_listings(),
                    1,
                    "subdirs={subdirs}, maximum={maximum}: must not descend past bound"
                );
                // Root claims 1, so listing must break on entry `maximum`
                // rather than draining all `total_children` entries.
                assert_eq!(
                    metrics.entries_read(),
                    maximum,
                    "subdirs={subdirs}, maximum={maximum}: read {} of {total_children}",
                    metrics.entries_read()
                );
                assert!(visited.load(Ordering::Relaxed) > maximum);
            }
        }
    }

    fn oracle(path: &Path, relative: &Path, out: &mut BTreeMap<PathBuf, bool>) {
        let directory = std::fs::symlink_metadata(path)
            .expect("oracle metadata")
            .is_dir();
        out.insert(relative.to_owned(), directory);
        if directory {
            for entry in std::fs::read_dir(path).expect("oracle listing") {
                let entry = entry.expect("oracle entry");
                oracle(&entry.path(), &relative.join(entry.file_name()), out);
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 32,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        // A flat listing with both files and symlinks must agree with the
        // filesystem without per-file or per-symlink metadata syscalls.
        // This operation bound is independent of disk speed.
        #[test]
        fn bulk_inspection_matches_the_filesystem_without_per_file_stats(
            files in 2_usize..40,
            links in 2_usize..40,
        ) {
            let temp = tempfile::tempdir_in("/tmp").expect("fixture");
            let outside = tempfile::tempdir_in("/tmp").expect("outside");
            let root = temp.path().canonicalize().expect("root");
            let mut expected = BTreeSet::new();
            expected.insert(root.clone());
            for index in 0..files {
                let path = root.join(format!("file-{index}"));
                std::fs::write(&path, [b'x'; 17]).expect("file");
                expected.insert(path);
            }
            for index in 0..links {
                let path = root.join(format!("link-{index}"));
                let target = match index % 3 {
                    0 => root.join("file-0"),
                    1 => outside.path().to_path_buf(),
                    _ => PathBuf::from("dangling-target"),
                };
                std::os::unix::fs::symlink(target, &path).expect("symlink");
                expected.insert(path);
            }
            let recorder = Recorder::new();
            let visited = AtomicUsize::new(0);
            let budget = Budget::new(&visited, usize::MAX);
            let metrics = WalkMetrics::default();
            inspect(&root, &budget, &recorder, &metrics).expect("inspect");
            let found: BTreeSet<_> = recorder.into_map().into_keys().collect();
            prop_assert_eq!(found, expected);
            prop_assert_eq!(metrics.dir_listings(), 1);
            prop_assert_eq!(metrics.open_dirs(), 0);
            prop_assert!(
                metrics.entry_stats() <= 1,
                "listing {} files and {} symlinks made {} individual stats",
                files,
                links,
                metrics.entry_stats()
            );
        }

        // A second traversal, using lstat and no d_type shortcut, is the
        // oracle for descendants and link boundaries under both root aliases
        // and both single-worker and multi-worker pools.
        #[test]
        fn bulk_inspection_matches_a_nofollow_oracle(
            kinds in prop::collection::vec(0_u8..4, 1..40),
        ) {
            let temp = tempfile::tempdir_in("/tmp").expect("fixture");
            let outside = tempfile::tempdir_in("/tmp").expect("outside");
            std::fs::write(outside.path().join("keep"), b"outside")
                .expect("outside file");
            for (index, kind) in kinds.into_iter().enumerate() {
                let parent = temp.path().join(format!("a/{}/b", index % 3));
                std::fs::create_dir_all(&parent).expect("parents");
                let path = parent.join(format!("{index}-é-\\-\n"));
                match kind {
                    0 => std::fs::create_dir(&path).expect("directory"),
                    1 => std::fs::write(&path, b"payload").expect("file"),
                    2 => std::os::unix::fs::symlink(outside.path(), &path)
                        .expect("directory link"),
                    _ => std::os::unix::fs::symlink("missing", &path)
                        .expect("dangling link"),
                }
            }
            let canonical = temp.path().canonicalize().expect("canonical");
            let mut expected = BTreeMap::new();
            oracle(&canonical, Path::new(""), &mut expected);
            let expected_dirs = expected.values().filter(|&&dir| dir).count();
            for threads in [1, 4] {
                let workers = pool(threads);
                for root in [temp.path(), canonical.as_path()] {
                    let recorder = Recorder::new();
                    let visited = AtomicUsize::new(0);
                    let budget = Budget::new(&visited, usize::MAX);
                    let metrics = WalkMetrics::default();
                    workers
                        .install(|| {
                            inspect_in_current_pool(
                                root, &budget, &recorder, &metrics,
                            )
                        })
                        .expect("inspect");
                    let found: BTreeMap<_, _> = recorder
                        .into_map()
                        .into_iter()
                        .map(|(path, is_dir)| {
                            (
                                path.strip_prefix(root)
                                    .expect("under root")
                                    .to_owned(),
                                is_dir,
                            )
                        })
                        .collect();
                    prop_assert_eq!(&found, &expected);
                    prop_assert_eq!(
                        visited.load(Ordering::Relaxed),
                        expected.len()
                    );
                    prop_assert_eq!(metrics.dir_listings(), expected_dirs);
                    prop_assert_eq!(metrics.open_dirs(), 0);
                    prop_assert!(metrics.entry_stats() <= 1);
                }
            }
            prop_assert!(outside.path().join("keep").exists());
        }
    }
}
