//! Turn rollback review flow for the agent panel: a pure state machine plus the
//! labels used to describe a preview, its conflicts, and its failures.

use mera_app_host::AppHostError;
use mera_app_host::file_history::{TurnRollbackAction, TurnRollbackOutcome, TurnRollbackPreview};

/// Why a rollback preview or apply failed, classified from the bridge error so
/// the panel can decide whether the stored preview is still usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RollbackFailure {
    /// The plan expired: the user must review a fresh preview.
    Expired,
    /// The plan id is unknown for this turn and project.
    Invalid,
    /// A conflicting file changed again after the preview was prepared.
    ConflictChanged,
    /// Conflicts need the explicit acknowledgement before applying.
    ConflictConfirmation,
    /// A blocker makes the turn unrestorable right now.
    Blocked,
    /// The active project moved on; the panel must reopen file history.
    ProjectChanged,
    /// Anything else: keep the preview so the user can retry.
    Other,
}

impl RollbackFailure {
    /// Whether the stored preview is unusable after this failure and must go.
    pub(super) fn clears_preview(self) -> bool {
        matches!(
            self,
            Self::Expired
                | Self::Invalid
                | Self::ConflictChanged
                | Self::ConflictConfirmation
                | Self::Blocked
                | Self::ProjectChanged
        )
    }
}

/// Identity of one in-flight apply request; stale results are ignored.
#[derive(Clone)]
pub(super) struct ApplyToken {
    pub seq: u64,
    pub turn_id: String,
    pub plan_id: String,
    pub confirm_conflicts: bool,
}

struct PreviewState {
    preview: TurnRollbackPreview,
    acknowledged: bool,
}

/// Rollback preview/apply flow owned by the agent panel.
///
/// Every request carries a sequence number: a result that echoes an older
/// sequence, a different turn, or arrives after the project switched is
/// dropped instead of reviving a stale plan.
#[derive(Default)]
pub(super) struct RollbackFlow {
    epoch: u64,
    seq: u64,
    requested_turn: Option<String>,
    preview: Option<PreviewState>,
    busy: bool,
    applying: bool,
    error: Option<String>,
}

impl RollbackFlow {
    pub(super) fn new(epoch: u64) -> Self {
        Self {
            epoch,
            ..Default::default()
        }
    }

    /// Bind the flow to a project epoch; a new epoch drops every pending plan.
    pub(super) fn set_epoch(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.clear();
        }
    }

    /// Drop the preview, error, and any in-flight marker, and invalidate
    /// results that are still on their way back.
    pub(super) fn clear(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        self.requested_turn = None;
        self.preview = None;
        self.busy = false;
        self.applying = false;
        self.error = None;
    }

    /// Start a preview request for `turn_id`; returns the request token that
    /// [`RollbackFlow::offer_preview`] and [`RollbackFlow::preview_failed`]
    /// must echo back. `None` while an apply is in flight.
    pub(super) fn begin_preview(&mut self, turn_id: &str) -> Option<u64> {
        if self.applying {
            return None;
        }
        self.seq = self.seq.wrapping_add(1);
        self.requested_turn = Some(turn_id.to_owned());
        self.preview = None;
        self.busy = true;
        self.error = None;
        Some(self.seq)
    }

    /// Accept a prepared preview when it belongs to the newest request and the
    /// turn that request asked about.
    pub(super) fn offer_preview(&mut self, request_seq: u64, preview: TurnRollbackPreview) -> bool {
        if !self.busy || request_seq != self.seq {
            return false;
        }
        if self.requested_turn.as_deref() != Some(preview.turn_id.as_str()) {
            return false;
        }
        self.busy = false;
        self.error = None;
        self.preview = Some(PreviewState {
            preview,
            acknowledged: false,
        });
        true
    }

    /// Record a failed preview request; returns whether the failure was current.
    pub(super) fn preview_failed(&mut self, request_seq: u64, message: String) -> bool {
        if !self.busy || request_seq != self.seq {
            return false;
        }
        self.busy = false;
        self.error = Some(message);
        true
    }

    pub(super) fn preview(&self) -> Option<&TurnRollbackPreview> {
        self.preview.as_ref().map(|state| &state.preview)
    }

    /// Whether the listed conflicts were explicitly acknowledged.
    pub(super) fn acknowledged(&self) -> bool {
        self.preview
            .as_ref()
            .is_some_and(|state| state.acknowledged)
    }

    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(super) fn busy(&self) -> bool {
        self.busy
    }

    pub(super) fn applying(&self) -> bool {
        self.applying
    }

    pub(super) fn has_preview(&self) -> bool {
        self.preview.is_some()
    }

    /// Conflicts are listed but not yet acknowledged.
    pub(super) fn needs_confirmation(&self) -> bool {
        self.preview
            .as_ref()
            .is_some_and(|state| !state.preview.conflicts.is_empty() && !state.acknowledged)
    }

    /// Whether the final rollback button may fire: the preview must be
    /// restorable, free of blockers, idle, and either conflict-free or
    /// explicitly acknowledged.
    pub(super) fn can_apply(&self) -> bool {
        let Some(state) = &self.preview else {
            return false;
        };
        !self.busy
            && !self.applying
            && state.preview.restorable
            && state.preview.blockers.is_empty()
            && (state.preview.conflicts.is_empty() || state.acknowledged)
    }

    /// Acknowledge the listed conflicts of the preview with `plan_id`.
    pub(super) fn acknowledge_conflicts(&mut self, plan_id: &str) -> bool {
        let Some(state) = &mut self.preview else {
            return false;
        };
        if state.preview.plan_id != plan_id || state.preview.conflicts.is_empty() {
            return false;
        }
        state.acknowledged = true;
        true
    }

    /// Start applying the current preview. Bumps the sequence so an in-flight
    /// preview or a duplicate click is ignored; `None` unless `can_apply()`.
    pub(super) fn begin_apply(&mut self) -> Option<ApplyToken> {
        if !self.can_apply() {
            return None;
        }
        let state = self.preview.as_ref()?;
        let turn_id = state.preview.turn_id.clone();
        let plan_id = state.preview.plan_id.clone();
        let confirm_conflicts = !state.preview.conflicts.is_empty();
        self.seq = self.seq.wrapping_add(1);
        self.applying = true;
        self.error = None;
        Some(ApplyToken {
            seq: self.seq,
            turn_id,
            plan_id,
            confirm_conflicts,
        })
    }

    /// Finish the apply request identified by `token`.
    ///
    /// Returns the success message when the rollback was applied. Failures
    /// record their message and drop the preview when the plan itself became
    /// unusable, so the user reviews a fresh one.
    pub(super) fn finish_apply(
        &mut self,
        token: &ApplyToken,
        result: Result<TurnRollbackOutcome, (RollbackFailure, String)>,
    ) -> Option<String> {
        if token.seq != self.seq || !self.applying {
            return None;
        }
        self.applying = false;
        match result {
            Ok(outcome) => {
                self.preview = None;
                self.requested_turn = None;
                self.error = None;
                Some(rollback_success_message(&outcome))
            }
            Err((failure, message)) => {
                if failure.clears_preview() {
                    self.preview = None;
                    self.requested_turn = None;
                }
                self.error = Some(message);
                None
            }
        }
    }
}

/// Label for a blocker reported by a rollback preview.
///
/// Blockers arrive as `CODE: detail`; the code maps to a sentence and any
/// detail stays visible in parentheses so the offending folder or path is named.
pub(super) fn blocker_label(blocker: &str) -> String {
    let trimmed = blocker.trim();
    if trimmed.is_empty() {
        return "Rollback is unavailable for this turn.".to_owned();
    }
    let (head, detail) = match trimmed.split_once(':') {
        Some((head, detail)) => (head.trim(), detail.trim()),
        None => (trimmed, ""),
    };
    let upper = head.to_ascii_uppercase();
    let headline = if upper.contains("TURN_INCOMPLETE") {
        "Turn record is incomplete — rollback is unavailable.".to_owned()
    } else if upper.contains("BASELINE_SCAN_CANCELLED") {
        "The scan before the turn was cancelled.".to_owned()
    } else if upper.contains("BASELINE_SCAN_FAILED") {
        "The scan before the turn did not complete.".to_owned()
    } else if upper.contains("END_SCAN_CANCELLED") {
        "The scan after the turn was cancelled.".to_owned()
    } else if upper.contains("END_SCAN_FAILED") {
        "The scan after the turn did not complete.".to_owned()
    } else if upper.contains("TURN_INTERRUPTED") {
        "The turn was interrupted before it finished.".to_owned()
    } else if upper.contains("TURN_ALREADY_ROLLED_BACK") {
        "This turn has already been rolled back.".to_owned()
    } else if upper.contains("BLOB_MISSING") {
        "A stored version is missing (may have been cleaned up).".to_owned()
    } else if upper.contains("OVERSIZED_NOT_RESTORABLE") {
        "A changed file is too large to restore.".to_owned()
    } else if upper.contains("TARGET_IS_DIRECTORY") {
        "A restore target is now a directory.".to_owned()
    } else if upper.contains("TARGET_NOT_DIRECTORY") {
        "A directory path is now occupied by a file.".to_owned()
    } else if upper.contains("CURRENT_STATE_UNREADABLE") {
        "A workspace path could not be inspected on disk.".to_owned()
    } else if upper.contains("FOLDER_RELINKED") {
        "A workspace folder moved since this turn was recorded.".to_owned()
    } else if upper.contains("FOLDER_ROOT_MISSING") {
        "A workspace folder root is missing from disk.".to_owned()
    } else if upper.contains("FOLDER_ROOT_REPLACED") || upper.contains("FOLDER_ROOT_NOT_ABSOLUTE") {
        "A workspace folder root changed or was replaced by a symlink.".to_owned()
    } else if upper.contains("FOLDER") {
        "A workspace folder is missing or was revoked.".to_owned()
    } else if upper.contains("SYMLINK") {
        "A symlink in the workspace is no longer safe to restore.".to_owned()
    } else if upper.contains("INVALID_BASELINE") || upper.contains("UNSUPPORTED_ENTRY") {
        "The recorded baseline for a file is not usable.".to_owned()
    } else if upper.contains("TURN_NOT_FOUND") {
        "The turn record is no longer available.".to_owned()
    } else if detail.is_empty() {
        format!("Rollback is unavailable ({trimmed}).")
    } else {
        "Rollback is unavailable.".to_owned()
    };
    if detail.is_empty() {
        headline
    } else {
        format!("{headline} ({detail})")
    }
}

/// Label for a conflict reason reported for one path.
pub(super) fn conflict_reason_label(reason: &str) -> String {
    match reason.trim() {
        "changed_after_turn" => "Changed after this turn".to_owned(),
        "deleted_after_turn" => "Deleted after this turn".to_owned(),
        "created_after_turn" => "Created after this turn".to_owned(),
        "type_changed" | "type_changed_after_turn" => "Type changed after this turn".to_owned(),
        "" => "Changed after this turn".to_owned(),
        other => other.to_owned(),
    }
}

/// Label for the snake_case change key stored on a turn-changes card.
pub(super) fn turn_change_label(change: &str) -> &'static str {
    match change.trim() {
        "modified" => "Modified",
        "added" => "Added",
        "deleted" => "Deleted",
        "type_changed" => "Type changed",
        _ => "Changed",
    }
}

/// Label for the snake_case outcome key stored on a turn-changes card.
pub(super) fn turn_outcome_label(outcome: &str) -> String {
    match outcome.trim() {
        "completed" => "Completed".to_owned(),
        "cancelled" => "Cancelled".to_owned(),
        "failed" => "Failed".to_owned(),
        "interrupted" => "Interrupted".to_owned(),
        "running" => "Running".to_owned(),
        "" => "Recorded".to_owned(),
        other => other.to_owned(),
    }
}

/// What a rollback change does to one path.
pub(super) fn rollback_action_label(action: &TurnRollbackAction) -> &'static str {
    match action {
        TurnRollbackAction::RestoreFile => "Restore file",
        TurnRollbackAction::RestoreSymlink => "Restore symlink",
        TurnRollbackAction::RemoveAdded => "Move added file to trash",
    }
}

/// Success message after one applied rollback.
pub(super) fn rollback_success_message(outcome: &TurnRollbackOutcome) -> String {
    let files = outcome.restored.len() + outcome.trashed.len();
    if files == 1 {
        "Rolled back turn (1 file)".to_owned()
    } else {
        format!("Rolled back turn ({files} files)")
    }
}

/// Compact label for the conflict acknowledgement button so narrow docks and
/// floating canvas cards never clip the action row.
pub(super) fn conflict_ack_button_label(count: usize) -> String {
    if count == 1 {
        "Acknowledge 1 conflict".to_owned()
    } else {
        format!("Acknowledge {count} conflicts")
    }
}

/// Expiry hint for a prepared rollback plan.
pub(super) fn plan_expiry_label(expires_at: &str) -> String {
    let trimmed = expires_at.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    format!(
        "Plan valid until {}",
        crate::panels::history::compact_timestamp(trimmed)
    )
}

/// Machine code and message of a bridge error, for failure classification.
fn error_code_text(error: &AppHostError) -> String {
    match error {
        AppHostError::Diagnostic(diag) => {
            format!("{} {}", diag.code().as_str(), diag.message())
        }
        other => other.to_string(),
    }
}

/// Classify a rollback apply error so the flow knows whether to keep the preview.
pub(super) fn classify_rollback_failure(error: &AppHostError) -> RollbackFailure {
    let upper = error_code_text(error).to_ascii_uppercase();
    if upper.contains("TURN_PLAN_EXPIRED") {
        RollbackFailure::Expired
    } else if upper.contains("TURN_PLAN_INVALID") {
        RollbackFailure::Invalid
    } else if upper.contains("CONFLICT_CHANGED_AGAIN") {
        RollbackFailure::ConflictChanged
    } else if upper.contains("CONFLICT_REQUIRES_CONFIRMATION") {
        RollbackFailure::ConflictConfirmation
    } else if upper.contains("TURN_INCOMPLETE")
        || upper.contains("BASELINE_SCAN_FAILED")
        || upper.contains("BASELINE_SCAN_CANCELLED")
        || upper.contains("END_SCAN_FAILED")
        || upper.contains("END_SCAN_CANCELLED")
        || upper.contains("TURN_INTERRUPTED")
        || upper.contains("BLOB_MISSING")
        || upper.contains("OVERSIZED_NOT_RESTORABLE")
        || upper.contains("TURN_ROLLBACK_BLOCKED")
        || upper.contains("FOLDER_REVOKED")
        || upper.contains("FOLDER_RELINKED")
        || upper.contains("FOLDER_ROOT_MISSING")
        || upper.contains("FOLDER_ROOT_REPLACED")
        || upper.contains("FOLDER_ROOT_NOT_ABSOLUTE")
        || upper.contains("TURN_ALREADY_ROLLED_BACK")
        || upper.contains("TARGET_IS_DIRECTORY")
        || upper.contains("TARGET_NOT_DIRECTORY")
        || upper.contains("SYMLINK")
        || upper.contains("UNSUPPORTED_ENTRY")
        || upper.contains("INVALID_BASELINE")
        || upper.contains("CURRENT_STATE_UNREADABLE")
        || upper.contains("TURN_NOT_FOUND")
    {
        RollbackFailure::Blocked
    } else if upper.contains("PROJECT_CHANGED") || upper.contains("UNKNOWN_PROJECT") {
        RollbackFailure::ProjectChanged
    } else {
        RollbackFailure::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mera_app_host::file_history::{TurnRollbackPath, TurnRollbackPreview};
    use mera_core::diagnostic::{
        Diagnostic, DiagnosticCode, DiagnosticSeverity, DiagnosticSourceName, DiagnosticTarget,
        DiagnosticTargetDomain,
    };
    use mera_core::model::{DiagnosticId, FileSnapshotId, ProjectId, WorkspaceFolderId};

    fn conflict(rel_path: &str, reason: &str) -> mera_app_host::file_history::TurnConflict {
        mera_app_host::file_history::TurnConflict {
            folder_id: WorkspaceFolderId::new("folder-1"),
            rel_path: rel_path.to_owned(),
            reason: reason.to_owned(),
            expected_after: None,
            current: None,
        }
    }

    fn preview(
        turn_id: &str,
        restorable: bool,
        blockers: Vec<&str>,
        conflicts: Vec<mera_app_host::file_history::TurnConflict>,
    ) -> TurnRollbackPreview {
        TurnRollbackPreview {
            turn_id: turn_id.to_owned(),
            project_id: ProjectId::new("project-a"),
            plan_id: format!("plan-{turn_id}"),
            expires_at: "2026-12-21T03:00:00Z".to_owned(),
            restorable,
            blockers: blockers.into_iter().map(str::to_owned).collect(),
            conflicts,
            changes: Vec::new(),
            created_dirs: Vec::new(),
            removed_dirs: Vec::new(),
        }
    }

    fn outcome(turn_id: &str, restored: usize, trashed: usize) -> TurnRollbackOutcome {
        let path = |ix: usize| TurnRollbackPath {
            folder_id: WorkspaceFolderId::new("folder-1"),
            rel_path: format!("file-{ix}.md"),
        };
        TurnRollbackOutcome {
            turn_id: turn_id.to_owned(),
            plan_id: format!("plan-{turn_id}"),
            restored: (0..restored).map(path).collect(),
            trashed: (0..trashed).map(path).collect(),
            pre_restore_snapshot_ids: Vec::<FileSnapshotId>::new(),
            rolled_back_at: "2026-12-21T02:30:00Z".to_owned(),
        }
    }

    fn diagnostic(code: &str, message: &str) -> AppHostError {
        AppHostError::Diagnostic(Box::new(Diagnostic::new(
            DiagnosticId::new(format!("file_history:{code}")),
            DiagnosticCode::new(format!("FILE_HISTORY/CALLER_{code}")),
            DiagnosticSeverity::Error,
            DiagnosticSourceName::new("file_history"),
            message,
            DiagnosticTarget::new(DiagnosticTargetDomain::new("file_history")),
        )))
    }

    #[test]
    fn conflicts_require_explicit_acknowledgement_before_applying() {
        let mut flow = RollbackFlow::new(3);
        let seq = flow.begin_preview("turn-1").expect("preview token");
        assert!(flow.busy());
        assert!(
            flow.offer_preview(
                seq,
                preview(
                    "turn-1",
                    true,
                    vec![],
                    vec![conflict("notes.md", "changed_after_turn")]
                )
            ),
            "current preview is accepted"
        );
        assert!(!flow.busy());
        assert!(flow.has_preview());
        assert!(flow.needs_confirmation());
        assert!(
            !flow.can_apply(),
            "conflicts block apply until acknowledged"
        );
        assert!(flow.begin_apply().is_none());

        assert!(
            !flow.acknowledge_conflicts("plan-other"),
            "an acknowledgement for another plan is ignored"
        );
        assert!(!flow.can_apply());

        assert!(flow.acknowledge_conflicts("plan-turn-1"));
        assert!(flow.acknowledged());
        assert!(!flow.needs_confirmation());
        assert!(flow.can_apply());

        let token = flow.begin_apply().expect("apply token");
        assert!(
            token.confirm_conflicts,
            "acknowledged conflicts are confirmed"
        );
        assert_eq!(token.turn_id, "turn-1");
        assert_eq!(token.plan_id, "plan-turn-1");
        assert!(flow.applying());
        assert!(!flow.can_apply(), "a second apply is impossible while busy");
        assert!(flow.begin_apply().is_none());

        let message = flow
            .finish_apply(&token, Ok(outcome("turn-1", 1, 1)))
            .expect("success message");
        assert_eq!(message, "Rolled back turn (2 files)");
        assert!(!flow.has_preview(), "a successful apply clears the flow");
        assert!(!flow.applying());
        assert!(flow.error().is_none());
    }

    #[test]
    fn conflict_free_previews_apply_without_acknowledgement() {
        let mut flow = RollbackFlow::new(1);
        let seq = flow.begin_preview("turn-2").expect("preview token");
        assert!(flow.offer_preview(seq, preview("turn-2", true, vec![], vec![])));
        assert!(!flow.needs_confirmation());
        assert!(flow.can_apply());
        let token = flow.begin_apply().expect("apply token");
        assert!(
            !token.confirm_conflicts,
            "a conflict-free preview applies without confirming"
        );
        let message = flow
            .finish_apply(&token, Ok(outcome("turn-2", 1, 0)))
            .expect("success message");
        assert_eq!(message, "Rolled back turn (1 file)");
    }

    #[test]
    fn blockers_and_non_restorable_previews_disable_apply() {
        let mut flow = RollbackFlow::new(1);
        let seq = flow.begin_preview("turn-3").expect("preview token");
        assert!(flow.offer_preview(seq, preview("turn-3", true, vec!["BLOB_MISSING"], vec![])));
        assert!(!flow.can_apply(), "blockers disable apply");
        assert!(flow.begin_apply().is_none());

        let seq = flow.begin_preview("turn-3").expect("preview token");
        assert!(flow.offer_preview(
            seq,
            preview("turn-3", false, vec!["TURN_INCOMPLETE"], vec![])
        ));
        assert!(!flow.can_apply(), "incomplete turns disable apply");
        assert!(flow.begin_apply().is_none());
        assert!(flow.has_preview(), "the preview still explains why");
    }

    #[test]
    fn stale_or_cross_turn_preview_results_are_ignored() {
        let mut flow = RollbackFlow::new(1);
        let first = flow.begin_preview("turn-a").expect("token");
        let second = flow.begin_preview("turn-b").expect("token");
        assert_ne!(first, second);

        assert!(
            !flow.offer_preview(first, preview("turn-a", true, vec![], vec![])),
            "an older preview response is dropped"
        );
        assert!(flow.busy(), "the newest request is still pending");
        assert!(
            !flow.offer_preview(second, preview("turn-a", true, vec![], vec![])),
            "a preview for another turn is dropped"
        );
        assert!(flow.busy());
        assert!(flow.offer_preview(second, preview("turn-b", true, vec![], vec![])));
        assert!(!flow.busy());
        assert_eq!(
            flow.preview().map(|preview| preview.turn_id.as_str()),
            Some("turn-b")
        );

        // A stale apply result cannot touch the flow that replaced it.
        let token = flow.begin_apply().expect("apply token");
        let stale = ApplyToken {
            seq: token.seq.wrapping_sub(1),
            ..token.clone()
        };
        assert!(
            flow.finish_apply(&stale, Ok(outcome("turn-b", 1, 0)))
                .is_none(),
            "stale apply results are ignored"
        );
        assert!(flow.applying(), "the real apply is still in flight");
        assert!(
            flow.finish_apply(&token, Ok(outcome("turn-b", 1, 0)))
                .is_some()
        );
    }

    #[test]
    fn failed_previews_report_errors_and_drop_stale_results() {
        let mut flow = RollbackFlow::new(1);
        let seq = flow.begin_preview("turn-4").expect("token");
        assert!(flow.preview_failed(seq, "turn not found".to_owned()));
        assert_eq!(flow.error(), Some("turn not found"));
        assert!(!flow.busy());
        assert!(!flow.has_preview());
        assert!(!flow.preview_failed(seq, "older failure".to_owned()));

        let next = flow.begin_preview("turn-4").expect("token");
        assert!(flow.offer_preview(next, preview("turn-4", true, vec![], vec![])));
        assert_eq!(flow.error(), None, "a fresh preview clears the old error");
    }

    #[test]
    fn expired_and_changed_plans_drop_the_preview_but_other_errors_keep_it() {
        // Expired plan: the preview can no longer be applied.
        let mut flow = RollbackFlow::new(1);
        let seq = flow.begin_preview("turn-5").expect("token");
        flow.offer_preview(seq, preview("turn-5", true, vec![], vec![]));
        let token = flow.begin_apply().expect("apply token");
        assert_eq!(
            flow.finish_apply(
                &token,
                Err((RollbackFailure::Expired, "rollback plan expired".to_owned()))
            ),
            None
        );
        assert!(!flow.has_preview(), "an expired plan is dropped");
        assert_eq!(flow.error(), Some("rollback plan expired"));
        assert!(!flow.applying());

        // Conflict changed again: requires a fresh preview.
        let mut flow = RollbackFlow::new(1);
        let seq = flow.begin_preview("turn-6").expect("token");
        flow.offer_preview(
            seq,
            preview(
                "turn-6",
                true,
                vec![],
                vec![conflict("notes.md", "changed_after_turn")],
            ),
        );
        flow.acknowledge_conflicts("plan-turn-6");
        let token = flow.begin_apply().expect("apply token");
        assert!(
            flow.finish_apply(
                &token,
                Err((
                    RollbackFailure::ConflictChanged,
                    "a file changed again".to_owned()
                ))
            )
            .is_none()
        );
        assert!(!flow.has_preview(), "a re-changed conflict is dropped");

        // An unclassified failure keeps the preview so the user can retry.
        let mut flow = RollbackFlow::new(1);
        let seq = flow.begin_preview("turn-7").expect("token");
        flow.offer_preview(seq, preview("turn-7", true, vec![], vec![]));
        let token = flow.begin_apply().expect("apply token");
        assert!(
            flow.finish_apply(
                &token,
                Err((RollbackFailure::Other, "disk busy".to_owned()))
            )
            .is_none()
        );
        assert!(flow.has_preview(), "a retryable failure keeps the preview");
        assert_eq!(flow.error(), Some("disk busy"));
        assert!(flow.can_apply(), "the user may retry immediately");
    }

    #[test]
    fn project_switches_and_cancels_clear_every_pending_state() {
        let mut flow = RollbackFlow::new(1);
        let seq = flow.begin_preview("turn-8").expect("token");
        flow.offer_preview(
            seq,
            preview(
                "turn-8",
                true,
                vec![],
                vec![conflict("notes.md", "changed_after_turn")],
            ),
        );
        flow.acknowledge_conflicts("plan-turn-8");
        assert!(flow.can_apply());

        flow.set_epoch(2);
        assert!(!flow.has_preview());
        assert!(!flow.busy());
        assert!(!flow.applying());
        assert!(!flow.acknowledged());
        assert_eq!(flow.error(), None);
        assert!(
            !flow.offer_preview(seq, preview("turn-8", true, vec![], vec![])),
            "results from the previous epoch are dropped"
        );

        // Re-setting the same epoch keeps the flow untouched.
        let seq = flow.begin_preview("turn-9").expect("token");
        flow.offer_preview(seq, preview("turn-9", true, vec![], vec![]));
        flow.set_epoch(2);
        assert!(flow.has_preview());

        flow.clear();
        assert!(!flow.has_preview());
        assert!(!flow.busy());
        assert!(!flow.can_apply());
    }

    #[test]
    fn previews_are_replaced_and_acknowledgement_resets() {
        let mut flow = RollbackFlow::new(1);
        let seq = flow.begin_preview("turn-10").expect("token");
        flow.offer_preview(
            seq,
            preview(
                "turn-10",
                true,
                vec![],
                vec![conflict("notes.md", "changed_after_turn")],
            ),
        );
        assert!(flow.acknowledge_conflicts("plan-turn-10"));
        assert!(flow.can_apply());

        let seq = flow.begin_preview("turn-10").expect("token");
        assert!(
            !flow.has_preview(),
            "a new preview clears the old one first"
        );
        flow.offer_preview(
            seq,
            preview(
                "turn-10",
                true,
                vec![],
                vec![conflict("notes.md", "changed_after_turn")],
            ),
        );
        assert!(
            !flow.can_apply(),
            "the replacement preview needs its own acknowledgement"
        );
    }

    #[test]
    fn labels_describe_blockers_conflicts_changes_and_outcomes() {
        assert_eq!(
            blocker_label("TURN_INCOMPLETE"),
            "Turn record is incomplete — rollback is unavailable."
        );
        assert_eq!(
            blocker_label("BASELINE_SCAN_FAILED"),
            "The scan before the turn did not complete."
        );
        assert_eq!(
            blocker_label("END_SCAN_FAILED"),
            "The scan after the turn did not complete."
        );
        assert_eq!(
            blocker_label("TURN_INTERRUPTED"),
            "The turn was interrupted before it finished."
        );
        assert!(blocker_label("BLOB_MISSING").contains("missing"));
        assert!(blocker_label("OVERSIZED_NOT_RESTORABLE").contains("too large"));
        assert!(blocker_label("UNKNOWN_CODE").contains("UNKNOWN_CODE"));
        assert_eq!(
            blocker_label("   "),
            "Rollback is unavailable for this turn."
        );
        assert_eq!(
            blocker_label("BASELINE_SCAN_CANCELLED"),
            "The scan before the turn was cancelled."
        );
        assert_eq!(
            blocker_label("END_SCAN_CANCELLED"),
            "The scan after the turn was cancelled."
        );
        // A `CODE: detail` blocker keeps the detail so the offending path is named.
        assert_eq!(
            blocker_label("FOLDER_REVOKED: workspace folder `f-1` is gone"),
            "A workspace folder is missing or was revoked. (workspace folder `f-1` is gone)"
        );
        assert_eq!(
            blocker_label("UNKNOWN_CODE: something odd"),
            "Rollback is unavailable. (something odd)"
        );
        assert_eq!(
            blocker_label("TARGET_IS_DIRECTORY: `notes.md` is now a directory"),
            "A restore target is now a directory. (`notes.md` is now a directory)"
        );

        assert_eq!(
            conflict_reason_label("changed_after_turn"),
            "Changed after this turn"
        );
        assert_eq!(
            conflict_reason_label("deleted_after_turn"),
            "Deleted after this turn"
        );
        assert_eq!(
            conflict_reason_label("created_after_turn"),
            "Created after this turn"
        );
        assert_eq!(
            conflict_reason_label("type_changed"),
            "Type changed after this turn"
        );
        assert_eq!(conflict_reason_label(""), "Changed after this turn");
        assert_eq!(conflict_reason_label("custom_reason"), "custom_reason");

        assert_eq!(turn_change_label("modified"), "Modified");
        assert_eq!(turn_change_label("added"), "Added");
        assert_eq!(turn_change_label("deleted"), "Deleted");
        assert_eq!(turn_change_label("type_changed"), "Type changed");
        assert_eq!(turn_change_label("weird"), "Changed");

        assert_eq!(turn_outcome_label("completed"), "Completed");
        assert_eq!(turn_outcome_label("cancelled"), "Cancelled");
        assert_eq!(turn_outcome_label("failed"), "Failed");
        assert_eq!(turn_outcome_label("interrupted"), "Interrupted");
        assert_eq!(turn_outcome_label("running"), "Running");
        assert_eq!(turn_outcome_label(""), "Recorded");
        assert_eq!(turn_outcome_label("other"), "other");

        assert_eq!(
            rollback_action_label(&TurnRollbackAction::RestoreFile),
            "Restore file"
        );
        assert_eq!(
            rollback_action_label(&TurnRollbackAction::RestoreSymlink),
            "Restore symlink"
        );
        assert_eq!(
            rollback_action_label(&TurnRollbackAction::RemoveAdded),
            "Move added file to trash"
        );

        assert_eq!(
            rollback_success_message(&outcome("turn-1", 0, 0)),
            "Rolled back turn (0 files)"
        );
        assert_eq!(
            rollback_success_message(&outcome("turn-1", 1, 0)),
            "Rolled back turn (1 file)"
        );
        assert_eq!(
            rollback_success_message(&outcome("turn-1", 2, 1)),
            "Rolled back turn (3 files)"
        );

        assert_eq!(
            plan_expiry_label("2026-12-21T03:00:00Z"),
            "Plan valid until 2026-12-21 03:00"
        );
        assert_eq!(plan_expiry_label("  "), "");
    }

    #[test]
    fn bridge_errors_are_classified_by_code() {
        assert_eq!(
            classify_rollback_failure(&diagnostic("TURN_PLAN_EXPIRED", "plan is stale")),
            RollbackFailure::Expired
        );
        assert_eq!(
            classify_rollback_failure(&diagnostic("TURN_PLAN_INVALID", "unknown plan")),
            RollbackFailure::Invalid
        );
        assert_eq!(
            classify_rollback_failure(&diagnostic("CONFLICT_CHANGED_AGAIN", "changed again")),
            RollbackFailure::ConflictChanged
        );
        assert_eq!(
            classify_rollback_failure(&diagnostic(
                "CONFLICT_REQUIRES_CONFIRMATION",
                "confirm conflicts"
            )),
            RollbackFailure::ConflictConfirmation
        );
        assert_eq!(
            classify_rollback_failure(&diagnostic("BLOB_MISSING", "baseline blob missing")),
            RollbackFailure::Blocked
        );
        assert_eq!(
            classify_rollback_failure(&diagnostic("TURN_INCOMPLETE", "incomplete")),
            RollbackFailure::Blocked
        );
        for code in [
            "TURN_ROLLBACK_BLOCKED",
            "FOLDER_REVOKED",
            "FOLDER_RELINKED",
            "FOLDER_ROOT_MISSING",
            "FOLDER_ROOT_REPLACED",
            "TURN_ALREADY_ROLLED_BACK",
            "TARGET_IS_DIRECTORY",
            "TARGET_NOT_DIRECTORY",
            "SYMLINK_ESCAPE",
            "SYMLINK_TARGET_MISSING",
            "UNSUPPORTED_ENTRY",
            "INVALID_BASELINE",
            "CURRENT_STATE_UNREADABLE",
            "TURN_NOT_FOUND",
        ] {
            let failure = classify_rollback_failure(&diagnostic(code, "blocked"));
            assert_eq!(failure, RollbackFailure::Blocked, "{code}");
            assert!(failure.clears_preview(), "{code} must drop the stale plan");
        }
        assert_eq!(
            classify_rollback_failure(&diagnostic("PROJECT_CHANGED", "project changed")),
            RollbackFailure::ProjectChanged
        );
        assert_eq!(
            classify_rollback_failure(&diagnostic("SOMETHING_ELSE", "unexpected")),
            RollbackFailure::Other
        );
        assert_eq!(
            blocker_label("FOLDER_RELINKED: moved"),
            "A workspace folder moved since this turn was recorded. (moved)"
        );
        assert_eq!(
            blocker_label("INVALID_BASELINE: bad"),
            "The recorded baseline for a file is not usable. (bad)"
        );
        assert_eq!(
            blocker_label("END_SCAN_CANCELLED"),
            "The scan after the turn was cancelled."
        );
        assert_eq!(
            blocker_label("TURN_ALREADY_ROLLED_BACK"),
            "This turn has already been rolled back."
        );
        assert_eq!(
            blocker_label("FOLDER_ROOT_REPLACED: symlink root"),
            "A workspace folder root changed or was replaced by a symlink. (symlink root)"
        );
        assert_eq!(
            blocker_label("TARGET_NOT_DIRECTORY: sub"),
            "A directory path is now occupied by a file. (sub)"
        );
        assert_eq!(
            blocker_label("CURRENT_STATE_UNREADABLE: notes.md"),
            "A workspace path could not be inspected on disk. (notes.md)"
        );
        assert_eq!(conflict_ack_button_label(1), "Acknowledge 1 conflict");
        assert_eq!(conflict_ack_button_label(3), "Acknowledge 3 conflicts");
        assert!(RollbackFailure::Expired.clears_preview());
        assert!(RollbackFailure::ConflictChanged.clears_preview());
        assert!(!RollbackFailure::Other.clears_preview());
    }
}
