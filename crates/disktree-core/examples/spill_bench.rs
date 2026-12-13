//! Volume shape profiler and 20 TB-scale disk-spill stress benchmark.
//!
//! Usage:
//! - Profile a real volume (e.g. `/` on macOS) and extrapolate its 20x shape:
//!   `cargo run --release -p disktree-core --example spill_bench -- --profile /`
//!   Optional flags: `--no-clones`, `--skip-walk`, `--spill=auto|off|bounded`, `--min-mb=N`, `--max-mb=N`, `--spill-dir=PATH`
//! - Run a deterministic synthetic 20 TB-shaped stress benchmark (20x the M2 Max 1 TB profile):
//!   `cargo run --release -p disktree-core --example spill_bench -- --synthetic-20tb --toggle-metric`
//! - Or custom synthetic dimensions:
//!   `cargo run --release -p disktree-core --example spill_bench -- --synthetic --dirs=5000000 --files=27000000`
#![allow(
    unsafe_code,
    reason = "proc_pid_rusage on macOS for physical footprint and disk writes"
)]
#![allow(clippy::cast_precision_loss, reason = "benchmark report figures")]

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash as _, Hasher as _};
use std::path::PathBuf;
use std::time::Instant;

use disktree_core::scan::{ScanOptions, scan};
use disktree_core::sharing::{Allocation, CloneInfo};
use disktree_core::space::space_info;
use disktree_core::tree::{
    Facts, Metric, Node, NodeKind, SpillBudget, SpillPolicy, Tree, aggregate,
    host_memory, reorder,
};
use rustc_hash::FxHasher;

const MIB: f64 = 1024.0 * 1024.0;
const GB: f64 = 1_000_000_000.0;

type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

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

#[cfg(not(target_os = "macos"))]
const fn macos_rusage() -> (u64, u64, u64) {
    (0, 0, 0)
}

fn hash_str(s: &str) -> u64 {
    let mut h = FxHasher::default();
    s.hash(&mut h);
    h.finish()
}

struct Histogram {
    counts: Vec<u64>,
    overflow: u64,
    max_val: u64,
    sum: u128,
    total: u64,
}

impl Histogram {
    fn new(max_bucket: usize) -> Self {
        Self {
            counts: vec![0; max_bucket + 1],
            overflow: 0,
            max_val: 0,
            sum: 0,
            total: 0,
        }
    }

    fn record(&mut self, value: u64) {
        self.total += 1;
        self.sum += u128::from(value);
        if value > self.max_val {
            self.max_val = value;
        }
        let idx = usize::try_from(value).unwrap_or(usize::MAX);
        if idx < self.counts.len() {
            self.counts[idx] += 1;
        } else {
            self.overflow += 1;
        }
    }

    fn mean(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            self.sum as f64 / self.total as f64
        }
    }

    fn percentile(&self, pct: f64) -> u64 {
        if self.total == 0 {
            return 0;
        }
        let target = ((self.total as f64) * pct / 100.0).ceil() as u64;
        let mut acc = 0_u64;
        for (i, &c) in self.counts.iter().enumerate() {
            acc += c;
            if acc >= target {
                return i as u64;
            }
        }
        self.max_val
    }
}

struct VolumeStats {
    dirs: u64,
    files: u64,
    symlinks: u64,
    other: u64,
    total_bytes: u64,
    empty_dirs: u64,
    leaf_only_dirs: u64,
    zero_leaf_dirs: u64,
    depth_hist: Histogram,
    dir_fanout_hist: Histogram,
    leaf_fanout_hist: Histogram,
    file_name_len: Histogram,
    dir_name_len: Histogram,
    file_name_bytes: u64,
    dir_name_bytes: u64,
    all_name_freq: FxMap<u64, u32>,
    file_name_freq: FxMap<u64, u32>,
    dir_name_freq: FxMap<u64, u32>,
    size_zero: u64,
    size_4k: u64,
    size_4k_u8: u64,
    size_other: u64,
    files_with_alloc: u64,
    clones_total: u64,
    clones_full_shared: u64,
    clones_partial: u64,
    clone_groups: FxMap<(u64, u64), u32>,
    hardlinked_files: u64,
    dirs_with_sharing: u64,
    dirs_ge_64k_files: u64,
    dirs_ge_64k_dirs: u64,
    dirs_wide_dirs: u64,
    dirs_wide_leaves: u64,
}

impl VolumeStats {
    fn new() -> Self {
        Self {
            dirs: 0,
            files: 0,
            symlinks: 0,
            other: 0,
            total_bytes: 0,
            empty_dirs: 0,
            leaf_only_dirs: 0,
            zero_leaf_dirs: 0,
            depth_hist: Histogram::new(256),
            dir_fanout_hist: Histogram::new(4096),
            leaf_fanout_hist: Histogram::new(4096),
            file_name_len: Histogram::new(512),
            dir_name_len: Histogram::new(512),
            file_name_bytes: 0,
            dir_name_bytes: 0,
            all_name_freq: FxMap::default(),
            file_name_freq: FxMap::default(),
            dir_name_freq: FxMap::default(),
            size_zero: 0,
            size_4k: 0,
            size_4k_u8: 0,
            size_other: 0,
            files_with_alloc: 0,
            clones_total: 0,
            clones_full_shared: 0,
            clones_partial: 0,
            clone_groups: FxMap::default(),
            hardlinked_files: 0,
            dirs_with_sharing: 0,
            dirs_ge_64k_files: 0,
            dirs_ge_64k_dirs: 0,
            dirs_wide_dirs: 0,
            dirs_wide_leaves: 0,
        }
    }

    fn walk(&mut self, node: Node<'_>, depth: u64) {
        if node.is_dir() {
            self.dirs += 1;
            self.depth_hist.record(depth);
            let name = node.name();
            self.dir_name_len.record(name.len() as u64);
            self.dir_name_bytes += name.len() as u64;
            let h = hash_str(name);
            *self.dir_name_freq.entry(h).or_insert(0) += 1;
            *self.all_name_freq.entry(h).or_insert(0) += 1;
            if node.stored_sharing().is_some() {
                self.dirs_with_sharing += 1;
            }
            if node.files >= u64::from(u16::MAX) {
                self.dirs_ge_64k_files += 1;
            }
            if node.dirs >= u32::from(u16::MAX) {
                self.dirs_ge_64k_dirs += 1;
            }
            let mut subdirs = 0_u64;
            let mut leaves = 0_u64;
            for child in node.children() {
                if child.is_dir() {
                    subdirs += 1;
                    self.walk(child, depth + 1);
                } else {
                    leaves += 1;
                    self.visit_leaf(child);
                }
            }
            if subdirs == 0 && leaves == 0 {
                self.empty_dirs += 1;
            }
            if subdirs == 0 {
                self.leaf_only_dirs += 1;
            }
            if leaves == 0 {
                self.zero_leaf_dirs += 1;
            }
            if subdirs >= 1023 {
                self.dirs_wide_dirs += 1;
            }
            if leaves >= 2047 {
                self.dirs_wide_leaves += 1;
            }
            self.dir_fanout_hist.record(subdirs);
            self.leaf_fanout_hist.record(leaves);
        } else {
            self.visit_leaf(node);
        }
    }

    fn visit_leaf(&mut self, node: Node<'_>) {
        match node.kind {
            NodeKind::File => self.files += 1,
            NodeKind::Symlink => self.symlinks += 1,
            NodeKind::Other => self.other += 1,
            NodeKind::Directory => unreachable!(),
        }
        self.total_bytes = self.total_bytes.saturating_add(node.bytes);
        if node.bytes == 0 {
            self.size_zero += 1;
        } else if node.bytes == 4096 {
            self.size_4k += 1;
        } else if node.bytes.trailing_zeros() >= 12
            && u8::try_from(node.bytes >> 12).is_ok()
        {
            self.size_4k_u8 += 1;
        } else {
            self.size_other += 1;
        }
        let name = node.name();
        self.file_name_len.record(name.len() as u64);
        self.file_name_bytes += name.len() as u64;
        let h = hash_str(name);
        *self.file_name_freq.entry(h).or_insert(0) += 1;
        *self.all_name_freq.entry(h).or_insert(0) += 1;

        if let Some(alloc) = node.allocation() {
            self.files_with_alloc += 1;
            if alloc.links > 1 {
                self.hardlinked_files += 1;
            }
            if let Some(c) = alloc.clone {
                self.clones_total += 1;
                if c.private_bytes == Some(0) {
                    self.clones_full_shared += 1;
                } else {
                    self.clones_partial += 1;
                }
                if c.device != 0 && c.id != 0 {
                    *self.clone_groups.entry((c.device, c.id)).or_insert(0) +=
                        1;
                }
            }
        }
    }
}

fn summarize_freq(freq: &FxMap<u64, u32>) -> (usize, usize, usize, u64) {
    let distinct = freq.len();
    let mut singletons = 0usize;
    let mut repeated_distinct = 0usize;
    let mut total_occurrences = 0u64;
    for &c in freq.values() {
        total_occurrences += u64::from(c);
        if c == 1 {
            singletons += 1;
        } else {
            repeated_distinct += 1;
        }
    }
    (distinct, singletons, repeated_distinct, total_occurrences)
}

fn run_profile(
    root: &std::path::Path,
    no_clones: bool,
    spill: SpillPolicy,
    skip_walk: bool,
) -> std::io::Result<()> {
    let space = space_info(root)?;
    let total_gb = space.total as f64 / GB;
    let used_gb = space.total.saturating_sub(space.available) as f64 / GB;
    let avail_gb = space.available as f64 / GB;
    println!(
        "=== Volume Space ===\ntotal_gb={total_gb:.2} used_gb={used_gb:.2} avail_gb={avail_gb:.2}"
    );

    let mut options = ScanOptions::default();
    if no_clones {
        options.apfs_clone_metadata = false;
    }
    options.spill = spill;

    let started = Instant::now();
    let tree = scan(root, options)?;
    let scan_s = started.elapsed().as_secs_f64();
    let (phys, peak, diskio) = macos_rusage();
    let storage = tree.storage_bytes();
    let spill_stats = tree.spill_stats();
    let (allocs, sharings, both) = tree.side_records();

    let r = tree.root();
    println!(
        "\n=== Scan Summary ===\n\
         host_memory={:?}\n\
         scan_s={scan_s:.2} files={} dirs={} total_bytes={} ({:.2} GB)\n\
         storage_used_mib={:.2} storage_reserved_mib={:.2}\n\
         footprint_mib={:.2} peak_footprint_mib={:.2} diskio_written_mib={:.2}\n\
         spilled_mib={:.2} spill_written_mib={:.2} spill_nodes_mib={:.2} \
         spill_names_mib={:.2} spill_alloc_mib={:.2} spill_sharings_mib={:.2} fallback={:?}\n\
         side_records: allocations={allocs} sharings={sharings} both={both}",
        host_memory(),
        r.files,
        r.dirs,
        r.bytes,
        r.bytes as f64 / GB,
        storage.used as f64 / MIB,
        storage.reserved as f64 / MIB,
        phys as f64 / MIB,
        peak as f64 / MIB,
        diskio as f64 / MIB,
        spill_stats.spilled_bytes() as f64 / MIB,
        spill_stats.bytes_written as f64 / MIB,
        spill_stats.nodes_spilled_bytes as f64 / MIB,
        spill_stats.names_spilled_bytes as f64 / MIB,
        spill_stats.allocations_spilled_bytes as f64 / MIB,
        spill_stats.sharings_spilled_bytes as f64 / MIB,
        spill_stats.fallback,
    );

    if skip_walk {
        return Ok(());
    }

    let walk_start = Instant::now();
    let mut stats = VolumeStats::new();
    stats.walk(tree.root(), 0);
    let walk_s = walk_start.elapsed().as_secs_f64();
    let total_leaves = stats.files + stats.symlinks + stats.other;
    let total_entries = stats.dirs + total_leaves;

    let (all_dist, all_sing, all_rep, all_occ) =
        summarize_freq(&stats.all_name_freq);
    let (f_dist, f_sing, f_rep, f_occ) = summarize_freq(&stats.file_name_freq);
    let (d_dist, d_sing, d_rep, d_occ) = summarize_freq(&stats.dir_name_freq);

    println!("\n=== Volume Shape (walked in {walk_s:.2}s) ===");
    println!(
        "entries={total_entries} dirs={} files={} symlinks={} other={}",
        stats.dirs, stats.files, stats.symlinks, stats.other
    );
    println!(
        "per_gb_capacity: dirs={:.1} files={:.1} entries={:.1}",
        stats.dirs as f64 / total_gb,
        stats.files as f64 / total_gb,
        total_entries as f64 / total_gb,
    );
    println!(
        "per_gb_used:     dirs={:.1} files={:.1} entries={:.1}",
        stats.dirs as f64 / used_gb.max(1.0),
        stats.files as f64 / used_gb.max(1.0),
        total_entries as f64 / used_gb.max(1.0),
    );
    println!(
        "depth:       mean={:.2} p50={} p90={} p99={} max={}",
        stats.depth_hist.mean(),
        stats.depth_hist.percentile(50.0),
        stats.depth_hist.percentile(90.0),
        stats.depth_hist.percentile(99.0),
        stats.depth_hist.max_val,
    );
    println!(
        "dir_fanout:  mean={:.2} p50={} p90={} p99={} max={} (leaf_only={:.1}%, empty={:.1}%, wide>=1023={})",
        stats.dir_fanout_hist.mean(),
        stats.dir_fanout_hist.percentile(50.0),
        stats.dir_fanout_hist.percentile(90.0),
        stats.dir_fanout_hist.percentile(99.0),
        stats.dir_fanout_hist.max_val,
        100.0 * stats.leaf_only_dirs as f64 / stats.dirs.max(1) as f64,
        100.0 * stats.empty_dirs as f64 / stats.dirs.max(1) as f64,
        stats.dirs_wide_dirs,
    );
    println!(
        "leaf_fanout: mean={:.2} p50={} p90={} p99={} max={} (zero_leaves={:.1}%, wide>=2047={})",
        stats.leaf_fanout_hist.mean(),
        stats.leaf_fanout_hist.percentile(50.0),
        stats.leaf_fanout_hist.percentile(90.0),
        stats.leaf_fanout_hist.percentile(99.0),
        stats.leaf_fanout_hist.max_val,
        100.0 * stats.zero_leaf_dirs as f64 / stats.dirs.max(1) as f64,
        stats.dirs_wide_leaves,
    );
    println!(
        "names_all:   total={all_occ} distinct={all_dist} singletons={all_sing} ({:.1}% of entries) repeated_distinct={all_rep} rep_ratio={:.2}x",
        100.0 * all_sing as f64 / all_occ.max(1) as f64,
        all_occ as f64 / all_dist.max(1) as f64,
    );
    println!(
        "names_file:  total={f_occ} distinct={f_dist} singletons={f_sing} repeated_distinct={f_rep} mean_len={:.1} p50={} p90={} max={} raw_mib={:.1}",
        stats.file_name_len.mean(),
        stats.file_name_len.percentile(50.0),
        stats.file_name_len.percentile(90.0),
        stats.file_name_len.max_val,
        stats.file_name_bytes as f64 / MIB,
    );
    println!(
        "names_dir:   total={d_occ} distinct={d_dist} singletons={d_sing} repeated_distinct={d_rep} mean_len={:.1} p50={} p90={} max={} raw_mib={:.1}",
        stats.dir_name_len.mean(),
        stats.dir_name_len.percentile(50.0),
        stats.dir_name_len.percentile(90.0),
        stats.dir_name_len.max_val,
        stats.dir_name_bytes as f64 / MIB,
    );
    println!(
        "leaf_sizes:  zero={:.1}% 4KiB={:.1}% 4KiB*u8={:.1}% varint={:.1}%",
        100.0 * stats.size_zero as f64 / total_leaves.max(1) as f64,
        100.0 * stats.size_4k as f64 / total_leaves.max(1) as f64,
        100.0 * stats.size_4k_u8 as f64 / total_leaves.max(1) as f64,
        100.0 * stats.size_other as f64 / total_leaves.max(1) as f64,
    );
    println!(
        "clones/links: with_alloc={} clones={} ({:.1}% of leaves) full_shared={} partial={} distinct_groups={} hardlinks={} dirs_with_sharing={}",
        stats.files_with_alloc,
        stats.clones_total,
        100.0 * stats.clones_total as f64 / total_leaves.max(1) as f64,
        stats.clones_full_shared,
        stats.clones_partial,
        stats.clone_groups.len(),
        stats.hardlinked_files,
        stats.dirs_with_sharing,
    );
    println!(
        "dir_overflows: ge_64k_files={} ge_64k_dirs={} wide_dirs={} wide_leaves={}",
        stats.dirs_ge_64k_files,
        stats.dirs_ge_64k_dirs,
        stats.dirs_wide_dirs,
        stats.dirs_wide_leaves,
    );
    println!(
        "\n=== 20x Target Extrapolation (20 TB at same density) ===\n\
         target_dirs={} target_files={} target_leaves={} target_entries={}\n\
         est_storage_used_gib={:.2} est_dirs_buf_gib={:.2}",
        stats.dirs * 20,
        stats.files * 20,
        total_leaves * 20,
        total_entries * 20,
        (storage.used as f64 * 20.0) / (1024.0 * MIB),
        (stats.dirs as f64 * 20.0 * 28.0) / (1024.0 * MIB),
    );
    Ok(())
}

fn run_synthetic(
    target_dirs: usize,
    target_files: usize,
    spill: SpillPolicy,
    toggle_metric: bool,
    with_clones: bool,
) {
    // Match the measured 1 TB M2 Max leaf fanout distribution:
    // ~23% dirs have 0 leaves, remaining ~77% average ~7 leaves -> overall ~5.38 leaves/dir.
    let base_leaves = target_files / target_dirs.max(1);
    let extra_rem = target_files % target_dirs.max(1);
    let check_dir = spill.budget().and_then(|b| b.dir.clone());
    let before_scratch_count = check_dir
        .as_deref()
        .and_then(|d| std::fs::read_dir(d).ok().map(Iterator::count));

    println!(
        "=== Synthetic Stress Build ===\n\
         host_memory={:?}\n\
         target_dirs={target_dirs} target_files={target_files} \
         with_clones={with_clones} spill={spill:?}",
        host_memory()
    );
    let (phys0, _, disk0) = macos_rusage();
    let started = Instant::now();

    // Pre-build pools matching measured 1 TB M2 Max name lengths & repetition:
    // ~17% singleton, ~83% repeated; mean file name ~23 bytes, mean dir name ~10 bytes.
    let rep_pool: Vec<String> = (0..131_072)
        .map(|i| format!("module_item_{i:06}_data.rs"))
        .collect();
    let dir_pool: Vec<String> =
        (0..16_384).map(|i| format!("pkg_{i:05}")).collect();
    // Scale distinct clone groups proportionally to measured 1 TB density (~526k/TB -> ~10.5M at 20 TB).
    let clone_groups = ((target_files / 24).max(1024)) as u64;

    // Build a realistic hierarchy: root -> 64 branches -> subbranches(256) -> leaf dirs.
    let branches = 64usize;
    let dirs_per_branch = target_dirs.div_ceil(branches);

    let mut tree = Tree::build_with_spill(spill, |builder| {
        use rayon::prelude::*;
        let branch_nodes: Vec<_> = (0..branches)
            .into_par_iter()
            .filter_map(|b| {
                let start = b * dirs_per_branch;
                let end = (start + dirs_per_branch).min(target_dirs);
                if start >= end {
                    return None;
                }
                let mut subbranches =
                    Vec::with_capacity((end - start).div_ceil(256));
                let mut leaf_dirs = Vec::with_capacity(256);
                let mut name_buf: Vec<String> =
                    Vec::with_capacity(base_leaves + 4);
                let mut facts_buf: Vec<Facts> =
                    Vec::with_capacity(base_leaves + 4);
                let mut alloc_buf: Vec<Option<Allocation>> =
                    Vec::with_capacity(base_leaves + 4);
                let mut sb = 0usize;

                for d in start..end {
                    let n_leaves = base_leaves + usize::from(d < extra_rem);
                    name_buf.clear();
                    facts_buf.clear();
                    alloc_buf.clear();
                    for i in 0..n_leaves {
                        let global_id = (d as u64)
                            .saturating_mul((base_leaves + 1) as u64)
                            .saturating_add(i as u64);
                        // ~17% singletons (1 in 6), ~83% repeated from pool.
                        let name = if global_id.is_multiple_of(6) {
                            format!("uniq_{global_id:011}_asset.bin")
                        } else {
                            rep_pool[((global_id as usize)
                                .wrapping_mul(2_654_435_761))
                                % rep_pool.len()]
                            .clone()
                        };
                        // Measured 1 TB size buckets: 7% zero, 63% 4 KiB, 29% 4 KiB * u8, 1% larger.
                        let bytes = match global_id % 100 {
                            0..=6 => 0,
                            7..=69 => 4096,
                            70..=98 => ((global_id % 64) + 1) * 4096,
                            _ => 1024 * 1024 + (global_id % 65_536),
                        };
                        let mut f = Facts::entry(NodeKind::File, bytes);
                        f.modified = 1_700_000_000
                            + i64::try_from(d % 86_400).unwrap_or(0)
                            + i64::try_from(i % 5).unwrap_or(0);
                        let alloc = if with_clones && bytes > 0 {
                            match global_id % 100 {
                                // ~36% full-shared APFS clones across `clone_groups` groups.
                                0..=35 => Some(Allocation {
                                    bytes,
                                    identity: None,
                                    links: 1,
                                    followed: false,
                                    clone: Some(CloneInfo {
                                        device: 1,
                                        id: (global_id % clone_groups) + 1,
                                        references: 4,
                                        private_bytes: Some(0),
                                        data_bytes: bytes,
                                    }),
                                }),
                                // ~4% hardlinked files.
                                36..=39 => {
                                    let ino =
                                        (global_id / 2).saturating_add(100_000);
                                    f.inode = std::num::NonZeroU64::new(ino)
                                        .map(|n| (1, n));
                                    Some(Allocation {
                                        bytes,
                                        identity: Some((1, ino)),
                                        links: 2,
                                        followed: false,
                                        clone: None,
                                    })
                                }
                                _ => None,
                            }
                        } else {
                            None
                        };
                        name_buf.push(name);
                        facts_buf.push(f);
                        alloc_buf.push(alloc);
                    }
                    // Sort descending by bytes, then ascending by name
                    // (matching `scan.rs` -> `pack_leaves_sorted`).
                    let mut order: Vec<usize> = (0..n_leaves).collect();
                    order.sort_unstable_by(|&a, &b| {
                        facts_buf[b]
                            .bytes
                            .cmp(&facts_buf[a].bytes)
                            .then_with(|| name_buf[a].cmp(&name_buf[b]))
                    });
                    let packed =
                        builder.pack_leaves_sorted(order.iter().map(|&idx| {
                            (
                                name_buf[idx].as_str(),
                                facts_buf[idx],
                                alloc_buf[idx].as_ref(),
                            )
                        }));
                    let dname = if d % 10 == 0 {
                        format!("udir_{d:08}")
                    } else {
                        dir_pool[d % dir_pool.len()].clone()
                    };
                    leaf_dirs.push(builder.directory_packed(
                        &dname,
                        Facts::directory(),
                        None,
                        packed,
                        Vec::new(),
                    ));
                    if leaf_dirs.len() == 256 {
                        let chunk = std::mem::replace(
                            &mut leaf_dirs,
                            Vec::with_capacity(256),
                        );
                        subbranches.push(builder.directory(
                            &format!("sub_{b:02}_{sb:05}"),
                            Facts::directory(),
                            None,
                            chunk,
                        ));
                        sb += 1;
                    }
                }
                if !leaf_dirs.is_empty() {
                    subbranches.push(builder.directory(
                        &format!("sub_{b:02}_{sb:05}"),
                        Facts::directory(),
                        None,
                        leaf_dirs,
                    ));
                }
                Some(builder.directory(
                    &format!("branch_{b:02}"),
                    Facts::directory(),
                    None,
                    subbranches,
                ))
            })
            .collect();
        builder.directory(
            "synthetic-root",
            Facts::directory(),
            None,
            branch_nodes,
        )
    });

    let build_s = started.elapsed().as_secs_f64();
    let (phys_build, peak_build, disk_build) = macos_rusage();

    let agg_start = Instant::now();
    aggregate(&mut tree, Metric::Bytes);
    let agg_s = agg_start.elapsed().as_secs_f64();

    let cls_start = Instant::now();
    disktree_core::classify::classify(&mut tree);
    let cls_s = cls_start.elapsed().as_secs_f64();

    let seal_start = Instant::now();
    tree.seal_cold_buffers();
    let seal_s = seal_start.elapsed().as_secs_f64();

    let (phys_end, peak_end, disk_end) = macos_rusage();
    let storage = tree.storage_bytes();
    let spill_stats = tree.spill_stats();
    let (allocs, sharings, both) = tree.side_records();
    let write_amp = if spill_stats.spilled_bytes() > 0 {
        spill_stats.bytes_written as f64 / spill_stats.spilled_bytes() as f64
    } else {
        0.0
    };

    println!(
        "build={build_s:.2}s agg={agg_s:.2}s classify={cls_s:.2}s seal={seal_s:.2}s total={:.2}s\n\
         root: files={} dirs={} bytes={}\n\
         storage_used_mib={:.1} storage_reserved_mib={:.1}\n\
         side_records: allocations={allocs} sharings={sharings} both={both}\n\
         build_footprint+={:.1}MiB build_peak+={:.1}MiB build_diskio+={:.1}MiB\n\
         steady_footprint+={:.1}MiB peak_footprint+={:.1}MiB total_diskio+={:.1}MiB\n\
         spilled_mib={:.1} spill_written_mib={:.1} write_amp={write_amp:.3}x\n\
         spill_breakdown: nodes={:.1}MiB names={:.1}MiB alloc={:.1}MiB sharings={:.1}MiB fallback={:?}",
        started.elapsed().as_secs_f64(),
        tree.root().files,
        tree.root().dirs,
        tree.root().bytes,
        storage.used as f64 / MIB,
        storage.reserved as f64 / MIB,
        phys_build.saturating_sub(phys0) as f64 / MIB,
        peak_build.saturating_sub(phys0) as f64 / MIB,
        disk_build.saturating_sub(disk0) as f64 / MIB,
        phys_end.saturating_sub(phys0) as f64 / MIB,
        peak_end.saturating_sub(phys0) as f64 / MIB,
        disk_end.saturating_sub(disk0) as f64 / MIB,
        spill_stats.spilled_bytes() as f64 / MIB,
        spill_stats.bytes_written as f64 / MIB,
        spill_stats.nodes_spilled_bytes as f64 / MIB,
        spill_stats.names_spilled_bytes as f64 / MIB,
        spill_stats.allocations_spilled_bytes as f64 / MIB,
        spill_stats.sharings_spilled_bytes as f64 / MIB,
        spill_stats.fallback,
    );

    // Measure treemap layout responsiveness at root and zoomed 2 levels down.
    let bounds = disktree_core::treemap::Rect {
        x: 0.0,
        y: 0.0,
        w: 1440.0,
        h: 900.0,
    };
    let layout_opts = disktree_core::treemap::LayoutOptions::default();
    let tm_start = Instant::now();
    let tiles = disktree_core::treemap::layout(
        tree.root(),
        &[],
        bounds,
        Metric::Bytes,
        &layout_opts,
    );
    let tm_ms = tm_start.elapsed().as_secs_f64() * 1000.0;

    let zoom_start = Instant::now();
    let zoom_tiles = disktree_core::treemap::layout(
        tree.root(),
        &[0, 0],
        bounds,
        Metric::Bytes,
        &layout_opts,
    );
    let zoom_ms = zoom_start.elapsed().as_secs_f64() * 1000.0;
    println!(
        "treemap_root_ms={tm_ms:.2} tiles={} treemap_zoom2_ms={zoom_ms:.2} zoom_tiles={}",
        tiles.len(),
        zoom_tiles.len()
    );

    if toggle_metric {
        let t_start = Instant::now();
        reorder(&mut tree, Metric::Files);
        let t_s = t_start.elapsed().as_secs_f64();
        let tm_files_start = Instant::now();
        let files_tiles = disktree_core::treemap::layout(
            tree.root(),
            &[0, 0],
            bounds,
            Metric::Files,
            &layout_opts,
        );
        let tm_files_ms = tm_files_start.elapsed().as_secs_f64() * 1000.0;
        let (phys_tog, peak_tog, disk_tog) = macos_rusage();
        println!(
            "reorder_files={t_s:.2}s treemap_files_zoom2_ms={tm_files_ms:.2} tiles={} \
             footprint+={:.1}MiB peak+={:.1}MiB diskio_delta={:.1}MiB",
            files_tiles.len(),
            phys_tog.saturating_sub(phys0) as f64 / MIB,
            peak_tog.saturating_sub(phys0) as f64 / MIB,
            disk_tog.saturating_sub(disk_end) as f64 / MIB,
        );
    }

    let drop_start = Instant::now();
    drop(tree);
    let drop_s = drop_start.elapsed().as_secs_f64();
    let (phys_after, _, _) = macos_rusage();
    println!(
        "drop_s={drop_s:.3} post_drop_footprint+={:.1}MiB",
        phys_after.saturating_sub(phys0) as f64 / MIB
    );
    if let (Some(dir), Some(before)) = (check_dir, before_scratch_count) {
        let after = std::fs::read_dir(&dir).map_or(0, Iterator::count);
        println!("scratch_files_before={before} scratch_files_after={after}");
        assert_eq!(after, before, "leftover scratch files after dropping Tree");
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut profile_path: Option<PathBuf> = None;
    let mut synthetic = false;
    let mut target_dirs = 1_000_000usize;
    let mut target_files = 5_000_000usize;
    let mut no_clones = false;
    let mut with_clones = false;
    let mut skip_walk = false;
    let mut toggle_metric = false;
    let mut spill_mode = String::from("auto");
    let mut min_mb: Option<u64> = None;
    let mut max_mb: Option<u64> = None;
    let mut spill_dir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => {
                i += 1;
                profile_path = Some(PathBuf::from(
                    args.get(i).expect("--profile needs path"),
                ));
            }
            "--synthetic" => synthetic = true,
            "--synthetic-20tb" => {
                // Exact 20x extrapolated target from M2 Max 1 TB profile:
                // 2,291,754 dirs * 20 = 45,835,080; 12,326,596 leaves * 20 = 246,531,920.
                synthetic = true;
                target_dirs = 45_835_080;
                target_files = 246_531_920;
                with_clones = true;
            }
            "--with-clones" => with_clones = true,
            "--no-clones" => {
                no_clones = true;
                with_clones = false;
            }
            "--skip-walk" => skip_walk = true,
            "--toggle-metric" => toggle_metric = true,
            arg if arg.starts_with("--dirs=") => {
                target_dirs = arg["--dirs=".len()..].parse().expect("dirs");
            }
            arg if arg.starts_with("--files=") => {
                target_files = arg["--files=".len()..].parse().expect("files");
            }
            arg if arg.starts_with("--spill=") => {
                arg["--spill=".len()..].clone_into(&mut spill_mode);
            }
            arg if arg.starts_with("--min-mb=") => {
                min_mb = Some(arg["--min-mb=".len()..].parse().expect("min"));
            }
            arg if arg.starts_with("--max-mb=") => {
                max_mb = Some(arg["--max-mb=".len()..].parse().expect("max"));
            }
            arg if arg.starts_with("--spill-dir=") => {
                spill_dir = Some(PathBuf::from(&arg["--spill-dir=".len()..]));
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let spill = if spill_mode.eq_ignore_ascii_case("off") {
        SpillPolicy::Off
    } else {
        let mut budget = SpillBudget::default();
        if let Some(m) = min_mb {
            budget.min_spill_bytes = m * 1024 * 1024;
        }
        if let Some(m) = max_mb {
            budget.max_write_bytes = m * 1024 * 1024;
        }
        budget.dir = spill_dir;
        if spill_mode.eq_ignore_ascii_case("auto") {
            SpillPolicy::Auto(budget)
        } else {
            SpillPolicy::Bounded(budget)
        }
    };

    if let Some(path) = profile_path {
        run_profile(&path, no_clones, spill, skip_walk)?;
    } else if synthetic {
        run_synthetic(
            target_dirs,
            target_files,
            spill,
            toggle_metric,
            with_clones,
        );
    } else {
        eprintln!(
            "usage: spill_bench --profile PATH | --synthetic-20tb | --synthetic --dirs=N --files=N"
        );
        std::process::exit(2);
    }
    Ok(())
}
