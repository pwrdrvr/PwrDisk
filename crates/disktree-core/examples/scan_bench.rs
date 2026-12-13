//! Headless scan timing; run each sample in a fresh process.
//!
//! Optional environment variables:
//! - `BENCH_NOCLONE=1`: disable APFS clone metadata on macOS.
//! - `BENCH_SPILL=off` or `0`: disable spilling (default is `auto`).
//! - `BENCH_SPILL=auto`: smart memory-pressure / RAM-watermark spilling.
//! - `BENCH_SPILL=1` or `BENCH_SPILL=all` / `bounded`: force bounded two-stage spill.
//! - `BENCH_SPILL=stage1` (or `leaves` / `names`): force Stage 1 leaf-chunk
//!   spilling only.
//! - `BENCH_SPILL_MIN_MB=<N>`: override `SpillBudget::min_spill_bytes` in MiB.
//! - `BENCH_SPILL_MAX_MB=<N>`: override `SpillBudget::max_write_bytes` in MiB.
#![allow(
    unsafe_code,
    reason = "proc_pid_rusage on macOS for physical footprint and disk writes"
)]
#![allow(clippy::cast_precision_loss, reason = "report figures")]

use std::path::PathBuf;
use std::time::Instant;

use disktree_core::scan::{ScanOptions, scan};
use disktree_core::tree::{SpillBudget, SpillPolicy};

const MIB: f64 = 1024.0 * 1024.0;

fn spill_from_env() -> SpillPolicy {
    let Some(mode) = std::env::var_os("BENCH_SPILL") else {
        return SpillPolicy::default();
    };
    let mode = mode.to_string_lossy();
    if mode == "0" || mode.eq_ignore_ascii_case("off") {
        return SpillPolicy::Off;
    }
    let mut budget = SpillBudget::default();
    if mode.eq_ignore_ascii_case("stage1")
        || mode.eq_ignore_ascii_case("leaves")
        || mode.eq_ignore_ascii_case("names")
    {
        budget.spill_sealed_nodes = false;
    }
    if let Ok(min_mb) = std::env::var("BENCH_SPILL_MIN_MB")
        && let Ok(mb) = min_mb.parse::<u64>()
    {
        budget.min_spill_bytes = mb * 1024 * 1024;
    }
    if let Ok(max_mb) = std::env::var("BENCH_SPILL_MAX_MB")
        && let Ok(mb) = max_mb.parse::<u64>()
    {
        budget.max_write_bytes = mb * 1024 * 1024;
    }
    if mode.eq_ignore_ascii_case("auto") {
        SpillPolicy::Auto(budget)
    } else {
        SpillPolicy::Bounded(budget)
    }
}

#[cfg(target_os = "macos")]
fn macos_rusage() -> (u64, u64, u64) {
    // SAFETY: `proc_pid_rusage` populates the v4 struct for our own PID.
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let pid = i32::try_from(std::process::id()).expect("pid fits i32");
    // SAFETY: as above.
    let status = unsafe {
        libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, (&raw mut info).cast())
    };
    assert_eq!(status, 0, "proc_pid_rusage failed");
    (
        info.ri_phys_footprint,
        info.ri_lifetime_max_phys_footprint,
        info.ri_diskio_byteswritten,
    )
}

fn main() -> std::io::Result<()> {
    let root = PathBuf::from(std::env::args_os().nth(1).expect("scan root"));
    let mut options = ScanOptions::default();
    if std::env::var_os("BENCH_NOCLONE").is_some() {
        options.apfs_clone_metadata = false;
    }
    options.spill = spill_from_env();
    let started = Instant::now();
    let tree = scan(&root, options)?;
    let elapsed = started.elapsed().as_secs_f64();
    let node = tree.root();
    let storage = tree.storage_bytes();
    let spill = tree.spill_stats();
    println!(
        "files={} dirs={} bytes={} storage_used_mib={:.1}",
        node.files,
        node.dirs,
        node.bytes,
        storage.used as f64 / MIB,
    );
    #[cfg(target_os = "macos")]
    {
        let (phys, peak, disk_written) = macos_rusage();
        println!(
            "footprint_mib={:.1} peak_footprint_mib={:.1} \
             diskio_written_mib={:.1}",
            phys as f64 / MIB,
            peak as f64 / MIB,
            disk_written as f64 / MIB,
        );
    }
    if spill.bytes_written > 0
        || spill.spilled_bytes() > 0
        || spill.fallback.is_some()
    {
        println!(
            "spill_written_mib={:.1} spill_names_mib={:.1} \
             spill_nodes_mib={:.1} spill_alloc_mib={:.1} \
             spill_sharings_mib={:.1} fallback={:?}",
            spill.bytes_written as f64 / MIB,
            spill.names_spilled_bytes as f64 / MIB,
            spill.nodes_spilled_bytes as f64 / MIB,
            spill.allocations_spilled_bytes as f64 / MIB,
            spill.sharings_spilled_bytes as f64 / MIB,
            spill.fallback,
        );
    }
    let started = Instant::now();
    drop(tree);
    println!(
        "scan_s={elapsed:.6} free_s={:.6}",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
