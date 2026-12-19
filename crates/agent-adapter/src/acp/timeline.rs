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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolEvent {
    pub id: String,
    pub title: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub path: Option<String>,
    pub detail: Option<String>,
    pub diff: Option<String>,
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
        }
    }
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
}
