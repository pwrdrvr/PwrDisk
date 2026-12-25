//! Automatic ephemeral disk-spill policy helpers and privacy-safe Diagnostics
//! formatting.
//!
//! Spilling is enabled by default via [`SpillPolicy::Auto`]: normal scans that
//! fit comfortably in RAM write zero bytes and never open a scratch file,
//! while large or memory-pressured scans self-configure a local real-disk
//! scratch directory within conservative free-space guardrails.

use std::ffi::OsStr;
use std::path::PathBuf;

use disktree_core::size::human_bytes;
use disktree_core::tree::{
    SpillBudget, SpillFallback, SpillPolicy, SpillStats,
};

/// Resolve the default [`SpillPolicy`] with optional environment variable
/// overrides for power users, benchmarks, and automated testing:
///
/// - `PWRDISK_SPILL`: `auto` (default), `off` / `0` / `false`, or `bounded` /
///   `force` / `1`
/// - `PWRDISK_SPILL_DIR`: explicit absolute path to an existing scratch folder
/// - `PWRDISK_SPILL_MAX_MB`: maximum cumulative spill write budget in MiB
/// - `PWRDISK_SPILL_MIN_MB`: minimum accumulated bytes before spilling in MiB
pub fn policy_from_env() -> SpillPolicy {
    let mode = std::env::var_os("PWRDISK_SPILL");
    let dir = std::env::var_os("PWRDISK_SPILL_DIR");
    let max_mb = std::env::var_os("PWRDISK_SPILL_MAX_MB");
    let min_mb = std::env::var_os("PWRDISK_SPILL_MIN_MB");
    policy_from_vars(
        mode.as_deref(),
        dir.as_deref(),
        max_mb.as_deref(),
        min_mb.as_deref(),
    )
}

fn policy_from_vars(
    mode: Option<&OsStr>,
    dir: Option<&OsStr>,
    max_mb: Option<&OsStr>,
    min_mb: Option<&OsStr>,
) -> SpillPolicy {
    let mut budget = SpillBudget::default();
    if let Some(raw_dir) = dir
        && !raw_dir.is_empty()
    {
        let path = PathBuf::from(raw_dir);
        if path.is_absolute() {
            // Preserve unavailable absolute overrides (e.g. an unmounted
            // external volume) so `resolve_spill_dir_and_cap` keeps the scan
            // in RAM rather than silently spilling onto the boot disk.
            budget.dir = Some(dunce::canonicalize(&path).unwrap_or(path));
        } else {
            // Invalid relative override: stay in RAM instead of redirecting
            // spilling to the OS default temp directory.
            return SpillPolicy::Off;
        }
    }
    if let Some(mb) = max_mb
        .and_then(OsStr::to_str)
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        budget.max_write_bytes = mb.saturating_mul(1024 * 1024);
    }
    if let Some(mb) = min_mb
        .and_then(OsStr::to_str)
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        budget.min_spill_bytes = mb.saturating_mul(1024 * 1024);
    }
    match mode.and_then(OsStr::to_str).map(str::trim) {
        Some(raw)
            if raw.eq_ignore_ascii_case("off")
                || raw == "0"
                || raw.eq_ignore_ascii_case("false") =>
        {
            SpillPolicy::Off
        }
        Some(raw)
            if raw.eq_ignore_ascii_case("bounded")
                || raw.eq_ignore_ascii_case("force")
                || raw == "1" =>
        {
            SpillPolicy::Bounded(budget)
        }
        _ => SpillPolicy::Auto(budget),
    }
}

/// Privacy-safe summary for Settings › Diagnostics and logs (never includes
/// paths).
///
/// When a scanned tree is displayed (`active`), its own spill policy is paired
/// with its `SpillStats`; if `next` differs in mode, the pending next-scan
/// mode is noted separately.
pub fn summary(
    next: &SpillPolicy,
    active: Option<(&SpillPolicy, SpillStats)>,
) -> String {
    let Some((tree_policy, stats)) = active else {
        return mode_label(next).to_owned();
    };
    let label = mode_label(tree_policy);
    let mut text = match tree_policy {
        SpillPolicy::Off => "Off".to_owned(),
        SpillPolicy::Auto(_) | SpillPolicy::Bounded(_)
            if stats.spilled_bytes() > 0 =>
        {
            let mut detail = format!(
                "{} spilled, {} written",
                human_bytes(stats.spilled_bytes()),
                human_bytes(stats.bytes_written),
            );
            if let Some(reason) = stats.fallback {
                detail.push_str("; ");
                detail.push_str(fallback_label(reason));
            }
            format!("{label} ({detail})")
        }
        SpillPolicy::Auto(_) | SpillPolicy::Bounded(_) => {
            match stats.fallback {
                Some(reason) => {
                    format!("{label} (kept in RAM: {})", fallback_label(reason))
                }
                None => format!("{label} (kept in RAM)"),
            }
        }
    };
    let next_label = mode_label(next);
    if next_label != label {
        let pending = format!("next scan: {next_label}");
        if text.ends_with(')') {
            text.pop();
            text.push_str("; ");
        } else {
            text.push_str(" (");
        }
        text.push_str(&pending);
        text.push(')');
    }
    text
}

const fn mode_label(policy: &SpillPolicy) -> &'static str {
    match policy {
        SpillPolicy::Off => "Off",
        SpillPolicy::Auto(_) => "Auto",
        SpillPolicy::Bounded(_) => "Bounded",
    }
}

const fn fallback_label(reason: SpillFallback) -> &'static str {
    match reason {
        SpillFallback::LowFreeSpace => "low free space",
        SpillFallback::MemoryBackedFs => "memory-backed temp folder",
        SpillFallback::BudgetReached => "write budget reached",
        SpillFallback::IoError => "scratch I/O fallback",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_overrides_default_to_auto_and_parse_overrides_safely() {
        assert_eq!(
            policy_from_vars(None, None, None, None),
            SpillPolicy::Auto(SpillBudget::default())
        );
        assert_eq!(
            policy_from_vars(Some(OsStr::new("off")), None, None, None),
            SpillPolicy::Off
        );
        assert_eq!(
            policy_from_vars(Some(OsStr::new("0")), None, None, None),
            SpillPolicy::Off
        );
        assert_eq!(
            policy_from_vars(
                Some(OsStr::new("bounded")),
                None,
                Some(OsStr::new("4096")),
                Some(OsStr::new("128")),
            ),
            SpillPolicy::Bounded(SpillBudget {
                max_write_bytes: 4096 * 1024 * 1024,
                min_spill_bytes: 128 * 1024 * 1024,
                ..SpillBudget::default()
            })
        );
        let dir = tempfile::tempdir().expect("scratch");
        let canonical =
            dunce::canonicalize(dir.path()).expect("canonical scratch");
        assert_eq!(
            policy_from_vars(
                Some(OsStr::new("auto")),
                Some(dir.path().as_os_str()),
                None,
                None,
            ),
            SpillPolicy::Auto(SpillBudget {
                dir: Some(canonical),
                ..SpillBudget::default()
            })
        );
        // Unavailable absolute PWRDISK_SPILL_DIR (e.g. unmounted volume) is
        // preserved so core keeps the scan in RAM rather than redirecting to
        // boot temp.
        let missing = dir.path().join("unmounted-scratch");
        assert_eq!(
            policy_from_vars(None, Some(missing.as_os_str()), None, None,),
            SpillPolicy::Auto(SpillBudget {
                dir: Some(missing),
                ..SpillBudget::default()
            })
        );
        // Relative PWRDISK_SPILL_DIR disables spilling rather than silently
        // falling back to boot temp.
        assert_eq!(
            policy_from_vars(
                None,
                Some(OsStr::new("relative/scratch")),
                None,
                None,
            ),
            SpillPolicy::Off
        );
    }

    #[test]
    fn diagnostics_summary_never_exposes_paths() {
        let secret = PathBuf::from("/Users/alice/private-scratch");
        let auto = SpillPolicy::Auto(SpillBudget {
            dir: Some(secret.clone()),
            ..SpillBudget::default()
        });
        let bounded = SpillPolicy::Bounded(SpillBudget {
            dir: Some(secret),
            ..SpillBudget::default()
        });
        for policy in [&auto, &bounded] {
            for active in [
                None,
                Some((policy, SpillStats::default())),
                Some((
                    policy,
                    SpillStats {
                        bytes_written: 10 * 1024 * 1024,
                        nodes_spilled_bytes: 8 * 1024 * 1024,
                        fallback: Some(SpillFallback::BudgetReached),
                        ..SpillStats::default()
                    },
                )),
                Some((
                    policy,
                    SpillStats {
                        fallback: Some(SpillFallback::LowFreeSpace),
                        ..SpillStats::default()
                    },
                )),
            ] {
                let text = summary(policy, active);
                assert!(!text.contains("alice"), "{text}");
                assert!(!text.contains("private-scratch"), "{text}");
            }
        }
        assert_eq!(summary(&SpillPolicy::Off, None), "Off");
        assert_eq!(summary(&auto, None), "Auto");
        assert_eq!(
            summary(&auto, Some((&auto, SpillStats::default()))),
            "Auto (kept in RAM)"
        );
        assert_eq!(
            summary(&bounded, Some((&SpillPolicy::Off, SpillStats::default()))),
            "Off (next scan: Bounded)"
        );
        let spilled = SpillStats {
            bytes_written: 4 * 1024 * 1024,
            nodes_spilled_bytes: 4 * 1024 * 1024,
            ..SpillStats::default()
        };
        let pending_off = summary(&SpillPolicy::Off, Some((&auto, spilled)));
        assert!(pending_off.starts_with("Auto ("), "{pending_off}");
        assert!(pending_off.contains("spilled"), "{pending_off}");
        assert!(pending_off.ends_with("; next scan: Off)"), "{pending_off}");
    }
}
