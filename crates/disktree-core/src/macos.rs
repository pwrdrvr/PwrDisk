//! What a walk on macOS needs beyond the standard library.
//!
//! `std::fs::read_dir` lists a directory with `readdir`, whose records carry
//! a name and a type, and `DirEntry::metadata` is then an `lstat` of each
//! entry's full path. `getattrlistbulk(2)` returns every entry's size,
//! identity, age and flags for a whole buffer of entries, without the kernel
//! setting up per-file state for each one as a stat must.

#![allow(
    unsafe_code,
    reason = "Darwin attribute calls, which neither std nor rustix wraps; each block \
              says why it is sound"
)]

use std::cell::RefCell;
use std::ffi::{CStr, CString, OsStr, c_int, c_void};
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt as _;

use std::io;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, FileType};

use crate::sharing::CloneInfo;

mod capacity;
#[cfg(any(test, feature = "test-support"))]
pub use capacity::test_support as capacity_test_support;
pub use capacity::{
    ReclaimableAvailable, invalidate_cache as invalidate_space_cache,
    presentation as space_presentation, reclaimable_available,
};

/// Ask macOS libmalloc to purge freed pages in its magazine caches back to the
/// kernel between scan phases, so temporary buffers from the walk do not stack
/// with post-walk aggregation and sharing maps in `phys_footprint`.
pub fn release_unused_memory() {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut c_void, goal: usize)
        -> usize;
    }
    // SAFETY: Passing NULL requests pressure relief across all registered
    // zones with goal 0 (release as much unused cache as practical); safe to
    // call from any thread at any time per `<malloc/malloc.h>`.
    unsafe {
        let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

/// Default macOS `WALK_POOL` cap. APFS catalog and object-map lookups contend
/// on container `IORWLock`s past ~6 concurrent walkers on Apple Silicon: on an
/// 18-core M5 Max, 6 workers match or beat 12 workers in wall time while
/// cutting total CPU by >50% and lowering peak memory footprint.
const MACOS_WALK_THREAD_CAP: usize = 6;

/// APFS listing throughput falls and kernel `IORWLock` CPU climbs sharply as
/// more workers contend on the same container. Keep `performance +
/// efficiency.div_ceil(2)` up to [`MACOS_WALK_THREAD_CAP`]; unknown topologies
/// and smaller Rayon pools keep their existing budget. An explicit
/// `ScanThreads` budget bypasses this default.
pub fn walk_threads(threads: usize) -> usize {
    let Some((performance, efficiency)) =
        logical_cpus(c"hw.perflevel0.logicalcpu")
            .zip(logical_cpus(c"hw.perflevel1.logicalcpu"))
    else {
        return threads;
    };
    walk_threads_for(threads, performance, efficiency)
}

const fn walk_threads_for(
    threads: usize,
    performance: usize,
    efficiency: usize,
) -> usize {
    if performance == 0
        || performance > threads
        || efficiency != threads - performance
    {
        return threads;
    }
    let budget = performance + efficiency.div_ceil(2);
    if budget > MACOS_WALK_THREAD_CAP {
        MACOS_WALK_THREAD_CAP
    } else {
        budget
    }
}

fn logical_cpus(name: &CStr) -> Option<usize> {
    let mut count = 0_u32;
    let mut size = std::mem::size_of_val(&count);
    // SAFETY: the NUL-terminated name is borrowed for this call, and the
    // output points to a writable u32 whose byte length is supplied. No
    // value is written to the sysctl; malformed or absent results fall back.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut count).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || size != std::mem::size_of_val(&count) {
        return None;
    }
    usize::try_from(count).ok()
}

/// Bytes the kernel fills per call: some hundreds of entries.
const BUFFER_BYTES: usize = 64 * 1024;

const REFCNT: u32 = 0x1000;
const FULL_SHARE: u64 = 0x40;
const MAY_SHARE: u64 = 0x1 | FULL_SHARE;
const EXTENDED: u32 = libc::FSOPT_ATTR_CMN_EXTENDED;
const RETURNED: u32 = libc::ATTR_CMN_RETURNED_ATTRS;
const REAL_DEVICE: u32 = 0x40;
/// A file's clone group: cheap to list, since APFS keeps it in the inode.
const IDS: u32 = REAL_DEVICE | libc::ATTR_CMNEXT_CLONEID;
/// The group and whether it shares blocks. The flags are dear to list:
/// for every file that was ever cloned APFS looks up how many files share
/// its data, and listing threads queue for that lookup in the kernel. On
/// 8.9 million files of agent worktrees, 7.8 million of them clones, the
/// flags made an 18-thread walk 16 s slower (27 s without them, 43 s with;
/// the group alone cost about 1 s), and the more threads, the more each
/// lookup cost: 3 us of system time a clone on 4 threads, 20 us on 16.
const HINTS: u32 = IDS | libc::ATTR_CMNEXT_EXT_FLAGS;

// From <sys/attr.h> and <sys/vnode.h>, which the libc crate does not cover.
const ATTR_BIT_MAP_COUNT: u16 = 5;
const ATTR_CMN_NAME: u32 = 0x0000_0001;
const ATTR_CMN_DEVID: u32 = 0x0000_0002;
const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
const ATTR_CMN_FLAGS: u32 = 0x0004_0000;
const ATTR_CMN_FILEID: u32 = 0x0200_0000;
const ATTR_CMN_ERROR: u32 = 0x2000_0000;
const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
const ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
/// Every fork, which is what `st_blocks` counts: a resource fork is on the
/// disk too.
const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
/// The data fork alone, which is what `st_size` is.
const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;
/// Data-fork allocation, requested alongside clone flags so full clones
/// need zero follow-up `getattrlist` calls.
const ATTR_FILE_DATAALLOCSIZE: u32 = libc::ATTR_FILE_DATAALLOCSIZE;
const VREG: u32 = 1;
const VDIR: u32 = 2;
const VLNK: u32 = 5;
/// `SF_DATALESS` from <sys/stat.h>.
const SF_DATALESS: u32 = 0x4000_0000;

const COMMON_ATTRIBUTES: u32 = ATTR_CMN_RETURNED_ATTRS
    | ATTR_CMN_NAME
    | ATTR_CMN_DEVID
    | ATTR_CMN_OBJTYPE
    | ATTR_CMN_MODTIME
    | ATTR_CMN_FLAGS
    | ATTR_CMN_FILEID
    | ATTR_CMN_ERROR;
const FILE_ATTRIBUTES: u32 =
    ATTR_FILE_LINKCOUNT | ATTR_FILE_ALLOCSIZE | ATTR_FILE_DATALENGTH;
/// What [`Cursor::entry`] reads after the name; a file system may leave
/// any of them out.
const MEASURED: u32 = ATTR_CMN_DEVID
    | ATTR_CMN_OBJTYPE
    | ATTR_CMN_MODTIME
    | ATTR_CMN_FLAGS
    | ATTR_CMN_FILEID;

#[repr(C)]
struct AttrList {
    bitmapcount: u16,
    reserved: u16,
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

unsafe extern "C" {
    fn getattrlistbulk(
        dirfd: c_int,
        attr_list: *mut AttrList,
        attr_buf: *mut c_void,
        attr_buf_size: usize,
        options: u64,
    ) -> c_int;

    fn getattrlistat(
        dirfd: c_int,
        path: *const libc::c_char,
        attr_list: *mut c_void,
        attr_buf: *mut c_void,
        attr_buf_size: usize,
        options: libc::c_ulong,
    ) -> c_int;
}

thread_local! {
    /// The last finished listing's buffer, for the next one on this thread:
    /// a walk lists millions of directories, one at a time per thread.
    static SPARE: RefCell<Option<Box<[u64]>>> = const { RefCell::new(None) };
}

/// What an entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Directory,
    Link,
    File,
    /// A FIFO, a socket or a device node.
    Other,
}

/// One directory entry, with what a measurement needs.
#[derive(Debug)]
pub struct Entry {
    name: Box<str>,
    /// The name as the file system spells it, only when `name` could not:
    /// a name that is not UTF-8 is shown lossy but must still open.
    exact: Option<Box<OsStr>>,
    kind: Kind,
    apparent: u64,
    allocated: u64,
    modified: i64,
    device: u64,
    inode: u64,
    links: u32,
    flags: u32,
    hints: Option<Hints>,
}

/// What a listing says about an entry's clone group.
#[derive(Clone, Copy, Debug)]
struct Hints {
    /// `ATTR_CMNEXT_REALDEVID`: zero when the file system did not say.
    device: u64,
    id: u64,
    /// `ATTR_CMNEXT_EXT_FLAGS`, when the listing asked for them.
    flags: Option<u64>,
    /// `ATTR_CMNEXT_CLONE_REFCNT`, when the bulk listing returned it.
    references: Option<u32>,
    /// `ATTR_FILE_DATAALLOCSIZE`, when the bulk listing returned it.
    data_bytes: Option<u64>,
}

/// What a listing asks about clones; see [`IDS`] and [`HINTS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clones {
    Off,
    /// Clone groups only. A file's sharing flags then come from another
    /// member of its group met earlier in the scan, or from the file's own
    /// metadata read. Fastest when the clone cache is already warm.
    Ids,
    /// Clone groups and every file's sharing flags (`ATTR_CMNEXT_EXT_FLAGS`),
    /// without `REFCNT` or `DATAALLOCSIZE`. Avoids extra bulk attribute cost
    /// on plain non-cloned directories.
    Flags,
    /// Sharing flags plus `ATTR_CMNEXT_CLONE_REFCNT` and
    /// `ATTR_FILE_DATAALLOCSIZE` in `getattrlistbulk`. Resolves full clones
    /// with zero follow-up syscalls and seeds `clone_cache` for repeated
    /// subtrees.
    FlagsBulk,
}

impl Clones {
    const fn attributes(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::Ids => IDS,
            Self::Flags | Self::FlagsBulk => HINTS,
        }
    }
}

impl Entry {
    /// The entry's path inside `dir`, the directory it was listed from.
    pub fn path(&self, dir: &Path) -> PathBuf {
        dir.join(self.file_name())
    }

    pub fn file_name(&self) -> &OsStr {
        self.exact
            .as_deref()
            .unwrap_or_else(|| OsStr::new(&*self.name))
    }

    /// The name as text; see [`Self::file_name`] for what it may lose.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The name, moved out: it is copied once, into the tree's names. The
    /// entry's other accessors keep working; `name`, `file_name` and
    /// `path` do not.
    pub fn take_name(&mut self) -> Box<str> {
        std::mem::take(&mut self.name)
    }

    pub const fn kind(&self) -> Kind {
        self.kind
    }

    /// `st_size`.
    pub const fn apparent(&self) -> u64 {
        self.apparent
    }

    /// `st_blocks * 512`.
    pub const fn allocated(&self) -> u64 {
        self.allocated
    }

    /// Last write, in Unix seconds.
    pub const fn modified(&self) -> i64 {
        self.modified
    }

    /// `(st_dev, st_ino)`: the same for two names of one file.
    pub fn identity(&self) -> (u64, u64) {
        (
            self.hints.map_or(self.device, |hints| {
                if hints.device == 0 {
                    self.device
                } else {
                    hints.device
                }
            }),
            self.inode,
        )
    }

    pub const fn device(&self) -> u64 {
        self.device
    }

    /// Whether the file has more than one name.
    pub const fn links(&self) -> u64 {
        self.links as u64
    }

    pub const fn shared(&self) -> bool {
        self.links > 1
    }

    /// Whether this is a directory iCloud Drive or a File Provider has
    /// evicted, which listing would make it fetch.
    pub const fn evicted(&self) -> bool {
        matches!(self.kind, Kind::Directory) && self.flags & SF_DATALESS != 0
    }

    /// Only clone candidates pay for private-size reads; ordinary metadata
    /// and identity remain the values returned by the bulk listing.
    ///
    /// A listing without sharing flags takes them from the file's clone
    /// group. A clone ID names a data stream, and files with the same one
    /// are pure clones of each other (getattrlist(2)); APFS keeps the
    /// stream's reference count with the stream, not with each file (the
    /// Apple File System Reference, `j_dstream_id_val_t`). So a file whose
    /// group shares all its blocks does too: across 2.9 million groups on
    /// three trees (worktrees, a home Library and a folder of checkouts)
    /// no two files of a group disagreed. A group the scan has not met yet
    /// is read from the file itself, in the read that measures its private
    /// size.
    #[cfg(test)]
    pub fn clone_info(
        &self,
        dir: &Path,
        cache: &crate::clone_cache::Cache,
    ) -> Option<CloneInfo> {
        self.clone_info_at(None, dir, cache).0
    }

    /// Like [`Self::clone_info`], but issues any needed follow-up query via
    /// `getattrlistat(dir_fd, name)` when the parent directory handle is still
    /// open, skipping full-path VFS resolution from `/`.
    ///
    /// The returned boolean is `true` when a clone group was already present
    /// in `cache` (a repeated copy rather than a first sighting).
    pub(crate) fn clone_info_at(
        &self,
        dir_fd: Option<BorrowedFd<'_>>,
        dir: &Path,
        cache: &crate::clone_cache::Cache,
    ) -> (Option<CloneInfo>, bool) {
        let Some(hints) = self.hints else {
            return (None, false);
        };
        if self.kind != Kind::File {
            return (None, false);
        }
        resolve(
            hints,
            self.inode,
            u64::from(self.links),
            self.allocated,
            cache,
            || {
                private_info_at(
                    dir_fd,
                    self.file_name(),
                    dir,
                    hints.device,
                    self.inode,
                    hints.id,
                    hints.flags,
                    true,
                )
            },
            |references, data_bytes| {
                private_size_only_at(
                    dir_fd,
                    self.file_name(),
                    dir,
                    hints.device,
                    self.inode,
                    hints.id,
                    references,
                    data_bytes,
                )
            },
        )
    }

    fn named(name: &[u8]) -> (Box<str>, Option<Box<OsStr>>) {
        match std::str::from_utf8(name) {
            Ok(text) => (text.into(), None),
            Err(_) => (
                String::from_utf8_lossy(name).into(),
                Some(OsStr::from_bytes(name).into()),
            ),
        }
    }

    fn from_stat(name: &[u8], stat: &rustix::fs::Stat) -> Self {
        let (name, exact) = Self::named(name);
        let kind = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => Kind::Directory,
            FileType::Symlink => Kind::Link,
            FileType::RegularFile => Kind::File,
            _ => Kind::Other,
        };
        Self {
            name,
            exact,
            kind,
            apparent: stat.st_size.max(0) as u64,
            allocated: (stat.st_blocks.max(0) as u64).saturating_mul(512),
            modified: stat.st_mtime,
            device: i64::from(stat.st_dev).cast_unsigned(),
            inode: stat.st_ino,
            links: u32::from(stat.st_nlink),
            flags: stat.st_flags,
            hints: None,
        }
    }
}

/// A regular file's clone facts from what its listing said.
///
/// `read_full` performs the complete per-file metadata query (returning flags
/// when the file matched); `read_private` queries only `ATTR_CMNEXT_PRIVATESIZE`
/// (plus identity verification) when `references` and `data_bytes` are already
/// known from the bulk listing, avoiding redundant kernel `get_dstream_id_refcnt`
/// B-tree lookups.
fn resolve(
    hints: Hints,
    inode: u64,
    links: u64,
    allocated: u64,
    cache: &crate::clone_cache::Cache,
    read_full: impl Fn() -> (CloneInfo, Option<u64>),
    read_private: impl Fn(u32, u64) -> CloneInfo,
) -> (Option<CloneInfo>, bool) {
    let Hints {
        device,
        id,
        flags,
        references,
        data_bytes,
    } = hints;
    let mut measured = None;
    let flags = match flags {
        Some(flags) => flags,
        None if cache.shares_all(device, id) => MAY_SHARE | FULL_SHARE,
        None => {
            let (info, flags) = read_full();
            measured = Some(info);
            // A file that could not be read again may be a clone: its
            // private size stays unknown, the side that never overstates
            // a saving.
            flags.unwrap_or(MAY_SHARE)
        }
    };
    if flags & MAY_SHARE == 0 {
        return (None, false);
    }
    if flags & FULL_SHARE != 0 {
        // When the bulk listing already delivered `EF_SHARES_ALL_BLOCKS`,
        // `REFCNT`, and `DATAALLOCSIZE`:
        // - `references >= 2`: every data block is shared with another live
        //   file -> zero follow-up syscalls and seed `clone_cache`.
        // - `references == 1`: shared only with an APFS snapshot (uncacheable);
        //   zero-byte data forks need 0 syscalls, non-zero ones skip the
        //   redundant `private = false` probe and query only `PRIVATESIZE`.
        if measured.is_none()
            && let (Some(references), Some(data_bytes)) =
                (references, data_bytes)
        {
            if references >= 2 {
                let info = CloneInfo {
                    device,
                    id,
                    references,
                    private_bytes: Some(0),
                    data_bytes,
                };
                let hit = cache.seed(device, id, inode, links, info);
                return (Some(info), hit);
            }
            if references == 1 {
                if data_bytes == 0 {
                    return (
                        Some(CloneInfo {
                            device,
                            id,
                            references: 1,
                            private_bytes: Some(0),
                            data_bytes: 0,
                        }),
                        false,
                    );
                }
                return (Some(read_private(1, data_bytes)), false);
            }
        }
        let mut missed = measured.is_some();
        let mut measured_flags = None;
        let measure = || {
            missed = true;
            measured.unwrap_or_else(|| {
                let (info, flags) = read_full();
                measured_flags = Some(flags);
                info
            })
        };
        // A resource fork can differ even when the data fork is cloned. Reuse
        // only when the listing agrees with the cached data allocation.
        let info = cache.get(device, id, inode, links, allocated, measure);
        if measured_flags
            .is_some_and(|flags| flags.is_some_and(|f| f & MAY_SHARE == 0))
        {
            return (None, false);
        }
        return (Some(info), !missed);
    }
    // Partial/modified clone (`MAY_SHARE` set, `FULL_SHARE` unset).
    if let Some(info) = measured {
        return (Some(info), false);
    }
    if let (Some(references), Some(data_bytes)) = (references, data_bytes) {
        if data_bytes == 0 {
            return (
                Some(CloneInfo {
                    device,
                    id,
                    references,
                    private_bytes: Some(0),
                    data_bytes: 0,
                }),
                false,
            );
        }
        return (Some(read_private(references, data_bytes)), false);
    }
    (Some(read_full().0), false)
}

/// A directory being listed; like `std::fs::ReadDir`, it leaves out `.`
/// and `..`.
#[derive(Debug)]
pub struct ReadDir {
    fd: Option<OwnedFd>,
    /// `u64`s for alignment; the records themselves are 4-byte aligned.
    buffer: Option<Box<[u64]>>,
    /// Records in the buffer not yet handed out.
    remaining: u32,
    /// Where the next of them starts.
    offset: usize,
    done: bool,
    clones: Clones,
    /// Ask `getattrlistbulk` for `ATTR_CMNEXT_CLONE_REFCNT` and
    /// `ATTR_FILE_DATAALLOCSIZE` alongside `Clones::Flags`. Disabled
    /// automatically on kernels/filesystems that reject `REFCNT` in bulk.
    bulk_refcnt: bool,
    listed_dirs: bool,
}

/// Directories listed without sharing flags, so a test can tell that its
/// own scan listed some: tests scan side by side.
#[cfg(test)]
static WITHOUT_FLAGS: std::sync::Mutex<Vec<PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// Record a directory listed without sharing flags via `read_dir_from`, so
/// tests that inspect `WITHOUT_FLAGS` see `openat`-opened listings too.
#[cfg(test)]
pub fn note_without_flags(dir: &Path) {
    WITHOUT_FLAGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(dir.to_path_buf());
}

/// List `dir`, with each entry's size, identity and age. A link at `dir`
/// itself is followed, as `std::fs::read_dir` follows it.
pub fn read_dir(dir: &Path, clones: Clones) -> io::Result<ReadDir> {
    #[cfg(test)]
    if clones == Clones::Ids {
        note_without_flags(dir);
    }
    let fd = crate::scan::open_directory(dir)?;
    Ok(read_dir_from(fd, clones))
}

/// List an already opened directory, taking ownership of its handle. Removal
/// preflight opens descendants relative to their parents without following
/// links, including when their complete paths cannot be passed to the kernel.
pub fn read_dir_from(fd: OwnedFd, clones: Clones) -> ReadDir {
    let buffer = SPARE
        .with_borrow_mut(Option::take)
        .unwrap_or_else(|| vec![0; BUFFER_BYTES / 8].into_boxed_slice());
    ReadDir {
        fd: Some(fd),
        buffer: Some(buffer),
        remaining: 0,
        offset: 0,
        done: false,
        clones,
        bulk_refcnt: clones == Clones::FlagsBulk,
        listed_dirs: false,
    }
}

impl Drop for ReadDir {
    fn drop(&mut self) {
        if let Some(buffer) = self.buffer.take() {
            SPARE.with_borrow_mut(|spare| *spare = Some(buffer));
        }
    }
}

impl Iterator for ReadDir {
    type Item = io::Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            if self.done {
                return None;
            }
            match self.fill() {
                Ok(0) => {
                    self.done = true;
                    return None;
                }
                Ok(count) => {
                    self.remaining = count;
                    self.offset = 0;
                }
                Err(error) => {
                    self.done = true;
                    return Some(Err(error));
                }
            }
        }
        self.remaining -= 1;
        match self.record() {
            Ok((entry, length)) => {
                self.offset += length;
                Some(entry)
            }
            Err(error) => {
                self.remaining = 0;
                self.done = true;
                Some(Err(error))
            }
        }
    }
}

impl ReadDir {
    /// A caller that checks directory boundaries itself can trust flags from
    /// the listing. Otherwise a covered mount point needs a fresh stat.
    pub(crate) const fn use_listed_directories(&mut self) {
        self.listed_dirs = true;
    }

    /// Borrow the open directory descriptor for relative `getattrlistat` calls.
    pub(crate) fn dir_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_ref().expect("held until into_fd").as_fd()
    }

    /// Return the open directory descriptor for relative `openat` descent into
    /// subdirectories, recycling the listing buffer back into thread-local storage.
    pub(crate) fn into_fd(mut self) -> OwnedFd {
        if let Some(buffer) = self.buffer.take() {
            SPARE.with_borrow_mut(|spare| *spare = Some(buffer));
        }
        self.fd.take().expect("held until into_fd")
    }

    /// Ask the kernel for the next buffer of records; how many it wrote.
    fn fill(&mut self) -> io::Result<u32> {
        let fd = self.fd.as_ref().expect("held until into_fd").as_raw_fd();
        let buffer = self.buffer.as_mut().expect("held until drop");
        let with_refcnt = self.clones == Clones::FlagsBulk && self.bulk_refcnt;
        let mut request = AttrList {
            bitmapcount: ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: COMMON_ATTRIBUTES,
            volattr: 0,
            dirattr: 0,
            fileattr: FILE_ATTRIBUTES
                | if with_refcnt {
                    ATTR_FILE_DATAALLOCSIZE
                } else {
                    0
                },
            forkattr: self.clones.attributes()
                | if with_refcnt { REFCNT } else { 0 },
        };
        loop {
            // SAFETY: the descriptor is an open directory owned by `self`;
            // `request` is a valid attrlist for the call's duration; and the
            // pointer and length describe `buffer`, which is writable for
            // that many bytes and not otherwise borrowed during the call.
            let count = unsafe {
                getattrlistbulk(
                    fd,
                    &raw mut request,
                    buffer.as_mut_ptr().cast(),
                    BUFFER_BYTES,
                    if self.clones == Clones::Off {
                        0
                    } else {
                        u64::from(EXTENDED)
                    },
                )
            };
            if let Ok(count) = u32::try_from(count) {
                return Ok(count);
            }
            let error = io::Error::last_os_error();
            // Optional clone hints must not disable ordinary enumeration on
            // volumes or kernels that reject extended attributes.
            if matches!(
                error.raw_os_error(),
                Some(libc::EINVAL | libc::ENOTSUP)
            ) {
                if self.clones == Clones::FlagsBulk && self.bulk_refcnt {
                    self.bulk_refcnt = false;
                    request.fileattr = FILE_ATTRIBUTES;
                    request.forkattr = self.clones.attributes();
                    continue;
                }
                if self.clones != Clones::Off {
                    self.clones = Clones::Off;
                    request.fileattr = FILE_ATTRIBUTES;
                    request.forkattr = 0;
                    continue;
                }
            }
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    /// The buffer as the bytes the kernel wrote.
    fn bytes(&self) -> &[u8] {
        let buffer = self.buffer.as_deref().expect("held until drop");
        // SAFETY: `[u64]` can be read as `u8`s of eight times its length:
        // one allocation, no alignment requirement for `u8`, and every byte
        // initialized, since the buffer starts zeroed.
        unsafe {
            std::slice::from_raw_parts(
                buffer.as_ptr().cast::<u8>(),
                size_of_val(buffer),
            )
        }
    }

    /// The entry at `self.offset` and the record's length. Every length and
    /// offset the kernel wrote is checked against the buffer before it is
    /// used.
    ///
    /// Layout per getattrlist(2): a `u32` length, the returned
    /// `attribute_set_t`, `ATTR_CMN_ERROR` when it is set, then every other
    /// attribute in bit order, each packed at 4-byte alignment.
    fn record(&self) -> io::Result<(io::Result<Entry>, usize)> {
        let bytes = self.bytes();
        let length = read_u32(bytes, self.offset)? as usize;
        let record = bytes
            .get(self.offset..self.offset + length)
            .ok_or_else(malformed)?;
        let mut cursor = Cursor { record, at: 4 };
        let common = cursor.u32()?;
        cursor.at += 8;
        let file = cursor.u32()?;
        let extended = cursor.u32()?;
        let error = if common & ATTR_CMN_ERROR == 0 {
            0
        } else {
            cursor.u32()?
        };
        let name = cursor.name()?;
        if error != 0 {
            let error = io::Error::from_raw_os_error(error.cast_signed());
            return Ok((Err(error), length));
        }
        let entry = if common & MEASURED == MEASURED {
            cursor.entry(file, extended, self.clones, name, self.listed_dirs)?
        } else {
            None
        };
        Ok((entry.map_or_else(|| self.stat(name), Ok), length))
    }

    /// An entry the file system described only in part, read the ordinary
    /// way, relative to the directory already open.
    fn stat(&self, name: &[u8]) -> io::Result<Entry> {
        let fd = self.fd.as_ref().expect("held until into_fd");
        let stat = rustix::fs::statat(fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(Entry::from_stat(name, &stat))
    }
}

fn malformed() -> io::Error {
    io::Error::other("the kernel returned a malformed record")
}

fn read_u32(bytes: &[u8], at: usize) -> io::Result<u32> {
    let field = at
        .checked_add(4)
        .and_then(|end| bytes.get(at..end))
        .ok_or_else(malformed)?;
    Ok(u32::from_ne_bytes(
        field.try_into().map_err(|_| malformed())?,
    ))
}

/// Reads a record's attributes in order; reading past its end is a
/// malformed record.
struct Cursor<'a> {
    record: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn u32(&mut self) -> io::Result<u32> {
        let value = read_u32(self.record, self.at)?;
        self.at += 4;
        Ok(value)
    }

    fn u64(&mut self) -> io::Result<u64> {
        let field = self
            .at
            .checked_add(8)
            .and_then(|end| self.record.get(self.at..end))
            .ok_or_else(malformed)?;
        self.at += 8;
        Ok(u64::from_ne_bytes(
            field.try_into().map_err(|_| malformed())?,
        ))
    }

    /// An `attrreference_t`: an offset from itself and a length that counts
    /// the terminating NUL.
    fn name(&mut self) -> io::Result<&'a [u8]> {
        let reference = self.at;
        let offset = isize::try_from(self.u32()?.cast_signed())
            .map_err(|_| malformed())?;
        let length = self.u32()? as usize;
        let name = reference
            .checked_add_signed(offset)
            .zip(length.checked_sub(1))
            .and_then(|(start, length)| {
                self.record.get(start..start.checked_add(length)?)
            })
            .ok_or_else(malformed)?;
        if name.is_empty() || name == b"." || name == b".." || name.contains(&0)
        {
            return Err(malformed());
        }
        Ok(name)
    }

    /// The attributes after the name, every one of them asked for; `None`
    /// for a file whose sizes the file system left out.
    fn entry(
        &mut self,
        file: u32,
        extended: u32,
        clones: Clones,
        name: &[u8],
        listed_dirs: bool,
    ) -> io::Result<Option<Entry>> {
        let device = self.u32()?.cast_signed();
        let kind = match self.u32()? {
            VDIR => Kind::Directory,
            VLNK => Kind::Link,
            VREG => Kind::File,
            _ => Kind::Other,
        };
        let modified = self.u64()?.cast_signed();
        self.at += 8;
        let flags = self.u32()?;
        let inode = self.u64()?;
        if kind == Kind::Directory && listed_dirs {
            let (name, exact) = Entry::named(name);
            // Directory sizes and dates are derived from descendants.
            // Only identity and the dataless flag are read by the walk.
            return Ok(Some(Entry {
                name,
                exact,
                kind,
                apparent: 0,
                allocated: 0,
                modified,
                device: i64::from(device).cast_unsigned(),
                inode,
                links: 0,
                flags,
                hints: None,
            }));
        }
        // A directory is stated the ordinary way. A mount point is listed
        // with the attributes of the directory it covers, so its DEVID is
        // the parent volume's, and the walk would cross into every disk,
        // share and system volume mounted below the root. `statat` reads
        // the mounted root, as `lstat` did; directories are few beside files.
        let (links, allocated, apparent) = if kind == Kind::Directory {
            return Ok(None);
        } else if file & FILE_ATTRIBUTES == FILE_ATTRIBUTES {
            (self.u32()?, self.u64()?, self.u64()?)
        } else {
            return Ok(None);
        };
        let data_bytes = if file & ATTR_FILE_DATAALLOCSIZE != 0 {
            Some(self.u64()?)
        } else {
            None
        };
        let real_device = if extended & REAL_DEVICE != 0 {
            u64::from(self.u32()?)
        } else {
            0
        };
        let clone_id = if extended & libc::ATTR_CMNEXT_CLONEID != 0 {
            Some(self.u64()?)
        } else {
            None
        };
        let clone_flags = if extended & libc::ATTR_CMNEXT_EXT_FLAGS != 0 {
            Some(self.u64()?)
        } else {
            None
        };
        let clone_references = if extended & REFCNT != 0 {
            Some(self.u32()?)
        } else {
            None
        };
        // Flags that were asked for and not given mean no clone facts, as
        // they always have; flags not asked for come from the group.
        let hints = clone_id
            .filter(|_| clones == Clones::Ids || clone_flags.is_some())
            .map(|id| Hints {
                device: real_device,
                id,
                flags: clone_flags,
                references: clone_references,
                data_bytes,
            });
        let (name, exact) = Entry::named(name);
        Ok(Some(Entry {
            name,
            exact,
            kind,
            apparent,
            allocated,
            modified,
            device: i64::from(device).cast_unsigned(),
            inode,
            links,
            flags,
            hints,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    #[test]
    fn default_walk_budget_caps_apfs_contention_and_keeps_explicit_pools() {
        assert_eq!(walk_threads_for(12, 8, 4), 6);
        assert_eq!(walk_threads_for(18, 12, 6), 6);
        assert_eq!(walk_threads_for(18, 6, 12), 6);
        assert_eq!(walk_threads_for(10, 8, 2), 6);
        assert_eq!(walk_threads_for(8, 4, 4), 6);
        assert_eq!(walk_threads_for(4, 2, 2), 3);
        assert_eq!(walk_threads_for(4, 4, 0), 4);
        assert_eq!(walk_threads_for(12, 0, 0), 12);
        // A smaller caller pool is already a deliberate concurrency budget.
        for threads in 1..12 {
            assert_eq!(walk_threads_for(threads, 8, 4), threads);
        }
        // Stale or unrecognized topology must not enlarge a pool.
        for threads in 1..64 {
            for performance in 0..32 {
                for efficiency in 0..32 {
                    let budget =
                        walk_threads_for(threads, performance, efficiency);
                    assert!((1..=threads).contains(&budget));
                    if performance + efficiency == threads && performance > 0 {
                        assert!(budget <= MACOS_WALK_THREAD_CAP);
                        assert!(
                            budget >= performance.min(MACOS_WALK_THREAD_CAP)
                        );
                    }
                }
            }
        }
    }

    fn listed(dir: &Path) -> Vec<Entry> {
        let mut entries: Vec<Entry> = read_dir(dir, Clones::Off)
            .expect("list")
            .collect::<io::Result<_>>()
            .expect("entries");
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        entries
    }

    /// What `lstat` says of each entry, the way the standard listing reads it.
    fn stated(dir: &Path) -> Vec<Entry> {
        let mut entries: Vec<Entry> = fs::read_dir(dir)
            .expect("list")
            .map(|entry| {
                let entry = entry.expect("entry");
                let stat = rustix::fs::lstat(entry.path()).expect("lstat");
                Entry::from_stat(entry.file_name().as_bytes(), &stat)
            })
            .collect();
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        entries
    }

    type Fields = (String, Kind, u64, u64, i64, (u64, u64), bool, bool);

    /// What the walk reads of a leaf.
    fn fields(entry: &Entry) -> Fields {
        (
            entry.name.to_string(),
            entry.kind,
            entry.apparent,
            entry.allocated,
            entry.modified,
            entry.identity(),
            entry.shared(),
            entry.evicted(),
        )
    }

    #[test]
    fn listed_directory_identity_and_eviction_match_stat() {
        let mut rng = crate::test_rng::Rng::new(0);
        for _ in 0..32 {
            let temp = TempDir::new().expect("tempdir");
            for index in 0..=rng.below(24) {
                let name =
                    format!("{index}-é\n{}", "🦀".repeat(1 + index as usize));
                fs::create_dir(temp.path().join(name)).expect("mkdir");
            }
            let expected = listed(temp.path());
            let mut entries = read_dir(temp.path(), Clones::Off).expect("list");
            entries.use_listed_directories();
            let mut entries =
                entries.collect::<io::Result<Vec<_>>>().expect("entries");
            entries.sort_by(|left, right| left.name.cmp(&right.name));
            assert_eq!(entries.len(), expected.len());
            for (entry, expected) in entries.iter().zip(&expected) {
                assert_eq!(entry.name(), expected.name());
                assert_eq!(entry.kind(), Kind::Directory);
                assert_eq!(entry.device(), expected.device());
                assert_eq!(entry.identity(), expected.identity());
                assert_eq!(entry.evicted(), expected.evicted());
            }
        }
    }

    #[test]
    fn a_listing_has_names_kinds_lengths_and_no_dot_entries() {
        let temp = TempDir::new().expect("tempdir");
        fs::create_dir(temp.path().join("sub")).expect("mkdir");
        fs::write(temp.path().join("data.bin"), vec![7_u8; 100_000])
            .expect("write");
        symlink("data.bin", temp.path().join("link")).expect("symlink");

        let entries = listed(temp.path());
        let names: Vec<&OsStr> = entries.iter().map(Entry::file_name).collect();
        assert_eq!(names, ["data.bin", "link", "sub"]);
        assert_eq!(entries[0].kind(), Kind::File);
        assert_eq!(entries[0].apparent(), 100_000);
        assert_eq!(entries[0].path(temp.path()), temp.path().join("data.bin"));
        assert_eq!(entries[1].kind(), Kind::Link);
        assert_eq!(entries[2].kind(), Kind::Directory);
        assert!(entries[0].modified() > 0, "written just now");
    }

    #[test]
    fn every_leaf_reads_as_lstat_reads_it() {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        fs::write(root.join("plain"), b"hi").expect("write");
        fs::hard_link(root.join("plain"), root.join("hard")).expect("link");
        // Ten megabytes long, nothing written: no blocks.
        fs::File::create(root.join("sparse"))
            .and_then(|file| file.set_len(10 << 20))
            .expect("sparse");
        symlink("plain", root.join("link")).expect("symlink");
        // A resource fork, which `st_blocks` counts and `st_size` does not.
        let forked = root.join("forked");
        fs::write(&forked, b"data").expect("write");
        rustix::fs::setxattr(
            &forked,
            "com.apple.ResourceFork",
            &vec![b'r'; 20_000],
            rustix::fs::XattrFlags::empty(),
        )
        .expect("resource fork");

        let listed: Vec<Fields> = listed(root).iter().map(fields).collect();
        let stated: Vec<Fields> = stated(root).iter().map(fields).collect();
        assert_eq!(listed, stated);
        // Adding clone hints must preserve ordinary metadata, including
        // resource forks and hardlink identity in the same bulk record.
        let mut clone_entries: Vec<Entry> = read_dir(root, Clones::Flags)
            .expect("list with clone hints")
            .collect::<io::Result<_>>()
            .expect("entries");
        clone_entries.sort_by(|left, right| left.name.cmp(&right.name));
        let clone_fields: Vec<Fields> =
            clone_entries.iter().map(fields).collect();
        assert_eq!(clone_fields, stated);
        let forked = listed.iter().find(|leaf| leaf.0 == "forked").unwrap();
        assert_eq!(forked.2, 4, "the data fork's length");
        assert!(forked.3 >= 20_000, "the fork's blocks: {}", forked.3);
        let plain = listed.iter().find(|leaf| leaf.0 == "plain").unwrap();
        assert!(plain.6, "two names");
    }

    #[test]
    fn a_directory_larger_than_the_buffer_is_listed_whole() {
        let temp = TempDir::new().expect("tempdir");
        // About a hundred bytes a record: several fills.
        let count = 3 * BUFFER_BYTES / 100;
        for index in 0..count {
            fs::write(temp.path().join(format!("file-{index:05}")), b"")
                .expect("write");
        }
        let entries = listed(temp.path());
        assert_eq!(entries.len(), count);
        assert_eq!(entries[0].name(), "file-00000");
        assert_eq!(entries[count - 1].name(), format!("file-{:05}", count - 1));
    }

    #[test]
    fn names_are_text_and_open() {
        let temp = TempDir::new().expect("tempdir");
        for name in ["café", "日本語", "with space", "a\nb"] {
            fs::write(temp.path().join(name), b"x").expect("write");
        }
        let entries = listed(temp.path());
        assert_eq!(entries.len(), 4);
        for entry in entries {
            assert!(entry.exact.is_none(), "{}", entry.name());
            assert!(fs::metadata(entry.path(temp.path())).is_ok());
        }
    }

    #[test]
    fn a_missing_directory_is_an_error() {
        let temp = TempDir::new().expect("tempdir");
        let error = read_dir(&temp.path().join("gone"), Clones::Off)
            .expect_err("missing");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}

const fn clone_attrs(common: u32, file: u32, extended: u32) -> libc::attrlist {
    libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: RETURNED | common,
        volattr: 0,
        dirattr: 0,
        fileattr: file,
        forkattr: extended,
    }
}

/// Convert `bytes` to a NUL-terminated C string on the stack when it fits
/// (all APFS filenames are <= 255 bytes), falling back to `CString` for long
/// full paths.
fn with_c_bytes<R>(
    bytes: &[u8],
    f: impl FnOnce(*const libc::c_char) -> R,
) -> Option<R> {
    if bytes.contains(&0) {
        return None;
    }
    if bytes.len() < 256 {
        let mut stack = [0_u8; 256];
        stack[..bytes.len()].copy_from_slice(bytes);
        return Some(f(stack.as_ptr().cast()));
    }
    let heap = CString::new(bytes).ok()?;
    Some(f(heap.as_ptr()))
}

/// Issue `getattrlistat(dir_fd, name, ...)` when the parent directory is open,
/// otherwise `getattrlist(dir/name, ...)`.
fn call_getattrlist(
    dir_fd: Option<BorrowedFd<'_>>,
    name: &OsStr,
    dir: &Path,
    request: &mut libc::attrlist,
    buffer: &mut [u8],
) -> Option<c_int> {
    let options =
        EXTENDED | libc::FSOPT_NOFOLLOW | libc::FSOPT_PACK_INVAL_ATTRS;
    if let Some(fd) = dir_fd {
        with_c_bytes(name.as_bytes(), |c_name| {
            // SAFETY: `fd` is an open directory descriptor, `c_name` is
            // NUL-terminated, `request` is initialized, and `buffer` is
            // writable for `buffer.len()` bytes. `FSOPT_NOFOLLOW` never asks a
            // symlink target for data.
            unsafe {
                getattrlistat(
                    fd.as_raw_fd(),
                    c_name,
                    (&raw mut *request).cast(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    libc::c_ulong::from(options),
                )
            }
        })
    } else {
        let full = dir.join(name);
        with_c_bytes(full.as_os_str().as_bytes(), |c_path| {
            // SAFETY: valid NUL-terminated path, initialized ABI request and
            // writable buffer. NOFOLLOW never asks a symlink target for data.
            unsafe {
                libc::getattrlist(
                    c_path,
                    (&raw mut *request).cast(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    options,
                )
            }
        })
    }
}

/// A clone's private size and reference count, read via `getattrlistat` when
/// `dir_fd` is open (else by full path), and its sharing flags when the read
/// found the file the listing did.
///
/// When `known_flags` is `None` (`Clones::Ids`) or has `FULL_SHARE` set, probe
/// without `ATTR_CMNEXT_PRIVATESIZE` first — even when `id == inode` (which is
/// true for every original cloned file and every uncloned file). Plain files
/// (`MAY_SHARE == 0`) and confirmed full clones (`FULL_SHARE` + `refcnt >= 2`)
/// then skip APFS's expensive `fs_count_freeable_blocks_in_dstream` extent walk.
fn private_info_with(
    known_flags: Option<u64>,
    skip_plain: bool,
    probe: impl FnOnce() -> DecodedClone,
    read_private_only: impl FnOnce(u64, u32, u64) -> CloneInfo,
    read_full: impl FnOnce() -> DecodedClone,
) -> (CloneInfo, Option<u64>) {
    let skip_probe =
        known_flags.is_some_and(|f| f & MAY_SHARE != 0 && f & FULL_SHARE == 0);
    if !skip_probe {
        let sampled = probe();
        if sampled.info.private_bytes.is_some() {
            return (sampled.info, sampled.flags);
        }
        // A file that vanished or changed identity (`flags == None`) stops.
        let Some(flags) = sampled.flags else {
            return (sampled.info, None);
        };
        // In `resolve`, a file with `MAY_SHARE == 0` is discarded immediately
        // and never needs an extent walk (`fs_count_freeable_blocks_in_dstream`).
        if skip_plain && flags & MAY_SHARE == 0 {
            return (sampled.info, Some(flags));
        }
        // Partial or snapshot-shared clone (`FULL_SHARE` + `refcnt == 1`) whose
        // `references` and `ATTR_FILE_DATAALLOCSIZE` we both received: zero
        // allocated data blocks cannot have positive private bytes, and
        // non-zero ones only need `ATTR_CMNEXT_PRIVATESIZE` (not a second
        // `get_dstream_id_refcnt` lookup). If `ATTR_FILE_DATAALLOCSIZE` was
        // omitted, fall through to the full private-size query so an omitted
        // attribute is never mistaken for 0.
        if flags & MAY_SHARE != 0
            && sampled.has_data_bytes
            && sampled.info.references > 0
        {
            if sampled.info.data_bytes == 0 {
                let mut info = sampled.info;
                info.private_bytes = Some(0);
                return (info, Some(flags));
            }
            let info = read_private_only(
                sampled.info.device,
                sampled.info.references,
                sampled.info.data_bytes,
            );
            return (info, Some(flags));
        }
    }
    let full = read_full();
    (full.info, full.flags)
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal syscall wrapper passing verified bulk-listing fields"
)]
fn private_info_at(
    dir_fd: Option<BorrowedFd<'_>>,
    name: &OsStr,
    dir: &Path,
    device: u64,
    inode: u64,
    id: u64,
    known_flags: Option<u64>,
    skip_plain: bool,
) -> (CloneInfo, Option<u64>) {
    private_info_with(
        known_flags,
        skip_plain,
        || clone_metadata_at(dir_fd, name, dir, device, inode, id, false),
        |dev, refs, data_bytes| {
            private_size_only_at(
                dir_fd, name, dir, dev, inode, id, refs, data_bytes,
            )
        },
        || clone_metadata_at(dir_fd, name, dir, device, inode, id, true),
    )
}

/// Path-based entry point retained for followed symlinks and unit tests.
fn private_info(
    path: &Path,
    device: u64,
    inode: u64,
    id: u64,
) -> (CloneInfo, Option<u64>) {
    let (dir, name) = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => (parent, name),
        _ => (Path::new(""), path.as_os_str()),
    };
    private_info_at(None, name, dir, device, inode, id, None, false)
}

#[cfg(test)]
thread_local! {
    static PRIVATE_READS: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

/// Minimal per-file query for partial/modified clones whose `references` and
/// `data_bytes` were already returned by `getattrlistbulk` (or a probe).
///
/// Omits `ATTR_CMNEXT_EXT_FLAGS`, `ATTR_CMNEXT_CLONE_REFCNT` and
/// `ATTR_FILE_DATAALLOCSIZE` so APFS skips `get_clone_info` and
/// `get_dstream_id_refcnt`, while still re-checking `(inode, real_device, id)`
/// against concurrent replacement.
#[allow(
    clippy::too_many_arguments,
    reason = "internal syscall wrapper passing verified bulk-listing fields"
)]
fn private_size_only_at(
    dir_fd: Option<BorrowedFd<'_>>,
    name: &OsStr,
    dir: &Path,
    device: u64,
    inode: u64,
    id: u64,
    references: u32,
    data_bytes: u64,
) -> CloneInfo {
    #[cfg(test)]
    PRIVATE_READS.with(|reads| reads.set(reads.get() + 1));
    let fallback = CloneInfo {
        device,
        id,
        ..CloneInfo::default()
    };
    let mut request = clone_attrs(
        libc::ATTR_CMN_FILEID,
        0,
        IDS | libc::ATTR_CMNEXT_PRIVATESIZE,
    );
    let mut buffer = [0_u8; 64];
    let Some(0) =
        call_getattrlist(dir_fd, name, dir, &mut request, &mut buffer)
    else {
        return fallback;
    };
    decode_private_size_only(&buffer, device, inode, id, references, data_bytes)
}

fn decode_private_size_only(
    buffer: &[u8],
    device: u64,
    inode: u64,
    id: u64,
    references: u32,
    data_bytes: u64,
) -> CloneInfo {
    let fallback = CloneInfo {
        device,
        id,
        ..CloneInfo::default()
    };
    let Some(length) = clone_read_u32(buffer, 0) else {
        return fallback;
    };
    let Some(buffer) = buffer.get(..length as usize) else {
        return fallback;
    };
    let common = clone_read_u32(buffer, 4).unwrap_or(0);
    let extended = clone_read_u32(buffer, 20).unwrap_or(0);
    if common & libc::ATTR_CMN_FILEID == 0
        || clone_read_u64(buffer, 24) != Some(inode)
    {
        return fallback;
    }
    // Extended attribute order with PACK_INVAL_ATTRS:
    //   [32..40] ATTR_CMNEXT_PRIVATESIZE (0x0008)
    //   [40..44] ATTR_CMNEXT_REALDEVID   (0x0040)
    //   [44..52] ATTR_CMNEXT_CLONEID     (0x0100)
    let real_device = if extended & REAL_DEVICE != 0 {
        u64::from(clone_read_u32(buffer, 40).unwrap_or(0))
    } else {
        0
    };
    if device != 0 && device != real_device {
        return fallback;
    }
    if extended & libc::ATTR_CMNEXT_CLONEID == 0
        || clone_read_u64(buffer, 44) != Some(id)
    {
        return fallback;
    }
    let private_bytes = if extended & libc::ATTR_CMNEXT_PRIVATESIZE != 0 {
        clone_read_u64(buffer, 32)
    } else {
        None
    };
    CloneInfo {
        device: real_device,
        id,
        references,
        private_bytes,
        data_bytes,
    }
}

struct DecodedClone {
    info: CloneInfo,
    flags: Option<u64>,
    /// True only when `ATTR_FILE_DATAALLOCSIZE` was present in `returned_attrs`
    /// and decoded cleanly, distinguishing a genuine 0-byte data fork from an
    /// omitted attribute.
    has_data_bytes: bool,
}

fn clone_metadata_at(
    dir_fd: Option<BorrowedFd<'_>>,
    name: &OsStr,
    dir: &Path,
    device: u64,
    inode: u64,
    id: u64,
    private: bool,
) -> DecodedClone {
    #[cfg(test)]
    if private {
        PRIVATE_READS.with(|reads| reads.set(reads.get() + 1));
    }
    let fallback = DecodedClone {
        info: CloneInfo {
            device,
            id,
            ..CloneInfo::default()
        },
        flags: None,
        has_data_bytes: false,
    };
    // Re-read identity alongside private size: a replacement between the
    // listing/stat and this call must not receive the old file's estimate.
    let mut request = clone_attrs(
        libc::ATTR_CMN_FILEID,
        libc::ATTR_FILE_DATAALLOCSIZE,
        HINTS
            | REFCNT
            | if private {
                libc::ATTR_CMNEXT_PRIVATESIZE
            } else {
                0
            },
    );
    let mut buffer = [0_u8; 96];
    loop {
        let Some(result) =
            call_getattrlist(dir_fd, name, dir, &mut request, &mut buffer)
        else {
            return fallback;
        };
        if result == 0 {
            break;
        }
        if io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL)
            && request.forkattr & REFCNT != 0
        {
            request.forkattr &= !REFCNT;
            continue;
        }
        return fallback;
    }
    decode_clone_metadata(&buffer, device, inode, id, private)
}

#[cfg(test)]
fn clone_metadata(
    path: &Path,
    device: u64,
    inode: u64,
    id: u64,
    private: bool,
) -> (CloneInfo, Option<u64>) {
    let (dir, name) = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => (parent, name),
        _ => (Path::new(""), path.as_os_str()),
    };
    let decoded =
        clone_metadata_at(None, name, dir, device, inode, id, private);
    (decoded.info, decoded.flags)
}

fn decode_clone_metadata(
    buffer: &[u8],
    device: u64,
    inode: u64,
    id: u64,
    private: bool,
) -> DecodedClone {
    let mut info = CloneInfo {
        device,
        id,
        ..CloneInfo::default()
    };
    let fallback = |info| DecodedClone {
        info,
        flags: None,
        has_data_bytes: false,
    };
    let Some(length) = clone_read_u32(buffer, 0) else {
        return fallback(info);
    };
    let Some(buffer) = buffer.get(..length as usize) else {
        return fallback(info);
    };
    let common = clone_read_u32(buffer, 4).unwrap_or(0);
    let files = clone_read_u32(buffer, 16).unwrap_or(0);
    let extended = clone_read_u32(buffer, 20).unwrap_or(0);
    if common & libc::ATTR_CMN_FILEID == 0
        || clone_read_u64(buffer, 24) != Some(inode)
    {
        return fallback(info);
    }
    // Packed order includes realdevid before cloneid, even when unavailable.
    // PACK_INVAL_ATTRS reserves its slot; ordinary st_dev can alias APFS
    // System and Data volumes and must never substitute for this identity.
    let after_private = if private { 48 } else { 40 };
    let real_device = if extended & REAL_DEVICE != 0 {
        u64::from(clone_read_u32(buffer, after_private).unwrap_or(0))
    } else {
        0
    };
    if device != 0 && device != real_device {
        return fallback(info);
    }
    info.device = real_device;
    if extended & libc::ATTR_CMNEXT_CLONEID == 0
        || clone_read_u64(buffer, after_private + 4) != Some(id)
    {
        return fallback(info);
    }
    if extended & libc::ATTR_CMNEXT_PRIVATESIZE != 0 {
        info.private_bytes = clone_read_u64(buffer, 40);
    }
    let has_data_bytes = if files & libc::ATTR_FILE_DATAALLOCSIZE != 0 {
        if let Some(bytes) = clone_read_u64(buffer, 32) {
            info.data_bytes = bytes;
            true
        } else {
            false
        }
    } else {
        false
    };
    if extended & REFCNT != 0 {
        info.references =
            clone_read_u32(buffer, after_private + 20).unwrap_or(0);
    }
    let flags = if extended & libc::ATTR_CMNEXT_EXT_FLAGS == 0 {
        None
    } else {
        clone_read_u64(buffer, after_private + 12)
    };
    // EF_SHARES_ALL_BLOCKS promises that another file shares every data
    // block. None can be private, irrespective of snapshots. Require the
    // reference count and data allocation as well; older kernels and
    // incomplete replies fall back to the original private-size query.
    if !private
        && flags.is_some_and(|flags| flags & FULL_SHARE != 0)
        && info.references >= 2
        && has_data_bytes
    {
        info.private_bytes = Some(0);
    }
    DecodedClone {
        info,
        flags,
        has_data_bytes,
    }
}

fn clone_read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}
fn clone_read_u64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

/// Exceptional path for followed symlinks; ordinary entries use bulk hints.
pub fn clone_info(path: &Path, meta: &Metadata) -> Option<CloneInfo> {
    let path_c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut request = clone_attrs(0, 0, HINTS);
    let mut buffer = [0_u8; 48];
    // SAFETY: valid path, ABI request and writable buffer of the stated size.
    let result = unsafe {
        libc::getattrlist(
            path_c.as_ptr(),
            (&raw mut request).cast(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            EXTENDED | libc::FSOPT_NOFOLLOW | libc::FSOPT_PACK_INVAL_ATTRS,
        )
    };
    if result != 0
        || clone_read_u32(&buffer, 20)? & HINTS != HINTS
        || clone_read_u64(&buffer, 36)? & MAY_SHARE == 0
    {
        return None;
    }
    Some(
        private_info(
            path,
            u64::from(clone_read_u32(&buffer, 24)?),
            meta.ino(),
            clone_read_u64(&buffer, 28)?,
        )
        .0,
    )
}

#[cfg(test)]
mod clone_tests {
    use super::*;
    use crate::scan::{ScanOptions, scan};
    use proptest::prelude::*;
    use std::fs;
    use std::io::{Seek, SeekFrom, Write};
    use std::process::Command;

    fn fixture() -> tempfile::TempDir {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("original");
        fs::write(&source, vec![0x5a; 8 * 1024 * 1024]).expect("write");
        assert!(
            Command::new("cp")
                .arg("-c")
                .arg(&source)
                .arg(temp.path().join("clone"))
                .status()
                .expect("cp -c")
                .success()
        );
        temp
    }

    #[test]
    fn a_confirmed_full_clone_needs_no_private_extent_walk() {
        let temp = fixture();
        let entry = read_dir(temp.path(), Clones::Flags)
            .expect("listing")
            .map(Result::unwrap)
            .find(|entry| entry.name() == "clone")
            .expect("clone");
        let hints = entry.hints.expect("clone hints");
        assert_ne!(entry.inode, hints.id);
        let path = entry.path(temp.path());
        let expected =
            clone_metadata(&path, hints.device, entry.inode, hints.id, true);
        assert_eq!(expected.0.private_bytes, Some(0));
        assert!(expected.0.references >= 2);
        assert_ne!(expected.1.expect("flags") & FULL_SHARE, 0);
        PRIVATE_READS.with(|reads| reads.set(0));
        let actual = private_info(&path, hints.device, entry.inode, hints.id);
        assert_eq!(actual, expected);
        assert_eq!(PRIVATE_READS.with(std::cell::Cell::get), 0);
    }

    #[test]
    fn a_shortcut_requires_returned_facts_and_matching_identity() {
        let mut record = [0_u8; 64];
        record[..4].copy_from_slice(&64_u32.to_ne_bytes());
        record[4..8].copy_from_slice(&libc::ATTR_CMN_FILEID.to_ne_bytes());
        record[16..20]
            .copy_from_slice(&libc::ATTR_FILE_DATAALLOCSIZE.to_ne_bytes());
        let extended = HINTS | REFCNT;
        record[20..24].copy_from_slice(&extended.to_ne_bytes());
        record[24..32].copy_from_slice(&11_u64.to_ne_bytes());
        record[32..40].copy_from_slice(&4096_u64.to_ne_bytes());
        record[40..44].copy_from_slice(&7_u32.to_ne_bytes());
        record[44..52].copy_from_slice(&10_u64.to_ne_bytes());
        record[52..60].copy_from_slice(&FULL_SHARE.to_ne_bytes());
        record[60..64].copy_from_slice(&2_u32.to_ne_bytes());
        let decode =
            |record: &[u8]| decode_clone_metadata(record, 7, 11, 10, false);
        assert_eq!(decode(&record).info.private_bytes, Some(0));
        assert!(decode(&record).has_data_bytes);
        // PACK_INVAL_ATTRS retains a slot even when its bit is absent.
        // Stale bytes in that slot cannot establish sharing.
        for (at, mask) in [
            (4, libc::ATTR_CMN_FILEID),
            (16, libc::ATTR_FILE_DATAALLOCSIZE),
            (20, REAL_DEVICE),
            (20, libc::ATTR_CMNEXT_CLONEID),
            (20, libc::ATTR_CMNEXT_EXT_FLAGS),
            (20, REFCNT),
        ] {
            let mut missing = record;
            let bits = clone_read_u32(&missing, at).expect("bitmap") & !mask;
            missing[at..at + 4].copy_from_slice(&bits.to_ne_bytes());
            let decoded = decode(&missing);
            assert_eq!(decoded.info.private_bytes, None);
            if mask == libc::ATTR_FILE_DATAALLOCSIZE {
                assert!(!decoded.has_data_bytes);
            }
        }
        // Partial clone with omitted ATTR_FILE_DATAALLOCSIZE must report
        // `has_data_bytes == false` so `private_info_at` never mistakes the
        // default 0 for a genuinely 0-byte data fork.
        let mut partial_missing_data = record;
        partial_missing_data[16..20].copy_from_slice(&0_u32.to_ne_bytes());
        partial_missing_data[32..40].copy_from_slice(&0_u64.to_ne_bytes());
        partial_missing_data[52..60].copy_from_slice(&MAY_SHARE.to_ne_bytes());
        partial_missing_data[60..64].copy_from_slice(&1_u32.to_ne_bytes());
        let decoded_partial = decode(&partial_missing_data);
        assert!(!decoded_partial.has_data_bytes);
        assert_eq!(decoded_partial.info.private_bytes, None);
        assert_eq!(decoded_partial.flags, Some(MAY_SHARE));
        for at in [24, 40, 44, 52, 60] {
            let mut changed = record;
            changed[at..at + 4].copy_from_slice(&0_u32.to_ne_bytes());
            assert_eq!(decode(&changed).info.private_bytes, None);
        }
        for length in 0..record.len() {
            assert_eq!(decode(&record[..length]).info.private_bytes, None);
        }
    }

    #[test]
    fn private_size_only_decoder_requires_returned_facts_and_matching_identity()
    {
        let mut record = [0_u8; 52];
        record[..4].copy_from_slice(&52_u32.to_ne_bytes());
        record[4..8].copy_from_slice(&libc::ATTR_CMN_FILEID.to_ne_bytes());
        let extended = libc::ATTR_CMNEXT_PRIVATESIZE
            | REAL_DEVICE
            | libc::ATTR_CMNEXT_CLONEID;
        record[20..24].copy_from_slice(&extended.to_ne_bytes());
        record[24..32].copy_from_slice(&11_u64.to_ne_bytes());
        record[32..40].copy_from_slice(&8192_u64.to_ne_bytes());
        record[40..44].copy_from_slice(&7_u32.to_ne_bytes());
        record[44..52].copy_from_slice(&10_u64.to_ne_bytes());

        let decode =
            |buf: &[u8]| decode_private_size_only(buf, 7, 11, 10, 3, 16_384);
        assert_eq!(
            decode(&record),
            CloneInfo {
                device: 7,
                id: 10,
                references: 3,
                private_bytes: Some(8192),
                data_bytes: 16_384,
            }
        );
        for (at, mask) in [
            (4, libc::ATTR_CMN_FILEID),
            (20, libc::ATTR_CMNEXT_PRIVATESIZE),
            (20, REAL_DEVICE),
            (20, libc::ATTR_CMNEXT_CLONEID),
        ] {
            let mut missing = record;
            let bits = clone_read_u32(&missing, at).expect("bitmap") & !mask;
            missing[at..at + 4].copy_from_slice(&bits.to_ne_bytes());
            assert_eq!(decode(&missing).private_bytes, None);
        }
        for at in [24, 40, 44] {
            let mut changed = record;
            changed[at..at + 4].copy_from_slice(&0_u32.to_ne_bytes());
            assert_eq!(decode(&changed).private_bytes, None);
        }
        for length in 0..record.len() {
            assert_eq!(decode(&record[..length]).private_bytes, None);
        }
    }

    #[test]
    fn bulk_full_clones_and_ids_mode_avoid_private_extent_walks() {
        let temp = fixture();
        let root = temp.path();
        fs::write(root.join("plain"), vec![0x22; 64 * 1024]).expect("plain");
        assert!(
            Command::new("cp")
                .arg("-c")
                .arg(root.join("original"))
                .arg(root.join("partial"))
                .status()
                .expect("cp -c")
                .success()
        );
        let mut partial = fs::OpenOptions::new()
            .write(true)
            .open(root.join("partial"))
            .expect("open partial");
        partial.seek(SeekFrom::Start(0)).expect("seek");
        partial.write_all(&[0x77; 4096]).expect("write");
        partial.sync_all().expect("sync");

        // Clones::FlagsBulk: full clones (both original id == inode and copy
        // id != inode) and plain files must do zero private-size queries; only
        // the modified partial clone queries ATTR_CMNEXT_PRIVATESIZE.
        let cache = crate::clone_cache::Cache::default();
        let mut listing =
            read_dir(root, Clones::FlagsBulk).expect("flags-bulk listing");
        while let Some(entry) = listing.next() {
            let entry = entry.expect("entry");
            let hints = entry.hints.expect("hints");
            let path = entry.path(root);
            let oracle = clone_metadata(
                &path,
                hints.device,
                entry.inode,
                hints.id,
                true,
            );
            PRIVATE_READS.with(|reads| reads.set(0));
            let (actual, _) =
                entry.clone_info_at(Some(listing.dir_fd()), root, &cache);
            let reads = PRIVATE_READS.with(std::cell::Cell::get);
            match entry.name() {
                "plain" => {
                    assert_eq!(actual, None);
                    assert_eq!(reads, 0, "plain file must not read private");
                }
                "original" | "clone" => {
                    assert_eq!(actual, Some(oracle.0));
                    assert_eq!(
                        reads,
                        0,
                        "full clone {} must not read private",
                        entry.name()
                    );
                }
                "partial" => {
                    assert_eq!(actual, Some(oracle.0));
                    assert_eq!(reads, 1, "partial clone reads private once");
                }
                other => panic!("unexpected entry {other}"),
            }
        }

        // Clones::Ids (cold cache): plain files and full clones (including
        // original where id == inode) must still do zero private-size walks.
        let cold_cache = crate::clone_cache::Cache::default();
        let mut listing = read_dir(root, Clones::Ids).expect("ids listing");
        while let Some(entry) = listing.next() {
            let entry = entry.expect("entry");
            let hints = entry.hints.expect("hints");
            let path = entry.path(root);
            let oracle = clone_metadata(
                &path,
                hints.device,
                entry.inode,
                hints.id,
                true,
            );
            PRIVATE_READS.with(|reads| reads.set(0));
            let (actual, _) =
                entry.clone_info_at(Some(listing.dir_fd()), root, &cold_cache);
            let reads = PRIVATE_READS.with(std::cell::Cell::get);
            match entry.name() {
                "plain" => {
                    assert_eq!(actual, None);
                    assert_eq!(
                        reads, 0,
                        "Ids mode plain file must not read private"
                    );
                }
                "original" | "clone" => {
                    assert_eq!(actual, Some(oracle.0));
                    assert_eq!(
                        reads,
                        0,
                        "Ids mode full clone {} must not read private",
                        entry.name()
                    );
                }
                "partial" => {
                    assert_eq!(actual, Some(oracle.0));
                    assert_eq!(reads, 1);
                }
                other => panic!("unexpected entry {other}"),
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 16,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// The old, unconditional private-size query is the oracle. Full
        /// clones, changed streams, holes, hardlinks and resource forks
        /// must retain every field, including unknown values.
        #[test]
        fn staged_clone_metadata_matches_the_private_size_oracle(
            blocks in 0_usize..65,
            offset in 0_u64..65,
            fork_blocks in 0_usize..5,
        ) {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path();
            let source = root.join("source");
            fs::write(&source, vec![0x5a; blocks * 4096]).expect("source");
            for name in ["clone", "changed", "fork"] {
                assert!(Command::new("cp")
                    .arg("-c")
                    .arg(&source)
                    .arg(root.join(name))
                    .status()
                    .expect("cp -c")
                    .success());
            }
            let mut changed = fs::OpenOptions::new()
                .write(true)
                .open(root.join("changed"))
                .expect("open");
            changed.seek(SeekFrom::Start(offset * 4096)).expect("seek");
            changed.write_all(&[1; 4096]).expect("change clone");
            changed.sync_all().expect("sync");
            fs::hard_link(root.join("clone"), root.join("linked"))
                .expect("hardlink");
            fs::write(
                root.join("fork/..namedfork/rsrc"),
                vec![9; fork_blocks * 4096],
            ).expect("resource fork");
            let sparse = fs::File::create(root.join("sparse"))
                .expect("sparse file");
            sparse.set_len(offset * 4096).expect("hole");
            for entry in read_dir(root, Clones::Flags).expect("listing") {
                let entry = entry.expect("entry");
                let hints = entry.hints.expect("hints");
                let path = entry.path(root);
                let expected = clone_metadata(
                    &path, hints.device, entry.inode, hints.id, true,
                );
                let actual = private_info(
                    &path, hints.device, entry.inode, hints.id,
                );
                prop_assert_eq!(actual, expected, "{:?}", entry.name());
            }
        }
    }

    #[test]
    fn ten_apfs_worktrees_with_a_surviving_clone_only_credit_private_files() {
        let temp = fixture();
        for index in 0..10 {
            let dir = temp.path().join(format!("worktree-{index}"));
            fs::create_dir(&dir).expect("worktree");
            assert!(
                Command::new("cp")
                    .arg("-c")
                    .arg(temp.path().join("original"))
                    .arg(dir.join("shared"))
                    .status()
                    .expect("cp -c")
                    .success()
            );
            fs::write(dir.join("private"), vec![0x31; 64 * 1024])
                .expect("private file");
        }
        let tree = scan(temp.path(), ScanOptions::default()).expect("scan");
        let tree = tree.root();
        let selected: Vec<_> = tree
            .children()
            .iter()
            .filter(|node| node.name().starts_with("worktree-"))
            .collect();
        assert_eq!(selected.len(), 10);
        assert_eq!(
            selected.iter().map(|node| node.bytes).sum::<u64>(),
            10 * (8 * 1024 * 1024 + 64 * 1024)
        );
        let estimate = crate::sharing::estimate(selected);
        assert_eq!(estimate.lower, 10 * 64 * 1024);
        assert_eq!(estimate.upper, estimate.lower);
        assert!(!estimate.partial);
    }

    #[test]
    fn a_listing_without_flags_finds_what_one_with_them_finds() {
        let temp = fixture();
        let dir = temp.path();
        for name in ["second", "modified"] {
            assert!(
                Command::new("cp")
                    .arg("-c")
                    .arg(dir.join("original"))
                    .arg(dir.join(name))
                    .status()
                    .expect("cp -c")
                    .success()
            );
        }
        let mut modified = fs::OpenOptions::new()
            .write(true)
            .open(dir.join("modified"))
            .expect("open");
        modified.write_all(&[1; 4096]).expect("write");
        modified.sync_all().expect("sync");
        fs::write(dir.join("plain"), vec![7; 64 * 1024]).expect("plain");
        fs::hard_link(dir.join("second"), dir.join("linked")).expect("link");
        let infos = |clones| {
            let cache = crate::clone_cache::Cache::default();
            let mut entries: Vec<Entry> = read_dir(dir, clones)
                .expect("list")
                .collect::<io::Result<_>>()
                .expect("entries");
            entries.sort_by(|left, right| left.name.cmp(&right.name));
            if clones == Clones::Ids {
                assert!(entries.iter().all(|entry| {
                    entry.hints.is_some_and(|hints| hints.flags.is_none())
                }));
            }
            entries
                .iter()
                .map(|entry| {
                    (entry.name.clone(), entry.clone_info(dir, &cache))
                })
                .collect::<Vec<_>>()
        };
        let flagged = infos(Clones::Flags);
        let shared: Vec<&str> = flagged
            .iter()
            .filter(|(_, info)| info.is_some())
            .map(|(name, _)| &**name)
            .collect();
        assert_eq!(
            shared,
            ["clone", "linked", "modified", "original", "second"]
        );
        assert_eq!(infos(Clones::Ids), flagged);
    }

    /// Every node's name, size, allocation and sharing figures, children
    /// by name: two scans of one tree read the same only if all agree.
    fn every_figure(node: crate::tree::Node<'_>, into: &mut Vec<String>) {
        into.push(format!(
            "{} {} {} {:?} {:?}",
            node.name(),
            node.bytes,
            node.files,
            node.allocation(),
            node.sharing()
        ));
        let mut children: Vec<_> = node.children().iter().collect();
        children.sort_by(|left, right| left.name().cmp(right.name()));
        for child in children {
            every_figure(child, into);
        }
    }

    /// Worktrees cloned from a source tree, as an agent makes them: some
    /// with a modified clone, a file of their own, a hardlink, a resource
    /// fork, and clones at the top that put their siblings' listings
    /// without flags. Scanned as listings choose and with flags in every
    /// listing, every figure agrees.
    #[test]
    fn worktrees_scan_the_same_with_flags_in_every_listing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let source = root.join("source");
        fs::create_dir_all(source.join("nested/deeper")).expect("source");
        for (name, size) in [
            ("a", 64 * 1024),
            ("b", 8 * 1024),
            ("nested/c", 16 * 1024),
            ("nested/deeper/d", 4096),
            ("nested/deeper/e", 12 * 1024),
        ] {
            fs::write(source.join(name), vec![name.len() as u8; size])
                .expect("source file");
        }
        let clone = |from: &Path, to: &Path| {
            assert!(
                Command::new("cp")
                    .arg("-c")
                    .arg("-R")
                    .arg(from)
                    .arg(to)
                    .status()
                    .expect("cp -c")
                    .success()
            );
        };
        for index in 0..6 {
            clone(&source, &root.join(format!("worktree-{index}")));
        }
        for name in ["top-a", "top-b"] {
            clone(&source.join("a"), &root.join(name));
        }
        let mut modified = fs::OpenOptions::new()
            .write(true)
            .open(root.join("worktree-1/nested/c"))
            .expect("open");
        modified.write_all(&[9; 4096]).expect("write");
        modified.sync_all().expect("sync");
        fs::write(root.join("worktree-2/nested/own"), vec![3; 20 * 1024])
            .expect("own file");
        fs::hard_link(
            root.join("worktree-3/b"),
            root.join("worktree-3/nested/linked"),
        )
        .expect("hardlink");
        fs::write(
            root.join("worktree-4/nested/deeper/d/..namedfork/rsrc"),
            [1; 4096],
        )
        .expect("resource fork");
        let scanned = || {
            let tree = scan(
                root,
                ScanOptions {
                    // Which name of a hardlink is charged depends on the
                    // order workers meet them.
                    dedup_hardlinks: false,
                    ..ScanOptions::default()
                },
            )
            .expect("scan");
            let mut figures = Vec::new();
            every_figure(tree.root(), &mut figures);
            figures
        };
        let chosen = scanned();
        // The walk lists the root as it resolves: /var is /private/var.
        let real = fs::canonicalize(root).expect("canonical root");
        assert!(
            WITHOUT_FLAGS
                .lock()
                .expect("listings")
                .iter()
                .any(|dir| dir.starts_with(root) || dir.starts_with(&real)),
            "some listing of this tree left the flags out"
        );
        let flagged = {
            /// Clears the switch even if the scan panics, so no later test
            /// in this process scans with it set.
            struct Reset;
            impl Drop for Reset {
                fn drop(&mut self) {
                    crate::scan::ALWAYS_FLAGS
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                }
            }
            crate::scan::ALWAYS_FLAGS
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let _reset = Reset;
            scanned()
        };
        assert_eq!(chosen, flagged);
        // The clones were seen as clones: the copies repeat bytes.
        let root = &chosen[0];
        assert!(!root.contains("duplicate_bytes: 0,"), "{root}");
    }

    #[test]
    fn real_clones_keep_listed_bytes_and_report_sharing() {
        let temp = fixture();
        let tree = scan(temp.path(), ScanOptions::default()).expect("scan");
        let tree = tree.root();
        assert_eq!(tree.bytes, 16 * 1024 * 1024);
        assert_eq!(tree.sharing().files, 2, "{tree:#?}");
        assert_eq!(tree.sharing().bytes, tree.bytes);
        assert_eq!(tree.sharing().duplicate_bytes, 8 * 1024 * 1024);
        assert_eq!(tree.sharing().private_bytes, 0);
        assert_eq!(tree.sharing().unknown_files, 0);
        let baseline = scan(
            temp.path(),
            ScanOptions {
                apfs_clone_metadata: false,
                ..ScanOptions::default()
            },
        )
        .expect("scan without clone metadata");
        let baseline = baseline.root();
        assert_eq!(baseline.bytes, tree.bytes);
        assert_eq!(baseline.sharing().files, 0);
        let apparent = scan(
            temp.path(),
            ScanOptions {
                apparent_size: true,
                ..ScanOptions::default()
            },
        )
        .expect("apparent scan");
        assert_eq!(apparent.root().sharing().files, 0);
    }

    #[test]
    fn real_clone_hardlinks_and_followed_names_have_set_level_savings() {
        let temp = fixture();
        let original = temp.path().join("original");
        fs::hard_link(&original, temp.path().join("alias")).expect("hardlink");
        std::os::unix::fs::symlink(&original, temp.path().join("followed"))
            .expect("symlink");
        let tree = scan(
            temp.path(),
            ScanOptions {
                follow_links: true,
                ..ScanOptions::default()
            },
        )
        .expect("scan");
        let tree = tree.root();
        let by_name = |name: &str| {
            tree.children()
                .iter()
                .find(|node| node.name() == name)
                .expect("entry")
        };
        let original = by_name("original");
        let alias = by_name("alias");
        let clone = by_name("clone");
        let followed = by_name("followed");
        for node in [original, alias, clone, followed] {
            assert_eq!(crate::sharing::estimate([node]).lower, 0);
        }
        assert_eq!(crate::sharing::estimate([original, clone]).lower, 0);
        assert_eq!(crate::sharing::estimate([original, alias, clone]).lower, 0);
        assert_eq!(tree.sharing().reclaimable(tree.bytes), 0);
        assert_eq!(tree.sharing().possible(tree.bytes), 8 * 1024 * 1024);
        for node in [original, alias, clone] {
            assert_ne!(
                node.allocation()
                    .expect("allocation")
                    .clone
                    .expect("clone")
                    .device,
                0
            );
        }
    }

    #[test]
    fn resource_fork_allocation_remains_in_the_range_for_full_clones() {
        let temp = fixture();
        let fork = temp.path().join("clone/..namedfork/rsrc");
        fs::write(fork, vec![0x31; 4096]).expect("resource fork");
        let tree = scan(temp.path(), ScanOptions::default()).expect("scan");
        let tree = tree.root();
        assert_eq!(tree.sharing().private_bytes, 0);
        assert_eq!(tree.sharing().reclaimable(tree.bytes), 0);
        assert_eq!(tree.sharing().possible(tree.bytes), 8 * 1024 * 1024 + 4096);
        assert_eq!(tree.sharing().duplicate_bytes, 8 * 1024 * 1024);
        let clone = tree
            .children()
            .iter()
            .find(|node| node.name() == "clone")
            .expect("clone");
        assert_eq!(clone.sharing().reclaimable(clone.bytes), 0);
        assert_eq!(clone.sharing().possible(clone.bytes), 4096);
    }

    #[test]
    fn modified_clones_keep_private_bytes_and_hardlinks_are_not_clones() {
        let temp = fixture();
        let clone = temp.path().join("clone");
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(&clone)
            .expect("open");
        file.seek(SeekFrom::Start(1024 * 1024)).expect("seek");
        file.write_all(&[1; 4096]).expect("write");
        file.sync_all().expect("sync");
        fs::hard_link(&clone, temp.path().join("linked")).expect("hardlink");
        std::os::unix::fs::symlink(&clone, temp.path().join("symlink"))
            .expect("symlink");
        for follow_links in [false, true] {
            let tree = scan(
                temp.path(),
                ScanOptions {
                    follow_links,
                    ..ScanOptions::default()
                },
            )
            .expect("scan");
            let tree = tree.root();
            assert_eq!(tree.sharing().files, 2, "{tree:#?}");
            assert!(tree.sharing().private_bytes >= 4096);
            assert!(tree.sharing().private_bytes < tree.sharing().bytes);
            assert_eq!(tree.sharing().duplicate_bytes, 0);
        }
    }

    #[test]
    fn unreadable_private_metadata_is_unknown_not_full_allocation() {
        let temp = fixture();
        let source = temp.path().join("original");
        let meta = fs::metadata(&source).expect("metadata");
        let (info, flags) = private_info(
            &temp.path().join("missing"),
            meta.dev(),
            meta.ino(),
            42,
        );
        assert_eq!(flags, None);
        assert_eq!(info.private_bytes, None);
        assert_eq!(info.references, 0);
    }

    #[test]
    fn malformed_bulk_names_and_records_are_rejected() {
        assert!(
            Cursor {
                record: &[],
                at: 24
            }
            .name()
            .is_err()
        );
        let mut record = vec![0_u8; 64];
        record[4..8]
            .copy_from_slice(&(RETURNED | libc::ATTR_CMN_NAME).to_ne_bytes());
        record[24..28].copy_from_slice(&8_u32.to_ne_bytes());
        record[28..32].copy_from_slice(&3_u32.to_ne_bytes());
        record[32..35].copy_from_slice(b"ok\0");
        assert_eq!(
            Cursor {
                record: &record,
                at: 24
            }
            .name()
            .expect("name"),
            b"ok"
        );
        record[32..35].copy_from_slice(b"..\0");
        assert!(
            Cursor {
                record: &record,
                at: 24
            }
            .name()
            .is_err()
        );
        record[24..28].copy_from_slice(&u32::MAX.to_ne_bytes());
        assert!(
            Cursor {
                record: &record,
                at: 24
            }
            .name()
            .is_err()
        );
    }
}

/// A model of APFS clones checked against [`resolve`]: listing without
/// sharing flags must find what listing with them finds.
#[cfg(test)]
mod resolve_tests {
    use super::*;
    use crate::clone_cache::Cache;
    use crate::test_rng::Rng;
    use std::cell::Cell;

    /// One file as the volume knows it.
    #[derive(Clone, Copy, Debug)]
    struct File {
        device: u64,
        id: u64,
        inode: u64,
        links: u64,
        /// Every fork's allocation, as the listing reports it.
        allocated: u64,
        flags: u64,
        /// What the file's own metadata read finds; `None` flags for a
        /// file gone since it was listed.
        read: (CloneInfo, Option<u64>),
    }

    /// Clone groups as APFS keeps them: files of a group share one data
    /// stream, so its reference count and whether it is shared are the
    /// group's; whether a file may share is its own, and set on every
    /// file whose stream is shared. Some files are hardlinked, some have
    /// a resource fork the group does not share, some are gone by the
    /// time they are read, and some groups are on a volume of no known
    /// identity.
    fn world(rng: &mut Rng) -> Vec<File> {
        let mut files = Vec::new();
        let mut inode = 100;
        for id in 1..=rng.below(12) + 1 {
            let device = u64::from(!rng.percent(10));
            let kind = rng.below(4);
            // Include genuine 0-byte data forks alongside non-zero forks for
            // partial and snapshot-shared clones.
            let data = if matches!(kind, 1 | 2) && rng.percent(25) {
                0
            } else {
                4096 * (rng.below(4) + 1)
            };
            let (references, flags, private, members) = match kind {
                // A stream shared by files in the scan and maybe outside.
                0 => {
                    let members = rng.below(5) + 1;
                    let outside = rng.below(3);
                    let references =
                        u32::try_from(members + outside).expect("small");
                    (references.max(2), MAY_SHARE | FULL_SHARE, 0, members)
                }
                // Shared only with an APFS snapshot (`FULL_SHARE` + `refcnt == 1`).
                1 => {
                    let private =
                        if data == 0 { 0 } else { rng.below(2) * 4096 };
                    (1, MAY_SHARE | FULL_SHARE, private, 1)
                }
                // Cloned once, now alone: a modified clone or an original
                // whose clones are gone.
                2 => {
                    let private =
                        if data == 0 { 0 } else { rng.below(2) * 4096 };
                    (1, MAY_SHARE, private, 1)
                }
                // Never cloned.
                _ => (1, 0, data, 1),
            };
            for _ in 0..members {
                inode += 1;
                let fork = if rng.percent(10) { 4096 } else { 0 };
                let links = if rng.percent(15) { 2 } else { 1 };
                let gone = rng.percent(5);
                let info = CloneInfo {
                    device,
                    id,
                    references,
                    private_bytes: (!gone).then_some(private),
                    data_bytes: data,
                };
                let file = File {
                    device,
                    id,
                    inode,
                    links,
                    allocated: data + fork,
                    flags,
                    read: (info, (!gone).then_some(flags)),
                };
                for _ in 0..links {
                    files.push(file);
                }
            }
        }
        rng.shuffle(&mut files);
        files
    }

    #[derive(Clone, Copy)]
    enum Mode {
        Flags,
        FlagsBulk,
        Ids,
    }

    struct RunResult {
        found: Vec<Option<CloneInfo>>,
        hits: Vec<bool>,
        full_reads_sharing: u64,
        full_reads_plain: u64,
        private_reads: u64,
    }

    fn run_with_cache(files: &[File], mode: Mode, cache: &Cache) -> RunResult {
        let (mut full_reads_sharing, mut full_reads_plain, mut private_reads) =
            (0, 0, 0);
        let mut found = Vec::with_capacity(files.len());
        let mut hits = Vec::with_capacity(files.len());
        for file in files {
            let full_calls = Cell::new(0);
            let priv_calls = Cell::new(0);
            let hints = match mode {
                Mode::Flags => Hints {
                    device: file.device,
                    id: file.id,
                    flags: Some(file.flags),
                    references: None,
                    data_bytes: None,
                },
                Mode::FlagsBulk => Hints {
                    device: file.device,
                    id: file.id,
                    flags: Some(file.flags),
                    references: Some(file.read.0.references),
                    data_bytes: Some(file.read.0.data_bytes),
                },
                Mode::Ids => Hints {
                    device: file.device,
                    id: file.id,
                    flags: None,
                    references: None,
                    data_bytes: None,
                },
            };
            let (info, cached) = resolve(
                hints,
                file.inode,
                file.links,
                file.allocated,
                cache,
                || {
                    full_calls.set(full_calls.get() + 1);
                    file.read
                },
                |references, data_bytes| {
                    priv_calls.set(priv_calls.get() + 1);
                    let mut out = file.read.0;
                    out.references = references;
                    out.data_bytes = data_bytes;
                    out
                },
            );
            if file.flags & MAY_SHARE == 0 {
                full_reads_plain += full_calls.get();
            } else {
                full_reads_sharing += full_calls.get();
            }
            private_reads += priv_calls.get();
            found.push(info);
            hits.push(cached);
        }
        RunResult {
            found,
            hits,
            full_reads_sharing,
            full_reads_plain,
            private_reads,
        }
    }

    #[test]
    fn a_listing_without_flags_resolves_every_file_as_one_with_them() {
        for seed in 0..2000 {
            let files = world(&mut Rng::new(seed));
            let listed = run_with_cache(&files, Mode::Flags, &Cache::default());
            let grouped = run_with_cache(&files, Mode::Ids, &Cache::default());
            assert_eq!(listed.full_reads_plain, 0, "seed {seed}");
            assert_eq!(listed.private_reads, 0, "seed {seed}");
            assert_eq!(grouped.private_reads, 0, "seed {seed}");
            for ((file, listed), grouped) in
                files.iter().zip(&listed.found).zip(&grouped.found)
            {
                if file.flags & MAY_SHARE == 0 && file.read.1.is_none() {
                    // Gone before it was read, and never a clone: without
                    // the listing's word for it, it counts as a clone of
                    // unknown size, which overstates no saving.
                    assert_eq!(*listed, None, "seed {seed}");
                    let grouped = grouped.expect("counted as a clone");
                    assert_eq!(grouped.private_bytes, None, "seed {seed}");
                } else {
                    assert_eq!(grouped, listed, "seed {seed}: {file:?}");
                }
            }
            // Files that may share are read no more often; a file never
            // cloned is read once a name, which the listing policy weighs.
            assert_eq!(
                grouped.full_reads_sharing, listed.full_reads_sharing,
                "seed {seed}"
            );
            let plain = files.iter().filter(|f| f.flags & MAY_SHARE == 0);
            assert_eq!(
                grouped.full_reads_plain,
                plain.count() as u64,
                "seed {seed}"
            );

            // Model-test `FlagsBulk` and `FlagsBulk -> Ids` cache seeding.
            let shared_cache = Cache::default();
            let bulk = run_with_cache(&files, Mode::FlagsBulk, &shared_cache);
            // `FlagsBulk` never invokes `read_full` for any file whose bulk
            // attributes are present (`FULL_SHARE` >= 2, `FULL_SHARE` == 1,
            // partial clones, or plain files).
            assert_eq!(bulk.full_reads_plain, 0, "seed {seed}");
            assert_eq!(bulk.full_reads_sharing, 0, "seed {seed}");
            let expected_private_reads = files
                .iter()
                .filter(|f| {
                    f.flags & MAY_SHARE != 0
                        && f.read.0.references == 1
                        && f.read.0.data_bytes > 0
                })
                .count() as u64;
            assert_eq!(
                bulk.private_reads, expected_private_reads,
                "seed {seed}"
            );
            for ((file, oracle), actual) in
                files.iter().zip(&listed.found).zip(&bulk.found)
            {
                let bulk_zero_syscall = file.flags & MAY_SHARE != 0
                    && ((file.flags & FULL_SHARE != 0
                        && file.read.0.references >= 2)
                        || (file.read.0.references == 1
                            && file.read.0.data_bytes == 0));
                if file.read.1.is_none() && bulk_zero_syscall {
                    // Vanished after listing, but `FlagsBulk` resolved it
                    // atomically from the listing without a follow-up call.
                    let info = actual.expect("bulk resolved clone");
                    assert_eq!(info.private_bytes, Some(0), "seed {seed}");
                    assert_eq!(
                        info.references, file.read.0.references,
                        "seed {seed}"
                    );
                    assert_eq!(
                        info.data_bytes, file.read.0.data_bytes,
                        "seed {seed}"
                    );
                } else {
                    assert_eq!(actual, oracle, "seed {seed}: {file:?}");
                }
            }

            // Handoff: a second copy of live full-clone members listed in `Ids`
            // mode reuses the groups seeded by `FlagsBulk` with zero reads when
            // within the reference budget and without an unshared resource fork.
            let second_copy: Vec<File> = files
                .iter()
                .filter(|f| {
                    f.read.1.is_some()
                        && f.flags & FULL_SHARE != 0
                        && f.read.0.references >= 2
                        && f.device != 0
                        && f.allocated == f.read.0.data_bytes
                })
                .enumerate()
                .map(|(offset, f)| {
                    let mut copy = *f;
                    copy.inode = 100_000 + offset as u64;
                    copy.links = 1;
                    copy
                })
                .collect();
            let handoff =
                run_with_cache(&second_copy, Mode::Ids, &shared_cache);
            let handoff_oracle =
                run_with_cache(&second_copy, Mode::Flags, &Cache::default());
            assert_eq!(handoff.found, handoff_oracle.found, "seed {seed}");
            assert_eq!(handoff.private_reads, 0, "seed {seed}");
            // At least one seeded full-clone member reuses the cache when any
            // group has remaining reference budget.
            if !second_copy.is_empty()
                && second_copy.iter().any(|f| {
                    let seen_in_first = files
                        .iter()
                        .filter(|g| g.device == f.device && g.id == f.id)
                        .count() as u32;
                    f.read.0.references > seen_in_first
                })
            {
                assert!(
                    handoff.hits.iter().any(|hit| *hit),
                    "seed {seed}: expected cache hit after FlagsBulk seed"
                );
            }
        }
    }

    #[test]
    fn stale_cache_entry_with_uncloned_member_returns_none() {
        let cache = Cache::default();
        // Member 1 seeds clone group (device=1, id=10) as full-share.
        let seeded = CloneInfo {
            device: 1,
            id: 10,
            references: 2,
            private_bytes: Some(0),
            data_bytes: 8192,
        };
        assert!(!cache.seed(1, 10, 101, 1, seeded));

        // Member 2 is listed in `Ids` mode (`flags: None`) with a resource fork
        // (`allocated != data_bytes`), forcing a cache miss -> `read_full()`.
        // Concurrently, Member 1 was unlinked so Member 2 is now a plain file
        // (`flags = Some(0)`), and `private_info_at(..., skip_plain: true)`
        // returns `(CloneInfo { private_bytes: None, references: 1, .. }, Some(0))`.
        let plain_read = (
            CloneInfo {
                device: 1,
                id: 10,
                references: 1,
                private_bytes: None,
                data_bytes: 8192,
            },
            Some(0_u64),
        );
        let (actual, hit) = resolve(
            Hints {
                device: 1,
                id: 10,
                flags: None,
                references: None,
                data_bytes: None,
            },
            102,
            1,
            12_288,
            &cache,
            || plain_read,
            |_, _| panic!("plain file must not call read_private"),
        );
        assert_eq!(
            actual, None,
            "plain file after stale cache hit must return None, not unknown clone"
        );
        assert!(!hit);
    }

    #[test]
    fn private_info_routes_snapshot_shared_and_plain_files_cleanly() {
        // Snapshot-shared (`FULL_SHARE` + `refcnt == 1`) with non-zero data:
        // must use minimal `read_private_only` instead of redundant `read_full`.
        let mut priv_calls = 0;
        let mut full_calls = 0;
        let (info, flags) = private_info_with(
            Some(MAY_SHARE | FULL_SHARE),
            true,
            || DecodedClone {
                info: CloneInfo {
                    device: 1,
                    id: 10,
                    references: 1,
                    private_bytes: None,
                    data_bytes: 8192,
                },
                flags: Some(MAY_SHARE | FULL_SHARE),
                has_data_bytes: true,
            },
            |device, references, data_bytes| {
                priv_calls += 1;
                CloneInfo {
                    device,
                    id: 10,
                    references,
                    private_bytes: Some(0),
                    data_bytes,
                }
            },
            || {
                full_calls += 1;
                panic!("snapshot-shared file must not pay redundant full read")
            },
        );
        assert_eq!(priv_calls, 1);
        assert_eq!(full_calls, 0);
        assert_eq!(info.private_bytes, Some(0));
        assert_eq!(flags, Some(MAY_SHARE | FULL_SHARE));

        // Snapshot-shared (`FULL_SHARE` + `refcnt == 1`) with 0-byte data fork:
        // must resolve in 0 follow-up calls.
        let mut priv_calls = 0;
        let mut full_calls = 0;
        let (info, flags) = private_info_with(
            Some(MAY_SHARE | FULL_SHARE),
            true,
            || DecodedClone {
                info: CloneInfo {
                    device: 1,
                    id: 11,
                    references: 1,
                    private_bytes: None,
                    data_bytes: 0,
                },
                flags: Some(MAY_SHARE | FULL_SHARE),
                has_data_bytes: true,
            },
            |_, _, _| {
                priv_calls += 1;
                unreachable!()
            },
            || {
                full_calls += 1;
                unreachable!()
            },
        );
        assert_eq!(priv_calls, 0);
        assert_eq!(full_calls, 0);
        assert_eq!(info.private_bytes, Some(0));
        assert_eq!(flags, Some(MAY_SHARE | FULL_SHARE));

        // Plain file (`MAY_SHARE == 0`) with `skip_plain == false` must not
        // take the partial-clone shortcut.
        let mut priv_calls = 0;
        let mut full_calls = 0;
        let (info, flags) = private_info_with(
            None,
            false,
            || DecodedClone {
                info: CloneInfo {
                    device: 1,
                    id: 12,
                    references: 1,
                    private_bytes: None,
                    data_bytes: 4096,
                },
                flags: Some(0),
                has_data_bytes: true,
            },
            |_, _, _| {
                priv_calls += 1;
                unreachable!("plain file must not take partial-clone shortcut")
            },
            || {
                full_calls += 1;
                DecodedClone {
                    info: CloneInfo {
                        device: 1,
                        id: 12,
                        references: 1,
                        private_bytes: Some(4096),
                        data_bytes: 4096,
                    },
                    flags: Some(0),
                    has_data_bytes: true,
                }
            },
        );
        assert_eq!(priv_calls, 0);
        assert_eq!(full_calls, 1);
        assert_eq!(info.private_bytes, Some(4096));
        assert_eq!(flags, Some(0));
    }
}
