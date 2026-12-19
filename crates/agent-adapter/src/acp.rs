//! One sandboxed TARS process per turn. The MCP credential and approvals
//! expire with the turn. Only the project-scoped TARS store survives.
pub(crate) mod command;
pub use command::Scope as CommandScope;
mod controls;
pub use controls::{SessionControls, SessionOption};
mod launch;
mod library;
pub use library::{Instruction, Library};
mod model;
mod preferences;
pub use preferences::ModelFields;
mod protocol;
mod runtime;
pub use runtime::{ContextEstimate, RuntimeSnapshot, ServerStatus};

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
    New,
    History(Option<String>),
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
    pub transcript: String,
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
    Context(&'static str),
    Text(String),
    Tool(String),
    Approval {
        preview: String,
        decision: oneshot::Sender<bool>,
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

#[derive(Clone)]
pub struct Settings {
    pub folder: Option<WorkspaceFolder>,
    pub access: Access,
    pub binary: PathBuf,
    pub home: PathBuf,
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
            app_data,
        })
    }
}

pub struct Turn {
    pub events: mpsc::Receiver<Event>,
    pub settled: CancellationToken,
    stop: CancellationToken,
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
        let (tx, events) = mpsc::channel(128);
        let gate = Arc::new(Gate {
            host,
            project,
            stop: stop.clone(),
            commands: Default::default(),
            grants: Mutex::default(),
        });
        let settled = CancellationToken::new();
        let done = settled.clone();
        tokio::spawn(async move {
            let result = run(gate, settings, action, &tx).await;
            done.cancel();
            let _ = tx.send(Event::Finished(result)).await;
        });
        Self {
            events,
            stop,
            settled,
        }
    }
}

struct Gate {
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

async fn run(
    gate: Arc<Gate>,
    settings: Settings,
    action: Action,
    tx: &mpsc::Sender<Event>,
) -> Result<&'static str> {
    if let Action::Prompt(prompt) = &action
        && (prompt.trim().is_empty() || prompt.len() > 65536)
    {
        return Err("Enter a prompt up to 64 KiB");
    }
    let folders = gate.folders().await?;
    let data = gate.workspace().config().paths().base_path().to_path_buf();
    if !cfg!(target_os = "macos") {
        return Err("Hosted TARS requires macOS Seatbelt port isolation");
    }
    if gate.stop.is_cancelled() {
        return Ok("Cancelled");
    }
    let registry = Arc::new(ConnectionRegistry::new());
    let token = registry.issue(ConnectionBinding {
        id: "tars".into(),
        label: "TARS".into(),
        scope: ConnectionScope::Project(gate.project.clone()),
    });
    let library = settings.library()?;
    let action = match action {
        Action::Prompt(prompt) => Action::Prompt(library.expand_skill(prompt)),
        other => other,
    };
    if !library.mcp && settings.access == Access::Commands {
        return Err("Enable Mera MCP to use offline shell");
    }
    let adapter = if library.mcp {
        Some(
            AgentAdapter::start(([127, 0, 0, 1], 0).into(), gate.clone(), registry.clone())
                .await
                .map_err(|_| "Cannot start local Mera tools")?,
        )
    } else {
        None
    };
    let url = adapter
        .as_ref()
        .map(|a| format!("http://{}/mcp", a.local_addr()));
    let launch = match launch::prepare(
        &settings,
        &gate.project,
        &folders,
        &data,
        adapter.as_ref().map(|a| a.local_addr().port()),
        &library,
        gate.stop.clone(),
    )
    .await
    {
        Ok(launch) => launch,
        Err(error) => {
            gate.stop.cancel();
            registry.revoke(&token);
            if let Some(a) = adapter {
                let _ = a.shutdown().await;
            }
            return Err(error);
        }
    };
    if let Some(scope) = launch.commands.clone() {
        let _ = gate.commands.set(scope);
    }
    let monitor = async {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if gate.folders().await.as_ref() != Ok(&folders) || !launch::unchanged(&folders) {
                gate.stop.cancel();
                break;
            }
        }
    };
    let result = tokio::select! {
        result = protocol::execute(&launch, &gate, tx, &token, url.as_deref(), action) => result,
        _ = monitor => Err("Workspace changed. Start a new turn."),
    };
    gate.stop.cancel();
    registry.revoke(&token);
    if let Some(a) = adapter {
        let _ = tokio::time::timeout(Duration::from_secs(2), a.shutdown()).await;
    }
    result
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
