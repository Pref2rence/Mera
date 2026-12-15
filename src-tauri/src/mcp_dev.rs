//! Tauri entry wrapper for the shared development MCP adapter.

use std::sync::Arc;

pub(crate) use mera_agent_adapter::AgentAdapterState;
use tauri::Manager;

use crate::desktop_host::DesktopHostState;

pub(crate) async fn start(app: &tauri::AppHandle) -> AgentAdapterState {
    let host = Arc::new(app.state::<DesktopHostState>().host().clone());
    mera_agent_adapter::start_dev_from_env(host).await
}
