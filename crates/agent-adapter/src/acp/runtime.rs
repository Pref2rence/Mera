use serde::Deserialize;
use serde_json::Value;

pub(super) const KEY: &str = "tars.dev/sessionRuntime";
pub(super) const WORKSPACE_TRUST_KEY: &str = "tars.dev/workspaceTrust";
pub(super) const WORKSPACE_TRUST_METHOD: &str = "_tars/workspace/trust";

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
    #[serde(default)]
    pub workspace: Option<Box<WorkspaceRuntimeInfo>>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRuntimeInfo {
    pub default_profile: Option<String>,
    pub system_prompt_mode: String,
    #[serde(default)]
    pub available_profiles: Vec<String>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub artifacts: Option<WorkspaceArtifacts>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceArtifacts {
    pub workspace_config: WorkspaceConfigTrust,
    pub workspace_agents: WorkspaceAgentsTrust,
    pub permissions_toml: ArtifactDigestInfo,
    pub workspace_mcp: ArtifactDigestInfo,
    pub commands: CommandsTrust,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceConfigTrust {
    pub status: String,
    pub sha256: Option<String>,
    pub default_profile: Option<String>,
    #[serde(default)]
    pub requires_workspace_agents: bool,
    #[serde(default)]
    pub active: bool,
    pub diff: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceAgentsTrust {
    pub status: String,
    pub sha256: Option<String>,
    #[serde(default)]
    pub profiles: Vec<WorkspaceAgentMeta>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceAgentMeta {
    pub name: String,
    pub system_prompt_mode: String,
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub mcp: Option<Vec<String>>,
    #[serde(default)]
    pub model_profile: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactDigestInfo {
    pub status: String,
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CommandsTrust {
    pub status: String,
    pub count: u64,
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
        let workspace_ok = state.workspace.as_ref().is_none_or(|ws| {
            ws.available_profiles.len() <= 128
                && ws.available_profiles.iter().all(safe)
                && ws
                    .artifacts
                    .as_ref()
                    .is_none_or(|a| a.workspace_agents.profiles.len() <= 128)
        });
        (state.session_id == session
            && state.loaded_skills.len() <= 128
            && state.mcp.len() <= 128
            && state.loaded_skills.iter().all(safe)
            && state.mcp.iter().all(|s| safe(&s.id))
            && workspace_ok)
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

    #[test]
    fn workspace_trust_snapshot_parses_per_artifact_states() {
        let value = serde_json::json!({
            "sessionId": "s1",
            "loadedSkills": [],
            "mcp": [],
            "truncated": false,
            "availableSkills": 0,
            "backgroundTasks": 0,
            "workspace": {
                "defaultProfile": "reviewer",
                "systemPromptMode": "replace_all",
                "availableProfiles": ["explore", "general", "reviewer"],
                "truncated": false,
                "artifacts": {
                    "workspaceConfig": {
                        "status": "untrusted",
                        "sha256": "a".repeat(64),
                        "defaultProfile": "reviewer",
                        "requiresWorkspaceAgents": true,
                        "active": false
                    },
                    "workspaceAgents": {
                        "status": "untrusted",
                        "sha256": "b".repeat(64),
                        "profiles": [{
                            "name": "reviewer",
                            "systemPromptMode": "replace_all",
                            "tools": ["read_file"],
                            "mcp": ["mera"],
                            "modelProfile": "primary"
                        }],
                        "truncated": false
                    },
                    "permissionsToml": { "status": "absent", "sha256": null },
                    "workspaceMcp": { "status": "absent", "sha256": null },
                    "commands": { "status": "folder-untrusted", "count": 1 }
                }
            }
        });
        let snap = RuntimeSnapshot::parse(value, "s1").unwrap();
        let ws = snap.workspace.unwrap();
        assert_eq!(ws.default_profile.as_deref(), Some("reviewer"));
        assert_eq!(ws.system_prompt_mode, "replace_all");
        let artifacts = ws.artifacts.unwrap();
        assert_eq!(artifacts.workspace_config.status, "untrusted");
        assert!(artifacts.workspace_config.requires_workspace_agents);
        assert_eq!(artifacts.commands.status, "folder-untrusted");
    }
}
