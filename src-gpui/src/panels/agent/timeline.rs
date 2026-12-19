use mera_agent_adapter::acp::{NoticeSeverity, TimelineItem, ToolEvent};
use std::collections::HashSet;

const MAX_BYTES: usize = 128 * 1024;
const TRIM_TO_BYTES: usize = 96 * 1024;

#[derive(Default)]
pub(super) struct TimelineState {
    pub items: Vec<TimelineItem>,
    pub expanded_tools: HashSet<String>,
    pub expanded_thoughts: HashSet<usize>,
    bytes: usize,
    streaming_assistant: bool,
    streaming_thought: bool,
}

impl TimelineState {
    pub fn clear(&mut self) {
        self.items.clear();
        self.expanded_tools.clear();
        self.expanded_thoughts.clear();
        self.bytes = 0;
        self.streaming_assistant = false;
        self.streaming_thought = false;
    }

    pub fn load(&mut self, items: Vec<TimelineItem>) {
        self.clear();
        self.bytes = items.iter().map(TimelineItem::byte_len).sum();
        self.items = items;
        self.trim();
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
}
