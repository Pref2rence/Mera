use serde::Deserialize;
use serde_json::Value;

pub(super) const KEY: &str = "tars.dev/sessionRuntime";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSnapshot {
    pub session_id: String,
    pub available_skills: u64,
    pub loaded_skills: Vec<String>,
    pub mcp: Vec<ServerStatus>,
    pub truncated: bool,
    pub background_tasks: u64,
    pub context: Option<ContextEstimate>,
}

#[derive(Debug, Deserialize)]
pub struct ServerStatus {
    pub id: String,
    pub enabled: bool,
    pub ready: bool,
    pub tools: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextEstimate {
    pub system: u64,
    pub instructions: u64,
    pub skills_agents: u64,
    pub environment: u64,
    pub summaries: u64,
    pub conversation: u64,
    pub tools: u64,
    pub media: u64,
    pub auto_compact: bool,
}

impl RuntimeSnapshot {
    pub(super) fn parse(value: Value, session: &str) -> Option<Self> {
        let state: Self = serde_json::from_value(value).ok()?;
        let safe = |s: &String| !s.is_empty() && s.len() <= 128 && !s.contains(char::is_control);
        (state.session_id == session
            && state.loaded_skills.len() <= 128
            && state.mcp.len() <= 128
            && state.loaded_skills.iter().all(safe)
            && state.mcp.iter().all(|s| safe(&s.id)))
        .then_some(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_is_optional_and_bound_to_the_selected_session() {
        let mut value = serde_json::json!({"sessionId":"a","loadedSkills":[],"mcp":[],
            "truncated":false,"availableSkills":0,"backgroundTasks":0});
        assert!(RuntimeSnapshot::parse(value.clone(), "a").is_some());
        assert!(RuntimeSnapshot::parse(value.clone(), "b").is_none());
        value["loadedSkills"] = serde_json::json!(["fake\nstatus"]);
        assert!(RuntimeSnapshot::parse(value, "a").is_none());
    }
}
