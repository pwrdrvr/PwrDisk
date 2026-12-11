#![cfg(target_os = "macos")]

/// A workspace build turns `test-support` on through other crates' tests,
/// and then the query is answered without macOS.
#[cfg(feature = "test-support")]
#[test]
#[ignore = "opt in to real CacheDelete on the startup volume"]
fn important_capacity_on_the_startup_volume() {
    panic!(
        "run alone: cargo test -p disktree-core --test pwrdisk_capacity \
         -- --ignored"
    );
}

#[cfg(not(feature = "test-support"))]
#[test]
#[ignore = "opt in to real CacheDelete on the startup volume"]
fn important_capacity_on_the_startup_volume() {
    use disktree_core::space::{
        MACOS_DATA_VOLUME, display_space_info, refresh_display_space_info,
    };
    use std::path::Path;

    let root = Path::new("/");
    let cold = display_space_info(root).expect("read startup volume");
    assert_eq!(cold.reclaimable_available(), None);

    let sample = refresh_display_space_info(root).expect("read native space");
    assert!(sample.available <= sample.total);
    let sampled = sample
        .reclaimable_available()
        .expect("startup volume reports important available capacity");
    assert!((sample.available..=sample.total).contains(&sampled));

    // `/` and `/System/Volumes/Data` share one cache entry, so a cache-only
    // read of Data hits immediately with zero extra CacheDelete queries.
    let data_cached = display_space_info(Path::new(MACOS_DATA_VOLUME))
        .expect("read startup data volume from cache");
    let data_avail = data_cached
        .reclaimable_available()
        .expect("Data volume reuses startup volume cache");
    assert!((data_cached.available..=data_cached.total).contains(&data_avail));

    // A second refresh uses the same budget and stays populated even if
    // background writes shift raw free blocks by a few pages.
    let repeated =
        refresh_display_space_info(root).expect("reuse native space");
    assert!(repeated.available <= repeated.total);
    let repeated_avail = repeated
        .reclaimable_available()
        .expect("cached estimate survives routine raw free-block drift");
    assert!((repeated.available..=repeated.total).contains(&repeated_avail));
}
