//! Negotiated ACP child-agent lifecycle notifications and cancellation helpers.
use serde_json::Value;

pub(super) const KEY: &str = "tars.dev/sessionAgents";
pub(super) const NOTIFICATION: &str = "_tars/session/agent";
pub(super) const CANCEL_METHOD: &str = "_tars/session/agent/cancel";
const MAX_SUMMARY_BYTES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DelegationEvent {
    pub agent_id: String,
    pub name: String,
    pub preset: Option<String>,
    pub operation_id: Option<String>,
    pub parent_operation_id: Option<String>,
    pub status: String,
    pub summary: Option<String>,
}

fn clean_field(raw: Option<&str>, max_bytes: usize) -> Option<String> {
    let cleaned: String = raw?
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= max_bytes {
        return Some(trimmed.to_owned());
    }
    let end = trimmed.floor_char_boundary(max_bytes);
    Some(format!("{}…", &trimmed[..end]))
}

pub(super) fn parse_event(params: &Value) -> Option<DelegationEvent> {
    let agent_id = clean_field(params["agentId"].as_str(), 256)?;
    let name = clean_field(params["name"].as_str(), 96).unwrap_or_else(|| "agent".into());
    let status = clean_field(params["status"].as_str(), 48)?;
    Some(DelegationEvent {
        agent_id,
        name,
        preset: clean_field(params["preset"].as_str(), 96),
        operation_id: clean_field(params["operationId"].as_str(), 256),
        parent_operation_id: clean_field(params["parentOperationId"].as_str(), 256),
        status,
        summary: clean_field(params["summary"].as_str(), MAX_SUMMARY_BYTES),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_bounded_delegation_event() {
        let ev = parse_event(&json!({
            "sessionId": "s1",
            "agentId": "a1",
            "name": "explore",
            "preset": "explore",
            "operationId": "op-1",
            "status": "running",
            "summary": "tool:\nread_file"
        }))
        .expect("event");
        assert_eq!(ev.agent_id, "a1");
        assert_eq!(ev.name, "explore");
        assert_eq!(ev.preset.as_deref(), Some("explore"));
        assert_eq!(ev.operation_id.as_deref(), Some("op-1"));
        assert_eq!(ev.status, "running");
        assert_eq!(ev.summary.as_deref(), Some("tool: read_file"));
        assert!(parse_event(&json!({"status": "running"})).is_none());
    }
}
