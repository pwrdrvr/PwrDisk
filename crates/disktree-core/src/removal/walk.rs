//! Read-only removal preflight using the remover's directory boundaries.

#[cfg(unix)]
use std::ffi::{CStr, CString, OsStr};
#[cfg(unix)]
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt as _;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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
    peak_buffered_dirs: AtomicUsize,
    peak_queued_dirs: AtomicUsize,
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
            peak_buffered_dirs: AtomicUsize::new(0),
            peak_queued_dirs: AtomicUsize::new(0),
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

    pub fn record_buffered_dirs(&self, count: usize) {
        self.peak_buffered_dirs.fetch_max(count, Ordering::Relaxed);
    }

    pub fn peak_buffered_dirs(&self) -> usize {
        self.peak_buffered_dirs.load(Ordering::Relaxed)
    }

    fn record_queued_dirs(&self, count: usize) {
        self.peak_queued_dirs.fetch_max(count, Ordering::Relaxed);
    }

    pub fn peak_queued_dirs(&self) -> usize {
        self.peak_queued_dirs.load(Ordering::Relaxed)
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

    pub const fn record_buffered_dirs(&self, _count: usize) {}

    const fn record_queued_dirs(&self, _count: usize) {}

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

/// One name of lookahead keeps single-child chains on the tail path. The
/// other name is dispatched as soon as the listing sees a second child.
pub struct ListingProgress<T> {
    child: Option<T>,
    entries: usize,
    flush_at: usize,
}

impl<T> ListingProgress<T> {
    pub(crate) fn new(budget: &Budget<'_>) -> Self {
        Self {
            child: None,
            entries: 0,
            flush_at: budget.batch_limit(),
        }
    }

    pub(crate) fn count(
        &mut self,
        budget: &Budget<'_>,
    ) -> Result<(), WalkError> {
        if self.entries == 0 && budget.maximum != usize::MAX {
            self.flush_at = budget.batch_limit();
        }
        self.entries += 1;
        if self.entries >= self.flush_at {
            self.flush(budget)?;
        }
        Ok(())
    }

    pub(crate) fn offer(
        &mut self,
        child: T,
        budget: &Budget<'_>,
        metrics: &WalkMetrics,
    ) -> Result<Option<T>, WalkError> {
        let previous = self.child.replace(child);
        metrics.record_buffered_dirs(1 + usize::from(previous.is_some()));
        // An admitted child can start another listing immediately. With a
        // finite budget, charge the parent's entries before that can happen.
        if previous.is_some() && budget.maximum != usize::MAX {
            self.flush(budget)?;
        }
        Ok(previous)
    }

    pub(crate) fn flush(
        &mut self,
        budget: &Budget<'_>,
    ) -> Result<(), WalkError> {
        budget.claim(std::mem::take(&mut self.entries))
    }

    pub(crate) fn finish(&mut self) -> DirStep<T> {
        self.child.take().map_or(DirStep::Done, DirStep::Last)
    }
}

pub enum DirStep<T> {
    Branch(T),
    Last(T),
    Done,
}

/// Backend-specific listing and boundary checks. A job is a child that can
/// be opened by another worker without sharing the parent's listing cursor.
pub trait DirectoryWalk: Sync {
    type Frame;
    type Child;
    type Job: Send;

    fn step(
        &self,
        frame: &mut Self::Frame,
    ) -> Result<DirStep<Self::Child>, WalkError>;
    fn descend(
        &self,
        frame: &Self::Frame,
        child: Self::Child,
    ) -> Result<Self::Frame, WalkError>;
    fn job(
        &self,
        frame: &mut Self::Frame,
        child: Self::Child,
    ) -> Result<Self::Job, WalkError>;
    fn resume(&self, job: Self::Job) -> Result<Self::Frame, WalkError>;
}

struct DirQueue {
    pending: AtomicUsize,
    maximum: usize,
}

impl DirQueue {
    fn reserve(&self, metrics: &WalkMetrics) -> Option<QueuedDir<'_>> {
        let old = self
            .pending
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |pending| {
                (pending < self.maximum).then_some(pending + 1)
            })
            .ok()?;
        metrics.record_queued_dirs(old + 1);
        Some(QueuedDir(self))
    }
}

struct QueuedDir<'a>(&'a DirQueue);

impl Drop for QueuedDir<'_> {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Traversal<'a> {
    budget: &'a Budget<'a>,
    metrics: &'a WalkMetrics,
    queue: DirQueue,
    first_error: OnceLock<WalkError>,
}

impl Traversal<'_> {
    fn record(&self, error: WalkError) {
        let _ = self.first_error.set(error);
        self.budget.cancel();
    }

    fn walk<'scope, W: DirectoryWalk>(
        &'scope self,
        scope: &rayon::Scope<'scope>,
        walker: &'scope W,
        mut frame: W::Frame,
    ) -> Result<(), WalkError> {
        let mut parents = Vec::new();
        loop {
            if self.budget.stopped() {
                return Ok(());
            }
            match walker.step(&mut frame)? {
                DirStep::Branch(child) => {
                    if let Some(queued) = self.queue.reserve(self.metrics) {
                        let job = walker.job(&mut frame, child)?;
                        scope.spawn(move |scope| {
                            drop(queued);
                            if !self.budget.stopped()
                                && let Err(error) =
                                    walker.resume(job).and_then(|frame| {
                                        self.walk(scope, walker, frame)
                                    })
                            {
                                self.record(error);
                            }
                        });
                    } else {
                        let child = walker.descend(&frame, child)?;
                        parents.push(std::mem::replace(&mut frame, child));
                    }
                }
                DirStep::Last(child) => {
                    frame = walker.descend(&frame, child)?;
                }
                DirStep::Done => {
                    let Some(parent) = parents.pop() else {
                        return Ok(());
                    };
                    frame = parent;
                }
            }
        }
    }
}

/// Bound waiting Rayon jobs independently of tree size. A worker with no
/// slot walks a branch itself using a heap stack, so it never waits for a
/// slot while holding a listing. Last children replace their parent frame.
pub fn walk_bounded<W: DirectoryWalk>(
    walker: &W,
    root: impl FnOnce() -> Result<W::Frame, WalkError> + Send,
    budget: &Budget<'_>,
    metrics: &WalkMetrics,
) -> Result<(), WalkError> {
    let traversal = Traversal {
        budget,
        metrics,
        queue: DirQueue {
            pending: AtomicUsize::new(0),
            // Two waiting jobs per other worker keep work available for
            // stealing without queuing every sibling in a wide listing.
            maximum: rayon::current_num_threads().saturating_sub(1) * 2,
        },
        first_error: OnceLock::new(),
    };
    rayon::scope(|scope| {
        if let Err(error) =
            root().and_then(|frame| traversal.walk(scope, walker, frame))
        {
            traversal.record(error);
        }
    });
    if let Some(error) = traversal.first_error.into_inner() {
        return Err(error);
    }
    if budget.externally_cancelled() {
        return Err(WalkError::Cancelled);
    }
    Ok(())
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

/// Inspect each directory once, without handing descendant paths to the
/// kernel. Relative opens preserve the removal boundary and support paths
/// beyond `PATH_MAX`. Only unknown entry types require a metadata lookup.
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
    let walker = UnixWalk {
        visitor,
        top,
        budget,
        metrics,
    };
    walk_bounded(
        &walker,
        || walker.begin(path.to_owned(), dir),
        budget,
        metrics,
    )
}

#[cfg(unix)]
struct UnixWalk<'a, V> {
    visitor: &'a V,
    top: Volume,
    budget: &'a Budget<'a>,
    metrics: &'a WalkMetrics,
}

#[cfg(unix)]
struct UnixFrame<'a, S> {
    path: PathBuf,
    listing: TrackedDir<'a>,
    state: Option<S>,
    progress: ListingProgress<CString>,
    shared_parent: Option<Arc<UnixParent<'a>>>,
}

#[cfg(unix)]
struct UnixParent<'a> {
    path: PathBuf,
    fd: DirFd<'a>,
}

#[cfg(unix)]
impl<'a, V: Visitor> UnixWalk<'a, V> {
    fn begin(
        &self,
        path: PathBuf,
        dir: DirFd<'a>,
    ) -> Result<UnixFrame<'a, V::DirState>, WalkError> {
        let state =
            self.visitor.enter_dir(&path).map_err(WalkError::Visitor)?;
        let listing = dir.into_listing().map_err(|error| {
            WalkError::Io(format!("Cannot list {}: {error}", path.display()))
        })?;
        Ok(UnixFrame {
            path,
            listing,
            state: Some(state),
            progress: ListingProgress::new(self.budget),
            shared_parent: None,
        })
    }

    fn open(
        &self,
        parent: BorrowedFd<'_>,
        path: &Path,
        name: &CStr,
    ) -> Result<UnixFrame<'a, V::DirState>, WalkError> {
        let child = path.join(OsStr::from_bytes(name.to_bytes()));
        let dir = open_child(parent, name, &child, &self.top, self.metrics)?;
        self.begin(child, dir)
    }
}

#[cfg(unix)]
impl<S> UnixFrame<'_, S> {
    fn fd(&self) -> Result<BorrowedFd<'_>, WalkError> {
        self.listing.dir.fd().map_err(|error| {
            WalkError::Io(format!(
                "Cannot inspect {}: {error}",
                self.path.display()
            ))
        })
    }
}

#[cfg(unix)]
impl<'a, V: Visitor> DirectoryWalk for UnixWalk<'a, V> {
    type Frame = UnixFrame<'a, V::DirState>;
    type Child = CString;
    type Job = (Arc<UnixParent<'a>>, CString);

    fn step(
        &self,
        frame: &mut Self::Frame,
    ) -> Result<DirStep<CString>, WalkError> {
        let mut bound = Ok(());
        while let Some(entry) = frame.listing.dir.next() {
            if self.budget.stopped() {
                return Ok(DirStep::Done);
            }
            let entry = entry.map_err(|error| {
                WalkError::Io(format!(
                    "Cannot list {}: {error}",
                    frame.path.display()
                ))
            })?;
            let name = entry.file_name();
            if name == c"." || name == c".." {
                continue;
            }
            self.metrics.record_entry_read();
            let mut kind = entry.file_type();
            if kind == FileType::Unknown {
                let stat = entry_stat(frame.fd()?, name, self.metrics)
                    .map_err(|error| {
                        let path =
                            frame.path.join(OsStr::from_bytes(name.to_bytes()));
                        WalkError::Io(format!(
                            "Cannot inspect {}: {error}",
                            path.display()
                        ))
                    })?;
                kind = FileType::from_raw_mode(stat.st_mode);
            }
            self.visitor.see_child(
                frame.state.as_mut().expect("listing state"),
                &frame.path,
                OsStr::from_bytes(name.to_bytes()),
                kind,
            );
            bound = frame.progress.count(self.budget);
            if bound.is_err() {
                break;
            }
            if kind == FileType::Directory {
                match frame.progress.offer(
                    name.to_owned(),
                    self.budget,
                    self.metrics,
                ) {
                    Ok(Some(child)) => return Ok(DirStep::Branch(child)),
                    Ok(None) => {}
                    Err(error) => {
                        bound = Err(error);
                        break;
                    }
                }
            }
        }
        // Finish shape recognition before returning a listing-budget error.
        let state = frame.state.take().expect("listing state");
        self.visitor
            .finish_dir(&frame.path, frame.fd()?, state, self.metrics)
            .map_err(WalkError::Visitor)?;
        bound?;
        frame.progress.flush(self.budget)?;
        Ok(frame.progress.finish())
    }

    fn descend(
        &self,
        frame: &Self::Frame,
        child: CString,
    ) -> Result<Self::Frame, WalkError> {
        self.open(frame.fd()?, &frame.path, &child)
    }

    fn job(
        &self,
        frame: &mut Self::Frame,
        child: CString,
    ) -> Result<Self::Job, WalkError> {
        if frame.shared_parent.is_none() {
            let fd =
                DirFd::dup(frame.fd()?, self.metrics).map_err(|error| {
                    WalkError::Io(format!(
                        "Cannot inspect {}: {error}",
                        frame.path.display()
                    ))
                })?;
            frame.shared_parent = Some(Arc::new(UnixParent {
                path: frame.path.clone(),
                fd,
            }));
        }
        Ok((
            Arc::clone(frame.shared_parent.as_ref().expect("shared parent")),
            child,
        ))
    }

    fn resume(
        &self,
        (parent, child): Self::Job,
    ) -> Result<Self::Frame, WalkError> {
        self.open(parent.fd.as_fd(), &parent.path, &child)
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
    /// directory stream or descending into an entry past the bound.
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
                if subdirs {
                    // An earlier admitted child may already have been listed
                    // when the parent runs out of budget. No child beyond
                    // that prefix can be opened.
                    assert!(metrics.dir_listings() <= maximum);
                } else {
                    assert_eq!(metrics.dir_listings(), 1);
                }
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

    /// Buffered parent entries must spend their budget before a branch
    /// starts, including when neither parent nor child fills a batch.
    #[test]
    fn streaming_charges_parent_entries_before_descending() {
        let temp = tempfile::tempdir_in("/tmp").expect("fixture");
        let mut parents = vec![temp.path().to_owned()];
        for _ in 0..4 {
            parents = parents
                .iter()
                .flat_map(|parent| [parent.join("a"), parent.join("b")])
                .collect();
            for path in &parents {
                std::fs::create_dir(path).expect("branch");
            }
        }
        let visited = AtomicUsize::new(0);
        let budget = Budget::new(&visited, 3);
        let metrics = WalkMetrics::new();
        let recorder = Recorder::new();
        let result = pool(1).install(|| {
            inspect_in_current_pool(temp.path(), &budget, &recorder, &metrics)
        });
        assert!(matches!(result, Err(WalkError::Bound(_))), "{result:?}");
        assert_eq!(
            metrics.entries_read(),
            3,
            "the first entry past the bound stops the walk"
        );
    }

    #[test]
    fn external_stop_interrupts_an_active_listing() {
        struct StopAt<'a> {
            flag: &'a AtomicBool,
            entries: AtomicUsize,
            at: usize,
        }

        impl Visitor for StopAt<'_> {
            type DirState = ();

            fn enter_dir(&self, _: &Path) -> Result<(), String> {
                Ok(())
            }

            fn see_child(&self, (): &mut (), _: &Path, _: &OsStr, _: FileType) {
                if self.entries.fetch_add(1, Ordering::Relaxed) + 1 == self.at {
                    self.flag.store(true, Ordering::Relaxed);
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

        let temp = tempfile::tempdir_in("/tmp").expect("fixture");
        for index in 0..64 {
            std::fs::write(
                temp.path().join(format!("file-{index}")),
                b"payload",
            )
            .unwrap();
        }
        for at in [1, 9, 63] {
            let flag = AtomicBool::new(false);
            let visited = AtomicUsize::new(0);
            let budget = Budget::with_cancel(&visited, usize::MAX, &flag);
            let visitor = StopAt {
                flag: &flag,
                entries: AtomicUsize::new(0),
                at,
            };
            let metrics = WalkMetrics::new();
            assert_eq!(
                inspect(temp.path(), &budget, &visitor, &metrics),
                Err(WalkError::Cancelled)
            );
            assert_eq!(metrics.entries_read(), at);
            assert_eq!(metrics.open_dirs(), 0);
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
