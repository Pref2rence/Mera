//! Structured timeline and tool-card projections for ACP updates and replay.
use serde_json::Value;

const MAX_DETAIL_BYTES: usize = 16 * 1024;
const MAX_TITLE_CHARS: usize = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoticeSeverity {
    Info,
    Warning,
    Error,
}

impl NoticeSeverity {
    pub(super) fn from_wire(raw: Option<&str>) -> Self {
        match raw {
            Some("error") => Self::Error,
            Some("warning") => Self::Warning,
            _ => Self::Info,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolEvent {
    pub id: String,
    pub title: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub path: Option<String>,
    pub detail: Option<String>,
    pub diff: Option<String>,
}

/// Most changed files embedded in one persisted turn card. A turn that touches
/// more files keeps its summary bounded; the rollback preview reads the full
/// change list from the host on demand.
pub const MAX_TIMELINE_TURN_FILES: usize = 24;

/// One workspace file changed during a turn, as shown on a timeline card.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimelineTurnFile {
    pub folder_id: String,
    pub rel_path: String,
    /// Persisted change kind name: `modified`, `added`, `deleted` or
    /// `type_changed`.
    pub change: String,
    /// The baseline or end state was too large to keep, so this file cannot
    /// be rolled back.
    pub unavailable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TimelineItem {
    User {
        text: String,
    },
    Assistant {
        text: String,
    },
    Thought {
        text: String,
    },
    Tool {
        id: String,
        title: String,
        kind: Option<String>,
        status: Option<String>,
        path: Option<String>,
        detail: Option<String>,
        diff: Option<String>,
    },
    TaskCompletion {
        id: String,
        summary: String,
    },
    Delegation {
        agent_id: String,
        name: String,
        preset: Option<String>,
        operation_id: Option<String>,
        status: String,
        summary: Option<String>,
    },
    Notice {
        severity: NoticeSeverity,
        text: String,
    },
    /// File-history summary of one workspace turn. Persisted so a restarted
    /// panel can still show the turn and offer rollback.
    TurnChanges {
        turn_id: String,
        outcome: String,
        restorable: bool,
        reason: Option<String>,
        rolled_back: bool,
        files: Vec<TimelineTurnFile>,
        /// Total changed files recorded for the turn; may exceed `files.len()`
        /// when the persisted card is bounded.
        #[serde(default)]
        total_files: usize,
    },
}

impl TimelineItem {
    pub fn byte_len(&self) -> usize {
        match self {
            Self::User { text } | Self::Assistant { text } | Self::Thought { text } => text.len(),
            Self::Tool {
                id,
                title,
                kind,
                status,
                path,
                detail,
                diff,
            } => {
                id.len()
                    + title.len()
                    + kind.as_deref().map_or(0, str::len)
                    + status.as_deref().map_or(0, str::len)
                    + path.as_deref().map_or(0, str::len)
                    + detail.as_deref().map_or(0, str::len)
                    + diff.as_deref().map_or(0, str::len)
            }
            Self::TaskCompletion { id, summary } => id.len() + summary.len(),
            Self::Delegation {
                agent_id,
                name,
                preset,
                operation_id,
                status,
                summary,
            } => {
                agent_id.len()
                    + name.len()
                    + preset.as_deref().map_or(0, str::len)
                    + operation_id.as_deref().map_or(0, str::len)
                    + status.len()
                    + summary.as_deref().map_or(0, str::len)
            }
            Self::Notice { text, .. } => text.len(),
            Self::TurnChanges {
                turn_id,
                outcome,
                restorable,
                reason,
                rolled_back,
                files,
                total_files,
            } => {
                turn_id.len()
                    + outcome.len()
                    + usize::from(*restorable)
                    + reason.as_deref().map_or(0, str::len)
                    + usize::from(*rolled_back)
                    + usize::from(*total_files != files.len())
                    + files
                        .iter()
                        .map(|file| {
                            file.folder_id.len()
                                + file.rel_path.len()
                                + file.change.len()
                                + usize::from(file.unavailable)
                        })
                        .sum::<usize>()
            }
        }
    }

    /// Project a persisted workspace turn record onto its timeline card. The
    /// change kind and outcome keep their persisted snake_case names so a
    /// stored timeline stays stable across builds.
    pub fn from_turn_record(record: &mera_app_host::file_history::WorkspaceTurnRecord) -> Self {
        let total_files = record.changes.len();
        let files = record
            .changes
            .iter()
            .take(MAX_TIMELINE_TURN_FILES)
            .map(|change| TimelineTurnFile {
                folder_id: change.folder_id.as_str().to_owned(),
                rel_path: change.rel_path.clone(),
                change: name(&change.change),
                unavailable: change.before.as_ref().is_some_and(|state| state.oversized)
                    || change.after.as_ref().is_some_and(|state| state.oversized),
            })
            .collect();
        Self::TurnChanges {
            turn_id: record.id.clone(),
            outcome: name(&record.outcome),
            restorable: record.restorable_now(),
            reason: record.incomplete_reason(),
            rolled_back: record.rolled_back_at.is_some(),
            files,
            total_files,
        }
    }
}

/// The persisted serde name of a turn enum value (`completed`, `modified`, …).
fn name<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|raw| raw.as_str().map(str::to_owned))
        .unwrap_or_default()
}

pub(super) fn bound_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let end = input.floor_char_boundary(max_bytes);
    format!("{}…", &input[..end])
}

fn clean_title(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(MAX_TITLE_CHARS)
        .collect()
}

pub(super) fn parse_tool_event(update: &Value, include_payload: bool) -> Option<ToolEvent> {
    let id = update["toolCallId"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 512)?
        .to_owned();
    let title = update["title"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(clean_title);
    let kind = update["kind"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 48)
        .map(str::to_owned);
    let status = update["status"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 48)
        .map(str::to_owned);
    let path = update["locations"][0]["path"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 1024 && !s.contains(char::is_control))
        .map(str::to_owned);

    let mut detail = None;
    let mut diff = None;
    if include_payload {
        if let Some(items) = update["content"].as_array() {
            let mut texts = Vec::new();
            for item in items {
                match item["type"].as_str() {
                    Some("diff") => {
                        let new_text = item["newText"].as_str().unwrap_or_default();
                        let old_text = item["oldText"].as_str();
                        let formatted = format_diff(old_text, new_text);
                        if !formatted.is_empty() {
                            diff = Some(bound_utf8(&formatted, MAX_DETAIL_BYTES));
                        }
                    }
                    Some("content") => {
                        if let Some(text) = item["content"]["text"].as_str()
                            && !text.is_empty()
                        {
                            texts.push(text);
                        }
                    }
                    _ => {}
                }
            }
            if !texts.is_empty() {
                detail = Some(bound_utf8(&texts.join("\n"), MAX_DETAIL_BYTES));
            }
        }
        if detail.is_none()
            && let Some(raw) = update.get("rawOutput")
            && !raw.is_null()
        {
            let encoded = raw
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| raw.to_string());
            if !encoded.is_empty() {
                detail = Some(bound_utf8(&encoded, MAX_DETAIL_BYTES));
            }
        }
    }

    Some(ToolEvent {
        id,
        title,
        kind,
        status,
        path,
        detail,
        diff,
    })
}

fn format_diff(old_text: Option<&str>, new_text: &str) -> String {
    match old_text {
        Some(old) => {
            let mut out = String::new();
            for line in old.lines() {
                out.push_str("- ");
                out.push_str(line);
                out.push('\n');
            }
            for line in new_text.lines() {
                out.push_str("+ ");
                out.push_str(line);
                out.push('\n');
            }
            out
        }
        None => new_text
            .lines()
            .map(|line| format!("+ {line}"))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

pub(super) fn parse_notice(update: &Value) -> Option<(NoticeSeverity, String)> {
    let title = update["title"].as_str().filter(|s| !s.trim().is_empty())?;
    let severity = NoticeSeverity::from_wire(update["severity"].as_str());
    let text = match update["description"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        Some(desc) => format!("{title}\n{desc}"),
        None => title.to_owned(),
    };
    Some((severity, bound_utf8(&text, 1024)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_tool_payload_and_hides_it_during_replay() {
        let update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "title": "Edit theme",
            "kind": "edit",
            "status": "completed",
            "locations": [{"path": "/tmp/a.rs"}],
            "rawOutput": {"bytes_written": 12},
            "content": [
                {"type": "content", "content": {"type": "text", "text": "ok"}},
                {"type": "diff", "path": "/tmp/a.rs", "newText": "line1\nline2"}
            ]
        });
        let live = parse_tool_event(&update, true).expect("live event");
        assert_eq!(live.id, "call-1");
        assert_eq!(live.path.as_deref(), Some("/tmp/a.rs"));
        assert_eq!(live.detail.as_deref(), Some("ok"));
        assert_eq!(live.diff.as_deref(), Some("+ line1\n+ line2"));

        let replay = parse_tool_event(&update, false).expect("replay event");
        assert!(replay.detail.is_none());
        assert!(replay.diff.is_none());
    }

    #[test]
    fn parses_notice_with_severity_and_description() {
        let update = json!({
            "sessionUpdate": "notice",
            "severity": "warning",
            "title": "Request trimmed",
            "description": "Saved history is unchanged."
        });
        let (severity, text) = parse_notice(&update).expect("notice");
        assert_eq!(severity, NoticeSeverity::Warning);
        assert!(text.contains("Request trimmed"));
        assert!(text.contains("Saved history is unchanged."));
    }

    fn turn_record(complete: bool) -> mera_app_host::file_history::WorkspaceTurnRecord {
        use mera_app_host::file_history::{
            FileEntryKind, TurnChangeKind, TurnEntryState, TurnFileChange, TurnOutcome,
            TurnScanState, WorkspaceTurnRecord,
        };
        use mera_core::model::{FileSnapshotId, ProjectId, WorkspaceFolderId};
        let state = |hash: &str| {
            Some(TurnEntryState {
                kind: FileEntryKind::File,
                hash: Some(hash.to_owned()),
                size: 4,
                symlink_target: None,
                oversized: false,
            })
        };
        WorkspaceTurnRecord {
            id: "turn-1".into(),
            project_id: ProjectId::new("default"),
            topic_id: Some("topic".into()),
            actor: None,
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: complete.then(|| "2026-01-01T00:00:01Z".into()),
            outcome: if complete {
                TurnOutcome::Completed
            } else {
                TurnOutcome::Failed
            },
            start_scan: if complete {
                TurnScanState::Complete
            } else {
                TurnScanState::Failed
            },
            end_scan: if complete {
                TurnScanState::Complete
            } else {
                TurnScanState::NotRun
            },
            baseline_complete: complete,
            end_complete: complete,
            folders: Vec::new(),
            changes: vec![
                TurnFileChange {
                    folder_id: WorkspaceFolderId::new("folder-1"),
                    rel_path: "notes.md".into(),
                    change: TurnChangeKind::Modified,
                    before: state("hash-a"),
                    after: state("hash-b"),
                    before_snapshot_id: Some(FileSnapshotId::new("snap-1")),
                    after_snapshot_id: None,
                },
                TurnFileChange {
                    folder_id: WorkspaceFolderId::new("folder-1"),
                    rel_path: "big.bin".into(),
                    change: TurnChangeKind::Added,
                    before: None,
                    after: Some(TurnEntryState {
                        kind: FileEntryKind::File,
                        hash: None,
                        size: 1 << 30,
                        symlink_target: None,
                        oversized: true,
                    }),
                    before_snapshot_id: None,
                    after_snapshot_id: None,
                },
            ],
            removed_dirs: Vec::new(),
            created_dirs: Vec::new(),
            rolled_back_at: None,
            note: None,
        }
    }

    #[test]
    fn turn_record_maps_onto_a_rollback_card() {
        let item = TimelineItem::from_turn_record(&turn_record(true));
        let TimelineItem::TurnChanges {
            turn_id,
            outcome,
            restorable,
            reason,
            rolled_back,
            files,
            total_files,
        } = item
        else {
            panic!("expected a turn changes card");
        };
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
            "oversized states cannot be rolled back"
        );

        let incomplete = TimelineItem::from_turn_record(&turn_record(false));
        let TimelineItem::TurnChanges {
            outcome,
            restorable,
            reason,
            ..
        } = incomplete
        else {
            panic!("expected a turn changes card");
        };
        assert_eq!(outcome, "failed");
        assert!(!restorable);
        assert!(reason.is_some(), "an incomplete turn explains itself");
    }

    #[test]
    fn turn_changes_card_counts_every_field_and_roundtrips() {
        let item = TimelineItem::from_turn_record(&turn_record(true));
        // turn-1 | completed | restorable | folder-1 notes.md modified |
        // folder-1 big.bin added (unavailable)
        assert_eq!(
            item.byte_len(),
            "turn-1".len()
                + "completed".len()
                + 1
                + ("folder-1".len() + "notes.md".len() + "modified".len())
                + ("folder-1".len() + "big.bin".len() + "added".len() + 1)
        );
        let encoded = serde_json::to_string(&item).expect("serialize card");
        let decoded: TimelineItem = serde_json::from_str(&encoded).expect("deserialize card");
        assert_eq!(decoded, item);
        assert_eq!(decoded.byte_len(), item.byte_len());

        let incomplete = TimelineItem::from_turn_record(&turn_record(false));
        let TimelineItem::TurnChanges {
            outcome, reason, ..
        } = &incomplete
        else {
            panic!("expected a turn changes card");
        };
        assert_eq!(
            incomplete.byte_len(),
            item.byte_len() - "completed".len()
                + outcome.len()
                - 1 // restorable flips to false
                + reason.as_deref().map_or(0, str::len)
        );
        assert_eq!(
            serde_json::from_str::<TimelineItem>(&serde_json::to_string(&incomplete).unwrap())
                .expect("roundtrip"),
            incomplete
        );
    }

    #[test]
    fn timelines_saved_without_turn_changes_still_load() {
        let notice: TimelineItem = serde_json::from_str(
            r#"{"type":"notice","severity":"warning","text":"Saved history is unchanged."}"#,
        )
        .expect("older notice item");
        assert_eq!(
            notice,
            TimelineItem::Notice {
                severity: NoticeSeverity::Warning,
                text: "Saved history is unchanged.".into(),
            }
        );
        let user: TimelineItem =
            serde_json::from_str(r#"{"type":"user","text":"hello"}"#).expect("older item");
        assert_eq!(
            user,
            TimelineItem::User {
                text: "hello".into()
            }
        );

        let card =
            serde_json::to_value(TimelineItem::from_turn_record(&turn_record(true))).unwrap();
        assert_eq!(card["type"], json!("turnchanges"));
        assert_eq!(card["turn_id"], json!("turn-1"));
        assert_eq!(card["files"][0]["change"], json!("modified"));
        assert_eq!(card["total_files"], json!(2));
    }

    #[test]
    fn turn_cards_bound_embedded_files_but_keep_the_total_count() {
        let mut record = turn_record(true);
        record.changes = (0..(MAX_TIMELINE_TURN_FILES + 5))
            .map(|index| mera_app_host::file_history::TurnFileChange {
                folder_id: mera_core::model::WorkspaceFolderId::new("folder-1"),
                rel_path: format!("file-{index}.txt"),
                change: mera_app_host::file_history::TurnChangeKind::Modified,
                before: None,
                after: None,
                before_snapshot_id: None,
                after_snapshot_id: None,
            })
            .collect();
        let item = TimelineItem::from_turn_record(&record);
        let TimelineItem::TurnChanges {
            files, total_files, ..
        } = &item
        else {
            panic!("expected a turn changes card");
        };
        assert_eq!(files.len(), MAX_TIMELINE_TURN_FILES);
        assert_eq!(*total_files, MAX_TIMELINE_TURN_FILES + 5);
        let encoded = serde_json::to_string(&item).expect("serialize bounded card");
        let decoded: TimelineItem = serde_json::from_str(&encoded).expect("deserialize card");
        assert_eq!(decoded, item);

        // Older stored cards without total_files still load; the count falls
        // back to the embedded list length.
        let legacy: TimelineItem = serde_json::from_str(
            r#"{"type":"turnchanges","turn_id":"turn-old","outcome":"completed","restorable":true,"reason":null,"rolled_back":false,"files":[]}"#,
        )
        .expect("legacy turn card");
        assert!(matches!(
            legacy,
            TimelineItem::TurnChanges { total_files: 0, .. }
        ));
    }
}
