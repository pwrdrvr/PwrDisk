//! The script is data, with bounded dimensions, times and output names.

use std::collections::HashSet;

use anyhow::{Result, ensure};
use disktree_core::classify::Category;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub size: [u16; 2],
    pub theme: Theme,
    /// Weigh files by apparent length, as the toolbar's Apparent size does.
    /// A fixture of sparse files can then stand in for a large disk.
    #[serde(default)]
    pub apparent_size: bool,
    /// Draw what a release install draws, for the product pages: About
    /// shows a release, and Agents (MCP) names the installed app rather
    /// than this checkout's binary.
    #[serde(default)]
    pub marketing: bool,
    pub steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    TokyoNight,
    FlexokiLight,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    /// Settings, on `pane` (General unless given).
    Settings {
        #[serde(default)]
        pane: Option<SettingsPane>,
    },
    /// Usage History over two invented reports of the fixture root, Before
    /// and After picked; `compare` also runs the comparison.
    UsageHistory {
        #[serde(default)]
        compare: bool,
    },
    /// The Logs window over an invented `main.log`, written beside the
    /// fixture root: no line is read from this computer.
    Logs,
    Hover {
        at: [f32; 2],
    },
    Click {
        at: [f32; 2],
    },
    /// The left button pressed at `from` (`clicks` in a row, one unless
    /// given), held through `moves` moves along the line to `to`, and let
    /// go there.
    Drag {
        from: [f32; 2],
        to: [f32; 2],
        #[serde(default = "one")]
        clicks: usize,
        #[serde(default = "eight")]
        moves: u16,
    },
    /// One trackpad swipe at `at`: `events` events of `pixels` each, the
    /// first began and the last ended, with no time between them.
    Scroll {
        at: [f32; 2],
        pixels: f32,
        events: u16,
    },
    Wait {
        ms: u64,
    },
    Setup {
        state: State,
    },
    Capture {
        name: String,
        #[serde(default)]
        pointer: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsPane {
    General,
    Updates,
    Safety,
    Agents,
    Diagnostics,
    About,
}

impl SettingsPane {
    pub const fn pane(self) -> crate::settings::Pane {
        use crate::settings::Pane;
        match self {
            Self::General => Pane::General,
            Self::Updates => Pane::Updates,
            Self::Safety => Pane::Safety,
            Self::Agents => Pane::Agents,
            Self::Diagnostics => Pane::Diagnostics,
            Self::About => Pane::About,
        }
    }
}

/// The longest agent name a scenario may give, in characters: the header's
/// pill is sized for a client name such as "Claude Code".
const AGENT_NAME_MAX: usize = 24;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum State {
    /// `client` connected over a stand-in link that nothing else can
    /// reach, as an MCP client's hello would. Later agent marks update
    /// what it last did.
    Agent {
        client: String,
    },
    SizeUnits {
        units: String,
    },
    Legend {
        kind: String,
    },
    Select {
        path: String,
    },
    CrumbMenu {
        path: String,
    },
    Mark {
        path: String,
    },
    AgentMark {
        path: String,
    },
    Removed {
        path: String,
    },
    Review,
    PermanentReview,
    CleanupReview,
    SystemFolders,
    DiskCapacity,
    // Invented free space, in decimal GB, on the sparse Studio image.
    DiskFree {
        gb: u16,
    },
    RemovalCheck,
    RemovalRefused,
    /// Paused at an invented read-only directory in the second mark.
    RemovalReadOnly,
    /// Done, after Stop answered that.
    RemovalReadOnlyStopped,
    FileList,
    Help,
    Chooser,
    ChooserRecent,
    CachedSnapshot,
    ScanFailed,
}

impl Scenario {
    pub fn parse(json: &str) -> Result<Self> {
        let scenario: Self = serde_json::from_str(json)?;
        scenario.validate()?;
        Ok(scenario)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.size.iter().all(|n| (320..=2560).contains(n)),
            "size must be 320..2560 logical pixels per side"
        );
        ensure!(
            !self.steps.is_empty() && self.steps.len() <= 256,
            "a scenario needs 1..256 steps"
        );
        let mut names = HashSet::new();
        let mut moved = false;
        for step in &self.steps {
            match step {
                Step::Settings { pane } => {
                    // Diagnostics lists this build's checkout and host, and
                    // Updates says a checkout build was not installed from
                    // a release: neither is what a release install shows.
                    ensure!(
                        !(self.marketing
                            && matches!(
                                pane,
                                Some(
                                    SettingsPane::Diagnostics
                                        | SettingsPane::Updates
                                )
                            )),
                        "marketing scenarios cannot show Diagnostics or \
                         Updates"
                    );
                }
                Step::UsageHistory { .. } | Step::Logs => {}
                Step::Drag {
                    from,
                    to,
                    clicks,
                    moves,
                } => {
                    ensure!(
                        from.iter()
                            .chain(to)
                            .zip(self.size.iter().cycle())
                            .all(|(&v, &side)| {
                                v.is_finite() && v >= 0.0 && v < f32::from(side)
                            }),
                        "pointer must be inside the logical window"
                    );
                    ensure!(
                        (1..=3).contains(clicks),
                        "a drag starts with 1..3 clicks"
                    );
                    ensure!(
                        (1..=200).contains(moves),
                        "a drag needs 1..200 moves"
                    );
                    moved = true;
                }
                Step::Scroll { at, pixels, events } => {
                    ensure!(
                        at.iter().zip(self.size).all(|(&v, side)| {
                            v.is_finite() && v >= 0.0 && v < f32::from(side)
                        }),
                        "pointer must be inside the logical window"
                    );
                    moved = true;
                    ensure!(
                        pixels.is_finite() && pixels.abs() <= 200.0,
                        "scroll pixels must be at most 200 per event"
                    );
                    ensure!(
                        (1..=600).contains(events),
                        "a swipe needs 1..600 events"
                    );
                }
                Step::Hover { at } | Step::Click { at } => {
                    ensure!(
                        at.iter().zip(self.size).all(|(&v, side)| {
                            v.is_finite() && v >= 0.0 && v < f32::from(side)
                        }),
                        "pointer must be inside the logical window"
                    );
                    moved = true;
                }
                Step::Wait { ms } => {
                    ensure!(*ms <= 60_000, "wait must be at most 60000 ms");
                }
                Step::Capture { name, pointer } => {
                    ensure!(
                        output_name(name),
                        "capture name must be a simple .png filename"
                    );
                    ensure!(names.insert(name), "duplicate capture {name}");
                    ensure!(
                        !pointer || moved,
                        "move the pointer before drawing it"
                    );
                }
                Step::Setup { state } => match state {
                    State::SizeUnits { units } => {
                        ensure!(
                            disktree_core::size::SizeUnits::parse(units)
                                .is_some(),
                            "unknown size units"
                        );
                    }
                    State::Legend { kind } => {
                        ensure!(
                            Category::LEGEND.iter().any(|k| k.name() == kind),
                            "unknown legend kind: {kind}"
                        );
                    }
                    State::Select { path }
                    | State::CrumbMenu { path }
                    | State::Mark { path }
                    | State::AgentMark { path }
                    | State::Removed { path } => {
                        // Scenario paths are portable POSIX fixture paths;
                        // no spelling may escape the explicitly scanned root.
                        ensure!(
                            !path.contains('\\')
                                && path.split('/').all(|part| {
                                    !part.is_empty()
                                        && part != "."
                                        && part != ".."
                                }),
                            "setup path must be relative to the fixture root"
                        );
                    }
                    State::DiskFree { gb } => {
                        ensure!(*gb > 0, "free space must be positive");
                    }
                    State::Agent { client } => {
                        ensure!(
                            !client.trim().is_empty()
                                && client.trim() == client
                                && client.chars().count() <= AGENT_NAME_MAX
                                && !client.chars().any(char::is_control),
                            "agent name must be 1..{AGENT_NAME_MAX} \
                             printable characters"
                        );
                    }
                    State::Review
                    | State::PermanentReview
                    | State::CleanupReview
                    | State::SystemFolders
                    | State::DiskCapacity
                    | State::RemovalCheck
                    | State::RemovalRefused
                    | State::RemovalReadOnly
                    | State::RemovalReadOnlyStopped
                    | State::FileList
                    | State::Help
                    | State::Chooser
                    | State::ChooserRecent
                    | State::CachedSnapshot
                    | State::ScanFailed => {}
                },
            }
        }
        ensure!(!names.is_empty(), "scenario has no captures");
        Ok(())
    }
}

const fn one() -> usize {
    1
}

const fn eight() -> u16 {
    8
}

fn output_name(name: &str) -> bool {
    name.strip_suffix(".png").is_some_and(|stem| {
        !stem.is_empty()
            && stem.len() <= 80
            && stem
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    fn script(steps: &serde_json::Value) -> String {
        json!({"size": [1180, 620], "theme": "tokyo_night", "steps": steps})
            .to_string()
    }

    #[test]
    fn apparent_size_is_off_unless_asked() {
        let steps = json!([{"op": "capture", "name": "x.png"}]);
        let plain = script(&steps);
        assert!(!Scenario::parse(&plain).expect("valid").apparent_size);
        let apparent = plain.replacen('{', "{\"apparent_size\": true,", 1);
        assert!(Scenario::parse(&apparent).expect("valid").apparent_size);
        let mistyped = plain.replacen('{', "{\"apparent_size\": 1,", 1);
        assert!(Scenario::parse(&mistyped).is_err());
    }

    #[test]
    fn every_settings_pane_opens_by_its_own_name() {
        // A scenario names a pane as the nav labels it, in snake case; the
        // mapping must not send two names to one pane.
        let names = [
            ("general", "General"),
            ("updates", "Updates"),
            ("safety", "Safety"),
            ("agents", "Agents (MCP)"),
            ("diagnostics", "Diagnostics"),
            ("about", "About"),
        ];
        assert_eq!(names.len(), crate::settings::Pane::ALL.len());
        for (name, label) in names {
            let pane: SettingsPane =
                serde_json::from_value(json!(name)).expect(name);
            assert_eq!(pane.pane().label(), label);
        }
    }

    #[test]
    fn marketing_is_off_unless_asked_and_never_shows_dev_only_panes() {
        let steps = json!([
            {"op": "settings", "pane": "diagnostics"},
            {"op": "capture", "name": "x.png"}
        ]);
        let plain = script(&steps);
        assert!(!Scenario::parse(&plain).expect("valid").marketing);
        let marketing = plain.replacen('{', "{\"marketing\": true,", 1);
        assert!(Scenario::parse(&marketing).is_err());
        let updates = marketing.replace("diagnostics", "updates");
        assert!(Scenario::parse(&updates).is_err());
        let about = marketing.replace("diagnostics", "about");
        assert!(Scenario::parse(&about).expect("valid").marketing);
    }

    #[test]
    fn usage_history_compares_only_when_asked() {
        let scenario = Scenario::parse(&script(&json!([
            {"op": "usage_history"},
            {"op": "usage_history", "compare": true},
            {"op": "capture", "name": "history.png"}
        ])))
        .expect("valid");
        let compares: Vec<bool> = scenario
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::UsageHistory { compare } => Some(*compare),
                _ => None,
            })
            .collect();
        assert_eq!(compares, [false, true]);
        assert!(
            Scenario::parse(&script(&json!([
                {"op": "usage_history", "compare": "yes"},
                {"op": "capture", "name": "history.png"}
            ])))
            .is_err()
        );
    }

    #[test]
    fn parses_all_steps_and_rejects_mistyped_fields() {
        let steps = json!([
            {"op": "settings"},
            {"op": "settings", "pane": "agents"},
            {"op": "setup", "state": {"type": "agent", "client": "Claude Code"}},
            {"op": "setup", "state": {"type": "size_units", "units": "decimal"}},
            {"op": "setup", "state": {"type": "legend", "kind": "code"}},
            {"op": "setup", "state": {"type": "select", "path": "a/b"}},
            {"op": "setup", "state": {"type": "mark", "path": ".cache"}},
            {"op": "setup", "state": {"type": "removed", "path": "a/b"}},
            {"op": "setup", "state": {"type": "review"}},
            {"op": "setup", "state": {"type": "permanent_review"}},
            {"op": "setup", "state": {"type": "file_list"}},
            {"op": "setup", "state": {"type": "help"}},
            {"op": "setup", "state": {"type": "chooser"}},
            {"op": "setup", "state": {"type": "chooser_recent"}},
            {"op": "setup", "state": {"type": "system_folders"}},
            {"op": "setup", "state": {"type": "disk_capacity"}},
            {"op": "setup", "state": {"type": "disk_free", "gb": 21}},
            {"op": "setup", "state": {"type": "removal_check"}},
            {"op": "setup", "state": {"type": "removal_refused"}},
            {"op": "setup", "state": {"type": "removal_read_only"}},
            {"op": "logs"},
            {"op": "hover", "at": [100, 200]},
            {"op": "click", "at": [100, 200]},
            {"op": "drag", "from": [57, 146], "to": [57, 246]},
            {"op": "drag", "from": [600, 246], "to": [600, 246], "clicks": 2,
             "moves": 1},
            {"op": "scroll", "at": [100, 200], "pixels": 5.0, "events": 24},
            {"op": "wait", "ms": 900},
            {"op": "capture", "name": "hover.png", "pointer": true}
        ]);
        let json = script(&steps);
        let parsed = Scenario::parse(&json).expect("valid scenario");
        assert!(matches!(parsed.theme, Theme::TokyoNight));
        assert_eq!(parsed.steps.len(), steps.as_array().unwrap().len());
        assert!(Scenario::parse(&json.replace("\"ms\"", "\"mss\"")).is_err());
        assert!(
            Scenario::parse(&json.replace("tokyo_night", "unknown")).is_err()
        );
    }

    #[test]
    fn refuses_duplicates_and_unknown_or_unbounded_steps() {
        for steps in [
            json!([]),
            json!([{"op": "wait", "ms": 60_001}]),
            json!([{"op": "capture", "name": "x.png", "pointer": true}]),
            json!([
                {"op": "capture", "name": "x.png"},
                {"op": "capture", "name": "x.png"}
            ]),
            json!([{"op": "setup", "state": {"type": "delete"}}]),
            json!([{"op": "setup", "state": {"type": "size_units", "units": "invalid"}}]),
            json!([{"op": "setup", "state": {"type": "legend", "kind": "x"}}]),
            json!([{"op": "setup", "state": {"type": "disk_free", "gb": 0}}]),
            json!([{"op": "setup", "state": {"type": "disk_free"}}]),
            json!([{"op": "setup", "state": {"type": "disk_free", "gb": -1}}]),
            json!([{"op": "settings", "pane": "network"}]),
            json!([{"op": "setup", "state": {"type": "agent", "client": ""}}]),
            json!([{"op": "setup", "state": {"type": "agent", "client": " Codex"}}]),
            json!([{"op": "setup", "state": {"type": "agent", "client": "a\nb"}}]),
            json!([{"op": "setup", "state": {"type": "agent",
                "client": "an agent with a very long name"}}]),
        ] {
            assert!(Scenario::parse(&script(&steps)).is_err());
        }
    }

    #[test]
    fn a_drag_stays_in_the_window_and_is_bounded() {
        let drag = |step: serde_json::Value| {
            Scenario::parse(&script(&json!([
                {"op": "logs"},
                step,
                {"op": "capture", "name": "drag.png", "pointer": true}
            ])))
        };
        let parsed = drag(json!({"op": "drag", "from": [1, 2], "to": [3, 4]}))
            .expect("defaults");
        assert!(matches!(
            parsed.steps[1],
            Step::Drag {
                clicks: 1,
                moves: 8,
                ..
            }
        ));
        for step in [
            json!({"op": "drag", "from": [1, 2], "to": [1180, 4]}),
            json!({"op": "drag", "from": [-1, 2], "to": [3, 4]}),
            json!({"op": "drag", "from": [1, 2], "to": [3, 620]}),
            json!({"op": "drag", "from": [1, 2], "to": [3, 4], "clicks": 0}),
            json!({"op": "drag", "from": [1, 2], "to": [3, 4], "clicks": 4}),
            json!({"op": "drag", "from": [1, 2], "to": [3, 4], "moves": 0}),
            json!({"op": "drag", "from": [1, 2], "to": [3, 4], "moves": 201}),
            json!({"op": "drag", "from": [1, 2]}),
            json!({"op": "logs", "path": "/tmp/main.log"}),
        ] {
            assert!(drag(step.clone()).is_err(), "{step}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        // A capture can only write one PNG immediately inside its output
        // directory. The accepted language has no path separators or dots.
        #[test]
        fn capture_names_are_single_portable_filenames(
            name in prop_oneof!["[a-zA-Z0-9_-]{1,80}\\.png", ".{0,100}"]
        ) {
            let accepted = Scenario::parse(&script(&json!([
                {"op": "capture", "name": name}
            ]))).is_ok();
            let expected = name.rsplit_once('.').is_some_and(|(stem, ext)| {
                ext == "png" &&
                (1..=80).contains(&stem.len()) && stem.chars().all(|c| {
                    c.is_ascii_alphanumeric() || c == '-' || c == '_'
                })
            });
            prop_assert_eq!(accepted, expected);
        }

        #[test]
        fn coordinates_obey_window_bounds(x in any::<f32>(), y in any::<f32>()) {
            let accepted = Scenario::parse(&script(&json!([
                {"op": "hover", "at": [x, y]},
                {"op": "capture", "name": "x.png", "pointer": true}
            ]))).is_ok();
            prop_assert_eq!(accepted,
                x.is_finite() && y.is_finite()
                    && (0.0..1180.0).contains(&x)
                    && (0.0..620.0).contains(&y));
        }

        #[test]
        fn relative_setup_paths_never_escape(
            parts in prop::collection::vec(prop_oneof![
                Just("..".to_owned()), Just(".".to_owned()),
                Just(String::new()), "[a-z]{1,8}"
            ], 0..8)
        ) {
            let path = parts.join("/");
            let expected = !parts.is_empty() && parts.iter().all(|p| {
                !p.is_empty() && p != "." && p != ".."
            });
            for kind in
                ["select", "crumb_menu", "mark", "agent_mark", "removed"]
            {
                let accepted = Scenario::parse(&script(&json!([
                    {"op": "setup", "state": {"type": kind, "path": path}},
                    {"op": "capture", "name": "x.png"}
                ]))).is_ok();
                prop_assert_eq!(accepted, expected);
            }
        }

        // A pointer capture requires a preceding move; waits and captures
        // do not invent a pointer position. This models sequences of steps.
        #[test]
        fn pointer_capture_tracks_moves(ops in prop::collection::vec(0_u8..3, 0..30)) {
            let mut steps = vec![];
            let mut moved = false;
            let mut valid = true;
            for (i, op) in ops.into_iter().enumerate() {
                steps.push(match op {
                    0 => { moved = true; json!({"op": "hover", "at": [0, 0]}) }
                    1 => json!({"op": "wait", "ms": 100}),
                    _ => {
                        valid &= moved;
                        json!({"op": "capture", "name": format!("s{i}.png"), "pointer": true})
                    }
                });
            }
            steps.push(json!({"op": "capture", "name": "last.png"}));
            let parsed = Scenario::parse(&script(&json!(steps)));
            prop_assert_eq!(parsed.is_ok(), valid);
            if let Ok(parsed) = parsed {
                prop_assert_eq!(parsed.steps.len(), steps.len());
            }
        }
    }
}
