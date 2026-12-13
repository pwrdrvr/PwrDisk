//! Deterministic cross-platform scan memory-budget runner and CI report gate.
//!
//! Creates temporary synthetic directory trees in distinct shapes (`wide`,
//! `deep`, `mixed`) using empty files so CI disks stay nearly untouched, then
//! measures each `(shape, mode)` pair in an isolated release subprocess so OS
//! lifetime peak memory (`VmHWM` on Linux, `phys_footprint` on macOS,
//! `PeakWorkingSetSize` on Windows) is uncontaminated by fixture generation or
//! prior scans.
//!
//! Budgets are evaluated on **delta** memory above each worker's pre-scan
//! startup baseline (`Peak+ = after.peak - before.current` and
//! `Ret+ = after.current - before.current`), so per-node figures reflect real
//! scanner and tree allocation rather than fixed process/DLL overhead.

mod process_memory;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use disktree_core::scan::{ScanOptions, scan};
use disktree_core::scan_threads::ScanThreads;
use disktree_core::tree::{
    DEFAULT_MAX_FREE_DIVISOR, DEFAULT_MAX_WRITE_BYTES, SpillBudget, SpillPolicy,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

const MIB: f64 = 1024.0 * 1024.0;
const DEFAULT_THREADS: usize = 4;
const DEFAULT_BUDGETS_REL: &str = "xtask/memory-budgets.json";
/// Low free-space floor for synthetic benchmark spill directories so CI and
/// developer machines with smaller scratch volumes still exercise spilling.
const BENCH_SPILL_MIN_FREE_BYTES: u64 = 256 * 1024 * 1024;
const BENCH_SPILL_MIN_FREE_PERCENT: u8 = 1;

const USAGE: &str = "\
usage: cargo xtask memory-budget [OPTIONS]

options:
  --budgets PATH       Budget JSON file (default: xtask/memory-budgets.json)
  --json-out PATH      Write structured JSON report to PATH
  --md-out PATH        Write Markdown report to PATH
  --summary-out PATH   Append Markdown report to PATH (default: $GITHUB_STEP_SUMMARY)
  --shape NAME         Filter to shape: wide, deep, mixed (repeatable)
  --mode NAME          Filter to mode: memory, bounded-spill (repeatable)
  --threads N          Scanner worker threads per subprocess (default: 4)
  --no-build           Run worker using current executable instead of release build
  --report-only        Always exit 0 even when a case exceeds its budget
  -h, --help           Show this help text
";

/// Directory topology shape for synthetic fixtures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FixtureShape {
    /// ~10,000 dirs across 40 wide buckets (+ 5,000 direct leaves in bucket 0)
    /// and 100,000 scattered files (`115,041` nodes).
    Wide,
    /// ~10,000 dirs across 100 chains of depth 100 and 100,000 scattered files
    /// (`110,001` nodes).
    Deep,
    /// ~20,800 dirs in a wide+deep hierarchy and 300,000 scattered files
    /// (`320,841` nodes).
    Mixed,
}

impl FixtureShape {
    const ALL: [Self; 3] = [Self::Wide, Self::Deep, Self::Mixed];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Wide => "wide",
            Self::Deep => "deep",
            Self::Mixed => "mixed",
        }
    }

    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "wide" => Ok(Self::Wide),
            "deep" => Ok(Self::Deep),
            "mixed" => Ok(Self::Mixed),
            other => Err(format!(
                "unknown shape `{other}` (expected wide, deep, or mixed)"
            )),
        }
    }

    /// Exact `(dirs, files)` count produced by [`generate_fixture`].
    const fn expected_counts(self) -> (u64, u64) {
        match self {
            // root + 40 buckets + 40 * 250 subdirs;
            // 10 files per subdir + 5,000 direct files in bucket 0.
            Self::Wide => (10_041, 105_000),
            // root + 100 chains * 100 depth; 10 files per directory in chain.
            Self::Deep => (10_001, 100_000),
            // root + 40 projects + 800 modules + 800 * 5 * 5 chain dirs;
            // 15 files in each of the 20,000 chain dirs.
            Self::Mixed => (20_841, 300_000),
        }
    }
}

/// Scanner storage policy measured by a worker subprocess.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BenchMode {
    /// Pure in-memory compact tree (`SpillPolicy::Off`). Zero scratch writes.
    Memory,
    /// Bounded ephemeral disk spilling (`SpillPolicy::Bounded`) with Stage 1
    /// leaf chunk streaming and Stage 2 sealed-buffer spilling forced active
    /// (`min_spill_bytes = 0`).
    BoundedSpill,
}

impl BenchMode {
    const ALL: [Self; 2] = [Self::Memory, Self::BoundedSpill];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::BoundedSpill => "bounded-spill",
        }
    }

    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "memory" => Ok(Self::Memory),
            "bounded-spill" => Ok(Self::BoundedSpill),
            other => Err(format!(
                "unknown mode `{other}` (expected memory or bounded-spill)"
            )),
        }
    }
}

/// Checked-in per-platform delta memory budget configuration
/// (`xtask/memory-budgets.json`).
///
/// Separate tables per OS keep ceilings tight against each kernel's peak
/// memory metric (`VmHWM` on Linux, `phys_footprint` on macOS,
/// `PeakWorkingSetSize` on Windows) instead of loosening Linux and macOS to
/// accommodate Windows working-set accounting.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BudgetConfig {
    pub version: u32,
    pub platforms: BTreeMap<String, Vec<BudgetCase>>,
}

/// Per-`(shape, mode)` delta memory ceilings above worker startup baseline.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct BudgetCase {
    pub shape: FixtureShape,
    pub mode: BenchMode,
    pub max_peak_delta_mib: f64,
    pub max_peak_bytes_per_node: f64,
    pub max_retained_bytes_per_node: f64,
}

/// JSON line emitted by a single isolated `--worker` subprocess.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct WorkerOutput {
    shape: FixtureShape,
    mode: BenchMode,
    dirs: u64,
    files: u64,
    total_nodes: u64,
    baseline_peak_bytes: u64,
    baseline_current_bytes: u64,
    peak_bytes: u64,
    current_bytes: u64,
    peak_delta_bytes: u64,
    retained_delta_bytes: u64,
    storage_used_bytes: u64,
    storage_reserved_bytes: u64,
    spilled_bytes: u64,
    spill_written_bytes: u64,
    metric: String,
    wall_ms: u64,
}

/// Evaluated row in the final JSON and Markdown reports.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReportRow {
    pub shape: FixtureShape,
    pub mode: BenchMode,
    pub dirs: u64,
    pub files: u64,
    pub total_nodes: u64,
    pub baseline_peak_bytes: u64,
    pub baseline_current_bytes: u64,
    pub peak_bytes: u64,
    pub current_bytes: u64,
    pub peak_delta_bytes: u64,
    pub retained_delta_bytes: u64,
    pub storage_used_bytes: u64,
    pub storage_reserved_bytes: u64,
    pub spilled_bytes: u64,
    pub spill_written_bytes: u64,
    pub baseline_mib: f64,
    pub peak_delta_mib: f64,
    pub retained_delta_mib: f64,
    pub spilled_mib: f64,
    pub budget_peak_delta_mib: f64,
    pub delta_mib: f64,
    pub delta_pct: f64,
    pub peak_bytes_per_node: f64,
    pub budget_peak_bytes_per_node: f64,
    pub retained_bytes_per_node: f64,
    pub budget_retained_bytes_per_node: f64,
    pub wall_ms: u64,
    pub passed: bool,
}

/// Complete machine-readable memory-budget report uploaded as a CI artifact.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BudgetReport {
    pub version: u32,
    pub os: String,
    pub arch: String,
    pub metric: String,
    pub threads: usize,
    pub passed: bool,
    pub passed_count: usize,
    pub total_count: usize,
    pub results: Vec<ReportRow>,
}

#[derive(Debug)]
enum CommandMode {
    Orchestrator(OrchestratorArgs),
    Worker(WorkerArgs),
    Help,
}

#[derive(Debug)]
struct OrchestratorArgs {
    budgets_path: PathBuf,
    json_out: Option<PathBuf>,
    md_out: Option<PathBuf>,
    summary_out: Option<PathBuf>,
    shapes: Vec<FixtureShape>,
    modes: Vec<BenchMode>,
    threads: usize,
    no_build: bool,
    report_only: bool,
}

#[derive(Debug)]
struct WorkerArgs {
    shape: FixtureShape,
    mode: BenchMode,
    root: PathBuf,
    spill_dir: Option<PathBuf>,
    threads: usize,
}

/// Entry point for `cargo xtask memory-budget`.
pub fn run(args: &[String]) -> Result<(), String> {
    match parse_args(args)? {
        CommandMode::Help => {
            println!("{USAGE}");
            Ok(())
        }
        CommandMode::Worker(worker) => run_worker(&worker),
        CommandMode::Orchestrator(opts) => run_orchestrator(&opts),
    }
}

fn parse_args(args: &[String]) -> Result<CommandMode, String> {
    if args.iter().any(|arg| arg == "--worker") {
        return parse_worker_args(args).map(CommandMode::Worker);
    }

    let mut budgets_path = crate::workspace_root().join(DEFAULT_BUDGETS_REL);
    let mut json_out = None;
    let mut md_out = None;
    let mut summary_out = std::env::var_os("GITHUB_STEP_SUMMARY")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let mut shapes = Vec::new();
    let mut modes = Vec::new();
    let mut threads = DEFAULT_THREADS;
    let mut no_build = false;
    let mut report_only = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(CommandMode::Help),
            "--budgets" => {
                budgets_path = PathBuf::from(next_value(args, &mut i)?);
            }
            "--json-out" => {
                json_out = Some(PathBuf::from(next_value(args, &mut i)?));
            }
            "--md-out" => {
                md_out = Some(PathBuf::from(next_value(args, &mut i)?));
            }
            "--summary-out" => {
                let value = next_value(args, &mut i)?;
                summary_out = if value.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(value))
                };
            }
            "--shape" => {
                let shape = FixtureShape::parse(next_value(args, &mut i)?)?;
                if !shapes.contains(&shape) {
                    shapes.push(shape);
                }
            }
            "--mode" => {
                let mode = BenchMode::parse(next_value(args, &mut i)?)?;
                if !modes.contains(&mode) {
                    modes.push(mode);
                }
            }
            "--threads" => {
                let raw = next_value(args, &mut i)?;
                threads =
                    raw.parse::<usize>().ok().filter(|&n| n > 0).ok_or_else(
                        || format!("invalid --threads value `{raw}`"),
                    )?;
            }
            "--no-build" => no_build = true,
            "--report-only" => report_only = true,
            other => {
                return Err(format!("unknown argument `{other}`\n\n{USAGE}"));
            }
        }
        i += 1;
    }

    if shapes.is_empty() {
        shapes.extend_from_slice(&FixtureShape::ALL);
    }
    if modes.is_empty() {
        modes.extend_from_slice(&BenchMode::ALL);
    }

    Ok(CommandMode::Orchestrator(OrchestratorArgs {
        budgets_path,
        json_out,
        md_out,
        summary_out,
        shapes,
        modes,
        threads,
        no_build,
        report_only,
    }))
}

fn parse_worker_args(args: &[String]) -> Result<WorkerArgs, String> {
    let mut shape = None;
    let mut mode = None;
    let mut root = None;
    let mut spill_dir = None;
    let mut threads = DEFAULT_THREADS;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--worker" => {}
            "--shape" => {
                shape = Some(FixtureShape::parse(next_value(args, &mut i)?)?);
            }
            "--mode" => {
                mode = Some(BenchMode::parse(next_value(args, &mut i)?)?);
            }
            "--root" => {
                root = Some(PathBuf::from(next_value(args, &mut i)?));
            }
            "--spill-dir" => {
                spill_dir = Some(PathBuf::from(next_value(args, &mut i)?));
            }
            "--threads" => {
                let raw = next_value(args, &mut i)?;
                threads =
                    raw.parse::<usize>().ok().filter(|&n| n > 0).ok_or_else(
                        || format!("invalid --threads value `{raw}`"),
                    )?;
            }
            other => return Err(format!("unknown worker argument `{other}`")),
        }
        i += 1;
    }

    Ok(WorkerArgs {
        shape: shape.ok_or("worker missing --shape")?,
        mode: mode.ok_or("worker missing --mode")?,
        root: root.ok_or("worker missing --root")?,
        spill_dir,
        threads,
    })
}

fn next_value<'a>(
    args: &'a [String],
    index: &mut usize,
) -> Result<&'a str, String> {
    let flag = &args[*index];
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn load_budgets(path: &Path) -> Result<BudgetConfig, String> {
    let raw = fs::read_to_string(path)
        .map_err(|err| format!("read budgets {}: {err}", path.display()))?;
    let config: BudgetConfig = serde_json::from_str(&raw)
        .map_err(|err| format!("parse budgets {}: {err}", path.display()))?;
    if config.version != 1 {
        return Err(format!(
            "unsupported budget schema version {} in {}",
            config.version,
            path.display()
        ));
    }
    Ok(config)
}

fn find_budget<'a>(
    config: &'a BudgetConfig,
    platform: &str,
    shape: FixtureShape,
    mode: BenchMode,
) -> Result<&'a BudgetCase, String> {
    let cases = config.platforms.get(platform).ok_or_else(|| {
        format!("missing budget table for platform `{platform}`")
    })?;
    cases
        .iter()
        .find(|case| case.shape == shape && case.mode == mode)
        .ok_or_else(|| {
            format!(
                "missing budget entry for platform={platform} shape={} mode={}",
                shape.as_str(),
                mode.as_str()
            )
        })
}

fn resolve_worker_exe(no_build: bool) -> Result<PathBuf, String> {
    if no_build {
        return std::env::current_exe()
            .map_err(|err| format!("locate current executable: {err}"));
    }

    let cargo = option_env!("CARGO").unwrap_or("cargo");
    let mut cmd = Command::new(cargo);
    cmd.args(["build", "--release", "--package", "xtask"])
        .stdin(Stdio::null());
    crate::cpu_budget::apply_current(&mut cmd, &crate::workspace_root());
    let status = cmd
        .status()
        .map_err(|err| format!("start release xtask build: {err}"))?;
    if !status.success() {
        return Err("`cargo build --release --package xtask` failed".to_owned());
    }

    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|value| !value.is_empty())
        .map_or_else(|| crate::workspace_root().join("target"), PathBuf::from);
    let exe_name = format!("xtask{}", std::env::consts::EXE_SUFFIX);
    let path = target_dir.join("release").join(exe_name);
    if !path.is_file() {
        return Err(format!(
            "expected release xtask binary at {}",
            path.display()
        ));
    }
    Ok(path)
}

/// Guard that cleans up canonicalized fixture directories (including Windows
/// `\\?\` paths longer than `MAX_PATH`) before `TempDir` drops.
struct FixtureWorkspace {
    _temp: TempDir,
    _spill_temp: Option<TempDir>,
    fixture_root: PathBuf,
    spill_dir: PathBuf,
}

impl FixtureWorkspace {
    fn create(shape: FixtureShape) -> Result<Self, String> {
        let temp = TempDir::new()
            .map_err(|err| format!("create temporary directory: {err}"))?;
        let base = temp
            .path()
            .canonicalize()
            .unwrap_or_else(|_| temp.path().to_path_buf());
        let fixture_root = base.join(shape.as_str());
        fs::create_dir(&fixture_root).map_err(|err| {
            format!("create fixture root {}: {err}", fixture_root.display())
        })?;

        let (spill_temp, spill_dir) = create_spill_dir(&base)?;
        // Construct the guard before populating the fixture so Drop removes
        // any partially created canonicalized tree (including >MAX_PATH deep
        // paths on Windows) if generation fails partway through.
        let workspace = Self {
            _temp: temp,
            _spill_temp: spill_temp,
            fixture_root,
            spill_dir,
        };

        let started = Instant::now();
        generate_fixture(shape, &workspace.fixture_root)?;
        let (expected_dirs, expected_files) = shape.expected_counts();
        eprintln!(
            "[memory-budget] generated {} fixture ({} dirs, {} files) in {:.2}s",
            shape.as_str(),
            expected_dirs,
            expected_files,
            started.elapsed().as_secs_f64()
        );

        Ok(workspace)
    }
}

impl Drop for FixtureWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.fixture_root);
        let _ = fs::remove_dir_all(&self.spill_dir);
    }
}

/// Create a scratch directory for `bounded-spill` mode. On Linux hosts where
/// the default temp directory is mounted on `tmpfs`/`ramfs` (which PwrDisk
/// intentionally refuses to spill onto), fall back to a temporary directory
/// inside `target/` so the bounded-spill benchmark still exercises disk-backed
/// spilling.
fn create_spill_dir(base: &Path) -> Result<(Option<TempDir>, PathBuf), String> {
    if is_linux_memory_backed(base) {
        let target_dir = std::env::var_os("CARGO_TARGET_DIR")
            .filter(|value| !value.is_empty())
            .map_or_else(
                || crate::workspace_root().join("target"),
                PathBuf::from,
            );
        fs::create_dir_all(&target_dir).map_err(|err| {
            format!("create target dir {}: {err}", target_dir.display())
        })?;
        let spill_temp = tempfile::Builder::new()
            .prefix("memory-budget-spill-")
            .tempdir_in(&target_dir)
            .map_err(|err| {
                format!(
                    "create disk-backed spill dir in {}: {err}",
                    target_dir.display()
                )
            })?;
        let spill_dir = spill_temp
            .path()
            .canonicalize()
            .unwrap_or_else(|_| spill_temp.path().to_path_buf());
        return Ok((Some(spill_temp), spill_dir));
    }

    let spill_dir = base.join("spill");
    fs::create_dir(&spill_dir).map_err(|err| {
        format!("create spill dir {}: {err}", spill_dir.display())
    })?;
    Ok((None, spill_dir))
}

/// Matches `disktree_core`'s `is_memory_backed_mount`: parses `/proc/self/mounts`
/// with octal unescaping, breaks equal-length stacked-mount ties in favor of the
/// last (active) entry via `max_by_key`, and treats `tmpfs`, `ramfs`, and
/// `devtmpfs` as memory-backed.
#[cfg(any(target_os = "linux", test))]
fn is_memory_backed_in_mounts(table: &str, path: &Path) -> bool {
    let mounts = disktree_core::space::parse_mounts(table);
    mounts
        .iter()
        .filter(|mount| path.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.as_os_str().len())
        .is_some_and(|mount| {
            matches!(mount.fstype.as_str(), "tmpfs" | "ramfs" | "devtmpfs")
        })
}

#[cfg(target_os = "linux")]
fn is_linux_memory_backed(path: &Path) -> bool {
    let Ok(table) = fs::read_to_string("/proc/self/mounts") else {
        return false;
    };
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    is_memory_backed_in_mounts(&table, &resolved)
}

#[cfg(not(target_os = "linux"))]
const fn is_linux_memory_backed(_path: &Path) -> bool {
    false
}

fn generate_fixture(shape: FixtureShape, root: &Path) -> Result<(), String> {
    match shape {
        FixtureShape::Wide => generate_wide(root),
        FixtureShape::Deep => generate_deep(root),
        FixtureShape::Mixed => generate_mixed(root),
    }
}

fn generate_wide(root: &Path) -> Result<(), String> {
    const COMMON_FILES: [&str; 4] =
        ["README.md", "index.json", "mod.rs", "config.toml"];

    (0..40_usize).into_par_iter().try_for_each(|bucket| {
        let bucket_dir = root.join(format!("b{bucket:02}"));
        fs::create_dir(&bucket_dir)
            .map_err(|err| format!("mkdir {}: {err}", bucket_dir.display()))?;
        if bucket == 0 {
            // Exceed 4,096 direct children in a single directory so compact
            // overflow paths and wide sibling sorting are exercised.
            for idx in 0..5_000_usize {
                create_empty(
                    &bucket_dir.join(format!("wide_leaf_{idx:04}.bin")),
                )?;
            }
        }
        for dir_idx in 0..250_usize {
            let leaf_dir = bucket_dir.join(format!("w{dir_idx:03}"));
            fs::create_dir(&leaf_dir).map_err(|err| {
                format!("mkdir {}: {err}", leaf_dir.display())
            })?;
            for name in COMMON_FILES {
                create_empty(&leaf_dir.join(name))?;
            }
            for k in 0..6_usize {
                create_empty(&leaf_dir.join(format!(
                    "item_{bucket:02}_{dir_idx:03}_{k:02}.dat"
                )))?;
            }
        }
        Ok(())
    })
}

fn generate_deep(root: &Path) -> Result<(), String> {
    const COMMON_FILES: [&str; 3] = ["meta.json", "index.txt", "README.md"];

    (0..100_usize).into_par_iter().try_for_each(|chain| {
        let mut cursor = root.join(format!("c{chain:02}"));
        fs::create_dir(&cursor)
            .map_err(|err| format!("mkdir {}: {err}", cursor.display()))?;
        for depth in 0..100_usize {
            if depth > 0 {
                cursor.push(format!("d{depth:02}"));
                fs::create_dir(&cursor).map_err(|err| {
                    format!("mkdir {}: {err}", cursor.display())
                })?;
            }
            for name in COMMON_FILES {
                create_empty(&cursor.join(name))?;
            }
            for k in 0..7_usize {
                create_empty(
                    &cursor.join(format!(
                        "chunk_{chain:02}_{depth:02}_{k:02}.bin"
                    )),
                )?;
            }
        }
        Ok(())
    })
}

fn generate_mixed(root: &Path) -> Result<(), String> {
    const COMMON_FILES: [&str; 5] = [
        "README.md",
        "index.js",
        "package.json",
        "mod.rs",
        "Cargo.toml",
    ];

    (0..40_usize).into_par_iter().try_for_each(|project| {
        let project_dir = root.join(format!("p{project:02}"));
        fs::create_dir(&project_dir)
            .map_err(|err| format!("mkdir {}: {err}", project_dir.display()))?;
        for module in 0..20_usize {
            let module_idx = project * 20 + module;
            let module_dir = project_dir.join(format!("m{module:02}"));
            fs::create_dir(&module_dir).map_err(|err| {
                format!("mkdir {}: {err}", module_dir.display())
            })?;

            for branch in 0..5_usize {
                let mut cursor = module_dir.clone();
                for depth in 0..5_usize {
                    let name = if depth == 0 {
                        format!("r{branch}")
                    } else {
                        format!("s{depth}")
                    };
                    cursor.push(name);
                    fs::create_dir(&cursor).map_err(|err| {
                        format!("mkdir {}: {err}", cursor.display())
                    })?;
                    let dir_seq = (module_idx * 5 + branch) * 5 + depth;
                    populate_mixed_dir(&cursor, dir_seq, &COMMON_FILES)?;
                }
            }
        }
        Ok(())
    })
}

fn populate_mixed_dir(
    dir: &Path,
    dir_seq: usize,
    common: &[&str; 5],
) -> Result<(), String> {
    for name in common {
        create_empty(&dir.join(name))?;
    }
    for k in 0..10_usize {
        create_empty(&dir.join(format!("f_{dir_seq:05}_{k:02}.bin")))?;
    }
    Ok(())
}

fn create_empty(path: &Path) -> Result<(), String> {
    File::create(path)
        .map(|_| ())
        .map_err(|err| format!("create {}: {err}", path.display()))
}

fn run_orchestrator(opts: &OrchestratorArgs) -> Result<(), String> {
    let config = load_budgets(&opts.budgets_path)?;
    let worker_exe = resolve_worker_exe(opts.no_build)?;
    let mut rows = Vec::new();
    let mut metric_name = String::new();

    for &shape in &opts.shapes {
        let workspace = FixtureWorkspace::create(shape)?;

        for &mode in &opts.modes {
            let budget =
                find_budget(&config, std::env::consts::OS, shape, mode)?;
            let spill_arg = match mode {
                BenchMode::Memory => None,
                BenchMode::BoundedSpill => Some(workspace.spill_dir.as_path()),
            };
            let measured = invoke_worker(
                &worker_exe,
                shape,
                mode,
                &workspace.fixture_root,
                spill_arg,
                opts.threads,
            )?;
            if metric_name.is_empty() {
                metric_name.clone_from(&measured.metric);
            }
            rows.push(evaluate_row(&measured, budget));
        }
    }

    let report = build_report(rows, metric_name, opts.threads);
    let markdown = render_markdown(&report);
    print!("{markdown}");

    if let Some(json_path) = &opts.json_out {
        write_text_file(
            json_path,
            &serde_json::to_string_pretty(&report)
                .map_err(|err| format!("serialize JSON report: {err}"))?,
        )?;
    }
    if let Some(md_path) = &opts.md_out {
        write_text_file(md_path, &markdown)?;
    }
    if let Some(summary_path) = &opts.summary_out {
        append_text_file(summary_path, &markdown)?;
    }

    if !report.passed && !opts.report_only {
        let failed = report.total_count - report.passed_count;
        return Err(format!(
            "{failed}/{} memory budget checks exceeded their ceiling",
            report.total_count
        ));
    }
    Ok(())
}

fn invoke_worker(
    worker_exe: &Path,
    shape: FixtureShape,
    mode: BenchMode,
    root: &Path,
    spill_dir: Option<&Path>,
    threads: usize,
) -> Result<WorkerOutput, String> {
    let mut cmd = Command::new(worker_exe);
    cmd.args([
        "memory-budget",
        "--worker",
        "--shape",
        shape.as_str(),
        "--mode",
        mode.as_str(),
        "--threads",
        &threads.to_string(),
    ])
    .arg("--root")
    .arg(root)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    if let Some(dir) = spill_dir {
        cmd.arg("--spill-dir").arg(dir);
    }

    let output = cmd.output().map_err(|err| {
        format!(
            "spawn worker {} ({}/{}): {err}",
            worker_exe.display(),
            shape.as_str(),
            mode.as_str()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "worker {}/{} failed ({}):\nstdout: {stdout}\nstderr: {stderr}",
            shape.as_str(),
            mode.as_str(),
            output.status
        ));
    }

    let stdout = String::from_utf8(output.stdout)
        .map_err(|err| format!("worker stdout not UTF-8: {err}"))?;
    let line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| {
            format!(
                "worker {}/{} produced empty stdout",
                shape.as_str(),
                mode.as_str()
            )
        })?;
    serde_json::from_str::<WorkerOutput>(line).map_err(|err| {
        format!(
            "parse worker output for {}/{}: {err}\nraw: {line}",
            shape.as_str(),
            mode.as_str()
        )
    })
}

fn run_worker(args: &WorkerArgs) -> Result<(), String> {
    let spill = match args.mode {
        BenchMode::Memory => SpillPolicy::Off,
        BenchMode::BoundedSpill => {
            let spill_dir = args
                .spill_dir
                .clone()
                .ok_or("bounded-spill mode requires --spill-dir")?;
            SpillPolicy::Bounded(SpillBudget {
                min_spill_bytes: 0,
                max_write_bytes: DEFAULT_MAX_WRITE_BYTES,
                min_free_bytes: BENCH_SPILL_MIN_FREE_BYTES,
                min_free_percent: BENCH_SPILL_MIN_FREE_PERCENT,
                max_free_divisor: DEFAULT_MAX_FREE_DIVISOR,
                spill_sealed_nodes: true,
                dir: Some(spill_dir),
            })
        }
    };

    // Capture startup baseline before spawning scan threads or touching tree
    // storage so delta memory isolates scan/tree/spill allocation from
    // binary/DLL load.
    let before = process_memory::sample()?;

    let options = ScanOptions {
        apparent_size: true,
        include_hidden: true,
        one_filesystem: true,
        threads: ScanThreads {
            max_threads: args.threads,
            adaptive: false,
            ..ScanThreads::default()
        },
        spill,
        ..ScanOptions::default()
    };

    let started = Instant::now();
    let tree = scan(&args.root, options)
        .map_err(|err| format!("scan error: {err}"))?;
    let wall_ms =
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let root = tree.root();
    let dirs = u64::from(root.dirs);
    let files = root.files;
    let (expected_dirs, expected_files) = args.shape.expected_counts();
    if dirs != expected_dirs || files != expected_files {
        return Err(format!(
            "fixture {} count mismatch: expected ({expected_dirs} dirs, \
             {expected_files} files), got ({dirs} dirs, {files} files)",
            args.shape.as_str()
        ));
    }

    let storage = tree.storage_bytes();
    let spill_stats = tree.spill_stats();
    match args.mode {
        BenchMode::Memory => {
            if spill_stats.bytes_written > 0 || spill_stats.spilled_bytes() > 0
            {
                return Err(format!(
                    "mode memory unexpectedly wrote {} spill bytes ({} mapped)",
                    spill_stats.bytes_written,
                    spill_stats.spilled_bytes()
                ));
            }
        }
        BenchMode::BoundedSpill => {
            if spill_stats.fallback.is_some()
                || spill_stats.bytes_written == 0
                || spill_stats.spilled_bytes() == 0
            {
                return Err(format!(
                    "mode bounded-spill did not spill cold buffers \
                     (written={}, spilled={}, fallback={:?})",
                    spill_stats.bytes_written,
                    spill_stats.spilled_bytes(),
                    spill_stats.fallback
                ));
            }
        }
    }

    // Sample while the completed tree is still live.
    let after = process_memory::sample()?;
    std::hint::black_box(&tree);

    let peak_delta_bytes =
        after.peak_bytes.saturating_sub(before.current_bytes);
    let retained_delta_bytes =
        after.current_bytes.saturating_sub(before.current_bytes);

    let result = WorkerOutput {
        shape: args.shape,
        mode: args.mode,
        dirs,
        files,
        total_nodes: dirs + files,
        baseline_peak_bytes: before.peak_bytes,
        baseline_current_bytes: before.current_bytes,
        peak_bytes: after.peak_bytes,
        current_bytes: after.current_bytes,
        peak_delta_bytes,
        retained_delta_bytes,
        storage_used_bytes: u64::try_from(storage.used).unwrap_or(u64::MAX),
        storage_reserved_bytes: u64::try_from(storage.reserved)
            .unwrap_or(u64::MAX),
        spilled_bytes: spill_stats.spilled_bytes(),
        spill_written_bytes: spill_stats.bytes_written,
        metric: after.metric.to_owned(),
        wall_ms,
    };
    let line = serde_json::to_string(&result)
        .map_err(|err| format!("serialize worker output: {err}"))?;
    println!("{line}");
    Ok(())
}

fn evaluate_row(measured: &WorkerOutput, budget: &BudgetCase) -> ReportRow {
    let baseline_mib = measured.baseline_current_bytes as f64 / MIB;
    let peak_delta_mib = measured.peak_delta_bytes as f64 / MIB;
    let retained_delta_mib = measured.retained_delta_bytes as f64 / MIB;
    let spilled_mib = measured.spilled_bytes as f64 / MIB;
    let (peak_bytes_per_node, retained_bytes_per_node) = if measured.total_nodes
        == 0
    {
        (0.0, 0.0)
    } else {
        (
            measured.peak_delta_bytes as f64 / measured.total_nodes as f64,
            measured.retained_delta_bytes as f64 / measured.total_nodes as f64,
        )
    };
    let delta_mib = peak_delta_mib - budget.max_peak_delta_mib;
    let delta_pct = if budget.max_peak_delta_mib > 0.0 {
        (delta_mib / budget.max_peak_delta_mib) * 100.0
    } else {
        0.0
    };
    let passed = peak_delta_mib <= budget.max_peak_delta_mib
        && peak_bytes_per_node <= budget.max_peak_bytes_per_node
        && retained_bytes_per_node <= budget.max_retained_bytes_per_node;

    ReportRow {
        shape: measured.shape,
        mode: measured.mode,
        dirs: measured.dirs,
        files: measured.files,
        total_nodes: measured.total_nodes,
        baseline_peak_bytes: measured.baseline_peak_bytes,
        baseline_current_bytes: measured.baseline_current_bytes,
        peak_bytes: measured.peak_bytes,
        current_bytes: measured.current_bytes,
        peak_delta_bytes: measured.peak_delta_bytes,
        retained_delta_bytes: measured.retained_delta_bytes,
        storage_used_bytes: measured.storage_used_bytes,
        storage_reserved_bytes: measured.storage_reserved_bytes,
        spilled_bytes: measured.spilled_bytes,
        spill_written_bytes: measured.spill_written_bytes,
        baseline_mib: round2(baseline_mib),
        peak_delta_mib: round2(peak_delta_mib),
        retained_delta_mib: round2(retained_delta_mib),
        spilled_mib: round2(spilled_mib),
        budget_peak_delta_mib: budget.max_peak_delta_mib,
        delta_mib: round2(delta_mib),
        delta_pct: round1(delta_pct),
        peak_bytes_per_node: round1(peak_bytes_per_node),
        budget_peak_bytes_per_node: budget.max_peak_bytes_per_node,
        retained_bytes_per_node: round1(retained_bytes_per_node),
        budget_retained_bytes_per_node: budget.max_retained_bytes_per_node,
        wall_ms: measured.wall_ms,
        passed,
    }
}

fn build_report(
    results: Vec<ReportRow>,
    metric: String,
    threads: usize,
) -> BudgetReport {
    let total_count = results.len();
    let passed_count = results.iter().filter(|row| row.passed).count();
    BudgetReport {
        version: 1,
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        metric,
        threads,
        passed: passed_count == total_count,
        passed_count,
        total_count,
        results,
    }
}

/// Render a GitHub-flavored Markdown summary table for logs and
/// `$GITHUB_STEP_SUMMARY`.
#[must_use]
pub fn render_markdown(report: &BudgetReport) -> String {
    let mut out = String::new();
    let verdict = if report.passed {
        format!(
            "PASS ({}/{} checks within budget)",
            report.passed_count, report.total_count
        )
    } else {
        let failed = report.total_count - report.passed_count;
        format!(
            "FAIL ({failed}/{} checks exceeded budget)",
            report.total_count
        )
    };
    let _ = writeln!(
        out,
        "## Memory Budget Report ({}/{})\n",
        report.os, report.arch
    );
    let _ = writeln!(
        out,
        "- **Metric**: `{}` delta above worker startup baseline (`Peak+`, \
         `Ret+`) · **Threads**: `{}` · **Result**: {}",
        report.metric, report.threads, verdict
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| Shape | Mode | Nodes (Dirs / Files) | Base MiB | Peak+ MiB | \
         Budget MiB | Delta | Peak+ B/Node | Budget B/Node | \
         Ret+ MiB (B/Node / Budget) | Spilled MiB | Wall | Status |"
    );
    let _ = writeln!(
        out,
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | \
         ---: | ---: | :---: |"
    );
    for row in &report.results {
        let sign = if row.delta_mib > 0.0 { "+" } else { "" };
        let status = if row.passed { "PASS" } else { "FAIL" };
        let _ = writeln!(
            out,
            "| `{}` | `{}` | {} ({} / {}) | {:.2} | {:.2} | {:.2} | \
             {sign}{:.2} MiB ({sign}{:.1}%) | {:.0} | {:.0} | \
             {:.2} ({:.0}/{:.0}) | {:.2} | {:.2}s | {} |",
            row.shape.as_str(),
            row.mode.as_str(),
            format_u64(row.total_nodes),
            format_u64(row.dirs),
            format_u64(row.files),
            row.baseline_mib,
            row.peak_delta_mib,
            row.budget_peak_delta_mib,
            row.delta_mib,
            row.delta_pct,
            row.peak_bytes_per_node,
            row.budget_peak_bytes_per_node,
            row.retained_delta_mib,
            row.retained_bytes_per_node,
            row.budget_retained_bytes_per_node,
            row.spilled_mib,
            row.wall_ms as f64 / 1000.0,
            status,
        );
    }
    let _ = writeln!(out);
    out
}

fn format_u64(value: u64) -> String {
    let raw = value.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    for (idx, ch) in raw.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn write_text_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| format!("create dir {}: {err}", parent.display()))?;
    }
    fs::write(path, content)
        .map_err(|err| format!("write {}: {err}", path.display()))
}

fn append_text_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| format!("create dir {}: {err}", parent.display()))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| format!("open {}: {err}", path.display()))?;
    file.write_all(content.as_bytes())
        .map_err(|err| format!("append {}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn checked_in_budget_file_covers_every_platform_shape_and_mode() {
        let path = crate::workspace_root().join(DEFAULT_BUDGETS_REL);
        let config = load_budgets(&path).expect("checked-in budgets parse");
        assert_eq!(config.version, 1);
        for platform in ["linux", "macos", "windows"] {
            for shape in FixtureShape::ALL {
                for mode in BenchMode::ALL {
                    let case = find_budget(&config, platform, shape, mode)
                        .expect("budget entry exists");
                    assert!(case.max_peak_delta_mib > 0.0);
                    assert!(case.max_peak_bytes_per_node > 0.0);
                    assert!(case.max_retained_bytes_per_node > 0.0);
                }
            }
        }
    }

    #[test]
    fn evaluation_fails_on_peak_delta_or_bytes_per_node_exceedance() {
        let budget = BudgetCase {
            shape: FixtureShape::Mixed,
            mode: BenchMode::Memory,
            max_peak_delta_mib: 16.0,
            max_peak_bytes_per_node: 60.0,
            max_retained_bytes_per_node: 45.0,
        };
        let within = WorkerOutput {
            shape: FixtureShape::Mixed,
            mode: BenchMode::Memory,
            dirs: 20_841,
            files: 300_000,
            total_nodes: 320_841,
            baseline_peak_bytes: 4 * 1024 * 1024,
            baseline_current_bytes: 4 * 1024 * 1024,
            peak_bytes: 16 * 1024 * 1024,
            current_bytes: 13 * 1024 * 1024,
            peak_delta_bytes: 12 * 1024 * 1024,
            retained_delta_bytes: 9 * 1024 * 1024,
            storage_used_bytes: 8 * 1024 * 1024,
            storage_reserved_bytes: 9 * 1024 * 1024,
            spilled_bytes: 0,
            spill_written_bytes: 0,
            metric: "VmHWM".to_owned(),
            wall_ms: 620,
        };
        assert!(evaluate_row(&within, &budget).passed);

        let over_peak = WorkerOutput {
            peak_delta_bytes: 17 * 1024 * 1024,
            ..within.clone()
        };
        let row = evaluate_row(&over_peak, &budget);
        assert!(!row.passed);
        assert!(row.delta_mib > 0.0);

        let tight_peak_bpn = BudgetCase {
            max_peak_delta_mib: 100.0,
            max_peak_bytes_per_node: 30.0,
            ..budget
        };
        assert!(!evaluate_row(&within, &tight_peak_bpn).passed);

        let tight_retained_bpn = BudgetCase {
            max_peak_delta_mib: 100.0,
            max_peak_bytes_per_node: 100.0,
            max_retained_bytes_per_node: 20.0,
            ..budget
        };
        assert!(!evaluate_row(&within, &tight_retained_bpn).passed);
    }

    #[test]
    fn markdown_report_includes_delta_columns_and_verdict() {
        let budget = BudgetCase {
            shape: FixtureShape::Wide,
            mode: BenchMode::BoundedSpill,
            max_peak_delta_mib: 10.0,
            max_peak_bytes_per_node: 95.0,
            max_retained_bytes_per_node: 80.0,
        };
        let measured = WorkerOutput {
            shape: FixtureShape::Wide,
            mode: BenchMode::BoundedSpill,
            dirs: 10_041,
            files: 105_000,
            total_nodes: 115_041,
            baseline_peak_bytes: 4 * 1024 * 1024,
            baseline_current_bytes: 4 * 1024 * 1024,
            peak_bytes: 16 * 1024 * 1024,
            current_bytes: 14 * 1024 * 1024,
            peak_delta_bytes: 12 * 1024 * 1024,
            retained_delta_bytes: 10 * 1024 * 1024,
            storage_used_bytes: 6 * 1024 * 1024,
            storage_reserved_bytes: 7 * 1024 * 1024,
            spilled_bytes: 5 * 1024 * 1024,
            spill_written_bytes: 5 * 1024 * 1024,
            metric: "VmHWM".to_owned(),
            wall_ms: 150,
        };
        let report = build_report(
            vec![evaluate_row(&measured, &budget)],
            "VmHWM".to_owned(),
            4,
        );
        assert!(!report.passed);
        let md = render_markdown(&report);
        assert!(md.contains("FAIL (1/1 checks exceeded budget)"));
        assert!(md.contains("Ret+ MiB (B/Node / Budget)"));
        assert!(md.contains(
            "| `wide` | `bounded-spill` | 115,041 (10,041 / 105,000) | 4.00 | 12.00 | 10.00 | +2.00 MiB (+20.0%) |"
        ));
        assert!(md.contains("| 10.00 (91/80) | 5.00 | 0.15s | FAIL |"));
    }

    #[test]
    fn linux_memory_backed_matches_stacked_escaped_and_devtmpfs_mounts() {
        let mounts = "\
rootfs / rootfs rw 0 0
tmpfs / tmpfs rw 0 0
/dev/sda1 /var ext4 rw 0 0
/dev/sda2 /tmp ext4 rw 0 0
tmpfs /tmp tmpfs rw 0 0
tmpfs /mnt/my\\040tmp tmpfs rw 0 0
devtmpfs /dev devtmpfs rw 0 0
";
        assert!(is_memory_backed_in_mounts(mounts, Path::new("/run/work")));
        assert!(!is_memory_backed_in_mounts(mounts, Path::new("/var/tmp/x")));
        assert!(is_memory_backed_in_mounts(mounts, Path::new("/tmp/bench")));
        assert!(is_memory_backed_in_mounts(
            mounts,
            Path::new("/mnt/my tmp/scratch")
        ));
        assert!(is_memory_backed_in_mounts(mounts, Path::new("/dev/shm")));
    }

    #[test]
    fn parse_args_deduplicates_filters_and_rejects_invalid_values() {
        let args: Vec<String> = [
            "--shape",
            "wide",
            "--shape",
            "wide",
            "--mode",
            "bounded-spill",
            "--mode",
            "bounded-spill",
            "--threads",
            "2",
            "--no-build",
            "--report-only",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let CommandMode::Orchestrator(opts) =
            parse_args(&args).expect("valid args")
        else {
            panic!("expected orchestrator mode");
        };
        assert_eq!(opts.shapes, vec![FixtureShape::Wide]);
        assert_eq!(opts.modes, vec![BenchMode::BoundedSpill]);
        assert_eq!(opts.threads, 2);
        assert!(opts.no_build);
        assert!(opts.report_only);

        let bad_threads = vec!["--threads".to_owned(), "0".to_owned()];
        assert!(parse_args(&bad_threads).is_err());

        let bad_mode = vec!["--mode".to_owned(), "redb-cold".to_owned()];
        assert!(parse_args(&bad_mode).is_err());
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 128,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// Property: `evaluate_row` passes if and only if all three delta
        /// ceilings hold simultaneously, and `build_report` aggregates row
        /// verdicts without dropping any failure.
        #[test]
        fn evaluate_row_enforces_conjunction_of_all_three_ceilings(
            total_nodes in 1_000u64..=1_000_000,
            peak_delta_bytes in 0u64..=(128 * 1024 * 1024),
            retained_delta_bytes in 0u64..=(128 * 1024 * 1024),
            max_peak_delta_mib in 0.5f64..=128.0,
            max_peak_bytes_per_node in 1.0f64..=512.0,
            max_retained_bytes_per_node in 1.0f64..=512.0,
        ) {
            let budget = BudgetCase {
                shape: FixtureShape::Wide,
                mode: BenchMode::Memory,
                max_peak_delta_mib,
                max_peak_bytes_per_node,
                max_retained_bytes_per_node,
            };
            let measured = WorkerOutput {
                shape: FixtureShape::Wide,
                mode: BenchMode::Memory,
                dirs: 1,
                files: total_nodes - 1,
                total_nodes,
                baseline_peak_bytes: 2 * 1024 * 1024,
                baseline_current_bytes: 2 * 1024 * 1024,
                peak_bytes: 2 * 1024 * 1024 + peak_delta_bytes,
                current_bytes: 2 * 1024 * 1024 + retained_delta_bytes,
                peak_delta_bytes,
                retained_delta_bytes,
                storage_used_bytes: 0,
                storage_reserved_bytes: 0,
                spilled_bytes: 0,
                spill_written_bytes: 0,
                metric: "VmHWM".to_owned(),
                wall_ms: 10,
            };
            let row = evaluate_row(&measured, &budget);
            let peak_mib = peak_delta_bytes as f64 / MIB;
            let peak_bpn = peak_delta_bytes as f64 / total_nodes as f64;
            let ret_bpn = retained_delta_bytes as f64 / total_nodes as f64;
            let expected_pass = peak_mib <= max_peak_delta_mib
                && peak_bpn <= max_peak_bytes_per_node
                && ret_bpn <= max_retained_bytes_per_node;
            prop_assert_eq!(row.passed, expected_pass);

            let report = build_report(vec![row], "VmHWM".to_owned(), 4);
            prop_assert_eq!(report.passed, expected_pass);
            prop_assert_eq!(report.passed_count, usize::from(expected_pass));
            prop_assert_eq!(report.total_count, 1);
        }
    }
}
