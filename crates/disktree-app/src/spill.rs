//! Saved ephemeral disk-spill preference: off by default, or bounded within
//! `disktree_core`'s 2 GiB write cap and 4 GiB / 5% free-space floor, with an
//! optional scratch folder override.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use disktree_core::size::human_bytes;
use disktree_core::tree::{
    SpillBudget, SpillFallback, SpillPolicy, SpillStats,
};

pub const FILE_NAME: &str = "disk-spill.json";

/// User-facing choice in Settings › General › Memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpillMode {
    /// Keep all scan tables in RAM (default). Zero scratch files, zero writes.
    #[default]
    Off,
    /// Spill cold scan tables to unlinked temporary files within the default
    /// write cap and free-space floor.
    Bounded,
}

impl SpillMode {
    pub const ALL: [Self; 2] = [Self::Off, Self::Bounded];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Bounded => "bounded",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Bounded => "Bounded",
        }
    }

    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Bounded)
    }

    pub const fn from_enabled(enabled: bool) -> Self {
        if enabled { Self::Bounded } else { Self::Off }
    }
}

/// Persisted disk-spill configuration.
#[derive(
    Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
#[serde(default)]
pub struct SpillSettings {
    pub enabled: bool,
    /// Optional explicit directory for unlinked scratch files; `None` uses the
    /// system temporary folder.
    pub dir: Option<PathBuf>,
}

impl SpillSettings {
    pub const fn mode(&self) -> SpillMode {
        SpillMode::from_enabled(self.enabled)
    }

    /// Convert saved settings into a core [`SpillPolicy`], keeping all
    /// conservative free-space and write-cap guardrails intact.
    pub fn to_policy(&self) -> SpillPolicy {
        if self.enabled {
            SpillPolicy::Bounded(SpillBudget {
                dir: self.dir.clone(),
                ..SpillBudget::default()
            })
        } else {
            SpillPolicy::Off
        }
    }
}

/// Broadcast via GPUI globals whenever Settings › General updates disk spill,
/// so open windows apply the new policy on the next scan without disturbing
/// the current view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved(pub SpillPolicy);
impl gpui_kit::Global for Saved {}

/// Validate an optional scratch directory path before saving or using it.
pub fn validate_dir(dir: Option<&Path>) -> Result<(), String> {
    if let Some(path) = dir
        && (path.as_os_str().is_empty() || !path.is_absolute())
    {
        return Err("Scratch folder must be an absolute path".to_owned());
    }
    Ok(())
}

/// Load `disk-spill.json` from `dir`. Missing files return `Off` with no
/// override; corrupt files report an error without modifying them.
pub fn load(dir: Option<&Path>) -> Result<SpillSettings, String> {
    let Some(dir) = dir else {
        return Ok(SpillSettings::default());
    };
    let path = dir.join(FILE_NAME);
    let raw = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SpillSettings::default());
        }
        Err(error) => {
            return Err(format!("Cannot read disk spill setting: {error}"));
        }
    };
    let settings: SpillSettings = serde_json::from_str(&raw)
        .map_err(|_| "Invalid disk spill setting in Settings > General")?;
    validate_dir(settings.dir.as_deref())?;
    Ok(settings)
}

/// Atomically save `disk-spill.json` in `dir`, keeping the prior setting
/// intact if writing fails (for example on a full disk).
pub fn save(
    dir: Option<&Path>,
    settings: &SpillSettings,
) -> Result<(), String> {
    validate_dir(settings.dir.as_deref())?;
    let dir =
        dir.ok_or_else(|| "No settings directory is available".to_owned())?;
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let mut encoded = serde_json::to_string_pretty(settings)
        .map_err(|error| error.to_string())?;
    encoded.push('\n');
    let mut file = tempfile::NamedTempFile::new_in(dir)
        .map_err(|error| error.to_string())?;
    file.write_all(encoded.as_bytes())
        .map_err(|error| error.to_string())?;
    file.persist(dir.join(FILE_NAME))
        .map_err(|error| error.error.to_string())?;
    Ok(())
}

/// Privacy-safe summary for Settings › Diagnostics (never includes paths).
///
/// When a scanned tree is displayed (`active`), its own spill policy is paired
/// with its `SpillStats`; if `next` differs in enabled mode (the user toggled
/// Disk spill after scanning), the pending next-scan mode is noted separately.
pub fn summary(
    next: &SpillPolicy,
    active: Option<(&SpillPolicy, SpillStats)>,
) -> String {
    let Some((tree_policy, stats)) = active else {
        return mode_label(next).to_owned();
    };
    let mut text = match tree_policy {
        SpillPolicy::Off => "Off".to_owned(),
        SpillPolicy::Bounded(_) if stats.spilled_bytes() > 0 => {
            let mut detail = format!(
                "{} spilled, {} written",
                human_bytes(stats.spilled_bytes()),
                human_bytes(stats.bytes_written),
            );
            if let Some(reason) = stats.fallback {
                detail.push_str("; ");
                detail.push_str(fallback_label(reason));
            }
            format!("Bounded ({detail})")
        }
        SpillPolicy::Bounded(_) => match stats.fallback {
            Some(reason) => {
                format!("Bounded (kept in RAM: {})", fallback_label(reason))
            }
            None => "Bounded (kept in RAM)".to_owned(),
        },
    };
    let next_enabled = matches!(next, SpillPolicy::Bounded(_));
    let tree_enabled = matches!(tree_policy, SpillPolicy::Bounded(_));
    if next_enabled != tree_enabled {
        let pending = format!("next scan: {}", mode_label(next));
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
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        // A restart must read the last successful write; failed writes must
        // never corrupt or replace the previously saved spill configuration.
        #[test]
        fn saved_spill_settings_follow_the_last_successful_write(
            steps in prop::collection::vec(
                (any::<bool>(), prop::option::of("[a-z0-9_-]{1,12}"), any::<bool>()),
                1..24,
            )
        ) {
            let dir = tempfile::tempdir().expect("settings");
            let mut model = SpillSettings::default();
            prop_assert_eq!(&load(Some(dir.path())).expect("missing"), &model);
            for (enabled, sub, fails) in steps {
                let next = SpillSettings {
                    enabled,
                    dir: sub.map(|name| dir.path().join(name)),
                };
                if fails {
                    let blocker = dir.path().join("blocker");
                    std::fs::write(&blocker, "not a dir").expect("blocker");
                    prop_assert!(save(Some(&blocker), &next).is_err());
                } else {
                    save(Some(dir.path()), &next).expect("save");
                    model = next;
                }
                let loaded = load(Some(dir.path())).expect("reload");
                prop_assert_eq!(&loaded, &model);
                let policy = loaded.to_policy();
                if model.enabled {
                    let expected = SpillPolicy::Bounded(SpillBudget {
                        dir: model.dir.clone(),
                        ..SpillBudget::default()
                    });
                    prop_assert_eq!(policy, expected);
                } else {
                    prop_assert_eq!(policy, SpillPolicy::Off);
                }
            }
        }
    }

    #[test]
    fn corrupt_or_relative_spill_settings_fail_without_rewriting() {
        let dir = tempfile::tempdir().expect("settings");
        let file = dir.path().join(FILE_NAME);
        std::fs::write(&file, "{not json").expect("corrupt");
        assert!(load(Some(dir.path())).is_err());
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "{not json");

        let relative = SpillSettings {
            enabled: true,
            dir: Some(PathBuf::from("relative/scratch")),
        };
        assert!(save(Some(dir.path()), &relative).is_err());
        std::fs::write(&file, r#"{"enabled":true,"dir":"relative/scratch"}"#)
            .expect("relative json");
        assert!(load(Some(dir.path())).is_err());
    }

    #[test]
    fn diagnostics_summary_never_exposes_paths() {
        let secret = PathBuf::from("/Users/alice/private-scratch");
        let policy = SpillPolicy::Bounded(SpillBudget {
            dir: Some(secret),
            ..SpillBudget::default()
        });
        for active in [
            None,
            Some((&policy, SpillStats::default())),
            Some((
                &policy,
                SpillStats {
                    bytes_written: 10 * 1024 * 1024,
                    nodes_spilled_bytes: 8 * 1024 * 1024,
                    fallback: Some(SpillFallback::BudgetReached),
                    ..SpillStats::default()
                },
            )),
            Some((
                &policy,
                SpillStats {
                    fallback: Some(SpillFallback::LowFreeSpace),
                    ..SpillStats::default()
                },
            )),
        ] {
            let text = summary(&policy, active);
            assert!(!text.contains("alice"), "{text}");
            assert!(!text.contains("private-scratch"), "{text}");
        }
        assert_eq!(summary(&SpillPolicy::Off, None), "Off");
        // Switching next-scan policy never misattributes live tree stats.
        assert_eq!(
            summary(&policy, Some((&SpillPolicy::Off, SpillStats::default()))),
            "Off (next scan: Bounded)"
        );
        let spilled = SpillStats {
            bytes_written: 4 * 1024 * 1024,
            nodes_spilled_bytes: 4 * 1024 * 1024,
            ..SpillStats::default()
        };
        let pending_off = summary(&SpillPolicy::Off, Some((&policy, spilled)));
        assert!(pending_off.starts_with("Bounded ("), "{pending_off}");
        assert!(pending_off.contains("spilled"), "{pending_off}");
        assert!(pending_off.ends_with("; next scan: Off)"), "{pending_off}");
    }
}
