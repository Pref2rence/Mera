//! Local project-bound sessionless timeline and archive persistence.
use mera_agent_adapter::acp::TimelineItem;
use mera_core::model::ProjectId;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_ARCHIVED_TOPICS: usize = 32;
const MAX_SNAPSHOT_BYTES: u64 = 512 * 1024;
const TIMELINES_DIR: &str = "agent-timelines";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ArchivedTopic {
    pub id: String,
    pub title: String,
    pub archived_at: String,
    #[serde(default)]
    pub session_id: Option<String>,
    pub items: Vec<TimelineItem>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct ProjectTimeline {
    pub topic: String,
    receipts: std::collections::BTreeSet<String>,
    pub active_items: Vec<TimelineItem>,
    pub archived: Vec<ArchivedTopic>,
}

fn new_topic_id() -> String {
    format!("topic-{}", jiff::Timestamp::now().as_nanosecond())
}

impl ProjectTimeline {
    pub fn topic_id(&mut self) -> String {
        if self.topic.is_empty() {
            self.topic = new_topic_id();
        }
        self.topic.clone()
    }
    // Terminal states are immutable. The receipt and the rendered item share
    // one atomic timeline snapshot. No destructive dequeue is necessary.
    pub fn receive(&mut self, rows: &[mera_app_host::tasks::TaskRecord]) -> bool {
        let mut changed = false;
        self.receipts.retain(|id| rows.iter().any(|r| &r.id == id));
        for row in rows {
            let Some(origin) = &row.origin else { continue };
            if !row.state.is_terminal() || self.receipts.contains(&row.id) {
                continue;
            }
            let items = if !self.topic.is_empty() && self.topic == origin.topic {
                &mut self.active_items
            } else if let Some(topic) = self.archived.iter_mut().find(|a| a.id == origin.topic) {
                &mut topic.items
            } else {
                continue;
            };
            let name = match row.kind {
                mera_app_host::tasks::TaskKind::BoardSummary => "Board summary",
                mera_app_host::tasks::TaskKind::OfflineShell => "Offline shell",
            };
            let summary = format!("{name} · {:?} · {}", row.state, super::tasks::detail(row));
            items.push(TimelineItem::TaskCompletion {
                id: row.id.clone(),
                summary,
            });
            self.receipts.insert(row.id.clone());
            changed = true;
        }
        changed
    }

    pub fn archive_current(&mut self, session_id: Option<String>, now: String) -> Option<String> {
        let id = self.topic_id();
        self.topic = new_topic_id();
        let title = derive_topic_title(&self.active_items)?;
        let items = std::mem::take(&mut self.active_items);
        self.archived.insert(
            0,
            ArchivedTopic {
                id,
                title: title.clone(),
                archived_at: now,
                session_id,
                items,
            },
        );
        self.archived.truncate(MAX_ARCHIVED_TOPICS);
        Some(title)
    }

    pub fn remove_archived(&mut self, topic_id: &str) {
        self.archived.retain(|topic| topic.id != topic_id);
    }

    pub fn restore_archived(&mut self, topic_id: &str) -> Option<ArchivedTopic> {
        let pos = self
            .archived
            .iter()
            .position(|topic| topic.id == topic_id)?;
        let topic = self.archived.remove(pos);
        self.archive_current(None, jiff::Timestamp::now().to_string());
        self.topic = topic.id.clone();
        let items = topic.items.clone();
        self.active_items = items;
        Some(topic)
    }
}

pub(super) fn derive_topic_title(items: &[TimelineItem]) -> Option<String> {
    let first_user = items.iter().find_map(|item| match item {
        TimelineItem::User { text } if !text.trim().is_empty() => Some(text.trim()),
        _ => None,
    });
    let raw = first_user.or_else(|| {
        items.iter().find_map(|item| match item {
            TimelineItem::Assistant { text } if !text.trim().is_empty() => Some(text.trim()),
            _ => None,
        })
    })?;
    let single_line = raw.lines().next().unwrap_or(raw).trim();
    let title: String = single_line.chars().take(60).collect();
    (!title.is_empty()).then_some(title)
}

fn fnv1a_hex(input: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn timeline_path(app_data_dir: &Path, project: &ProjectId) -> PathBuf {
    let safe_key = fnv1a_hex(project.as_str());
    app_data_dir
        .join(TIMELINES_DIR)
        .join(format!("{safe_key}.json"))
}

pub(super) fn load_timeline(app_data_dir: &Path, project: &ProjectId) -> ProjectTimeline {
    let path = timeline_path(app_data_dir, project);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return ProjectTimeline::default();
    };
    if !meta.is_file() || meta.len() > MAX_SNAPSHOT_BYTES {
        return ProjectTimeline::default();
    }
    let Ok(bytes) = fs::read(&path) else {
        return ProjectTimeline::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub(super) fn save_timeline(
    app_data_dir: &Path,
    project: &ProjectId,
    timeline: &ProjectTimeline,
) -> bool {
    let path = timeline_path(app_data_dir, project);
    let Some(parent) = path.parent() else {
        return false;
    };
    if fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(bytes) = serde_json::to_vec(timeline) else {
        return false;
    };
    if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
        return false;
    }
    let tmp = parent.join(format!(
        "{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("timeline")
    ));
    if tmp.is_symlink() {
        return false;
    }
    fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, &path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mera_agent_adapter::acp::NoticeSeverity;

    #[test]
    fn completion_survives_retry_reset_and_restore() {
        use mera_app_host::tasks::TaskRecord;
        let temp = tempfile::tempdir().unwrap();
        let project = ProjectId::new("test");
        let mut state = ProjectTimeline::default();
        let topic = state.topic_id();
        state.active_items.push(TimelineItem::User {
            text: "First".into(),
        });
        assert!(save_timeline(temp.path(), &project, &state));
        let row:TaskRecord=serde_json::from_value(serde_json::json!({
            "id":"job-1","project":"test","actor":mera_core::command::CommandActor::new(mera_core::command::CommandActorKind::Agent).with_id("tars"),
            "origin":{"topic":topic,"session":"old"},"kind":"OfflineShell","state":"Completed",
            "created_ms":10,"updated_ms":20,"result":"OfflineShell","failure":null
        })).unwrap();
        let rows = [row];
        let mut unsaved = state.clone();
        assert!(unsaved.receive(&rows));
        assert!(!save_timeline(
            &timeline_path(temp.path(), &project),
            &project,
            &unsaved
        ));
        let mut reopened = load_timeline(temp.path(), &project);
        reopened.archive_current(Some("old".into()), "today".into());
        reopened.active_items.push(TimelineItem::User {
            text: "Second".into(),
        });
        assert!(reopened.receive(&rows));
        assert_eq!(reopened.active_items.len(), 1);
        assert!(save_timeline(temp.path(), &project, &reopened));
        let mut saved = load_timeline(temp.path(), &project);
        assert!(!saved.receive(&rows));
        saved.restore_archived(&topic).unwrap();
        assert_eq!(saved.active_items.len(), 2);
        assert!(
            matches!(&saved.active_items[1],TimelineItem::TaskCompletion{id,..} if id=="job-1")
        );
        assert_eq!(saved.archived[0].title, "Second");
        assert!(!saved.receive(&rows));
        let mut unrelated = ProjectTimeline::default();
        assert!(!unrelated.receive(&rows));
    }

    #[test]
    fn archives_restores_and_persists_project_timeline() {
        let temp = tempfile::tempdir().expect("tempdir");
        let project = ProjectId::new("demo-project");
        let mut state = ProjectTimeline {
            active_items: vec![
                TimelineItem::Notice {
                    severity: NoticeSeverity::Info,
                    text: "Switched to Edit".into(),
                },
                TimelineItem::User {
                    text: "Organize reference notes".into(),
                },
                TimelineItem::Assistant {
                    text: "Done.".into(),
                },
            ],
            ..Default::default()
        };

        let title = state.archive_current(Some("sid-1".into()), "2026-12-19 16:30".into());
        assert_eq!(title.as_deref(), Some("Organize reference notes"));
        assert!(state.active_items.is_empty());
        assert_eq!(state.archived.len(), 1);
        save_timeline(temp.path(), &project, &state);

        let mut loaded = load_timeline(temp.path(), &project);
        assert_eq!(loaded.archived.len(), 1);
        let id = loaded.archived[0].id.clone();
        let restored = loaded.restore_archived(&id).expect("restore");
        assert_eq!(restored.session_id.as_deref(), Some("sid-1"));
        assert_eq!(loaded.active_items.len(), 3);
        assert!(loaded.archived.is_empty());
    }
}
