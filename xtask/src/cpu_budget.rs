//! Resolves and applies the local CPU budget for child `cargo` commands spawned
//! by `xtask` (`cargo`, `cargo-about`, `cargo-deny`, test binaries).
//!
//! Mirrors PwrAgent's `machine-cpu-budgets` file contract
//! (`<pwragentRoot>/runtime/machine-cpu-budgets/<profile>.json`):
//! - In CI (`CI` set to anything other than `""`, `"0"`, `"false"`), no cap is
//!   imposed so CI runners keep their full capacity.
//! - Outside CI, precedence is:
//!   1. `PWRAGENT_CPU_BUDGET` (explicit positive integer)
//!   2. Active PwrAgent grant matching `PWRAGENT_THREAD_ID` (and optional
//!      `PWRAGENT_BACKEND`), or deepest matching directory under `directories`
//!      when `PWRAGENT_THREAD_ID` is unset
//!   3. Local fallback of [`DEFAULT_LOCAL_CPU_BUDGET`] (`4`), capped to host
//!      logical CPUs.
//!
//! Explicit caller overrides on individual env vars (`CARGO_BUILD_JOBS`,
//! `RUST_TEST_THREADS`, `RAYON_NUM_THREADS`, `TOKIO_WORKER_THREADS`) are always
//! preserved.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;

/// Default local CPU cap outside CI when neither `PWRAGENT_CPU_BUDGET` nor an
/// active PwrAgent machine-CPU grant matches.
pub const DEFAULT_LOCAL_CPU_BUDGET: usize = 4;

/// Environment variables `xtask` populates when unset so Cargo, test runners,
/// Rayon tools (`cargo-about`, `cargo-deny`), and Tokio test runtimes all stay
/// within the resolved CPU budget.
pub const BUDGET_ENV_KEYS: [&str; 4] = [
    "CARGO_BUILD_JOBS",
    "RUST_TEST_THREADS",
    "RAYON_NUM_THREADS",
    "TOKIO_WORKER_THREADS",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetSource {
    Env,
    ThreadCheckout,
    DirectoryCheckout,
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBudget {
    pub units: usize,
    pub source: BudgetSource,
}

#[derive(Debug, Deserialize)]
struct BudgetSnapshotFile {
    version: serde_json::Value,
    #[serde(default)]
    grants: Vec<serde_json::Value>,
}

#[derive(Debug, Clone)]
struct ActiveGrant {
    allocation_id: String,
    units: usize,
    deadline_at: u64,
    backend: String,
    thread_id: String,
    directories: Vec<String>,
}

/// Resolves the active local CPU budget for `workspace_root` using the current
/// process environment and system clock.
pub fn resolve_current(workspace_root: &Path) -> Option<ResolvedBudget> {
    let env_map: BTreeMap<String, String> = env::vars().collect();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let host_cpus = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get);
    resolve_with(workspace_root, &env_map, now_ms, None, host_cpus)
}

/// Resolves the current budget for `workspace_root` and applies it to
/// `command`, preserving any non-empty caller overrides.
pub fn apply_current(command: &mut Command, workspace_root: &Path) {
    let budget = resolve_current(workspace_root);
    apply_to_command(command, budget.as_ref());
}

/// Applies `budget` to `command`, setting only the [`BUDGET_ENV_KEYS`] that are
/// not already set to a non-empty value in the current process environment.
pub fn apply_to_command(
    command: &mut Command,
    budget: Option<&ResolvedBudget>,
) {
    let env_map: BTreeMap<String, String> = env::vars().collect();
    apply_to_command_with(command, budget, &env_map);
}

/// Applies `budget` to `command` against an explicit `base_env` map.
pub fn apply_to_command_with(
    command: &mut Command,
    budget: Option<&ResolvedBudget>,
    base_env: &BTreeMap<String, String>,
) {
    for (key, value) in env_overrides(budget, base_env) {
        command.env(key, value);
    }
}

/// Computes the exact `(key, value)` environment overrides to apply for
/// `budget`, preserving any non-empty variable already set in `base_env`.
pub fn env_overrides(
    budget: Option<&ResolvedBudget>,
    base_env: &BTreeMap<String, String>,
) -> Vec<(&'static str, String)> {
    let Some(budget) = budget else {
        return Vec::new();
    };
    if budget.units == 0 {
        return Vec::new();
    }
    let value = budget.units.to_string();
    BUDGET_ENV_KEYS
        .into_iter()
        .filter(|key| base_env.get(*key).is_none_or(|v| v.trim().is_empty()))
        .map(|key| (key, value.clone()))
        .collect()
}

pub fn resolve_with(
    cwd: &Path,
    env_map: &BTreeMap<String, String>,
    now_ms: u64,
    budget_dir_override: Option<&Path>,
    host_cpus: usize,
) -> Option<ResolvedBudget> {
    if is_ci(env_map) {
        return None;
    }

    if let Some(units) = env_map
        .get("PWRAGENT_CPU_BUDGET")
        .and_then(|v| parse_positive_int(v))
    {
        return Some(ResolvedBudget {
            units,
            source: BudgetSource::Env,
        });
    }

    let budget_dir = budget_dir_override.map(Path::to_path_buf).or_else(|| {
        pwragent_root(env_map)
            .map(|root| root.join("runtime").join("machine-cpu-budgets"))
    });

    if let Some(dir) = budget_dir {
        let grants = read_active_grants(&dir, now_ms);
        if !grants.is_empty() {
            let thread_id = env_map
                .get("PWRAGENT_THREAD_ID")
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let backend = env_map
                .get("PWRAGENT_BACKEND")
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());

            if let Some(tid) = thread_id {
                let matched: Vec<&ActiveGrant> = grants
                    .iter()
                    .filter(|g| {
                        g.thread_id == tid
                            && backend.is_none_or(|b| g.backend == b)
                    })
                    .collect();
                if let Some(limiting) = select_limiting_grant(&matched) {
                    return Some(ResolvedBudget {
                        units: limiting.units,
                        source: BudgetSource::ThreadCheckout,
                    });
                }
            } else {
                let normalized_cwd = normalize_dir(cwd);
                let mut best_depth: Option<usize> = None;
                let mut best_matches: Vec<&ActiveGrant> = Vec::new();
                for grant in &grants {
                    let grant_best = grant
                        .directories
                        .iter()
                        .filter_map(|dir| {
                            directory_match_depth(
                                &normalized_cwd,
                                &normalize_dir(Path::new(dir)),
                            )
                        })
                        .max();
                    let Some(depth) = grant_best else {
                        continue;
                    };
                    match best_depth {
                        None => {
                            best_depth = Some(depth);
                            best_matches.push(grant);
                        }
                        Some(current) if depth > current => {
                            best_depth = Some(depth);
                            best_matches.clear();
                            best_matches.push(grant);
                        }
                        Some(current) if depth == current => {
                            best_matches.push(grant);
                        }
                        Some(_) => {}
                    }
                }
                if let Some(limiting) = select_limiting_grant(&best_matches) {
                    return Some(ResolvedBudget {
                        units: limiting.units,
                        source: BudgetSource::DirectoryCheckout,
                    });
                }
            }
        }
    }

    let capped_default = DEFAULT_LOCAL_CPU_BUDGET.min(host_cpus.max(1));
    Some(ResolvedBudget {
        units: capped_default,
        source: BudgetSource::Default,
    })
}

fn is_ci(env_map: &BTreeMap<String, String>) -> bool {
    env_map.get("CI").is_some_and(|raw| {
        let lower = raw.trim().to_ascii_lowercase();
        !lower.is_empty() && lower != "0" && lower != "false"
    })
}

fn parse_positive_int(raw: &str) -> Option<usize> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.bytes().all(|b| b.is_ascii_digit())
        || trimmed.starts_with('0')
    {
        return None;
    }
    trimmed.parse::<usize>().ok().filter(|&n| n >= 1)
}

fn parse_json_positive_int(value: &serde_json::Value) -> Option<usize> {
    match value {
        serde_json::Value::Number(num) => num
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n >= 1),
        serde_json::Value::String(s) => parse_positive_int(s),
        _ => None,
    }
}

fn pwragent_root(env_map: &BTreeMap<String, String>) -> Option<PathBuf> {
    if let Some(explicit) = env_map
        .get("PWRAGENT_HOME")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(PathBuf::from(explicit));
    }
    home_dir(env_map).map(|home| home.join(".pwragent"))
}

fn home_dir(env_map: &BTreeMap<String, String>) -> Option<PathBuf> {
    if let Some(home) = env_map.get("HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(home));
    }
    if let Some(profile) = env_map.get("USERPROFILE").filter(|s| !s.is_empty())
    {
        return Some(PathBuf::from(profile));
    }
    match (env_map.get("HOMEDRIVE"), env_map.get("HOMEPATH")) {
        (Some(drive), Some(path)) if !drive.is_empty() && !path.is_empty() => {
            Some(PathBuf::from(format!("{drive}{path}")))
        }
        _ => None,
    }
}

fn read_active_grants(budget_dir: &Path, now_ms: u64) -> Vec<ActiveGrant> {
    let Ok(entries) = fs::read_dir(budget_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().and_then(|e| e.to_str()) == Some("json")
        })
        .collect();
    files.sort();

    let mut active = Vec::new();
    for file in files {
        let Ok(contents) = fs::read_to_string(&file) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<BudgetSnapshotFile>(&contents)
        else {
            continue;
        };
        if parsed.version.as_u64() != Some(1) {
            continue;
        }
        for raw_grant in parsed.grants {
            let Some(obj) = raw_grant.as_object() else {
                continue;
            };
            let Some(units) =
                obj.get("units").and_then(parse_json_positive_int)
            else {
                continue;
            };
            let Some(deadline_at) =
                obj.get("deadlineAt").and_then(serde_json::Value::as_u64)
            else {
                continue;
            };
            if deadline_at <= now_ms {
                continue;
            }
            let allocation_id = obj
                .get("allocationId")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let backend = obj
                .get("backend")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let thread_id = obj
                .get("threadId")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let directories = obj
                .get("directories")
                .and_then(serde_json::Value::as_array)
                .map_or_else(Vec::new, |entries| {
                    entries
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .filter(|d| !d.trim().is_empty())
                        .map(str::to_owned)
                        .collect()
                });
            active.push(ActiveGrant {
                allocation_id,
                units,
                deadline_at,
                backend,
                thread_id,
                directories,
            });
        }
    }
    active
}

fn select_limiting_grant<'a>(
    grants: &[&'a ActiveGrant],
) -> Option<&'a ActiveGrant> {
    grants.iter().copied().min_by(|left, right| {
        left.units
            .cmp(&right.units)
            .then_with(|| left.deadline_at.cmp(&right.deadline_at))
            .then_with(|| left.allocation_id.cmp(&right.allocation_id))
    })
}

fn normalize_dir(path: &Path) -> PathBuf {
    let resolved =
        fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path));
    if cfg!(windows) {
        PathBuf::from(resolved.to_string_lossy().to_ascii_lowercase())
    } else {
        resolved
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn directory_match_depth(
    cwd_normalized: &Path,
    grant_dir_normalized: &Path,
) -> Option<usize> {
    cwd_normalized
        .strip_prefix(grant_dir_normalized)
        .ok()
        .map(|_| grant_dir_normalized.as_os_str().len())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use tempfile::TempDir;

    use super::*;

    fn write_snapshot(dir: &Path, name: &str, json: &str) {
        fs::write(dir.join(name), json).unwrap();
    }

    fn env_of(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// Regression test for the uncapped `cargo-about` Rayon spike: without an
    /// active checkout or explicit env overrides, `xtask` must populate all
    /// four thread-pool env vars (including `RAYON_NUM_THREADS` for
    /// `cargo-about`/`cargo-deny`) to the 4-CPU local fallback, capped to host
    /// CPUs on small machines.
    #[test]
    fn defaults_to_four_cpus_and_caps_rayon_and_tokio_when_unset() {
        let tmp = TempDir::new().unwrap();
        let env = env_of(&[]);
        let budget =
            resolve_with(tmp.path(), &env, 1_000, Some(tmp.path()), 18)
                .unwrap();
        assert_eq!(
            budget,
            ResolvedBudget {
                units: 4,
                source: BudgetSource::Default,
            }
        );
        let overrides: BTreeMap<_, _> =
            env_overrides(Some(&budget), &env).into_iter().collect();
        for key in BUDGET_ENV_KEYS {
            assert_eq!(overrides.get(key).map(String::as_str), Some("4"));
        }

        // Small host caps fallback to host CPUs.
        let small =
            resolve_with(tmp.path(), &env, 1_000, Some(tmp.path()), 2).unwrap();
        assert_eq!(
            small,
            ResolvedBudget {
                units: 2,
                source: BudgetSource::Default,
            }
        );
    }

    #[test]
    fn ci_disables_automatic_local_cap_unless_falsy() {
        let tmp = TempDir::new().unwrap();
        for truthy in ["true", "1", "yes", "TRUE"] {
            assert_eq!(
                resolve_with(
                    tmp.path(),
                    &env_of(&[("CI", truthy), ("PWRAGENT_CPU_BUDGET", "6")]),
                    1_000,
                    Some(tmp.path()),
                    18
                ),
                None,
                "CI={truthy} should skip local capping"
            );
        }
        for falsy in ["", "0", "false", "FALSE", "  false  "] {
            let resolved = resolve_with(
                tmp.path(),
                &env_of(&[("CI", falsy)]),
                1_000,
                Some(tmp.path()),
                18,
            );
            assert_eq!(
                resolved,
                Some(ResolvedBudget {
                    units: 4,
                    source: BudgetSource::Default,
                }),
                "CI={falsy:?} should still cap locally"
            );
        }
    }

    #[test]
    fn directory_matching_picks_deepest_prefix_and_rejects_sibling_prefix() {
        let tmp = TempDir::new().unwrap();
        let work_root = tmp.path().join("work");
        let repo = work_root.join("PwrDisk");
        let nested = repo.join("crates/disktree-core");
        let sibling = work_root.join("PwrDisk-other");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&sibling).unwrap();

        let budgets = tmp.path().join("budgets");
        fs::create_dir_all(&budgets).unwrap();
        write_snapshot(
            &budgets,
            "default.json",
            &serde_json::json!({
                "version": 1,
                "grants": [
                    {
                        "allocationId": "alloc-parent",
                        "units": 12,
                        "deadlineAt": 5_000,
                        "backend": "codex",
                        "threadId": "t-parent",
                        "directories": [work_root]
                    },
                    {
                        "allocationId": "alloc-repo",
                        "units": 8,
                        "deadlineAt": 5_000,
                        "backend": "acp:antigravity",
                        "threadId": "t-repo",
                        "directories": [repo]
                    }
                ]
            })
            .to_string(),
        );

        let env = env_of(&[]);
        // Inside PwrDisk and its nested crate: deepest match is `repo` (8),
        // not `work_root` (12).
        for path in [&repo, &nested] {
            assert_eq!(
                resolve_with(path, &env, 1_000, Some(&budgets), 18),
                Some(ResolvedBudget {
                    units: 8,
                    source: BudgetSource::DirectoryCheckout,
                })
            );
        }
        // Inside PwrDisk-other: must NOT match `repo` by string prefix; falls
        // back to `work_root` (12).
        assert_eq!(
            resolve_with(&sibling, &env, 1_000, Some(&budgets), 18),
            Some(ResolvedBudget {
                units: 12,
                source: BudgetSource::DirectoryCheckout,
            })
        );

        // Symlinked path to `repo` canonicalizes and still matches `repo` (8).
        #[cfg(unix)]
        {
            let link = tmp.path().join("repo-link");
            std::os::unix::fs::symlink(&repo, &link).unwrap();
            assert_eq!(
                resolve_with(&link, &env, 1_000, Some(&budgets), 18),
                Some(ResolvedBudget {
                    units: 8,
                    source: BudgetSource::DirectoryCheckout,
                })
            );
        }
    }

    #[test]
    fn thread_match_beats_directory_and_ignores_expired_or_malformed_files() {
        let tmp = TempDir::new().unwrap();
        let budgets = tmp.path().join("budgets");
        fs::create_dir_all(&budgets).unwrap();
        write_snapshot(&budgets, "00-corrupt.json", "{not json");
        write_snapshot(
            &budgets,
            "01-wrong-version.json",
            r#"{"version": 2, "grants": [{"allocationId": "a", "units": 1, "deadlineAt": 99999, "threadId": "t1"}]}"#,
        );
        write_snapshot(
            &budgets,
            "02-default.json",
            &serde_json::json!({
                "version": 1,
                "grants": [
                    "not-an-object",
                    {
                        "allocationId": "bad-deadline",
                        "units": 2,
                        "deadlineAt": "never",
                        "threadId": "t1"
                    },
                    {
                        "allocationId": "bad-units",
                        "units": 0,
                        "deadlineAt": 9_000,
                        "threadId": "t1"
                    },
                    {
                        "allocationId": "expired",
                        "units": 2,
                        "deadlineAt": 1_000,
                        "backend": "codex",
                        "threadId": "t1",
                        "directories": [tmp.path()]
                    },
                    {
                        "allocationId": "other-backend",
                        "units": 3,
                        "deadlineAt": 9_000,
                        "backend": "claude",
                        "threadId": "t1",
                        "directories": [tmp.path()]
                    },
                    {
                        "allocationId": "active-a",
                        "units": 8,
                        "deadlineAt": 9_000,
                        "backend": "codex",
                        "threadId": "t1",
                        "directories": []
                    },
                    {
                        "allocationId": "active-b",
                        "units": 6,
                        "deadlineAt": 9_000,
                        "backend": "codex",
                        "threadId": "t1",
                        "directories": []
                    }
                ]
            })
            .to_string(),
        );

        let env = env_of(&[
            ("PWRAGENT_THREAD_ID", "t1"),
            ("PWRAGENT_BACKEND", "codex"),
        ]);
        // Malformed items, wrong-backend grant, and expired grant at
        // deadline == now (1000) are ignored; min(8, 6) = 6 wins.
        assert_eq!(
            resolve_with(tmp.path(), &env, 1_000, Some(&budgets), 18),
            Some(ResolvedBudget {
                units: 6,
                source: BudgetSource::ThreadCheckout,
            })
        );
        // When thread ID is set without a matching grant, fall back to default
        // instead of borrowing another thread's directory grant.
        let unmatched = env_of(&[
            ("PWRAGENT_THREAD_ID", "t-other"),
            ("PWRAGENT_BACKEND", "codex"),
        ]);
        assert_eq!(
            resolve_with(tmp.path(), &unmatched, 1_000, Some(&budgets), 18),
            Some(ResolvedBudget {
                units: 4,
                source: BudgetSource::Default,
            })
        );
        // Once all grants expire, falls back cleanly to default 4.
        assert_eq!(
            resolve_with(tmp.path(), &env, 10_000, Some(&budgets), 18),
            Some(ResolvedBudget {
                units: 4,
                source: BudgetSource::Default,
            })
        );
    }

    #[test]
    fn apply_to_command_sets_only_unset_or_blank_vars() {
        let mut cmd = Command::new("cargo");
        let budget = ResolvedBudget {
            units: 8,
            source: BudgetSource::DirectoryCheckout,
        };
        let base_env =
            env_of(&[("CARGO_BUILD_JOBS", "2"), ("RAYON_NUM_THREADS", "   ")]);
        apply_to_command_with(&mut cmd, Some(&budget), &base_env);
        let applied: BTreeMap<String, String> = cmd
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().into_owned(),
                    v?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        assert!(!applied.contains_key("CARGO_BUILD_JOBS"));
        assert_eq!(
            applied.get("RUST_TEST_THREADS").map(String::as_str),
            Some("8")
        );
        assert_eq!(
            applied.get("RAYON_NUM_THREADS").map(String::as_str),
            Some("8")
        );
        assert_eq!(
            applied.get("TOKIO_WORKER_THREADS").map(String::as_str),
            Some("8")
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// Property: explicit `PWRAGENT_CPU_BUDGET` always wins outside CI,
        /// regardless of host CPU count or active grant files.
        #[test]
        fn explicit_env_budget_always_overrides_grants_and_default(
            explicit in 1usize..=64,
            grant_units in 1usize..=32,
            host_cpus in 1usize..=64,
        ) {
            let tmp = TempDir::new().unwrap();
            let budgets = tmp.path().join("budgets");
            fs::create_dir_all(&budgets).unwrap();
            write_snapshot(
                &budgets,
                "default.json",
                &serde_json::json!({
                    "version": 1,
                    "grants": [{
                        "allocationId": "a1",
                        "units": grant_units,
                        "deadlineAt": 9_999,
                        "directories": [tmp.path()]
                    }]
                })
                .to_string(),
            );
            let explicit_str = explicit.to_string();
            let env = env_of(&[("PWRAGENT_CPU_BUDGET", &explicit_str)]);
            let resolved =
                resolve_with(tmp.path(), &env, 1_000, Some(&budgets), host_cpus)
                    .unwrap();
            prop_assert_eq!(
                resolved,
                ResolvedBudget {
                    units: explicit,
                    source: BudgetSource::Env,
                }
            );
        }

        /// Model oracle: when multiple grants exist for a thread, the resolved
        /// budget always matches the minimum active `units`, or falls back to
        /// `min(4, host_cpus)` once none are active.
        #[test]
        fn limiting_grant_is_always_minimum_active_units(
            grants in prop::collection::vec((1usize..=32, 0u64..=20_000), 1..=8),
            now_ms in 0u64..=15_000,
            host_cpus in 1usize..=32,
        ) {
            let tmp = TempDir::new().unwrap();
            let budgets = tmp.path().join("budgets");
            fs::create_dir_all(&budgets).unwrap();
            let json_grants: Vec<_> = grants
                .iter()
                .enumerate()
                .map(|(idx, (units, deadline))| {
                    serde_json::json!({
                        "allocationId": format!("alloc-{idx}"),
                        "units": units,
                        "deadlineAt": deadline,
                        "backend": "codex",
                        "threadId": "thread-prop",
                        "directories": []
                    })
                })
                .collect();
            write_snapshot(
                &budgets,
                "default.json",
                &serde_json::json!({ "version": 1, "grants": json_grants })
                    .to_string(),
            );

            let env = env_of(&[("PWRAGENT_THREAD_ID", "thread-prop")]);
            let resolved =
                resolve_with(tmp.path(), &env, now_ms, Some(&budgets), host_cpus)
                    .unwrap();
            let expected_min = grants
                .into_iter()
                .filter(|(_, deadline)| *deadline > now_ms)
                .map(|(units, _)| units)
                .min();

            if let Some(min_units) = expected_min {
                prop_assert_eq!(resolved.source, BudgetSource::ThreadCheckout);
                prop_assert_eq!(resolved.units, min_units);
            } else {
                prop_assert_eq!(resolved.source, BudgetSource::Default);
                prop_assert_eq!(
                    resolved.units,
                    DEFAULT_LOCAL_CPU_BUDGET.min(host_cpus)
                );
            }
        }

        /// Model oracle: directory matching over ancestor/child/sibling paths
        /// selects the deepest component-wise ancestor grant (minimum units on
        /// ties), never matching a sibling sharing only a string prefix.
        #[test]
        fn directory_resolution_matches_model_oracle(
            // Each grant: (target_dir_idx in 0..4, units, active)
            // Dirs: 0 = root, 1 = root/repo, 2 = root/repo/sub, 3 = root/repo-other
            grants in prop::collection::vec((0usize..4, 1usize..=16, any::<bool>()), 1..=6),
            cwd_idx in 0usize..4,
            host_cpus in 1usize..=16,
        ) {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().join("w");
            let repo = root.join("repo");
            let sub = repo.join("sub");
            let sibling = root.join("repo-other");
            for dir in [&sub, &sibling] {
                fs::create_dir_all(dir).unwrap();
            }
            let dirs = [&root, &repo, &sub, &sibling];
            // Ancestor depths: (cwd_idx, grant_dir_idx) -> Some(depth) if ancestor.
            let ancestor_depth = |cwd: usize, grant: usize| -> Option<usize> {
                match (cwd, grant) {
                    (_, 0) => Some(1),
                    (1 | 2, 1) | (3, 3) => Some(2),
                    (2, 2) => Some(3),
                    _ => None,
                }
            };

            let budgets = tmp.path().join("budgets");
            fs::create_dir_all(&budgets).unwrap();
            let json_grants: Vec<_> = grants
                .iter()
                .enumerate()
                .map(|(idx, (dir_idx, units, active))| {
                    serde_json::json!({
                        "allocationId": format!("g-{idx}"),
                        "units": units,
                        "deadlineAt": if *active { 5_000 } else { 500 },
                        "directories": [dirs[*dir_idx]]
                    })
                })
                .collect();
            write_snapshot(
                &budgets,
                "default.json",
                &serde_json::json!({ "version": 1, "grants": json_grants })
                    .to_string(),
            );

            let env = env_of(&[]);
            let resolved = resolve_with(
                dirs[cwd_idx],
                &env,
                1_000,
                Some(&budgets),
                host_cpus,
            )
            .unwrap();

            let matching: Vec<(usize, usize)> = grants
                .into_iter()
                .filter(|(_, _, active)| *active)
                .filter_map(|(dir_idx, units, _)| {
                    ancestor_depth(cwd_idx, dir_idx).map(|d| (d, units))
                })
                .collect();
            let max_depth = matching.iter().map(|(d, _)| *d).max();
            let expected_units = max_depth.and_then(|best| {
                matching
                    .iter()
                    .filter(|(d, _)| *d == best)
                    .map(|(_, u)| *u)
                    .min()
            });

            if let Some(units) = expected_units {
                prop_assert_eq!(
                    resolved,
                    ResolvedBudget {
                        units,
                        source: BudgetSource::DirectoryCheckout,
                    }
                );
            } else {
                prop_assert_eq!(
                    resolved,
                    ResolvedBudget {
                        units: DEFAULT_LOCAL_CPU_BUDGET.min(host_cpus),
                        source: BudgetSource::Default,
                    }
                );
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// Property: `env_overrides` never clobbers a caller-provided non-empty
        /// env var and always populates every missing or blank key in
        /// `BUDGET_ENV_KEYS` with `budget.units`.
        #[test]
        fn env_overrides_preserve_explicit_vars_and_fill_missing_ones(
            units in 1usize..=32,
            // 0 = absent, 1 = blank whitespace, 2 = explicit value
            modes in prop::array::uniform4(0u8..3u8),
        ) {
            let mut base = BTreeMap::new();
            for (idx, key) in BUDGET_ENV_KEYS.iter().enumerate() {
                match modes[idx] {
                    1 => {
                        base.insert((*key).to_owned(), "  \t ".to_owned());
                    }
                    2 => {
                        base.insert((*key).to_owned(), format!("{}", idx + 99));
                    }
                    _ => {}
                }
            }
            let budget = ResolvedBudget {
                units,
                source: BudgetSource::Default,
            };
            let overrides: BTreeMap<_, _> =
                env_overrides(Some(&budget), &base).into_iter().collect();
            let expected = units.to_string();
            for (idx, key) in BUDGET_ENV_KEYS.iter().enumerate() {
                if modes[idx] == 2 {
                    prop_assert!(!overrides.contains_key(key));
                } else {
                    prop_assert_eq!(
                        overrides.get(key).map(String::as_str),
                        Some(expected.as_str())
                    );
                }
            }
        }
    }
}
