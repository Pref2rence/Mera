use std::ops::Deref;
use std::path::PathBuf;

use mera_app_host::{AppHostError, DesktopHost};
use mera_core::event::Event;
use tauri::ipc::Channel;

use crate::event_bridge::TauriEventBridge;

/// Tauri managed state wrapping [`DesktopHost`] and bridging events to IPC [`Channel`]s.
#[derive(Debug, Clone)]
pub struct DesktopHostState {
    host: DesktopHost,
    event_bridge: TauriEventBridge,
}

impl Deref for DesktopHostState {
    type Target = DesktopHost;

    fn deref(&self) -> &Self::Target {
        &self.host
    }
}

impl DesktopHostState {
    fn from_host(host: DesktopHost) -> Self {
        let event_bridge = TauriEventBridge::new();
        let mut event_rx = host.subscribe_events();
        let bridge_forwarder = event_bridge.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                match event_rx.recv().await {
                    Ok(event) => bridge_forwarder.broadcast(&event),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Self { host, event_bridge }
    }

    #[cfg(test)]
    pub async fn bootstrap(workspace_base_path: impl Into<PathBuf>) -> Result<Self, AppHostError> {
        Ok(Self::from_host(
            DesktopHost::bootstrap(workspace_base_path).await?,
        ))
    }

    #[cfg(test)]
    pub async fn bootstrap_with_disk_space(
        app_data_root: impl Into<PathBuf>,
        workspace_base_path: impl Into<PathBuf>,
        mods_root: impl Into<PathBuf>,
        available_bytes: u64,
        total_bytes: u64,
    ) -> Result<Self, AppHostError> {
        Ok(Self::from_host(
            DesktopHost::bootstrap_with_disk_space(
                app_data_root,
                workspace_base_path,
                mods_root,
                available_bytes,
                total_bytes,
            )
            .await?,
        ))
    }

    pub async fn bootstrap_with_roots(
        app_data_root: impl Into<PathBuf>,
        workspace_base_path: impl Into<PathBuf>,
        mods_root: impl Into<PathBuf>,
    ) -> Result<Self, AppHostError> {
        Ok(Self::from_host(
            DesktopHost::bootstrap_with_roots(app_data_root, workspace_base_path, mods_root)
                .await?,
        ))
    }

    pub fn host(&self) -> &DesktopHost {
        &self.host
    }

    pub fn subscribe_events(&self, channel: Channel<Event>) {
        self.event_bridge.subscribe(channel);
    }

    pub fn mods_open_dir(&self) -> Result<(), AppHostError> {
        let mods_root = self.host.ensure_mods_dir()?;
        opener::open(&mods_root).map_err(|e| AppHostError::Io {
            path: mods_root,
            message: format!("failed to open mods directory: {e}"),
        })
    }
}
