//! The disk figures the window reads for its meter, saved reports and
//! snapshots.
//!
//! [`read`] never asks macOS for a new purgeable estimate; [`refresh`] may,
//! within the budget in `docs/macos-capacity-budget.md`.
//!
//! Window harnesses and screenshots read the real raw counters for their
//! fixtures but never a purgeable estimate. That estimate lives in a
//! per-process cache keyed by volume, not by test, that expires on the wall
//! clock. Before tests stopped asking `CacheDelete`, a snapshot write filled
//! it, and a harness meter that read it grew a row partway through a test,
//! depending on what ran alongside it and how slowly. Tests can still seed
//! the cache, and a screenshot run's own scan still asks.

#[cfg(not(any(test, feature = "screenshots")))]
pub use disktree_core::space::{
    display_space_info as read, refresh_display_space_info as refresh,
};

#[cfg(any(test, feature = "screenshots"))]
pub use self::read as refresh;

/// The raw counters and volume usage for `path`, without any purgeable
/// estimate another caller in this process left in the cache.
#[cfg(any(test, feature = "screenshots"))]
pub fn read(
    path: &std::path::Path,
) -> std::io::Result<disktree_core::space::SpaceInfo> {
    disktree_core::space::display_space_info(path).map(without_estimate)
}

/// `space` without macOS's purgeable estimate, which only `CacheDelete`
/// supplies. The volume's used figure is measured directly and stays.
#[cfg(any(test, feature = "screenshots"))]
fn without_estimate(
    space: disktree_core::space::SpaceInfo,
) -> disktree_core::space::SpaceInfo {
    use disktree_core::space::{NativeSpace, SpaceInfo};
    SpaceInfo {
        native: space.native.and_then(|native| native.used).map(|used| {
            NativeSpace {
                used: Some(used),
                available: None,
            }
        }),
        ..space
    }
}
