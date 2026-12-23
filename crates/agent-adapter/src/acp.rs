//! Sandboxed TARS. Desktop read-only sessions can reuse a connection.
//! Tool grants expire at every turn boundary.
pub(crate) mod command;
pub use command::Scope as CommandScope;
mod activity;
pub use activity::{ActiveTool, Activity, Phase};
mod agents;
pub use agents::DelegationEvent;
mod controls;
pub use controls::{SessionControls, SessionOption};
mod elicitation;
pub use elicitation::{ElicitationField, ElicitationForm, ElicitationKind, ElicitationResponse};
mod launch;
mod library;
pub use library::{Instruction, Library};
mod preferences;
pub use preferences::{LegacyDesktopInfo, ModelFields};
pub mod tars_config;
pub use tars_config::{
    INPUT_MODALITIES, ModelLimitEntry, ModelProfileEntry, PROVIDER_PRESETS, ProviderPreset,
    SUPPORTED_PROVIDERS, fetch_models, fetch_models_in_thread, models_endpoint,
    provider_endpoint_path, resolve_endpoint, strip_endpoint_protocol_suffix,
};
pub mod workspace_profiles;
pub use workspace_profiles::{WorkspaceAgentProfile, WorkspaceProfileConfig};
mod prompt;
pub use prompt::{
    MAX_ATTACHMENTS_PER_PROMPT, MAX_IMAGE_BYTES, MAX_IMAGES_PER_PROMPT, PromptAttachment,
    detect_image_mime, encode_image_attachment,
};
mod selection;
pub use selection::{SelectionItem, SelectionTarget};
mod protocol;
pub use protocol::Desktop;
mod runtime;
pub use runtime::{
    ArtifactDigestInfo, CommandsTrust, ContextEstimate, RuntimeSnapshot, ServerStatus,
    WorkspaceAgentMeta, WorkspaceAgentsTrust, WorkspaceArtifacts, WorkspaceConfigTrust,
    WorkspaceRuntimeInfo,
};
mod timeline;
pub use timeline::{
    MAX_TIMELINE_TURN_FILES, NoticeSeverity, TimelineItem, TimelineTurnFile, ToolEvent,
};

use crate::{AgentAdapter, ConnectionBinding, ConnectionRegistry, ConnectionScope, HostContext};
use mera_app_host::WorkspaceHost;
use mera_core::{model::ProjectId, project::WorkspaceFolder};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
pub use tokio_util::sync::CancellationToken;

type Result<T> = std::result::Result<T, &'static str>;

pub enum Action {
    Inspect,
    Configure {
        session: String,
        key: String,
        value: String,
    },
    List,
    Prompt(String),
    PromptWithAttachments {
        text: String,
        attachments: Vec<PromptAttachment>,
    },
    New,
    History(Option<String>),
    Rename {
        session: String,
        title: String,
    },
    Delete {
        session: String,
    },
    TrustWorkspaceArtifact {
        artifact: String,
        sha256: String,
    },
}

#[derive(Clone, Debug)]
pub struct Conversation {
    pub id: String,
    pub title: String,
    pub updated: String,
}

#[derive(Debug)]
pub struct History {
    pub sessions: Vec<Conversation>,
    pub current: Option<String>,
    pub items: Vec<TimelineItem>,
}

#[derive(Debug)]
pub struct Capabilities {
    pub version: String,
    pub sessions: Vec<&'static str>,
    pub prompts: Vec<&'static str>,
}

pub enum Event {
    Capabilities(Capabilities),
    Conversations(Vec<Conversation>, Option<String>),
    History(History),
    Controls(SessionControls),
    Runtime(RuntimeSnapshot),
    Usage(u64, u64),
    Notice(NoticeSeverity, String),
    Text(String),
    Thought(String),
    ToolUpdate(ToolEvent),
    Delegation(DelegationEvent),
    Approval {
        preview: String,
        decision: oneshot::Sender<bool>,
    },
    Elicitation {
        form: ElicitationForm,
        decision: oneshot::Sender<ElicitationResponse>,
    },
    /// File-history summary of a completed workspace turn. Emitted before
    /// [`Event::Finished`] for every prompt turn.
    TurnChanges(mera_app_host::file_history::WorkspaceTurnRecord),
    WorkspaceTrustConfirmed {
        artifact: String,
        sha256: String,
        requires_restart: bool,
    },
    Finished(Result<&'static str>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Access {
    #[default]
    Read,
    Edit,
    Commands,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Settings {
    pub folder: Option<WorkspaceFolder>,
    pub access: Access,
    pub binary: PathBuf,
    /// Mera's own TARS store home (sessions, library, legacy migration input).
    pub home: PathBuf,
    /// TARS user-global config directory for this instance: the resolved
    /// `TARS_HOME`, else `~/.tars`. Pinned once in [`Settings::desktop`] so
    /// profile reads and writes never depend on process-wide env state.
    pub tars_home: PathBuf,
    pub app_data: PathBuf,
}

impl Settings {
    pub fn desktop(app_data: PathBuf) -> Result<Self> {
        let home = std::env::home_dir().ok_or("Home directory unavailable")?;
        Ok(Self {
            folder: None,
            access: Access::Read,
            binary: std::env::var_os("MERA_TARS_BIN")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local/bin/tars")),
            home: std::env::var_os("MERA_TARS_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".mera-tars")),
            tars_home: tars_config::default_tars_config_dir()?,
            app_data,
        })
    }
}

pub struct Turn {
    pub events: mpsc::Receiver<Event>,
    pub settled: CancellationToken,
    stop: CancellationToken,
    cancel_agent: Option<mpsc::Sender<String>>,
}
impl Drop for Turn {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}
impl Turn {
    pub fn cancel(&self) {
        self.stop.cancel();
    }
    pub fn agent_cancel_sender(&self) -> Option<mpsc::Sender<String>> {
        self.cancel_agent.clone()
    }
    /// Call within the desktop's Tokio runtime.
    pub fn start(
        host: Arc<dyn HostContext>,
        project: ProjectId,
        settings: Settings,
        prompt: String,
        stop: CancellationToken,
    ) -> Self {
        Self::request(host, project, settings, Action::Prompt(prompt), stop)
    }
    pub fn request(
        host: Arc<dyn HostContext>,
        project: ProjectId,
        settings: Settings,
        action: Action,
        stop: CancellationToken,
    ) -> Self {
        Desktop::with_idle_timeout(Duration::ZERO).request(host, project, settings, action, stop)
    }
}

struct Gate {
    topic: Option<String>,
    session: Mutex<Option<String>>,
    /// Turn id bound for the live workspace turn, if any. Only a prompt turn
    /// sets it; ACP `fs/write_text_file` writes are attributed to it.
    turn: Mutex<Option<String>>,
    host: Arc<dyn HostContext>,
    project: ProjectId,
    stop: CancellationToken,
    commands: std::sync::OnceLock<command::Scope>,
    grants: Mutex<Vec<(String, Value)>>,
}

impl HostContext for Gate {
    fn workspace(&self) -> Arc<WorkspaceHost> {
        self.host.workspace()
    }
    fn active_project(&self) -> ProjectId {
        self.host.active_project()
    }
    fn task_turn(&self) -> Option<mera_app_host::tasks::TaskTurn> {
        let origin = self
            .topic
            .clone()
            .zip(self.session.lock().ok()?.clone())
            .map(|(topic, session)| mera_app_host::tasks::TaskOrigin { topic, session });
        Some(mera_app_host::tasks::TaskTurn {
            stop: self.stop.clone(),
            origin,
        })
    }
    fn command_scope(&self) -> Option<&command::Scope> {
        self.commands.get()
    }
    fn authorize_tool(&self, tool: &str, input: &Value) -> bool {
        if self.stop.is_cancelled() || self.active_project() != self.project {
            return false;
        }
        let Ok(mut grants) = self.grants.lock() else {
            return false;
        };
        let Some(index) = grants
            .iter()
            .position(|(name, args)| name == tool && args == input)
        else {
            return false;
        };
        grants.swap_remove(index);
        true
    }
}

impl Gate {
    fn turn_id(&self) -> Option<String> {
        self.turn.lock().ok().and_then(|id| id.clone())
    }
    fn set_turn_id(&self, id: Option<String>) {
        if let Ok(mut turn) = self.turn.lock() {
            *turn = id;
        }
    }
    async fn folders(&self) -> Result<Vec<WorkspaceFolder>> {
        if self.active_project() != self.project {
            return Err("Project changed");
        }
        self.workspace()
            .project_service()
            .folders(&self.project)
            .await
            .map_err(|_| "Cannot load project folders")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    struct Stub;
    impl HostContext for Stub {
        fn workspace(&self) -> Arc<WorkspaceHost> {
            unreachable!()
        }
        fn active_project(&self) -> ProjectId {
            ProjectId::new("test")
        }
    }
    #[test]
    fn grant_is_exact_single_use_and_bound_to_the_live_project() {
        let args = json!({"ids":["a"]});
        let grant = ("remove".to_owned(), args.clone());
        let mut gate = Gate {
            topic: None,
            session: Default::default(),
            turn: Default::default(),
            host: Arc::new(Stub),
            project: ProjectId::new("other"),
            stop: CancellationToken::new(),
            commands: Default::default(),
            grants: Mutex::new(vec![grant.clone()]),
        };
        assert!(!gate.authorize_tool("remove", &args));
        gate.project = ProjectId::new("test");
        assert!(!gate.authorize_tool("other", &args));
        assert!(!gate.authorize_tool("remove", &json!({"ids":["b"]})));
        assert!(gate.authorize_tool("remove", &args));
        assert!(!gate.authorize_tool("remove", &args));
        gate.grants.lock().unwrap().push(grant);
        gate.stop.cancel();
        assert!(!gate.authorize_tool("remove", &args));
    }
}
