//! The host boundary the adapter runs against.
//!
//! The adapter is an operator layer above `app-host`; it must not depend on
//! the desktop shell or its UI toolkit. A desktop shell implements this trait
//! and hands the adapter the workspace that is current at call time, because
//! the workspace can be rebuilt (for example after a backend switch) while
//! the server keeps running.

use std::sync::Arc;

use mera_app_host::{DesktopHost, WorkspaceHost};
use mera_core::model::ProjectId;

/// What the MCP server needs from its host.
pub trait HostContext: Send + Sync {
    /// The workspace that serves requests right now.
    ///
    /// Called at adapter startup to subscribe to the event bus and on every
    /// `tools/list` and `tools/call`, never cached across calls, so a rebuilt
    /// workspace is visible without restarting the adapter.
    fn workspace(&self) -> Arc<WorkspaceHost>;

    /// The project a connection that follows the active project resolves to.
    fn active_project(&self) -> ProjectId;

    /// Only the hosted approval gate can expose project tasks.
    fn task_turn(&self) -> Option<mera_app_host::tasks::TaskTurn> {
        None
    }

    /// Only a hosted, explicitly enabled turn can supply an offline runner.
    fn command_scope(&self) -> Option<&crate::acp::CommandScope> {
        None
    }

    /// A hosted session may require a matching single-use grant before dispatch.
    fn authorize_tool(&self, _tool: &str, _input: &serde_json::Value) -> bool {
        true
    }
}

impl HostContext for DesktopHost {
    fn workspace(&self) -> Arc<WorkspaceHost> {
        self.workspace_arc()
    }

    fn active_project(&self) -> ProjectId {
        self.active_project_id()
    }
}
