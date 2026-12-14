//! Compact scan snapshots: explicit Save / Open and an on-by-default
//! per-root scan cache under the OS user cache directory for fast startup.
//!
//! Automatic per-root caching is on by default (matching upstream disktree) and
//! can be disabled or cleared in Settings › General (or bypassed on launch with
//! `--fresh` / `--no-cache`). Snapshots use `disktree_core::snapshot`'s
//! read-only `mmap` container with `0700`/`0600` permissions, live free-space
//! guardrails, and retention/size caps.
//!
//! A rehydrated snapshot stays clearly flagged via [`SnapshotOrigin`]: the
//! window shows its age, warns on marking, offers quick actions to re-scan the
//! selected folder or full root, reports cached status over MCP, and preserves
//! live on-disk removal preflight verification (Invariants 11 and 12).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use disktree_core::access::file_table_readable;
use disktree_core::path_style::PathStyle;
use disktree_core::snapshot::{
    self, CachePolicy, DEFAULT_CACHE_MAX_AGE_SECS, LoadedSnapshot,
    SNAPSHOT_EXTENSION, SnapshotCache, SnapshotMeta, SnapshotOptions,
};
use disktree_core::space::{device_for, volume_root_for};
use disktree_core::tree::SpillBudget;
use gpui_kit::{Context, Global};
use gpui_omarchy::Status;

use crate::meter::read as space_info;
use crate::state::{Disktree, Screen, View, now_seconds};

const ON: &str = "on";
const OFF: &str = "off";

/// Global notification emitted when Settings toggles scan snapshot caching so
/// open windows reload the preference.
pub struct Saved;

impl Global for Saved {}

/// Provenance of a tree loaded from disk rather than scanned live in this
/// session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotOrigin {
    /// Path of the `.pwrdisk` file backing this tree.
    pub path: PathBuf,
    /// Unix seconds when the snapshot was originally scanned.
    pub scanned_at: i64,
    /// True when rehydrated from the opt-in per-root cache; false when opened
    /// explicitly via File › Open Scan Snapshot.
    pub cached: bool,
}

/// Where the scan-cache preference is stored (`on` by default).
pub fn settings_path() -> Option<PathBuf> {
    crate::power::config_base().map(|base| base.join("pwrdisk/scan-cache"))
}

/// Load the scan-cache preference: **true (on) by default**.
pub fn load(path: &Path) -> io::Result<bool> {
    match std::fs::read_to_string(path) {
        Ok(value) => match value.trim() {
            ON => Ok(true),
            OFF => Ok(false),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown scan cache setting",
            )),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

pub fn save(path: &Path, on: bool) -> io::Result<()> {
    crate::power::write_setting(path, if on { ON } else { OFF })
}

/// Human-readable relative age for a snapshot timestamp (`just now`, `5 min ago`,
/// `2 h ago`, `3 d ago`).
#[must_use]
pub fn format_snapshot_age(now: i64, scanned_at: i64) -> String {
    if scanned_at <= 0 {
        return "age unknown".to_owned();
    }
    let secs = (now - scanned_at).max(0);
    match secs {
        0..60 => "just now".to_owned(),
        60..3_600 => format!("{} min ago", secs / 60),
        3_600..86_400 => format!("{} h ago", secs / 3_600),
        86_400..5_184_000 => format!("{} d ago", secs / 86_400),
        _ => format!("{} mo ago", secs / 2_592_000),
    }
}

/// Compact UTC timestamp for a snapshot tooltip / warning detail.
#[must_use]
pub fn format_snapshot_timestamp(scanned_at: i64) -> String {
    chrono::DateTime::from_timestamp(scanned_at, 0).map_or_else(
        || format!("{scanned_at}s"),
        |dt| dt.format("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

impl Disktree {
    /// Whether the tree currently on screen was rehydrated from a saved or
    /// cached snapshot rather than scanned live in this session.
    pub const fn is_cached_snapshot(&self) -> bool {
        self.snapshot_origin.is_some()
    }

    /// Short badge label for the explore header when showing a snapshot.
    #[must_use]
    pub fn snapshot_badge_label(&self) -> Option<String> {
        let origin = self.snapshot_origin.as_ref()?;
        let age = format_snapshot_age(now_seconds(), origin.scanned_at);
        let ts = format_snapshot_timestamp(origin.scanned_at);
        let prefix = if origin.cached {
            "Cached snapshot"
        } else {
            "Saved snapshot"
        };
        Some(format!("{prefix} \u{00b7} {age} ({ts})"))
    }

    /// Clear staleness warning shown when marking or reviewing a cached tree.
    #[must_use]
    pub fn snapshot_staleness_warning(&self) -> Option<String> {
        let origin = self.snapshot_origin.as_ref()?;
        let age = format_snapshot_age(now_seconds(), origin.scanned_at);
        Some(format!(
            "Cached snapshot from {age}: sizes and files may have changed on \
             disk. Removal preflight re-verifies every path live before \
             touching disk."
        ))
    }

    /// Reload the scan-cache preference after Settings changes it.
    pub(crate) fn reload_snapshot_cache_setting(&mut self) {
        self.cache_snapshots = self
            .snapshot_settings_path
            .as_deref()
            .is_none_or(|path| load(path).unwrap_or(true));
    }

    /// Why the current tree cannot be saved as a snapshot right now, or `None`.
    pub const fn snapshot_save_refusal(&self) -> Option<&'static str> {
        if self.remote.is_some() {
            Some("Scan snapshots cover this computer only, not SSH hosts.")
        } else if self.is_indexing() {
            Some("The scan is still running. Save a snapshot when it finishes.")
        } else if self.run.is_some() {
            Some("A removal is running. Rescan when it ends, then save.")
        } else if !self.removed.is_empty() {
            Some(
                "Files were removed since this scan. Rescan before saving a \
                 snapshot.",
            )
        } else if self.tree.is_none() {
            Some(
                "Nothing has been scanned yet, so there is no snapshot to save.",
            )
        } else {
            None
        }
    }

    /// File › Save Scan Snapshot…
    pub fn save_snapshot_prompt(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(reason) = self.snapshot_save_refusal() {
            self.say(reason, Status::Warning, cx);
            return;
        }
        let default_dir = self
            .snapshots_dir
            .clone()
            .or_else(|| self.home.clone())
            .unwrap_or_else(|| self.root_path.clone());
        let filename =
            snapshot::cache_file_name(&self.root_path, self.path_style());
        let chosen = cx.prompt_for_new_path(&default_dir, Some(&filename));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(mut path))) = chosen.await else {
                return;
            };
            if path.extension().is_none() {
                path.set_extension(SNAPSHOT_EXTENSION);
            }
            let _ = this.update(cx, |this, cx| {
                this.save_snapshot_to(path, cx);
            });
        })
        .detach();
    }

    /// Save the active tree to `path` off the UI thread with free-space
    /// guardrails.
    pub fn save_snapshot_to(
        &mut self,
        path: PathBuf,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(reason) = self.snapshot_save_refusal() {
            self.say(reason, Status::Warning, cx);
            return;
        }
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let meta = SnapshotMeta {
            root: self.root_path.clone(),
            path_style: self.path_style(),
            options: SnapshotOptions::from(&self.options),
            scanned_at: self.scanned_at,
            scan_elapsed_ms: self
                .scan_elapsed
                .and_then(|d| u64::try_from(d.as_millis()).ok()),
            unreadable: self.progress.errors,
        };
        let dest = path.clone();
        let saved = cx.background_executor().spawn(async move {
            let budget = SpillBudget::default();
            let written =
                snapshot::save_snapshot(&tree, &meta, &dest, Some(&budget));
            drop(tree);
            written
        });
        cx.spawn(async move |this, cx| {
            let result = saved.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(bytes) => {
                    this.say(
                        format!(
                            "Scan snapshot saved ({}) to {}.",
                            disktree_core::size::human_bytes(bytes),
                            this.display_path(&path),
                        ),
                        Status::Success,
                        cx,
                    );
                }
                Err(error) => {
                    this.say_until_closed(
                        format!("Could not save scan snapshot: {error}"),
                        Status::Warning,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// File › Open Scan Snapshot…
    pub fn open_snapshot_prompt(&mut self, cx: &mut Context<'_, Self>) {
        if self.run.is_some() || self.screen == Screen::Running {
            self.say(
                "A removal is running. Wait for it to finish before opening a \
                 snapshot.",
                Status::Warning,
                cx,
            );
            return;
        }
        let chosen = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open Scan Snapshot".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.pop() else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.run.is_some() || this.screen == Screen::Running {
                    this.say(
                        "A removal is running. Wait for it to finish before \
                         opening a snapshot.",
                        Status::Warning,
                        cx,
                    );
                    return;
                }
                this.open_snapshot_async(path, false, cx);
            });
        })
        .detach();
    }

    /// Load and validate a snapshot off the UI thread and rehydrate the window.
    /// Ignores stale completions if another root switch, scan, or newer open
    /// superseded this request before loading finished.
    pub fn open_snapshot_async(
        &mut self,
        path: PathBuf,
        cached: bool,
        cx: &Context<'_, Self>,
    ) {
        let expected_scan_epoch = self.scan_epoch;
        self.snapshot_open_seq = self.snapshot_open_seq.wrapping_add(1);
        let open_seq = self.snapshot_open_seq;
        let load_path = path.clone();
        let loaded = cx
            .background_executor()
            .spawn(async move { snapshot::load_snapshot(&load_path) });
        cx.spawn(async move |this, cx| {
            let result = loaded.await;
            let _ = this.update(cx, |this, cx| {
                if this.scan_epoch != expected_scan_epoch
                    || this.snapshot_open_seq != open_seq
                {
                    return;
                }
                if this.run.is_some() || this.screen == Screen::Running {
                    this.say(
                        "A removal is running. Wait for it to finish before \
                         opening a snapshot.",
                        Status::Warning,
                        cx,
                    );
                    return;
                }
                match result {
                    Ok(snap) => {
                        let _ = this
                            .install_loaded_snapshot(snap, path, cached, cx);
                    }
                    Err(error) => {
                        this.say_until_closed(
                            format!("Could not open scan snapshot: {error}"),
                            Status::Warning,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    /// Synchronously map, validate, and rehydrate a snapshot (used for instant
    /// opt-in cache rehydration and headless tests).
    pub fn load_snapshot_now(
        &mut self,
        path: PathBuf,
        cached: bool,
        cx: &mut Context<'_, Self>,
    ) -> io::Result<()> {
        if self.run.is_some() || self.screen == Screen::Running {
            return Err(io::Error::other("a removal is running"));
        }
        let loaded = snapshot::load_snapshot(&path)?;
        if !self.install_loaded_snapshot(loaded, path, cached, cx) {
            return Err(io::Error::other("a removal is running"));
        }
        Ok(())
    }

    /// Install an already-validated [`LoadedSnapshot`] onto the window.
    /// Returns `false` without mutating state if a removal is currently running.
    pub fn install_loaded_snapshot(
        &mut self,
        loaded: LoadedSnapshot,
        path: PathBuf,
        cached: bool,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if self.run.is_some() || self.screen == Screen::Running {
            self.say(
                "A removal is running. Wait for it to finish before opening a \
                 snapshot.",
                Status::Warning,
                cx,
            );
            return false;
        }
        if let Some(scan) = self.scan.take() {
            scan.cancel();
        }
        self.remote_scan = None;
        self.scan_epoch += 1;
        self.remote = None;
        self.remote_disk = false;
        self.awaiting_root = false;
        self.volumes_open = false;
        if self.path_open {
            self.close_path_bar(cx);
        }
        self.scan_error = None;
        self.scan_preview = None;
        self.preview_updated = None;
        self.remote_progress =
            disktree_core::remote_progress::Progress::default();
        self.report_wanted = None;
        self.report_started = None;
        self.report_landed = None;
        self.space_refresh_in_flight = None;
        self.accessible_progress = None;
        self.space_baseline = None;
        self.scan_started = None;
        self.confirm_open = false;

        let header = loaded.header;
        self.root_path = header.root;
        self.scan_root = self.root_path.clone();
        // Keep runtime-only execution settings (`threads`, `spill`) so opening
        // or rehydrating a snapshot never clobbers Power Efficiency or spill.
        let mut next_options = header.options.to_scan_options();
        next_options.threads = self.options.threads;
        next_options.spill = self.options.spill.clone();
        self.options = next_options;
        self.scanned_at = header.scanned_at;
        self.scan_elapsed = header.scan_elapsed_ms.map(Duration::from_millis);
        self.progress = disktree_core::scan::ScanSnapshot {
            files: header.total_files,
            dirs: header.total_dirs,
            bytes: header.total_bytes,
            errors: header.unreadable,
            finished: true,
            ..Default::default()
        };
        self.space = space_info(&self.root_path).ok();
        self.device = device_for(&self.root_path);
        self.disk_root = volume_root_for(&self.root_path);
        self.file_table = file_table_readable(&self.root_path);

        self.marks.refresh(
            &self.root_path,
            loaded.tree.root(),
            self.options.metric,
            self.path_style(),
        );
        self.removed.clear();
        self.unmarked = None;
        self.clear_filter();
        self.legend_matches = None;
        self.legend_epoch += 1;
        self.file_page = 0;
        self.insights.clear();
        self.insights_all = false;
        self.insights_has_more = false;
        self.agent_insights.clear();
        self.git.clear();
        self.checkout = None;
        self.crumbs.clear();
        self.view = View::default();
        self.transition = None;
        self.forget_hover();
        self.selected = None;
        self.screen = Screen::Explore;
        self.snapshot_origin = Some(SnapshotOrigin {
            path,
            scanned_at: header.scanned_at,
            cached,
        });
        self.cached_mark_warned = false;

        self.replace_tree_from_snapshot(Arc::new(loaded.tree), cx);
        cx.notify();
        true
    }

    /// Try to rehydrate a valid, non-expired cached snapshot for `root` when
    /// the opt-in scan cache is enabled and the cached snapshot matches the
    /// window's active scan options. Returns `true` when loaded.
    pub fn try_rehydrate_cached(
        &mut self,
        root: &Path,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.cache_snapshots
            || self.remote.is_some()
            || self.run.is_some()
            || self.screen == Screen::Running
        {
            return false;
        }
        let Some(dir) = self.snapshots_dir.clone() else {
            return false;
        };
        let cache = SnapshotCache::new(dir);
        let Some(found) = cache.find_for_root(
            root,
            PathStyle::Native,
            now_seconds(),
            DEFAULT_CACHE_MAX_AGE_SECS,
        ) else {
            return false;
        };
        if found.header.options != SnapshotOptions::from(&self.options) {
            return false;
        }
        self.load_snapshot_now(found.path, true, cx).is_ok()
    }

    /// Persist a freshly completed local scan to the opt-in per-root cache off
    /// the UI thread when `cache_snapshots` is enabled.
    pub(crate) fn maybe_cache_landed_scan(&self, cx: &Context<'_, Self>) {
        if !self.cache_snapshots
            || self.remote.is_some()
            || self.snapshot_origin.is_some()
            || !self.removed.is_empty()
        {
            return;
        }
        let (Some(tree), Some(dir)) =
            (self.tree.clone(), self.snapshots_dir.clone())
        else {
            return;
        };
        let meta = SnapshotMeta {
            root: self.root_path.clone(),
            path_style: self.path_style(),
            options: SnapshotOptions::from(&self.options),
            scanned_at: self.scanned_at,
            scan_elapsed_ms: self
                .scan_elapsed
                .and_then(|d| u64::try_from(d.as_millis()).ok()),
            unreadable: self.progress.errors,
        };
        let now = now_seconds();
        cx.background_executor()
            .spawn(async move {
                let cache = SnapshotCache::new(dir);
                let policy = CachePolicy::default();
                let _ = cache.save_for_root(&tree, &meta, &policy, now);
                drop(tree);
            })
            .detach();
    }

    /// Delete any cached snapshot for the current root (called when files are
    /// removed so the next launch never rehydrates pre-removal sizes).
    pub(crate) fn invalidate_cached_snapshot(&self) {
        if self.remote.is_some() {
            return;
        }
        let Some(dir) = self.snapshots_dir.clone() else {
            return;
        };
        let _ = SnapshotCache::new(dir)
            .invalidate_root(&self.root_path, self.path_style());
    }

    /// The directory that the quick "Rescan folder" action targets: the
    /// selected directory if a directory is selected, otherwise the directory
    /// currently open on screen.
    #[must_use]
    pub fn rescan_target_directory(&self) -> PathBuf {
        if let Some(sel) = self.selected.as_deref()
            && let Some(node) = self.node_at(sel)
            && node.is_dir()
            && let Some(path) = self.path_at(sel)
        {
            return path;
        }
        self.current_path()
    }

    /// Quick action: run a fresh live scan of the selected directory (or
    /// current directory if a file is selected), leaving cached mode.
    pub fn rescan_selected_directory(&mut self, cx: &mut Context<'_, Self>) {
        if self.run.is_some() {
            return;
        }
        let target = self.rescan_target_directory();
        self.snapshot_origin = None;
        self.cached_mark_warned = false;
        self.screen = Screen::Explore;
        self.set_root_live(target, cx);
    }

    /// Quick action: run a fresh live scan of the full scanned root, leaving
    /// cached mode.
    pub fn rescan_full_root(&mut self, cx: &mut Context<'_, Self>) {
        if self.run.is_some() {
            return;
        }
        self.snapshot_origin = None;
        self.cached_mark_warned = false;
        self.screen = Screen::Explore;
        self.start_scan(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_cache_setting_is_on_by_default_and_round_trips() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("pwrdisk/scan-cache");
        assert!(load(&path).expect("missing"), "on by default");
        for on in [false, true, false] {
            save(&path, on).expect("save");
            assert_eq!(load(&path).expect("load"), on);
        }
        std::fs::write(&path, "invalid\n").expect("corrupt");
        assert_eq!(
            load(&path).expect_err("corrupt").kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn snapshot_age_formats_cleanly() {
        assert_eq!(format_snapshot_age(1000, 975), "just now");
        assert_eq!(format_snapshot_age(1000, 700), "5 min ago");
        assert_eq!(format_snapshot_age(10_000, 2_800), "2 h ago");
        assert_eq!(format_snapshot_age(300_000, 40_000), "3 d ago");
        assert_eq!(format_snapshot_age(1000, 0), "age unknown");
    }
}
