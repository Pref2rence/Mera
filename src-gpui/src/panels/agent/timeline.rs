use mera_agent_adapter::acp::{DelegationEvent, NoticeSeverity, TimelineItem, ToolEvent};
use std::collections::HashSet;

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
}
