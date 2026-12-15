use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use mera_agent_adapter::{AgentAdapterState, start_dev_from_env};
use mera_app_host::dto::{ProjectDto, ProjectMetadataInputDto};
use mera_app_host::{
    AppHostError, DesktopHost, default_data_path, default_desktop_app_data_dir,
    resolve_desktop_roots,
};
use mera_core::board::{
    BoardCommand, BoardDocument, BoardItem, BoardItemKind, BoardItemPosition, BoardItemSize,
};
use mera_core::command::{CommandActor, CommandActorKind, CommandProvenance, OperationContext};
use mera_core::diagnostic::{
    Diagnostic, DiagnosticCode, DiagnosticSeverity, DiagnosticSourceName, DiagnosticTarget,
    DiagnosticTargetDomain,
};
use mera_core::event::{EventReceiver, Timestamp};
use mera_core::model::{BoardItemId, DiagnosticId, ProjectId};
use mera_core::project::ProjectMetadata;
use tokio::runtime::Runtime;

const DEFAULT_PROJECT_ID: &str = "default";
const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Owns the in-process Tokio runtime, [`DesktopHost`], and optional MCP adapter driven by the GPUI shell.
pub struct HostBridge {
    runtime: Arc<Runtime>,
    host: DesktopHost,
    mcp_adapter: AgentAdapterState,
    next_item_seq: AtomicU64,
}

impl HostBridge {
    /// Bootstrap against an explicit isolated directory without spawning the
    /// external `text-mod` binary or binding the dev MCP server from env.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn bootstrap(root_dir: PathBuf) -> Result<Arc<Self>, AppHostError> {
        let runtime = Self::build_runtime();
        let app_data_dir = root_dir.join("app-data");
        let data_dir = default_data_path(&app_data_dir);
        let mods_dir = app_data_dir.join("mods");

        let host = runtime.block_on(DesktopHost::bootstrap_isolated_roots(
            &app_data_dir,
            &data_dir,
            &mods_dir,
        ))?;

        let bridge = Arc::new(Self {
            runtime,
            host,
            mcp_adapter: AgentAdapterState::empty(),
            next_item_seq: AtomicU64::new(1),
        });

        bridge.ensure_default_project_and_seed()?;
        Ok(bridge)
    }

    /// Production desktop bootstrap: resolves the shared desktop workspace,
    /// mods directory, bundled `text-mod` binary, and optional env-gated MCP dev
    /// connection (`MERA_MCP_PORT` + `MERA_MCP_TOKEN`).
    pub fn bootstrap_desktop(dir_override: Option<PathBuf>) -> Result<Arc<Self>, AppHostError> {
        let runtime = Self::build_runtime();
        let default_app_data_dir = dir_override
            .or_else(default_desktop_app_data_dir)
            .unwrap_or_else(|| std::env::temp_dir().join("mera-gpui-dev"));
        let home_dir = std::env::home_dir();
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(std::path::Path::to_path_buf));
        let local_app_data_dir = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);

        let roots = resolve_desktop_roots(
            default_app_data_dir,
            home_dir.as_deref(),
            exe_dir.as_deref(),
            local_app_data_dir.as_deref(),
        )
        .map_err(bootstrap_root_error)?;

        for warning in &roots.warnings {
            eprintln!("[mera] {warning}");
        }

        let (host, mcp_adapter) = runtime.block_on(async {
            let host = DesktopHost::bootstrap_with_roots(
                &roots.app_data_dir,
                &roots.data_dir,
                &roots.mods_dir,
            )
            .await?;
            let mcp_adapter = start_dev_from_env(Arc::new(host.clone())).await;
            Ok::<_, AppHostError>((host, mcp_adapter))
        })?;

        let bridge = Arc::new(Self {
            runtime,
            host,
            mcp_adapter,
            next_item_seq: AtomicU64::new(1),
        });

        bridge.ensure_default_project_and_seed()?;
        Ok(bridge)
    }

    fn build_runtime() -> Arc<Runtime> {
        Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_name("mera-gpui-tokio")
                .build()
                .expect("failed to build tokio runtime"),
        )
    }

    fn ensure_default_project_and_seed(&self) -> Result<(), AppHostError> {
        let workspace = self.host.workspace_arc();
        let initial_project_id = self.host.active_project_id();
        let snapshot = self.runtime.block_on(async {
            let mut active_id = initial_project_id;
            let mut allow_seed = true;

            if workspace
                .project_service()
                .load_project(&active_id)
                .await
                .is_err()
            {
                let existing = self.host.list_projects().await?;
                if let Some(first) = existing.first() {
                    self.host.set_active_project(&first.id).await?;
                    active_id = ProjectId::new(&first.id);
                    allow_seed = false;
                } else {
                    let default_id = ProjectId::new(DEFAULT_PROJECT_ID);
                    let now = Timestamp::new(jiff::Timestamp::now().to_string());
                    let metadata = ProjectMetadata::new(
                        "Default Project",
                        "Mera GPUI parallel desktop shell",
                        now.clone(),
                        now,
                    );
                    workspace
                        .project_service()
                        .create_project(default_id.clone(), metadata)
                        .await?;
                    active_id = default_id;
                }
            }

            let doc = workspace.board_service().snapshot(&active_id).await?;
            // Only seed welcome notes on an untouched v0 default board so real
            // user workspaces that were intentionally cleared stay empty.
            if allow_seed && doc.items().is_empty() && doc.version().get() == 0 {
                let seed = vec![
                    BoardCommand::AddItem {
                        item_id: self.next_item_id("note"),
                        kind: BoardItemKind::Note {
                            content: "Welcome to Mera GPUI\nDouble-click to edit inline."
                                .to_string(),
                        },
                        position: BoardItemPosition::new(80, 80),
                        size: BoardItemSize::new(300, 150),
                    },
                    BoardCommand::AddItem {
                        item_id: self.next_item_id("note"),
                        kind: BoardItemKind::Note {
                            content: "2D Camera Canvas\nScroll to zoom (25%-200%), drag empty space to pan."
                                .to_string(),
                        },
                        position: BoardItemPosition::new(430, 110),
                        size: BoardItemSize::new(300, 150),
                    },
                ];
                workspace
                    .board_service()
                    .apply_commands(&active_id, &Self::human_context(), None, seed)
                    .await?;
            }

            workspace.board_service().snapshot(&active_id).await
        })?;

        self.sync_item_seq(&snapshot);
        Ok(())
    }

    fn sync_item_seq(&self, snapshot: &BoardDocument) {
        let max_seq = snapshot
            .items()
            .keys()
            .filter_map(|id| id.as_str().rsplit('-').next()?.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        self.next_item_seq
            .fetch_max(max_seq.saturating_add(1), Ordering::Relaxed);
    }

    pub fn runtime(&self) -> &Arc<Runtime> {
        &self.runtime
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn desktop_host(&self) -> &DesktopHost {
        &self.host
    }

    pub fn active_project_id(&self) -> ProjectId {
        self.host.active_project_id()
    }

    #[allow(dead_code)]
    pub fn mcp_local_addr(&self) -> Option<SocketAddr> {
        self.mcp_adapter.local_addr()
    }

    #[allow(dead_code)]
    pub fn list_projects(&self) -> Result<Vec<ProjectDto>, AppHostError> {
        self.runtime.block_on(self.host.list_projects())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn create_project(
        &self,
        project_id: String,
        metadata: ProjectMetadataInputDto,
    ) -> Result<ProjectDto, AppHostError> {
        self.runtime
            .block_on(self.host.create_project(project_id, metadata))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set_active_project(&self, project_id: &str) -> Result<ProjectDto, AppHostError> {
        self.runtime
            .block_on(self.host.set_active_project(project_id))
    }

    pub fn subscribe_events(&self) -> EventReceiver {
        self.host.subscribe_events()
    }

    pub fn snapshot_blocking(&self) -> Result<BoardSnapshotData, AppHostError> {
        let project_id = self.host.active_project_id();
        let workspace = self.host.workspace_arc();
        let doc = self
            .runtime
            .block_on(workspace.board_service().snapshot(&project_id))?;
        Ok(BoardSnapshotData::from_doc(&doc))
    }

    pub fn add_note(&self, x: i64, y: i64, content: String) -> Result<(), AppHostError> {
        let cmd = BoardCommand::AddItem {
            item_id: self.next_item_id("note"),
            kind: BoardItemKind::Note { content },
            position: BoardItemPosition::new(x, y),
            size: BoardItemSize::new(280, 140),
        };
        self.apply_commands_blocking(vec![cmd])
    }

    pub fn move_item(&self, item_id: BoardItemId, x: i64, y: i64) -> Result<(), AppHostError> {
        let cmd = BoardCommand::MoveItem {
            item_id,
            position: BoardItemPosition::new(x, y),
        };
        self.apply_commands_blocking(vec![cmd])
    }

    pub fn update_note(&self, item_id: BoardItemId, content: String) -> Result<(), AppHostError> {
        let cmd = BoardCommand::UpdateNote { item_id, content };
        self.apply_commands_blocking(vec![cmd])
    }

    pub fn remove_item(&self, item_id: BoardItemId) -> Result<(), AppHostError> {
        let cmd = BoardCommand::RemoveItem { item_id };
        self.apply_commands_blocking(vec![cmd])
    }

    pub fn spawn_stress_notes(&self, count: usize) -> Result<(), AppHostError> {
        let cols = 10_i64;
        let commands: Vec<BoardCommand> = (0..count)
            .map(|idx| {
                let col = (idx as i64) % cols;
                let row = (idx as i64) / cols;
                let x = 80 + col * 270;
                let y = 340 + row * 170;
                BoardCommand::AddItem {
                    item_id: self.next_item_id("stress"),
                    kind: BoardItemKind::Note {
                        content: format!("Stress card #{idx}\n({x}, {y})"),
                    },
                    position: BoardItemPosition::new(x, y),
                    size: BoardItemSize::new(240, 140),
                }
            })
            .collect();
        self.apply_commands_blocking(commands)
    }

    pub fn undo(&self) -> Result<bool, AppHostError> {
        let project_id = self.host.active_project_id();
        let workspace = self.host.workspace_arc();
        let res = self.runtime.block_on(workspace.board_service().undo(
            &project_id,
            CommandActor::new(CommandActorKind::Human),
            None,
        ))?;
        Ok(res.is_some())
    }

    pub fn redo(&self) -> Result<bool, AppHostError> {
        let project_id = self.host.active_project_id();
        let workspace = self.host.workspace_arc();
        let res = self.runtime.block_on(workspace.board_service().redo(
            &project_id,
            CommandActor::new(CommandActorKind::Human),
            None,
        ))?;
        Ok(res.is_some())
    }

    /// Gracefully stop the MCP adapter (if running) and registered mods.
    pub fn shutdown(&self) {
        self.runtime.block_on(async {
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, self.mcp_adapter.shutdown()).await;
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, self.host.shutdown()).await;
        });
    }

    fn apply_commands_blocking(&self, commands: Vec<BoardCommand>) -> Result<(), AppHostError> {
        let project_id = self.host.active_project_id();
        let workspace = self.host.workspace_arc();
        self.runtime
            .block_on(workspace.board_service().apply_commands(
                &project_id,
                &Self::human_context(),
                None,
                commands,
            ))?;
        Ok(())
    }

    fn next_item_id(&self, prefix: &str) -> BoardItemId {
        let seq = self.next_item_seq.fetch_add(1, Ordering::Relaxed);
        let ts = jiff::Timestamp::now().as_millisecond();
        BoardItemId::new(format!("{prefix}-{ts}-{seq}"))
    }

    fn human_context() -> OperationContext {
        OperationContext::new(
            CommandActor::new(CommandActorKind::Human),
            CommandProvenance::Direct,
        )
    }
}

fn bootstrap_root_error(message: String) -> AppHostError {
    AppHostError::Diagnostic(Box::new(Diagnostic::new(
        DiagnosticId::new("desktop_host:invalid_root_env"),
        DiagnosticCode::new("DESKTOP_HOST/INVALID_ROOT_ENV"),
        DiagnosticSeverity::Error,
        DiagnosticSourceName::new("gpui_bridge"),
        message,
        DiagnosticTarget::new(DiagnosticTargetDomain::new("desktop_host")),
    )))
}

#[derive(Debug, Clone)]
pub struct BoardSnapshotData {
    pub version: u64,
    pub items: Vec<BoardItem>,
}

impl BoardSnapshotData {
    pub fn from_doc(doc: &BoardDocument) -> Self {
        let mut items: Vec<BoardItem> = doc.items().values().cloned().collect();
        items.sort_by_key(|item| (item.z(), item.id().as_str().to_owned()));
        Self {
            version: doc.version().get(),
            items,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mera_agent_adapter::{AgentAdapter, ConnectionRegistry, HostContext};
    use mera_core::event::Event;

    #[test]
    fn bridge_roundtrip_event_and_undo_redo() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");

        let initial = bridge.snapshot_blocking().expect("initial snapshot");
        assert_eq!(initial.items.len(), 2, "expected 2 seeded notes");

        let mut rx = bridge.subscribe_events();
        bridge
            .add_note(120, 240, "测试中文笔记 Roundtrip".to_string())
            .expect("add_note");

        let after_add = bridge.snapshot_blocking().expect("snapshot after add");
        assert_eq!(after_add.items.len(), 3);
        assert!(after_add.version > initial.version);

        let mut saw_board_changed = false;
        while let Ok(event) = rx.try_recv() {
            if let Event::Document { kind, version, .. } = event
                && kind == "board.changed"
                && version == after_add.version
            {
                saw_board_changed = true;
            }
        }
        assert!(
            saw_board_changed,
            "EventBus should emit board.changed with matching version"
        );

        let undone = bridge.undo().expect("undo");
        assert!(undone);
        let after_undo = bridge.snapshot_blocking().expect("snapshot after undo");
        assert_eq!(after_undo.items.len(), 2);

        let redone = bridge.redo().expect("redo");
        assert!(redone);
        let after_redo = bridge.snapshot_blocking().expect("snapshot after redo");
        assert_eq!(after_redo.items.len(), 3);

        bridge.shutdown();
    }

    #[test]
    fn bridge_supports_multi_project_switching_and_mcp_context() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");

        let host_ctx: Arc<dyn HostContext> = Arc::new(bridge.desktop_host().clone());
        assert_eq!(host_ctx.active_project().as_str(), "default");

        let adapter = bridge
            .runtime()
            .block_on(AgentAdapter::start(
                SocketAddr::from(([127, 0, 0, 1], 0)),
                Arc::clone(&host_ctx),
                Arc::new(ConnectionRegistry::new()),
            ))
            .expect("adapter starts on loopback ephemeral port");
        assert_ne!(adapter.local_addr().port(), 0);

        bridge
            .create_project(
                "gpui-proj-2".to_owned(),
                ProjectMetadataInputDto {
                    name: "Project Two".to_owned(),
                    description: "GPUI multi-project".to_owned(),
                    created_at: None,
                    updated_at: None,
                },
            )
            .expect("create second project");
        bridge
            .set_active_project("gpui-proj-2")
            .expect("switch active project");

        assert_eq!(bridge.active_project_id().as_str(), "gpui-proj-2");
        assert_eq!(host_ctx.active_project().as_str(), "gpui-proj-2");

        let proj2_initial = bridge.snapshot_blocking().expect("proj2 snapshot");
        assert!(proj2_initial.items.is_empty());

        bridge
            .add_note(40, 60, "Project 2 note".to_string())
            .expect("add note to proj2");
        let proj2_after = bridge.snapshot_blocking().expect("proj2 after add");
        assert_eq!(proj2_after.items.len(), 1);

        bridge
            .set_active_project("default")
            .expect("switch back to default");
        assert_eq!(host_ctx.active_project().as_str(), "default");
        assert_eq!(
            bridge
                .snapshot_blocking()
                .expect("default snapshot")
                .items
                .len(),
            2
        );

        bridge.runtime().block_on(adapter.shutdown());
        bridge.shutdown();
    }

    #[test]
    fn existing_workspace_without_default_opens_first_project_without_creating_default() {
        let temp = tempfile::tempdir().expect("tempdir");
        let app_data_dir = temp.path().join("app-data");
        let data_dir = default_data_path(&app_data_dir);
        let mods_dir = app_data_dir.join("mods");

        // Pre-populate a workspace with only a non-default project.
        let rt = HostBridge::build_runtime();
        rt.block_on(async {
            let host = DesktopHost::bootstrap_isolated_roots(&app_data_dir, &data_dir, &mods_dir)
                .await
                .expect("bootstrap pre-existing workspace");
            host.create_project(
                "proj-1".to_owned(),
                ProjectMetadataInputDto {
                    name: "Existing Project".to_owned(),
                    description: "Non-default".to_owned(),
                    created_at: None,
                    updated_at: None,
                },
            )
            .await
            .expect("create proj-1");
            host.delete_project("default")
                .await
                .expect("delete default");
            host.shutdown().await;
        });

        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");
        assert_eq!(bridge.active_project_id().as_str(), "proj-1");

        let projects = bridge.list_projects().expect("list projects");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, "proj-1");
        assert!(!data_dir.join("projects/default").exists());

        let snapshot = bridge.snapshot_blocking().expect("snapshot proj-1");
        assert!(
            snapshot.items.is_empty(),
            "existing non-default project must not be seeded with welcome notes"
        );

        bridge.shutdown();
    }
}
