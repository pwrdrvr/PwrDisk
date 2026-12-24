//! Review and agent previews share the worker's cancellable cache inspection.
//! Results belong to an exact scan and selection; painting only reads them.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use disktree_core::cleanup::RawRefusal;
use disktree_core::removal::{RemovalMode, Target};
use disktree_core::tree::Tree;
use gpui_kit::Context;
use gpui_omarchy::Status;

use crate::state::{Disktree, Screen};

const LIFETIME: Duration = Duration::from_mins(5);
const PREPARING: &str = "Cache inspection is preparing; wait for it to finish before confirming removal";

static NEXT_INSPECTION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub struct RawInspection {
    /// Monotonic request identity (never aliases on coarse or virtual clocks).
    id: u64,
    root: std::path::PathBuf,
    marks: Vec<Target>,
    targets: Vec<Target>,
    tree: Weak<Tree>,
    /// Signals the background `WALK_POOL` walk to stop when this inspection is
    /// replaced, cleared on mark/scan change, or dropped with the window.
    cancel: Arc<AtomicBool>,
    /// Completion time and one typed result per planned mark.
    result: Option<(Instant, Vec<Result<(), RawRefusal>>)>,
}

impl Drop for RawInspection {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl RawInspection {
    fn fresh_at(&self, now: Instant) -> bool {
        self.result.as_ref().is_none_or(|(completed, _)| {
            now.duration_since(*completed) < LIFETIME
        })
    }

    fn complete(&mut self, result: Vec<Result<(), RawRefusal>>, now: Instant) {
        self.result = Some((now, result));
    }

    fn index_of(&self, target: &Target) -> Option<usize> {
        self.targets
            .binary_search_by(|entry| entry.path.cmp(&target.path))
            .ok()
            .filter(|&index| self.targets[index] == *target)
    }

    fn matches(&self, app: &Disktree) -> bool {
        self.root == app.root_path
            && self.marks == app.marks.items()
            && self.fresh_at(Instant::now())
            && app.remote.is_none()
            && app.scan.is_none()
            && app.tree.as_ref().is_some_and(|tree| {
                Weak::ptr_eq(&self.tree, &Arc::downgrade(tree))
            })
    }

    fn has_cache_for(&self, targets: &[Target]) -> bool {
        let Some((_, results)) = &self.result else {
            return false;
        };
        targets.iter().any(|target| {
            self.index_of(target).is_some_and(|index| {
                matches!(results[index], Err(RawRefusal::Cache(_)))
            })
        })
    }
}

impl Disktree {
    pub(crate) fn cancel_pending_raw_inspection(&mut self) {
        if self
            .raw_inspection
            .as_ref()
            .is_some_and(|check| check.result.is_none())
        {
            self.raw_inspection = None;
        }
    }

    pub(crate) fn prepare_raw_inspection(&mut self, cx: &Context<'_, Self>) {
        self.prepare_raw_inspection_for(&self.raw_review_targets(), cx);
    }

    pub(crate) fn prepare_raw_inspection_for(
        &mut self,
        targets: &[Target],
        cx: &Context<'_, Self>,
    ) {
        if self.remote.is_some()
            || self.scan.is_some()
            || self.screen == Screen::Running
            || self.restarting
            || self.marks.is_empty()
        {
            return;
        }
        let Some(tree) = &self.tree else {
            return;
        };
        if targets.is_empty()
            || self.raw_inspection.as_ref().is_some_and(|check| {
                check.matches(self)
                    && targets
                        .iter()
                        .all(|target| check.index_of(target).is_some())
            })
        {
            return;
        }
        let targets = targets.to_vec();
        let id = NEXT_INSPECTION_ID.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        self.raw_inspection = Some(RawInspection {
            id,
            root: self.root_path.clone(),
            marks: self.marks.items().to_vec(),
            targets: targets.clone(),
            tree: Arc::downgrade(tree),
            cancel,
            result: None,
        });
        let path = self.cleanup_path.clone();
        let task = cx.background_executor().spawn(async move {
            let result = disktree_core::cleanup::inspect_raw_cancellable(
                &targets,
                path.as_deref(),
                &worker_cancel,
            );
            (result, Instant::now())
        });
        cx.spawn(async move |this, cx| {
            let (result, completed) = task.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(check) = &mut this.raw_inspection
                    && check.id == id
                    && !check.cancel.load(Ordering::Relaxed)
                {
                    check.complete(result, completed);
                    this.route_inspected_caches(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn raw_inspection_ready(
        &self,
        targets: &[Target],
    ) -> Result<(), String> {
        if targets.is_empty() {
            return Ok(());
        }
        let check = self
            .raw_inspection
            .as_ref()
            .filter(|check| check.matches(self))
            .ok_or(PREPARING)?;
        let (_, results) = check.result.as_ref().ok_or(PREPARING)?;
        for target in targets {
            let index = check.index_of(target).ok_or(PREPARING)?;
            if let Err(refusal) = &results[index] {
                return Err(refusal.reason().to_owned());
            }
        }
        Ok(())
    }

    /// Whether an owner would clean a cache in `targets`, once a current
    /// inspection has asked.
    pub(crate) fn raw_inspection_found_cache(
        &self,
        targets: &[Target],
    ) -> Option<bool> {
        self.raw_inspection
            .as_ref()
            .filter(|check| {
                check.result.is_some()
                    && check.matches(self)
                    && targets
                        .iter()
                        .all(|target| check.index_of(target).is_some())
            })
            .map(|check| check.has_cache_for(targets))
    }

    pub(crate) fn raw_inspection_hint(&self) -> Option<String> {
        self.raw_inspection_ready(&self.raw_review_targets()).err()
    }

    pub(crate) fn route_inspected_caches(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) {
        let targets = self.raw_review_targets();
        if self.screen == Screen::Review
            && self
                .raw_inspection
                .as_ref()
                .filter(|check| check.matches(self))
                .is_some_and(|check| check.has_cache_for(&targets))
        {
            self.removal_mode = RemovalMode::OwnerCleanup;
            self.confirm_open = false;
            self.confirm_plan = None;
            cx.notify();
        }
    }

    fn raw_review_targets(&self) -> Vec<Target> {
        disktree_core::removal::plan_for_review(
            self.marks.items(),
            &self.root_path,
        )
        .targets
    }

    /// Both confirmation and the native removal entry point must wait.
    pub(crate) fn raw_removal_reviewed(
        &mut self,
        targets: &[Target],
        cx: &mut Context<'_, Self>,
    ) -> bool {
        self.prepare_raw_inspection_for(targets, cx);
        match self.raw_inspection_ready(targets) {
            Ok(()) => true,
            Err(reason) => {
                self.route_inspected_caches(cx);
                self.say(reason, Status::Warning, cx);
                cx.notify();
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn pending(targets: Vec<Target>) -> (RawInspection, Arc<AtomicBool>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let check = RawInspection {
            id: NEXT_INSPECTION_ID.fetch_add(1, Ordering::Relaxed),
            root: std::path::PathBuf::new(),
            marks: Vec::new(),
            targets,
            tree: Weak::new(),
            cancel: Arc::clone(&cancel),
            result: None,
        };
        (check, cancel)
    }

    fn sample_target(name: &str) -> Target {
        Target {
            path: std::path::PathBuf::from(format!("/root/{name}")),
            bytes: 1,
            is_dir: true,
            hidden: false,
        }
    }

    /// A walk's duration cannot evict its still-pending request.
    #[test]
    fn pending_raw_inspection_survives_its_result_lifetime() {
        let start = Instant::now();
        let (check, _) = pending(Vec::new());
        assert!(check.fresh_at(start + LIFETIME));
    }

    /// Finishing a slow walk grants a full lifetime to its new result.
    #[test]
    fn slow_raw_inspection_is_fresh_when_it_finishes() {
        let start = Instant::now();
        let (mut check, _) = pending(Vec::new());
        let finished = start + LIFETIME * 2;
        check.complete(vec![Ok(())], finished);
        assert!(check.fresh_at(finished));
        assert!(!check.fresh_at(finished + LIFETIME));
    }

    /// Dropping or replacing an inspection immediately raises its cancel flag.
    #[test]
    fn dropping_raw_inspection_cancels_in_flight_walk() {
        let (check, cancel) = pending(vec![sample_target("a")]);
        assert!(!cancel.load(Ordering::Relaxed));
        drop(check);
        assert!(cancel.load(Ordering::Relaxed));
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// Reference model: pending never ages out; ready expires exactly
        /// one lifetime after completion, independent of queue/walk time.
        #[test]
        fn raw_inspection_freshness_follows_completion_model(
            walk_seconds in 0_u64..3_600,
            idle_seconds in 0_u64..900,
            outcome in 0_u8..3,
        ) {
            let start = Instant::now();
            let target = sample_target("a");
            let (mut check, _) = pending(vec![target.clone()]);
            let finished = start + Duration::from_secs(walk_seconds);
            prop_assert!(check.fresh_at(finished));
            let result = match outcome {
                0 => Ok(()),
                1 => Err(RawRefusal::Cache("cache".into())),
                _ => Err(RawRefusal::Blocked("permission denied".into())),
            };
            check.complete(vec![result], finished);
            let idle = Duration::from_secs(idle_seconds);
            prop_assert_eq!(check.fresh_at(finished + idle), idle < LIFETIME);
            // Only `RawRefusal::Cache` routes Review to Cache cleanup;
            // `RawRefusal::Blocked` keeps raw removal blocked in place.
            prop_assert_eq!(
                check.has_cache_for(std::slice::from_ref(&target)),
                outcome == 1
            );
        }

        /// State-machine model: random prepare/replace/complete/drop/expire
        /// sequences never alias IDs, always cancel superseded walks on
        /// replacement or drop, ignore stale completions, and route only on
        /// `RawRefusal::Cache`.
        #[test]
        fn raw_inspection_lifecycle_state_machine(
            ops in prop::collection::vec(
                (0_u8..5, 0_u8..3, 0_u64..400),
                1..40,
            ),
        ) {
            let mut now = Instant::now();
            let mut active: Option<RawInspection> = None;
            let mut spawned: Vec<(u64, Arc<AtomicBool>, Vec<Target>)> = Vec::new();
            let targets = vec![sample_target("a"), sample_target("b")];

            for (op, outcome, advance_secs) in ops {
                now += Duration::from_secs(advance_secs);
                match op {
                    0 => {
                        // Start a new inspection, superseding any existing one.
                        let (check, cancel) = pending(targets.clone());
                        let id = check.id;
                        // IDs are strictly monotonic across all spawns.
                        if let Some((prev_id, _, _)) = spawned.last() {
                            prop_assert!(id > *prev_id);
                        }
                        let replaced_id = active.as_ref().map(|c| c.id);
                        active = Some(check);
                        if let Some(old_id) = replaced_id {
                            let old_cancel = spawned
                                .iter()
                                .find(|(sid, _, _)| *sid == old_id)
                                .expect("previous spawn")
                                .1
                                .load(Ordering::Relaxed);
                            prop_assert!(old_cancel, "superseded walk must be cancelled");
                        }
                        spawned.push((id, cancel, targets.clone()));
                    }
                    1 => {
                        // Complete the current inspection.
                        if let Some(check) = &mut active
                            && !check.cancel.load(Ordering::Relaxed)
                        {
                            let r0 = match outcome {
                                0 => Ok(()),
                                1 => Err(RawRefusal::Cache("uv".into())),
                                _ => Err(RawRefusal::Blocked("EACCES".into())),
                            };
                            check.complete(vec![r0, Ok(())], now);
                            prop_assert_eq!(
                                check.has_cache_for(&targets),
                                outcome == 1
                            );
                        }
                    }
                    2 => {
                        // Stale completion from an older spawned id must be ignored.
                        if spawned.len() >= 2
                            && let Some(check) = &active
                        {
                            let stale_id = spawned[0].0;
                            if stale_id != check.id {
                                prop_assert!(spawned[0].1.load(Ordering::Relaxed));
                            }
                        }
                    }
                    3 => {
                        // Clear (e.g. marks changed or scan started).
                        let cleared_id = active.as_ref().map(|c| c.id);
                        active = None;
                        if let Some(old_id) = cleared_id {
                            let cancelled = spawned
                                .iter()
                                .find(|(sid, _, _)| *sid == old_id)
                                .expect("cleared spawn")
                                .1
                                .load(Ordering::Relaxed);
                            prop_assert!(cancelled, "cleared walk must be cancelled");
                        }
                    }
                    _ => {
                        // Check freshness invariant at current time.
                        if let Some(check) = &active {
                            let expected_fresh = match &check.result {
                                None => true,
                                Some((completed, _)) => {
                                    now.duration_since(*completed) < LIFETIME
                                }
                            };
                            prop_assert_eq!(check.fresh_at(now), expected_fresh);
                        }
                    }
                }
            }
            drop(active);
            // Every spawned walk is cancelled once the inspection is dropped.
            for (_, cancel, _) in &spawned {
                prop_assert!(cancel.load(Ordering::Relaxed));
            }
        }
    }
}
