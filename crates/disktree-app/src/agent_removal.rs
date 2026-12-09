//! Explicit, single-use MCP removal intents. UI automation is never approval.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use disktree_core::cleanup::Approved;
use disktree_core::removal::{ApprovalScope, Target, detect_trash_backend};
use disktree_core::tree::Tree;
use disktree_link::{
    ConfirmedRemoval, PathDecision, RemovalChoice, RemovalPreview, Response,
};
use gpui_kit::Context;

use crate::state::{Disktree, Screen};

const LIFETIME: Duration = Duration::from_mins(5);
static NEXT_PREVIEW: AtomicU64 = AtomicU64::new(0);

/// Only a prepared operation can occupy a connection's single-use slot.
enum Preparation {
    Proposals(RemovalPreview),
    Ready(PreparedRemoval),
}

#[derive(Debug)]
pub struct PreparedRemoval {
    selection: PreviewSelection,
    /// A cache cleanup's confirmed decisions, run as they were previewed.
    cleanup: Option<Box<Approved>>,
    scope: ApprovalScope,
}

/// The data used to correlate a run, including a separately approved UI run.
#[derive(Debug)]
pub struct PreviewSelection {
    preview: RemovalPreview,
    marks: Vec<Target>,
    tree: Weak<Tree>,
    created: Instant,
}

/// Produced only after rechecking the consumed preview against this window.
pub struct ValidatedRemoval(PreparedRemoval);

impl ValidatedRemoval {
    pub(crate) fn into_parts(
        self,
    ) -> (Option<Approved>, ApprovalScope, PreviewSelection) {
        let PreparedRemoval {
            cleanup,
            scope,
            selection,
        } = self.0;
        (cleanup.map(|approved| *approved), scope, selection)
    }
}

impl PreviewSelection {
    fn accepts(&self, request: &ConfirmedRemoval) -> bool {
        let preview = &self.preview;
        self.created.elapsed() <= LIFETIME
            && request.preview_id == preview.preview_id
            && request.mode == preview.mode
            && request.paths == preview.paths
            && !preview.confirmation.is_empty()
            && request.confirmation == preview.confirmation
    }
}

impl Disktree {
    /// Associate a native UI run with a preview only for the same selection,
    /// mode and scan. This records an outcome; it never authorizes a run.
    pub(crate) fn track_agent_removal(
        &mut self,
        confirmed: Option<PreviewSelection>,
    ) {
        let matches = |prepared: &PreviewSelection| {
            prepared.preview.root == self.root_path
                && prepared.preview.mode.mode() == self.removal_mode
                && prepared.marks == self.marks.items()
                && self.tree.as_ref().is_some_and(|tree| {
                    Weak::ptr_eq(&Arc::downgrade(tree), &prepared.tree)
                })
                && prepared.preview.paths.iter().eq(self
                    .run_list
                    .items
                    .iter()
                    .map(|item| &item.target.path))
        };
        let Some(agent) = &mut self.agent else {
            return;
        };
        let selection = confirmed.filter(matches).or_else(|| {
            if agent
                .removal_preview
                .as_ref()
                .is_some_and(|p| matches(&p.selection))
            {
                return agent.removal_preview.take().map(|p| p.selection);
            }
            // Between protocol calls each connection owns its preview.
            // A native run correlates the newest matching one.
            let connection = agent
                .previews
                .iter()
                .filter(|(_, prepared)| matches(&prepared.selection))
                .max_by_key(|(_, prepared)| prepared.selection.created)
                .map(|(&connection, _)| connection)?;
            agent.previews.remove(&connection).map(|p| p.selection)
        });
        let Some(selection) = selection else { return };
        agent.removal_operation = Some(disktree_link::RemovalOperation {
            preview_id: selection.preview.preview_id,
            mode: selection.preview.mode,
            paths: selection.preview.paths,
            finished: false,
            removed: 0,
            failed: 0,
            pending: self.run_list.items.len(),
        });
        agent.removal_operation_epoch = self.run_epoch;
    }

    pub(crate) fn update_agent_removal(&mut self, finished: bool) {
        if let Some(agent) = &mut self.agent
            && agent.removal_operation_epoch == self.run_epoch
            && let Some(operation) = &mut agent.removal_operation
        {
            let totals = self.run_list.totals();
            operation.finished = finished;
            operation.removed = totals.removed;
            operation.failed = totals.failed_all();
            operation.pending = totals.total - totals.removed - totals.failed;
        }
    }

    pub(crate) fn agent_prepare_removal(
        &mut self,
        mode: RemovalChoice,
        decisions: Option<&[PathDecision]>,
        files: Option<RemovalChoice>,
        cx: &mut Context<'_, Self>,
    ) -> Response {
        // A new preview revokes the previous one even if preparation fails.
        if let Some(agent) = &mut self.agent {
            agent.removal_preview = None;
        }
        if mode == RemovalChoice::OwnerCleanup && self.cleanup_ready().is_err()
        {
            // A failed check says why once; the next request checks again,
            // rather than reporting "preparing" for good.
            if let Some(reason) = self.cleanup_failed() {
                self.cleanup_review = None;
                return Response::error(reason);
            }
            if !self.cleanup_preparing() {
                self.prepare_cleanup(cx);
            }
            return Response::error(self.cleanup_description());
        }
        match self.prepare_removal_intent(mode, decisions, files, Some(cx)) {
            Ok(preparation) => {
                let Some(agent) = &mut self.agent else {
                    return Response::error("No agent link is attached");
                };
                let preview = match preparation {
                    Preparation::Proposals(preview) => preview,
                    Preparation::Ready(prepared) => {
                        let preview = prepared.selection.preview.clone();
                        agent.removal_preview = Some(prepared);
                        preview
                    }
                };
                Response::RemovalPreview(preview)
            }
            Err(reason) => Response::error(reason),
        }
    }

    fn prepare_removal_intent(
        &mut self,
        mode: RemovalChoice,
        decisions: Option<&[PathDecision]>,
        files: Option<RemovalChoice>,
        prepare_cx: Option<&Context<'_, Self>>,
    ) -> Result<Preparation, String> {
        if self.remote.is_some()
            || self.scan.is_some()
            || self.screen == Screen::Running
            || self.restarting
        {
            return Err("Removal requires a complete, idle local scan".into());
        }
        if mode == RemovalChoice::Trash
            && !detect_trash_backend().is_available()
        {
            return Err("Trash is unavailable; permanent deletion requires a new preview and separate user confirmation".into());
        }
        let tree = Arc::clone(
            self.tree.as_ref().ok_or("No complete scan is available")?,
        );
        if mode == RemovalChoice::OwnerCleanup {
            return self.prepare_cleanup_intent(decisions, files, &tree);
        }
        if decisions.is_some() || files.is_some() {
            return Err("Decisions apply only to owner_cleanup".into());
        }
        let plan = {
            // Do not let a previously selected UI mode change the meaning
            // of an MCP raw-removal request.
            disktree_core::removal::plan(self.marks.items(), &self.root_path)
        };
        if !plan.blocked.is_empty() {
            return Err(format!(
                "Removal guards refuse: {}",
                plan.blocked
                    .iter()
                    .map(|blocked| format!(
                        "{}: {}",
                        blocked.path.display(),
                        blocked.reason
                    ))
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
        if plan.is_empty() {
            return Err("Nothing is marked".into());
        }
        let limit = self.reload_policy()?.agent_limit();
        self.refuse_awaiting_approval(&plan)?;
        let volumes = limit.check(&plan.targets)?;
        if let Some(cx) = prepare_cx {
            self.prepare_raw_inspection_for(&plan.targets, cx);
        }
        self.raw_inspection_ready(&plan.targets)?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_nanos();
        let preview = RemovalPreview {
            preview_id: format!(
                "{}-{nonce:x}-{}",
                std::process::id(),
                NEXT_PREVIEW.fetch_add(1, Ordering::Relaxed)
            ),
            root: self.root_path.clone(),
            mode,
            paths: plan
                .targets
                .iter()
                .map(|target| target.path.clone())
                .collect(),
            bytes: plan.bytes(),
            estimate: self.agent_selection_estimate(&plan),
            limit_percent: limit.percent(),
            volumes,
            expires_in_seconds: LIFETIME.as_secs(),
            cleanup: vec![],
            proposals: vec![],
            decisions: vec![],
            files: None,
            confirmation: mode.confirmation().into(),
            consent: String::new(),
        };
        self.bind_preview(preview, None, &plan, &tree)
    }

    /// Past the agent limit there is no preview to confirm: the selection
    /// waits for the person in Review, and the agent is told so. Callers
    /// read Settings › Safety again first, so a limit changed since counts.
    fn refuse_awaiting_approval(
        &self,
        plan: &disktree_core::removal::Plan,
    ) -> Result<(), String> {
        self.awaiting_for(plan)
            .map_or(Ok(()), |awaiting| Err(awaiting.describe()))
    }

    /// A cache cleanup preview. Without decisions it lists what each path
    /// offers and cannot be confirmed; with one decision per marked path it
    /// is a single-use preview of exactly those steps and their phrase.
    fn prepare_cleanup_intent(
        &self,
        decisions: Option<&[PathDecision]>,
        files: Option<RemovalChoice>,
        tree: &Arc<Tree>,
    ) -> Result<Preparation, String> {
        use disktree_core::cleanup::Action;
        let prepared = self.cleanup_ready()?;
        let limit = self.reload_policy()?.agent_limit();
        let files_action = match files {
            None => Action::Skip,
            Some(RemovalChoice::Trash) => {
                if !detect_trash_backend().is_available() {
                    return Err("Trash is unavailable; choose permanent deletion for Delete files, which needs its own confirmation".into());
                }
                Action::Trash
            }
            Some(RemovalChoice::Permanent) => Action::Permanent,
            Some(RemovalChoice::OwnerCleanup) => {
                return Err("Delete files uses trash or permanent".into());
            }
        };
        let approved = match decisions {
            None => None,
            Some(named) => {
                let named: Vec<_> = named
                    .iter()
                    .map(|decision| (decision.path.clone(), decision.action))
                    .collect();
                let decisions = prepared.decisions_for(&named)?;
                Some(prepared.approve(&decisions, files_action)?)
            }
        };
        let (plan, volumes) = match &approved {
            Some(approved) => {
                self.refuse_awaiting_approval(&approved.plan)?;
                (approved.plan.clone(), limit.check(&approved.plan.targets)?)
            }
            None => (disktree_core::removal::Plan::default(), vec![]),
        };
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_nanos();
        let preview = RemovalPreview {
            preview_id: if approved.is_some() {
                format!(
                    "{}-{nonce:x}-{}",
                    std::process::id(),
                    NEXT_PREVIEW.fetch_add(1, Ordering::Relaxed)
                )
            } else {
                String::new()
            },
            root: self.root_path.clone(),
            mode: RemovalChoice::OwnerCleanup,
            paths: plan
                .targets
                .iter()
                .map(|target| target.path.clone())
                .collect(),
            bytes: plan.bytes(),
            estimate: disktree_link::SelectionEstimate::unknown(&plan),
            limit_percent: limit.percent(),
            volumes,
            expires_in_seconds: LIFETIME.as_secs(),
            cleanup: approved.as_ref().map_or_else(Vec::new, |approved| {
                approved
                    .steps
                    .iter()
                    .filter_map(|step| match step {
                        disktree_core::cleanup::Step::Owner(index) => {
                            approved.prepared.operations.get(*index).cloned()
                        }
                        disktree_core::cleanup::Step::Files { .. } => None,
                    })
                    .collect()
            }),
            proposals: prepared.proposals.clone(),
            decisions: approved
                .as_ref()
                .map_or_else(Vec::new, |approved| approved.decisions.clone()),
            files: approved
                .as_ref()
                .filter(|approved| approved.file_steps() > 0)
                .and(files),
            confirmation: approved
                .as_ref()
                .map_or("", |approved| approved.confirmation())
                .into(),
            consent: approved.as_ref().map_or_else(
                || prepared.description(),
                disktree_core::cleanup::Approved::description,
            ),
        };
        match approved {
            None => Ok(Preparation::Proposals(preview)),
            Some(approved) => {
                self.bind_preview(preview, Some(approved), &plan, tree)
            }
        }
    }

    fn bind_preview(
        &self,
        preview: RemovalPreview,
        cleanup: Option<Approved>,
        plan: &disktree_core::removal::Plan,
        tree: &Arc<Tree>,
    ) -> Result<Preparation, String> {
        Ok(Preparation::Ready(PreparedRemoval {
            scope: ApprovalScope::capture(plan)?,
            cleanup: cleanup.map(Box::new),
            selection: PreviewSelection {
                preview,
                marks: self.marks.items().to_vec(),
                tree: Arc::downgrade(tree),
                created: Instant::now(),
            },
        }))
    }

    pub(crate) fn agent_remove(
        &mut self,
        request: &ConfirmedRemoval,
        cx: &mut Context<'_, Self>,
    ) -> Response {
        if self
            .agent
            .as_ref()
            .and_then(|a| a.removal_operation.as_ref())
            .is_some_and(|operation| {
                operation.preview_id == request.preview_id
                    && operation.mode == request.mode
                    && operation.paths == request.paths
            })
        {
            return Response::State(self.agent_state());
        }
        // Consume before validation: failures and retries need a new preview.
        let Some(prepared) = self
            .agent
            .as_mut()
            .and_then(|agent| agent.removal_preview.take())
        else {
            return Response::error(
                "No unused removal preview; prepare a new preview and obtain user confirmation",
            );
        };
        let validated = match self.validate_agent_removal(prepared, request) {
            Ok(validated) => validated,
            Err(reason) => return Response::error(reason),
        };
        self.removal_mode = request.mode.mode();
        self.confirm_open = false;
        self.rescan_after_removal = request.rescan;
        // Held to the agent limit, not the window's: with the window's Off
        // the preview was checked at the agent limit, and growth since must
        // be refused at the same limit.
        self.begin_agent_removal(validated, cx);
        if self.screen != Screen::Running {
            return Response::error(
                "Removal did not start; inspect status before preparing another preview",
            );
        }
        self.note_agent(None, "started confirmed removal".into());
        Response::State(self.agent_state())
    }

    fn validate_agent_removal(
        &mut self,
        prepared: PreparedRemoval,
        request: &ConfirmedRemoval,
    ) -> Result<ValidatedRemoval, String> {
        let selection = &prepared.selection;
        let preview = &selection.preview;
        if !selection.accepts(request) {
            return Err(
                "Removal confirmation does not match the unexpired preview; obtain a new preview and explicit user confirmation".into(),
            );
        }
        if self.root_path != preview.root
            || self.marks.items() != selection.marks
            || self.tree.as_ref().is_none_or(|tree| {
                !Weak::ptr_eq(&Arc::downgrade(tree), &selection.tree)
            })
        {
            return Err(
                "Scan or marked paths changed after preview; obtain a new preview and user confirmation".into(),
            );
        }
        let decisions: Vec<PathDecision> = preview
            .proposals
            .iter()
            .zip(&preview.decisions)
            .map(|(proposal, action)| PathDecision {
                path: proposal.selected.clone(),
                action: *action,
            })
            .collect();
        let Preparation::Ready(fresh) = self.prepare_removal_intent(
            request.mode,
            (request.mode == RemovalChoice::OwnerCleanup)
                .then_some(decisions.as_slice()),
            preview.files,
            None,
        )?
        else {
            return Err(
                "No confirmed filesystem scope; obtain a new preview".into()
            );
        };
        // Confirmation uses the prepared read-only result. The removal
        // worker independently inspects again before any filesystem write.
        // No later preview may reuse this operation's inspection.
        self.raw_inspection = None;
        let current = &fresh.selection.preview;
        if current.limit_percent != preview.limit_percent
            || current.volumes != preview.volumes
            || current.cleanup != preview.cleanup
            || current.paths != preview.paths
            || current.decisions != preview.decisions
            || current.confirmation != preview.confirmation
        {
            return Err(
                "Removal policy or volume capacity changed; obtain a new preview and user confirmation".into(),
            );
        }
        prepared.scope.check(&fresh.cleanup.as_ref().map_or_else(
            || {
                disktree_core::removal::plan(
                    self.marks.items(),
                    &self.root_path,
                )
            },
            |approved| approved.plan.clone(),
        ))?;
        Ok(ValidatedRemoval(prepared))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expired_or_different_intents_are_not_accepted() {
        let mut prepared = PreviewSelection {
            preview: RemovalPreview {
                preview_id: "fixture-id".into(),
                root: "/fixture".into(),
                mode: RemovalChoice::Permanent,
                paths: vec!["/fixture/junk".into()],
                bytes: 123,
                estimate: disktree_link::SelectionEstimate::unknown(
                    &disktree_core::removal::Plan::default(),
                ),
                limit_percent: 5,
                volumes: vec![],
                expires_in_seconds: LIFETIME.as_secs(),
                cleanup: vec![],
                proposals: vec![],
                decisions: vec![],
                files: None,
                confirmation: RemovalChoice::Permanent.confirmation().into(),
                consent: String::new(),
            },
            marks: vec![],
            tree: Weak::new(),
            created: Instant::now(),
        };
        let request = ConfirmedRemoval {
            rescan: false,
            preview_id: "fixture-id".into(),
            mode: RemovalChoice::Permanent,
            paths: vec!["/fixture/junk".into()],
            confirmation: "PERMANENTLY DELETE".into(),
        };
        assert!(prepared.accepts(&request));
        let mut trash = request.clone();
        trash.mode = RemovalChoice::Trash;
        assert!(!prepared.accepts(&trash));
        let mut extra = request.clone();
        extra.paths.push("/fixture/keep".into());
        assert!(!prepared.accepts(&extra));
        let mut no_confirmation = request.clone();
        no_confirmation.confirmation.clear();
        assert!(!prepared.accepts(&no_confirmation));
        prepared.created = Instant::now()
            .checked_sub(LIFETIME + Duration::from_secs(1))
            .expect("expiration before now");
        assert!(!prepared.accepts(&request));
    }
}
