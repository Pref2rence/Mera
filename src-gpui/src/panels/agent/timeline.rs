use mera_agent_adapter::acp::{
    DelegationEvent, MAX_TIMELINE_TURN_FILES, NoticeSeverity, TimelineItem, TimelineTurnFile,
    ToolEvent,
};
use mera_app_host::file_history::{TurnChangeKind, TurnOutcome, WorkspaceTurnRecord};
use std::collections::HashSet;

/// snake_case outcome key stored on a turn-changes timeline card.
pub(super) fn turn_outcome_key(outcome: &TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::Running => "running",
        TurnOutcome::Completed => "completed",
        TurnOutcome::Cancelled => "cancelled",
        TurnOutcome::Failed => "failed",
        TurnOutcome::Interrupted => "interrupted",
    }
}

/// snake_case change key stored per changed file on a turn-changes card.
pub(super) fn turn_change_key(kind: &TurnChangeKind) -> &'static str {
    match kind {
        TurnChangeKind::Modified => "modified",
        TurnChangeKind::Added => "added",
        TurnChangeKind::Deleted => "deleted",
        TurnChangeKind::TypeChanged => "type_changed",
    }
}

/// Convert one recorded turn into its timeline card.
///
/// Completed turns that changed no workspace files produce no card, so canvas
/// prompts never grow an empty rollback card. Incomplete or interrupted turns
/// still produce a disabled card so their non-restorable state stays visible.
/// A file is marked unavailable when either side of the change was too large
/// to capture, and the embedded file list is bounded to keep timeline
/// snapshots small.
pub(super) fn turn_timeline_item(record: &WorkspaceTurnRecord) -> Option<TimelineItem> {
    if record.changes.is_empty()
        && record.removed_dirs.is_empty()
        && record.created_dirs.is_empty()
        && record.restorable_now()
        && record.outcome == TurnOutcome::Completed
    {
        return None;
    }
    let total_files = record.changes.len();
    let files = record
        .changes
        .iter()
        .take(MAX_TIMELINE_TURN_FILES)
        .map(|change| TimelineTurnFile {
            folder_id: change.folder_id.as_str().to_owned(),
            rel_path: change.rel_path.clone(),
            change: turn_change_key(&change.change).to_owned(),
            unavailable: change.before.as_ref().is_some_and(|entry| entry.oversized)
                || change.after.as_ref().is_some_and(|entry| entry.oversized),
        })
        .collect();
    Some(TimelineItem::TurnChanges {
        turn_id: record.id.clone(),
        outcome: turn_outcome_key(&record.outcome).to_owned(),
        restorable: record.restorable_now(),
        reason: record.incomplete_reason(),
        rolled_back: record.rolled_back_at.is_some(),
        files,
        total_files,
    })
}

/// Turn id carried by a turn-changes card.
fn turn_changes_id(item: &TimelineItem) -> Option<&str> {
    match item {
        TimelineItem::TurnChanges { turn_id, .. } => Some(turn_id.as_str()),
        _ => None,
    }
}

const MAX_BYTES: usize = 128 * 1024;
const TRIM_TO_BYTES: usize = 96 * 1024;

#[derive(Default)]
pub(super) struct TimelineState {
    pub items: Vec<TimelineItem>,
    pub expanded_tools: HashSet<String>,
    pub expanded_thoughts: HashSet<usize>,
    pub undone_tools: HashSet<String>,
    bytes: usize,
    streaming_assistant: bool,
    streaming_thought: bool,
}

impl TimelineState {
    pub fn clear(&mut self) {
        self.items.clear();
        self.expanded_tools.clear();
        self.expanded_thoughts.clear();
        self.undone_tools.clear();
        self.bytes = 0;
        self.streaming_assistant = false;
        self.streaming_thought = false;
    }

    pub fn load(&mut self, items: Vec<TimelineItem>) {
        self.clear();
        self.bytes = items.iter().map(TimelineItem::byte_len).sum();
        self.items = items;
        self.settle_active_delegations("interrupted");
        self.trim();
    }

    /// Marks any still-active delegation cards with a terminal status when the
    /// owning turn is cancelled, interrupted, or restored without a live agent.
    pub fn settle_active_delegations(&mut self, next_status: &str) {
        for item in &mut self.items {
            if let TimelineItem::Delegation { status, .. } = item
                && matches!(status.as_str(), "registered" | "creating" | "running")
            {
                self.bytes = self.bytes.saturating_sub(status.len()) + next_status.len();
                *status = next_status.into();
            }
        }
    }

    pub fn push_user(&mut self, text: String) {
        self.end_streams();
        let item = TimelineItem::User { text };
        self.bytes += item.byte_len();
        self.items.push(item);
        self.trim();
    }

    pub fn push_text(&mut self, chunk: String) {
        self.streaming_thought = false;
        if self.streaming_assistant
            && let Some(TimelineItem::Assistant { text }) = self.items.last_mut()
        {
            self.bytes += chunk.len();
            text.push_str(&chunk);
            self.trim();
            return;
        }
        let item = TimelineItem::Assistant { text: chunk };
        self.bytes += item.byte_len();
        self.items.push(item);
        self.streaming_assistant = true;
        self.trim();
    }

    pub fn push_thought(&mut self, chunk: String) {
        self.streaming_assistant = false;
        if self.streaming_thought
            && let Some(TimelineItem::Thought { text }) = self.items.last_mut()
        {
            self.bytes += chunk.len();
            text.push_str(&chunk);
            self.trim();
            return;
        }
        let item = TimelineItem::Thought { text: chunk };
        self.bytes += item.byte_len();
        self.items.push(item);
        self.streaming_thought = true;
        self.trim();
    }

    pub fn push_notice(&mut self, severity: NoticeSeverity, text: String) {
        if matches!(self.items.last(), Some(TimelineItem::Notice { text: last, .. }) if last == &text)
        {
            return;
        }
        self.end_streams();
        let item = TimelineItem::Notice { severity, text };
        self.bytes += item.byte_len();
        self.items.push(item);
        self.trim();
    }

    pub fn push_delegation(&mut self, event: DelegationEvent) {
        self.end_streams();
        if let Some(TimelineItem::Delegation {
            name,
            preset,
            operation_id,
            status,
            summary,
            ..
        }) = self.items.iter_mut().rev().find(|item| {
            matches!(item, TimelineItem::Delegation { agent_id, .. } if agent_id == &event.agent_id)
        }) {
            self.bytes = self.bytes.saturating_sub(name.len()) + event.name.len();
            *name = event.name;
            if let Some(next) = event.preset {
                self.bytes = self
                    .bytes
                    .saturating_sub(preset.as_deref().map_or(0, str::len))
                    + next.len();
                *preset = Some(next);
            }
            if let Some(next) = event.operation_id {
                self.bytes = self
                    .bytes
                    .saturating_sub(operation_id.as_deref().map_or(0, str::len))
                    + next.len();
                *operation_id = Some(next);
            }
            self.bytes = self.bytes.saturating_sub(status.len()) + event.status.len();
            *status = event.status;
            if let Some(next) = event.summary {
                self.bytes = self
                    .bytes
                    .saturating_sub(summary.as_deref().map_or(0, str::len))
                    + next.len();
                *summary = Some(next);
            }
            self.trim();
            return;
        }
        let item = TimelineItem::Delegation {
            agent_id: event.agent_id,
            name: event.name,
            preset: event.preset,
            operation_id: event.operation_id,
            status: event.status,
            summary: event.summary,
        };
        self.bytes += item.byte_len();
        self.items.push(item);
        self.trim();
    }

    pub fn push_tool(&mut self, event: ToolEvent) {
        self.end_streams();
        if let Some(TimelineItem::Tool {
            title,
            kind,
            status,
            path,
            detail,
            diff,
            ..
        }) = self
            .items
            .iter_mut()
            .rev()
            .find(|item| matches!(item, TimelineItem::Tool { id, .. } if id == &event.id))
        {
            if let Some(next) = event.title {
                self.bytes = self.bytes.saturating_sub(title.len()) + next.len();
                *title = next;
            }
            if let Some(next) = event.kind {
                self.bytes = self
                    .bytes
                    .saturating_sub(kind.as_deref().map_or(0, str::len))
                    + next.len();
                *kind = Some(next);
            }
            if let Some(next) = event.status {
                self.bytes = self
                    .bytes
                    .saturating_sub(status.as_deref().map_or(0, str::len))
                    + next.len();
                *status = Some(next);
            }
            if let Some(next) = event.path {
                self.bytes = self
                    .bytes
                    .saturating_sub(path.as_deref().map_or(0, str::len))
                    + next.len();
                *path = Some(next);
            }
            if let Some(next) = event.detail {
                self.bytes = self
                    .bytes
                    .saturating_sub(detail.as_deref().map_or(0, str::len))
                    + next.len();
                *detail = Some(next);
            }
            if let Some(next) = event.diff {
                self.bytes = self
                    .bytes
                    .saturating_sub(diff.as_deref().map_or(0, str::len))
                    + next.len();
                *diff = Some(next);
            }
            self.trim();
            return;
        }
        let item = TimelineItem::Tool {
            id: event.id,
            title: event.title.unwrap_or_else(|| "Tool".into()),
            kind: event.kind,
            status: event.status,
            path: event.path,
            detail: event.detail,
            diff: event.diff,
        };
        self.bytes += item.byte_len();
        self.items.push(item);
        self.trim();
    }

    pub fn end_streams(&mut self) {
        self.streaming_assistant = false;
        self.streaming_thought = false;
    }

    /// Push or replace the turn-changes card for one turn, keyed by turn id so
    /// a repeated or retried event never renders the card twice.
    pub fn push_turn_changes(&mut self, item: TimelineItem) {
        self.end_streams();
        let Some(turn_id) = turn_changes_id(&item).map(str::to_owned) else {
            return;
        };
        if let Some(existing) = self
            .items
            .iter_mut()
            .find(|existing| turn_changes_id(existing) == Some(turn_id.as_str()))
        {
            self.bytes = self.bytes.saturating_sub(existing.byte_len()) + item.byte_len();
            *existing = item;
            self.trim();
            return;
        }
        self.bytes += item.byte_len();
        self.items.push(item);
        self.trim();
    }

    /// Mark the rendered card for `turn_id` as rolled back; returns whether a
    /// card changed (so callers only persist real edits).
    pub fn set_turn_rolled_back(&mut self, turn_id: &str, rolled_back: bool) -> bool {
        let Some(TimelineItem::TurnChanges {
            rolled_back: flag, ..
        }) = self
            .items
            .iter_mut()
            .find(|item| turn_changes_id(item) == Some(turn_id))
        else {
            return false;
        };
        if *flag == rolled_back {
            return false;
        }
        *flag = rolled_back;
        true
    }

    /// Reconcile every rendered turn card against the backend's recorded turns.
    ///
    /// Cards whose turn is unknown to the backend, and backend turns without a
    /// rendered card, are left untouched: reconciliation only refreshes cards
    /// that already exist, so restarting the app cannot duplicate them.
    pub fn reconcile_turn_changes(&mut self, records: &[WorkspaceTurnRecord]) -> bool {
        let mut changed = false;
        for record in records {
            let Some(updated) = turn_timeline_item(record) else {
                continue;
            };
            let Some(turn_id) = turn_changes_id(&updated).map(str::to_owned) else {
                continue;
            };
            let Some(existing) = self
                .items
                .iter_mut()
                .find(|item| turn_changes_id(item) == Some(turn_id.as_str()))
            else {
                continue;
            };
            if *existing == updated {
                continue;
            }
            self.bytes = self.bytes.saturating_sub(existing.byte_len()) + updated.byte_len();
            *existing = updated;
            changed = true;
        }
        if changed {
            self.trim();
        }
        changed
    }

    /// Reconcile existing cards and reconstruct missing cards for turns that
    /// belong to `topic` (for example a turn that finished after a project
    /// switch or before a restart). Backend turns for other topics are never
    /// mixed into the active timeline.
    pub fn sync_turn_changes(
        &mut self,
        records: &[WorkspaceTurnRecord],
        topic: Option<&str>,
    ) -> bool {
        let mut changed = self.reconcile_turn_changes(records);
        for record in records.iter().rev() {
            if topic.is_some_and(|active| record.topic_id.as_deref() != Some(active)) {
                continue;
            }
            let Some(item) = turn_timeline_item(record) else {
                continue;
            };
            let Some(turn_id) = turn_changes_id(&item).map(str::to_owned) else {
                continue;
            };
            if self
                .items
                .iter()
                .any(|existing| turn_changes_id(existing) == Some(turn_id.as_str()))
            {
                continue;
            }
            self.bytes += item.byte_len();
            self.items.push(item);
            self.trim();
            changed = true;
        }
        changed
    }

    pub fn toggle_tool(&mut self, id: &str) {
        if !self.expanded_tools.remove(id) {
            self.expanded_tools.insert(id.to_owned());
        }
    }

    pub fn toggle_thought(&mut self, index: usize) {
        if !self.expanded_thoughts.remove(&index) {
            self.expanded_thoughts.insert(index);
        }
    }

    fn trim(&mut self) {
        if self.bytes <= MAX_BYTES {
            return;
        }
        let mut removed = 0;
        while self.bytes > TRIM_TO_BYTES && self.items.len() > 1 {
            let item = self.items.remove(0);
            self.bytes = self.bytes.saturating_sub(item.byte_len());
            if let TimelineItem::Tool { id, .. } = item {
                self.expanded_tools.remove(&id);
            }
            removed += 1;
        }
        if removed > 0 {
            self.expanded_thoughts = self
                .expanded_thoughts
                .iter()
                .filter_map(|ix| ix.checked_sub(removed))
                .collect();
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ToolLinks {
    pub item_ids: Vec<String>,
    pub history_entry_id: Option<String>,
}

/// Extract affected board item IDs and optional history entry ID from a Mera MCP tool output.
pub(super) fn extract_tool_links(detail: Option<&str>) -> ToolLinks {
    let mut links = ToolLinks::default();
    let Some(raw) = detail.map(str::trim).filter(|s| s.starts_with('{')) else {
        return links;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return links;
    };
    fn collect_from(obj: &serde_json::Value, out: &mut ToolLinks) {
        for key in ["board_item_id", "item_id"] {
            if let Some(id) = obj
                .get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                && !out.item_ids.iter().any(|existing| existing == id)
            {
                out.item_ids.push(id.to_owned());
            }
        }
        for key in ["board_item_ids", "item_ids"] {
            if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
                for id in arr
                    .iter()
                    .filter_map(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    if !out.item_ids.iter().any(|existing| existing == id) {
                        out.item_ids.push(id.to_owned());
                    }
                }
            }
        }
        if out.history_entry_id.is_none() {
            out.history_entry_id = obj
                .get("history_entry_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
    }
    collect_from(&value, &mut links);
    if let Some(nested) = value.get("output") {
        collect_from(nested, &mut links);
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_streams_and_coalesces_tool_updates() {
        let mut state = TimelineState::default();
        state.push_user("hi".into());
        state.push_thought("think ".into());
        state.push_thought("more".into());
        state.push_text("hello ".into());
        state.push_text("world".into());
        state.push_tool(ToolEvent {
            id: "c1".into(),
            title: Some("board__read".into()),
            kind: None,
            status: Some("pending".into()),
            path: None,
            detail: None,
            diff: None,
        });
        state.push_tool(ToolEvent {
            id: "c1".into(),
            title: None,
            kind: None,
            status: Some("completed".into()),
            path: None,
            detail: Some("{\"ok\":true}".into()),
            diff: None,
        });
        assert_eq!(state.items.len(), 4);
        assert!(matches!(
            &state.items[1],
            TimelineItem::Thought { text } if text == "think more"
        ));
        assert!(matches!(
            &state.items[2],
            TimelineItem::Assistant { text } if text == "hello world"
        ));
        assert!(matches!(
            &state.items[3],
            TimelineItem::Tool { title, status: Some(status), detail: Some(detail), .. }
                if title == "board__read" && status == "completed" && detail == "{\"ok\":true}"
        ));
    }

    #[test]
    fn coalesces_delegation_updates_by_agent_id() {
        let mut state = TimelineState::default();
        state.push_delegation(DelegationEvent {
            agent_id: "child-1".into(),
            name: "explore".into(),
            preset: Some("explore".into()),
            operation_id: None,
            parent_operation_id: None,
            status: "registered".into(),
            summary: None,
        });
        state.push_delegation(DelegationEvent {
            agent_id: "child-1".into(),
            name: "explore".into(),
            preset: Some("explore".into()),
            operation_id: Some("op-1".into()),
            parent_operation_id: None,
            status: "running".into(),
            summary: Some("tool: read_file".into()),
        });
        assert_eq!(state.items.len(), 1);
        assert!(matches!(
            &state.items[0],
            TimelineItem::Delegation { operation_id: Some(op), status, summary: Some(sum), .. }
                if op == "op-1" && status == "running" && sum == "tool: read_file"
        ));
        state.settle_active_delegations("cancelled");
        assert!(matches!(
            &state.items[0],
            TimelineItem::Delegation { status, .. } if status == "cancelled"
        ));
    }

    #[test]
    fn extracts_board_item_and_history_links_from_tool_output() {
        let links = extract_tool_links(Some(
            r#"{"board_item_id":"item-1","output":{"board_item_ids":["item-1","item-2"],"history_entry_id":"board-history:b1"}}"#,
        ));
        assert_eq!(links.item_ids, vec!["item-1", "item-2"]);
        assert_eq!(links.history_entry_id.as_deref(), Some("board-history:b1"));
        assert_eq!(extract_tool_links(Some("plain text")), ToolLinks::default());
        assert_eq!(extract_tool_links(None), ToolLinks::default());
    }

    fn entry(oversized: bool) -> mera_app_host::file_history::TurnEntryState {
        mera_app_host::file_history::TurnEntryState {
            kind: mera_app_host::file_history::FileEntryKind::File,
            hash: Some("abc".to_owned()),
            size: 12,
            symlink_target: None,
            oversized,
        }
    }

    fn change(
        rel_path: &str,
        change: TurnChangeKind,
        oversized_before: bool,
    ) -> mera_app_host::file_history::TurnFileChange {
        mera_app_host::file_history::TurnFileChange {
            folder_id: mera_core::model::WorkspaceFolderId::new("folder-1"),
            rel_path: rel_path.to_owned(),
            change,
            before: Some(entry(oversized_before)),
            after: Some(entry(false)),
            before_snapshot_id: None,
            after_snapshot_id: None,
        }
    }

    fn turn_record(
        id: &str,
        changes: Vec<mera_app_host::file_history::TurnFileChange>,
        rolled_back_at: Option<&str>,
    ) -> WorkspaceTurnRecord {
        WorkspaceTurnRecord {
            id: id.to_owned(),
            project_id: mera_core::model::ProjectId::new("project-a"),
            topic_id: Some("topic-1".to_owned()),
            actor: Some(
                mera_core::command::CommandActor::new(mera_core::command::CommandActorKind::Agent)
                    .with_id("tars"),
            ),
            started_at: "2026-12-21T02:00:00Z".to_owned(),
            finished_at: Some("2026-12-21T02:01:00Z".to_owned()),
            outcome: TurnOutcome::Completed,
            start_scan: mera_app_host::file_history::TurnScanState::Complete,
            end_scan: mera_app_host::file_history::TurnScanState::Complete,
            baseline_complete: true,
            end_complete: true,
            folders: Vec::new(),
            changes,
            removed_dirs: Vec::new(),
            created_dirs: Vec::new(),
            rolled_back_at: rolled_back_at.map(str::to_owned),
            note: None,
        }
    }

    fn card_of(record: &WorkspaceTurnRecord) -> TimelineItem {
        turn_timeline_item(record).expect("turn card")
    }

    #[test]
    fn converts_recorded_turns_into_timeline_cards() {
        let record = turn_record(
            "turn-1",
            vec![
                change("notes.md", TurnChangeKind::Modified, false),
                change("big.bin", TurnChangeKind::Added, true),
            ],
            None,
        );
        match card_of(&record) {
            TimelineItem::TurnChanges {
                turn_id,
                outcome,
                restorable,
                reason,
                rolled_back,
                files,
                total_files,
            } => {
                assert_eq!(turn_id, "turn-1");
                assert_eq!(outcome, "completed");
                assert!(restorable);
                assert_eq!(reason, None);
                assert!(!rolled_back);
                assert_eq!(files.len(), 2);
                assert_eq!(total_files, 2);
                assert_eq!(files[0].folder_id, "folder-1");
                assert_eq!(files[0].rel_path, "notes.md");
                assert_eq!(files[0].change, "modified");
                assert!(!files[0].unavailable);
                assert_eq!(files[1].rel_path, "big.bin");
                assert_eq!(files[1].change, "added");
                assert!(
                    files[1].unavailable,
                    "oversized captures cannot be rolled back"
                );
            }
            other => panic!("unexpected item: {other:?}"),
        }

        assert!(
            turn_timeline_item(&turn_record("turn-empty", vec![], None)).is_none(),
            "completed turns that changed no files produce no card"
        );
        let mut incomplete_empty = turn_record("turn-incomplete-empty", vec![], None);
        incomplete_empty.end_complete = false;
        incomplete_empty.outcome = TurnOutcome::Failed;
        assert!(
            matches!(
                card_of(&incomplete_empty),
                TimelineItem::TurnChanges { restorable: false, files, .. } if files.is_empty()
            ),
            "incomplete turns keep a disabled card even without recorded files"
        );

        let many: Vec<_> = (0..(MAX_TIMELINE_TURN_FILES + 6))
            .map(|index| {
                change(
                    &format!("bulk-{index}.txt"),
                    TurnChangeKind::Modified,
                    false,
                )
            })
            .collect();
        match card_of(&turn_record("turn-many", many, None)) {
            TimelineItem::TurnChanges {
                files, total_files, ..
            } => {
                assert_eq!(files.len(), MAX_TIMELINE_TURN_FILES);
                assert_eq!(total_files, MAX_TIMELINE_TURN_FILES + 6);
            }
            other => panic!("unexpected item: {other:?}"),
        }

        let rolled = turn_record(
            "turn-rolled",
            vec![change("a.md", TurnChangeKind::Deleted, false)],
            Some("2026-12-21T02:05:00Z"),
        );
        assert!(matches!(
            card_of(&rolled),
            TimelineItem::TurnChanges { rolled_back, .. } if rolled_back
        ));

        let mut incomplete = turn_record(
            "turn-incomplete",
            vec![change("b.md", TurnChangeKind::Modified, false)],
            None,
        );
        incomplete.end_complete = false;
        incomplete.outcome = TurnOutcome::Interrupted;
        assert!(matches!(
            card_of(&incomplete),
            TimelineItem::TurnChanges { restorable, outcome, .. }
                if !restorable && outcome == "interrupted"
        ));

        assert_eq!(turn_change_key(&TurnChangeKind::Modified), "modified");
        assert_eq!(turn_change_key(&TurnChangeKind::Added), "added");
        assert_eq!(turn_change_key(&TurnChangeKind::Deleted), "deleted");
        assert_eq!(
            turn_change_key(&TurnChangeKind::TypeChanged),
            "type_changed"
        );
        assert_eq!(turn_outcome_key(&TurnOutcome::Running), "running");
        assert_eq!(turn_outcome_key(&TurnOutcome::Completed), "completed");
        assert_eq!(turn_outcome_key(&TurnOutcome::Cancelled), "cancelled");
        assert_eq!(turn_outcome_key(&TurnOutcome::Failed), "failed");
        assert_eq!(turn_outcome_key(&TurnOutcome::Interrupted), "interrupted");
    }

    #[test]
    fn turn_cards_deduplicate_by_turn_id_and_mark_rolled_back() {
        let mut state = TimelineState::default();
        state.push_user("Edit notes".into());
        let record = turn_record(
            "turn-1",
            vec![change("notes.md", TurnChangeKind::Modified, false)],
            None,
        );
        state.push_turn_changes(card_of(&record));
        state.push_turn_changes(card_of(&record));
        assert_eq!(state.items.len(), 2, "the repeated event replaces the card");
        assert_eq!(
            state
                .items
                .iter()
                .filter(|item| matches!(item, TimelineItem::TurnChanges { .. }))
                .count(),
            1
        );
        assert!(state.set_turn_rolled_back("turn-1", true));
        assert!(
            !state.set_turn_rolled_back("turn-1", true),
            "repeating the same state is a no-op"
        );
        assert!(
            !state.set_turn_rolled_back("turn-missing", true),
            "unknown turns are ignored"
        );
        assert!(matches!(
            &state.items[1],
            TimelineItem::TurnChanges { rolled_back, .. } if *rolled_back
        ));

        let rolled = turn_record(
            "turn-1",
            vec![change("notes.md", TurnChangeKind::Modified, false)],
            Some("2026-12-21T02:05:00Z"),
        );
        state.push_turn_changes(card_of(&rolled));
        assert_eq!(state.items.len(), 2, "a later event stays deduplicated");
    }

    #[test]
    fn reconcile_updates_existing_turn_cards_from_backend_records() {
        let mut state = TimelineState::default();
        state.push_turn_changes(card_of(&turn_record(
            "turn-1",
            vec![change("notes.md", TurnChangeKind::Modified, false)],
            None,
        )));
        let rolled = turn_record(
            "turn-1",
            vec![change("notes.md", TurnChangeKind::Modified, false)],
            Some("2026-12-21T02:05:00Z"),
        );
        let unknown = turn_record(
            "turn-9",
            vec![change("other.md", TurnChangeKind::Added, false)],
            None,
        );
        assert!(state.reconcile_turn_changes(&[rolled, unknown]));
        assert_eq!(
            state.items.len(),
            1,
            "backend turns without a rendered card are not appended"
        );
        assert!(matches!(
            &state.items[0],
            TimelineItem::TurnChanges { rolled_back, .. } if *rolled_back
        ));

        let again = turn_record(
            "turn-1",
            vec![change("notes.md", TurnChangeKind::Modified, false)],
            Some("2026-12-21T02:05:00Z"),
        );
        assert!(
            !state.reconcile_turn_changes(&[again]),
            "an unchanged record reports no edit"
        );
        let still_unknown = turn_record(
            "turn-10",
            vec![change("x.md", TurnChangeKind::Deleted, false)],
            None,
        );
        assert!(!state.reconcile_turn_changes(&[still_unknown]));
    }

    #[test]
    fn sync_reconstructs_missing_topic_turns_once_and_skips_other_topics() {
        let mut state = TimelineState::default();
        state.push_user("Edit notes".into());
        let mut mine = turn_record(
            "turn-mine",
            vec![change("notes.md", TurnChangeKind::Modified, false)],
            None,
        );
        mine.topic_id = Some("topic-1".into());
        let mut other = turn_record(
            "turn-other",
            vec![change("other.md", TurnChangeKind::Added, false)],
            None,
        );
        other.topic_id = Some("topic-other".into());
        let mut interrupted = turn_record("turn-crash", vec![], None);
        interrupted.topic_id = Some("topic-1".into());
        interrupted.outcome = TurnOutcome::Interrupted;
        interrupted.end_complete = false;
        interrupted.end_scan = mera_app_host::file_history::TurnScanState::NotRun;

        assert!(state.sync_turn_changes(
            &[other.clone(), mine.clone(), interrupted.clone()],
            Some("topic-1")
        ));
        let ids: Vec<&str> = state
            .items
            .iter()
            .filter_map(|item| match item {
                TimelineItem::TurnChanges { turn_id, .. } => Some(turn_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, ["turn-crash", "turn-mine"]);
        assert!(
            !state.sync_turn_changes(&[other, mine, interrupted], Some("topic-1")),
            "a second sync does not duplicate reconstructed cards"
        );
    }

    #[test]
    fn turn_cards_persist_through_project_timeline_and_old_json_still_loads() {
        use super::super::store::{ProjectTimeline, load_timeline, save_timeline};

        let temp = tempfile::tempdir().expect("tempdir");
        let project = mera_core::model::ProjectId::new("project-a");
        let mut state = TimelineState::default();
        state.push_user("Edit notes".into());
        state.push_turn_changes(card_of(&turn_record(
            "turn-1",
            vec![change("notes.md", TurnChangeKind::Modified, false)],
            None,
        )));
        assert!(state.set_turn_rolled_back("turn-1", true));
        let mut stored = ProjectTimeline::default();
        stored.topic_id();
        stored.active_items = state.items.clone();
        assert!(save_timeline(temp.path(), &project, &stored));

        let loaded = load_timeline(temp.path(), &project);
        let mut reopened = TimelineState::default();
        reopened.load(loaded.active_items);
        assert!(matches!(
            &reopened.items[1],
            TimelineItem::TurnChanges { turn_id, rolled_back, restorable, files, .. }
                if turn_id == "turn-1" && *rolled_back && *restorable && files.len() == 1
        ));

        // A timeline written before turn cards existed still deserializes.
        let legacy = r#"{"topic":"topic-old","receipts":[],"active_items":[{"type":"user","text":"hello"},{"type":"assistant","text":"hi"}],"archived":[]}"#;
        let parsed: ProjectTimeline = serde_json::from_str(legacy).expect("legacy timeline");
        let mut legacy_state = TimelineState::default();
        legacy_state.load(parsed.active_items);
        assert_eq!(legacy_state.items.len(), 2);
        assert!(
            legacy_state
                .items
                .iter()
                .all(|item| !matches!(item, TimelineItem::TurnChanges { .. }))
        );
    }
}
