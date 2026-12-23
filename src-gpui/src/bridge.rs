use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use mera_agent_adapter::acp::{Access, Action as AgentAction, CancellationToken, Settings, Turn};
use mera_agent_adapter::{AgentAdapterState, start_dev_from_env};
use mera_app_host::desktop::ProjectAssetImportOutcome;
use mera_app_host::dto::{
    ModEntryDto, ModInstallPreviewDto, ModListResponseDto, ModRuntimeEnvironmentDto,
    ModSourcesListDto, ProjectDto, ProjectMetadataInputDto, ScriptApprovalsSnapshotDto,
    StorageCleanResultDto, StoragePreflightReason, StoragePreflightResultDto, StorageStatusDto,
    StorageWriteKind, ThirdPartySourceDto,
};
use mera_app_host::file_history::{
    FileHistoryFileSummary, FileHistoryScanStatus, FileSnapshotRecord, RestoreOutcome,
    SnapshotView, TurnRollbackOutcome, TurnRollbackPreview, WorkspaceTurnRecord,
};
use mera_app_host::library_service::LibraryAddOutcome;
use mera_app_host::{
    AddResult, AppHostError, AssetStore, CollectionSummary, DesktopHost, InvokeResult, LibraryItem,
    LibraryListFilter, OperationInfo, default_data_path, default_desktop_app_data_dir,
    resolve_desktop_roots,
};
use mera_core::asset::AssetRecord;
use mera_core::board::{
    BoardCommand, BoardDocument, BoardItem, BoardItemKind, BoardItemPosition, BoardItemSize,
};
use mera_core::command::{CommandActor, CommandActorKind, CommandProvenance, OperationContext};
use mera_core::diagnostic::{
    Diagnostic, DiagnosticCode, DiagnosticSeverity, DiagnosticSourceName, DiagnosticTarget,
    DiagnosticTargetDomain,
};
use mera_core::event::{EventReceiver, Timestamp};
use mera_core::model::{
    ArtifactId, AssetId, BoardItemId, CollectionId, DiagnosticId, FileSnapshotId, ProjectId,
    SlotId, WorkspaceFolderId,
};
use mera_core::project::{ProjectMetadata, WorkspaceFolder};
use tokio::io::AsyncReadExt as _;
use tokio::runtime::Runtime;

const DEFAULT_PROJECT_ID: &str = "default";
const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Default text budget for a snapshot preview, matching the history viewer's cap.
const DEFAULT_SNAPSHOT_VIEW_TEXT_BYTES: usize = 512 * 1024;

/// Owns the in-process Tokio runtime, [`DesktopHost`], and optional MCP adapter driven by the GPUI shell.
pub struct HostBridge {
    runtime: Arc<Runtime>,
    host: DesktopHost,
    app_data_dir: PathBuf,
    mcp_adapter: AgentAdapterState,
    agent: mera_agent_adapter::acp::Desktop,
    agent_turn: std::sync::Mutex<Option<(CancellationToken, CancellationToken)>>,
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
            app_data_dir,
            mcp_adapter: AgentAdapterState::empty(),
            agent: Default::default(),
            agent_turn: Default::default(),
            next_item_seq: AtomicU64::new(1),
        });

        bridge.ensure_default_project_and_seed()?;
        Ok(bridge)
    }

    /// Bootstrap explicit isolated roots and start the bundled `text-mod`
    /// binary found beside `packaged_dir`, the directory a desktop bundle
    /// places both executables in.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn bootstrap_packaged(
        root_dir: PathBuf,
        packaged_dir: &Path,
    ) -> Result<Arc<Self>, AppHostError> {
        let runtime = Self::build_runtime();
        let app_data_dir = root_dir.join("app-data");
        let data_dir = default_data_path(&app_data_dir);
        let mods_dir = app_data_dir.join("mods");

        let host = runtime.block_on(DesktopHost::bootstrap_with_packaged_text_mod(
            &app_data_dir,
            &data_dir,
            &mods_dir,
            packaged_dir,
        ))?;

        let bridge = Arc::new(Self {
            runtime,
            host,
            app_data_dir,
            mcp_adapter: AgentAdapterState::empty(),
            agent: Default::default(),
            agent_turn: Default::default(),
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
            app_data_dir: roots.app_data_dir,
            mcp_adapter,
            agent: Default::default(),
            agent_turn: Default::default(),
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

    pub fn app_data_dir(&self) -> &Path {
        &self.app_data_dir
    }

    pub fn workspace_base_path(&self) -> PathBuf {
        self.host.workspace_base_path()
    }

    pub fn mods_root(&self) -> PathBuf {
        self.host
            .workspace_arc()
            .mod_manager()
            .paths()
            .mods_root()
            .to_path_buf()
    }

    pub fn active_project_id(&self) -> ProjectId {
        self.host.active_project_id()
    }

    pub fn mcp_local_addr(&self) -> Option<SocketAddr> {
        self.mcp_adapter.local_addr()
    }

    pub fn list_projects(&self) -> Result<Vec<ProjectDto>, AppHostError> {
        self.runtime.block_on(self.host.list_projects())
    }

    pub fn create_project(
        &self,
        project_id: String,
        metadata: ProjectMetadataInputDto,
    ) -> Result<ProjectDto, AppHostError> {
        self.runtime
            .block_on(self.host.create_project(project_id, metadata))
    }

    pub fn update_project(
        &self,
        project_id: &str,
        metadata: ProjectMetadataInputDto,
    ) -> Result<ProjectDto, AppHostError> {
        self.runtime
            .block_on(self.host.update_project(project_id, metadata))
    }

    pub fn delete_project(&self, project_id: &str) -> Result<(), AppHostError> {
        self.stop_agent();
        self.runtime.block_on(async {
            let projects = self.host.list_projects().await?;
            if projects.len() <= 1 && projects.iter().any(|p| p.id == project_id) {
                return Err(bridge_error(
                    "LAST_PROJECT",
                    "Cannot delete the last remaining project.",
                ));
            }
            self.host.delete_project(project_id).await
        })
    }

    pub fn set_active_project(&self, project_id: &str) -> Result<ProjectDto, AppHostError> {
        self.stop_agent();
        self.runtime
            .block_on(self.host.set_active_project(project_id))
    }

    pub fn list_project_assets(
        &self,
        project_id: &ProjectId,
    ) -> Result<Vec<ProjectAssetItem>, AppHostError> {
        let result = self.runtime.block_on(self.host.op_invoke(
            project_id.as_str(),
            "asset.list".to_owned(),
            serde_json::json!({}),
        ))?;
        let assets = result
            .output
            .get("assets")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let store = AssetStore::new(
            self.host
                .workspace_arc()
                .config()
                .paths()
                .project_dir(project_id.as_str()),
        );
        let mut previews: std::collections::HashMap<_, _> = self
            .runtime
            .block_on(store.list())
            .map_err(|d| AppHostError::Diagnostic(Box::new(d)))?
            .into_iter()
            .filter(|r| r.media_type.starts_with("image/"))
            .map(|r| (r.id.as_str().to_owned(), store.content_path(&r.hash)))
            .collect();
        Ok(assets
            .into_iter()
            .filter_map(|val| {
                Some(ProjectAssetItem {
                    preview: previews.remove(val.get("id")?.as_str()?),
                    id: val.get("id")?.as_str()?.to_owned(),
                    name: val.get("name")?.as_str()?.to_owned(),
                    media_type: val
                        .get("media_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("application/octet-stream")
                        .to_owned(),
                    size: val.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                    origin: val
                        .get("origin")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned(),
                    library_item: val
                        .get("library_item")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned),
                })
            })
            .collect())
    }

    /// Import external files into the project without storage preflight.
    ///
    /// GPUI imports go through [`HostBridge::import_project_assets_preflighted`];
    /// this raw form remains for tests and non-GPUI callers.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn import_project_assets(
        &self,
        project_id: &ProjectId,
        paths: Vec<PathBuf>,
    ) -> Result<Vec<String>, AppHostError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }

        let path_strings: Vec<String> = paths
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let result = self.runtime.block_on(self.host.op_invoke(
            project_id.as_str(),
            "asset.import".to_owned(),
            serde_json::json!({ "paths": path_strings }),
        ))?;
        let ids = result
            .output
            .get("assets")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
            .collect();
        Ok(ids)
    }

    /// Import project assets after evaluating storage preflight.
    ///
    /// With `confirmed == false`, an over-budget preflight returns
    /// [`PreflightGate::NeedsConfirm`] and nothing is written. `confirmed == true`
    /// runs the unchanged `asset.import` path (validation, dedup, and storage
    /// recording included).
    pub fn import_project_assets_preflighted(
        &self,
        project_id: &ProjectId,
        paths: Vec<PathBuf>,
        confirmed: bool,
    ) -> Result<PreflightGate<Vec<String>>, AppHostError> {
        let outcome = self
            .runtime
            .block_on(self.host.import_project_assets_preflighted(
                project_id.as_str(),
                paths,
                confirmed,
            ))?;
        Ok(match outcome {
            ProjectAssetImportOutcome::NeedsConfirm(result) => PreflightGate::NeedsConfirm(result),
            ProjectAssetImportOutcome::Imported(ids) => PreflightGate::Completed(ids),
        })
    }

    pub fn place_asset_on_board(
        &self,
        project_id: &ProjectId,
        asset_id: AssetId,
        x: i64,
        y: i64,
    ) -> Result<BoardItemId, AppHostError> {
        let id = self.next_item_id("asset");
        let size = BoardItemSize::new(260, 220);
        let cmd = BoardCommand::AddItem {
            item_id: id.clone(),
            kind: BoardItemKind::AssetRef {
                artifact_id: ArtifactId::new(asset_id.as_str()),
            },
            position: BoardItemPosition::new(
                x - (size.width as i64) / 2,
                y - (size.height as i64) / 2,
            ),
            size,
        };
        self.runtime
            .block_on(self.host.workspace_arc().board_service().apply_commands(
                project_id,
                &Self::human_context(),
                None,
                vec![cmd],
            ))?;
        Ok(id)
    }

    pub fn collect_asset(
        &self,
        project: &ProjectId,
        id: &str,
        name: &str,
    ) -> Result<(), AppHostError> {
        self.runtime.block_on(self.host.op_invoke(
            project.as_str(),
            "library.collect".into(),
            serde_json::json!({"items":[{"asset":id,"name":name}]}),
        ))?;
        Ok(())
    }

    pub fn list_library_items(
        &self,
        name_contains: Option<String>,
        media_type: Option<String>,
    ) -> Result<Vec<LibraryItem>, AppHostError> {
        let workspace = self.host.workspace_arc();
        let filter = LibraryListFilter {
            name_contains: name_contains.filter(|s| !s.trim().is_empty()),
            tag: None,
            media_type: media_type.filter(|s| !s.trim().is_empty()),
            include_removed: false,
        };
        self.runtime
            .block_on(workspace.library_service().list(&filter))
            .map_err(|diag| AppHostError::Diagnostic(Box::new(diag)))
    }

    /// Add files to the global library without storage preflight.
    ///
    /// GPUI adds go through [`HostBridge::add_library_files_preflighted`];
    /// this raw form remains for tests and non-GPUI callers.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn add_library_files(&self, paths: Vec<PathBuf>) -> Result<AddResult, AppHostError> {
        if paths.is_empty() {
            return Ok(AddResult {
                items: Vec::new(),
                version: 0,
            });
        }
        let workspace = self.host.workspace_arc();
        self.runtime
            .block_on(
                workspace
                    .library_service()
                    .add(paths, &Self::human_context()),
            )
            .map_err(|diag| AppHostError::Diagnostic(Box::new(diag)))
    }

    /// Add files to the global library after evaluating storage preflight.
    ///
    /// With `confirmed == false`, an over-budget preflight returns
    /// [`PreflightGate::NeedsConfirm`] and nothing is written. `confirmed == true`
    /// runs the unchanged library add path (validation, dedup, provenance, and
    /// storage recording included).
    pub fn add_library_files_preflighted(
        &self,
        paths: Vec<PathBuf>,
        confirmed: bool,
    ) -> Result<PreflightGate<AddResult>, AppHostError> {
        if paths.is_empty() {
            return Ok(PreflightGate::Completed(AddResult {
                items: Vec::new(),
                version: 0,
            }));
        }
        let workspace = self.host.workspace_arc();
        let outcome = self
            .runtime
            .block_on(workspace.library_service().add_preflighted(
                paths,
                &Self::human_context(),
                confirmed,
            ))
            .map_err(|diag| AppHostError::Diagnostic(Box::new(diag)))?;
        Ok(match outcome {
            LibraryAddOutcome::NeedsConfirm(result) => PreflightGate::NeedsConfirm(result),
            LibraryAddOutcome::Added(res) => PreflightGate::Completed(res),
        })
    }

    pub fn place_library_items_on_board(
        &self,
        project_id: &ProjectId,
        library_items: Vec<String>,
        x: i64,
        y: i64,
        name: Option<String>,
    ) -> Result<BoardItemId, AppHostError> {
        if library_items.is_empty() {
            return Err(bridge_error(
                "EMPTY_LIBRARY_SELECTION",
                "Select at least one library item to place.",
            ));
        }

        let mut input = serde_json::json!({
            "library_items": library_items,
            "position": { "x": x, "y": y },
        });
        if let Some(name) = name.filter(|s| !s.trim().is_empty()) {
            input["name"] = serde_json::Value::String(name);
        }
        let result = self.runtime.block_on(self.host.op_invoke(
            project_id.as_str(),
            "library.place".to_owned(),
            input,
        ))?;
        result.output["board_item_id"]
            .as_str()
            .and_then(|id| BoardItemId::try_new(id).ok())
            .ok_or_else(|| {
                bridge_error(
                    "INVALID_PLACEMENT",
                    "Missing board item after library placement",
                )
            })
    }

    #[allow(dead_code)]
    pub fn remove_library_item(&self, asset_id: AssetId) -> Result<(), AppHostError> {
        let workspace = self.host.workspace_arc();
        self.runtime
            .block_on(
                workspace
                    .library_service()
                    .remove(vec![asset_id], &Self::human_context()),
            )
            .map(|_| ())
            .map_err(|diag| AppHostError::Diagnostic(Box::new(diag)))
    }

    pub fn list_collections(&self) -> Result<Vec<CollectionSummary>, AppHostError> {
        let project_id = self.host.active_project_id();
        let workspace = self.host.workspace_arc();
        self.runtime
            .block_on(workspace.collection_service().list(&project_id))
    }

    pub fn get_collection(&self, collection_id: &str) -> Result<CollectionDetail, AppHostError> {
        let col_id = CollectionId::try_new(collection_id)
            .map_err(|msg| bridge_error("INVALID_COLLECTION_ID", msg))?;
        let project_id = self.host.active_project_id();
        let workspace = self.host.workspace_arc();
        let doc = self.runtime.block_on(
            workspace
                .collection_service()
                .snapshot(&project_id, &col_id),
        )?;
        Ok(CollectionDetail {
            id: doc.id().as_str().to_owned(),
            name: doc.name().to_owned(),
            version: doc.version().get(),
            slots: doc
                .slots()
                .iter()
                .map(|slot| CollectionSlotItem {
                    slot_id: slot.id.as_str().to_owned(),
                    asset_id: slot.asset.as_str().to_owned(),
                    stale_count: slot.stale_steps.len(),
                })
                .collect(),
        })
    }

    pub fn create_collection(
        &self,
        name: String,
        asset_ids: Vec<String>,
    ) -> Result<serde_json::Value, AppHostError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(bridge_error(
                "EMPTY_COLLECTION_NAME",
                "Collection name cannot be empty.",
            ));
        }
        let project_id = self.host.active_project_id();
        let result = self.runtime.block_on(self.host.op_invoke(
            project_id.as_str(),
            "collection.create".to_owned(),
            serde_json::json!({
                "name": trimmed,
                "assets": asset_ids,
            }),
        ))?;
        Ok(result.output)
    }

    pub fn place_collection_on_board(
        &self,
        collection_id: CollectionId,
        x: i64,
        y: i64,
    ) -> Result<(), AppHostError> {
        let size = BoardItemSize::new(300, 200);
        let cmd = BoardCommand::AddItem {
            item_id: self.next_item_id("col"),
            kind: BoardItemKind::Collection { collection_id },
            position: BoardItemPosition::new(
                x - (size.width as i64) / 2,
                y - (size.height as i64) / 2,
            ),
            size,
        };
        self.apply_commands_blocking(vec![cmd])
    }

    #[allow(dead_code)]
    pub fn set_collection_slot_asset(
        &self,
        collection_id: &str,
        slot_id: &str,
        asset_id: &str,
    ) -> Result<(), AppHostError> {
        let col_id = CollectionId::try_new(collection_id)
            .map_err(|msg| bridge_error("INVALID_COLLECTION_ID", msg))?;
        let slot_id =
            SlotId::try_new(slot_id).map_err(|msg| bridge_error("INVALID_SLOT_ID", msg))?;
        let asset_id =
            AssetId::try_new(asset_id).map_err(|msg| bridge_error("INVALID_ASSET_ID", msg))?;
        let project_id = self.host.active_project_id();
        let workspace = self.host.workspace_arc();
        self.runtime
            .block_on(workspace.collection_service().set_slot_asset(
                &project_id,
                &col_id,
                &Self::human_context(),
                slot_id,
                asset_id,
            ))?;
        Ok(())
    }

    pub fn list_operations(&self) -> Result<Vec<OperationInfo>, AppHostError> {
        let project_id = self.host.active_project_id();
        self.runtime
            .block_on(self.host.op_list(project_id.as_str()))
    }

    pub fn invoke_operation(
        &self,
        name: String,
        input: serde_json::Value,
    ) -> Result<InvokeResult, AppHostError> {
        let project_id = self.host.active_project_id();
        self.runtime
            .block_on(self.host.op_invoke(project_id.as_str(), name, input))
    }

    pub fn storage_status(&self) -> Result<StorageStatusDto, AppHostError> {
        self.runtime.block_on(self.host.storage_status())
    }

    pub fn storage_clean_cache(&self) -> Result<StorageCleanResultDto, AppHostError> {
        self.runtime.block_on(self.host.storage_clean_cache())
    }

    pub fn storage_clean_project_history(&self) -> Result<StorageCleanResultDto, AppHostError> {
        let project_id = self.host.active_project_id();
        self.runtime
            .block_on(self.host.storage_clean_project_history(project_id.as_str()))
    }

    pub fn storage_set_budget(
        &self,
        limit_bytes: Option<u64>,
    ) -> Result<StorageStatusDto, AppHostError> {
        self.runtime
            .block_on(self.host.storage_set_budget(limit_bytes))
    }

    pub fn storage_preflight_write(
        &self,
        kind: StorageWriteKind,
        estimated_bytes: u64,
        paths: Vec<PathBuf>,
    ) -> Result<StoragePreflightResultDto, AppHostError> {
        self.runtime.block_on(
            self.host
                .storage_preflight_write(kind, estimated_bytes, paths),
        )
    }

    // ─── File history & turn rollback facade ───────────────────────

    /// Workspace folders currently authorized for `project_id`, in project order.
    pub fn project_folders(
        &self,
        project_id: &ProjectId,
    ) -> Result<Vec<WorkspaceFolder>, AppHostError> {
        let workspace = self.host.workspace_arc();
        self.runtime
            .block_on(workspace.project_service().folders(project_id))
    }

    /// Recorded turn summaries for `project_id`, newest first.
    pub fn file_history_list_turns(
        &self,
        project_id: &ProjectId,
        limit: Option<usize>,
    ) -> Result<Vec<WorkspaceTurnRecord>, AppHostError> {
        let workspace = self.host.workspace_arc();
        self.runtime
            .block_on(workspace.file_history().list_turns(project_id, limit))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn file_history_get_turn(
        &self,
        project_id: &ProjectId,
        turn_id: &str,
    ) -> Result<Option<WorkspaceTurnRecord>, AppHostError> {
        let workspace = self.host.workspace_arc();
        self.runtime
            .block_on(workspace.file_history().get_turn(project_id, turn_id))
    }

    /// Build a rollback preview for one recorded turn; nothing is mutated.
    pub fn file_history_prepare_turn_rollback(
        &self,
        project_id: &ProjectId,
        turn_id: &str,
    ) -> Result<TurnRollbackPreview, AppHostError> {
        let workspace = self.host.workspace_arc();
        self.runtime.block_on(
            workspace
                .file_history()
                .prepare_turn_rollback(project_id, turn_id),
        )
    }

    /// Apply a previously prepared rollback plan. Refuses when the active
    /// project moved on, so a stale panel can never mutate another project.
    pub fn file_history_apply_turn_rollback(
        &self,
        project_id: &ProjectId,
        turn_id: &str,
        plan_id: &str,
        confirm_conflicts: bool,
    ) -> Result<TurnRollbackOutcome, AppHostError> {
        if self.active_project_id() != *project_id {
            return Err(bridge_error(
                "PROJECT_CHANGED",
                "Project changed. Reopen file history.",
            ));
        }
        let workspace = self.host.workspace_arc();
        self.runtime
            .block_on(workspace.file_history().apply_turn_rollback(
                project_id,
                turn_id,
                plan_id,
                confirm_conflicts,
                Some(CommandActor::new(CommandActorKind::Human)),
            ))
    }

    /// Distinct workspace files with recorded history for `project_id`.
    pub fn file_history_list_files(
        &self,
        project_id: &ProjectId,
    ) -> Result<Vec<FileHistoryFileSummary>, AppHostError> {
        let workspace = self.host.workspace_arc();
        self.runtime
            .block_on(workspace.file_history().list_files(project_id, None))
    }

    /// Snapshot records for one file, newest first.
    pub fn file_history_list_versions(
        &self,
        project_id: &ProjectId,
        folder_id: Option<&WorkspaceFolderId>,
        rel_path: Option<&str>,
    ) -> Result<Vec<FileSnapshotRecord>, AppHostError> {
        let workspace = self.host.workspace_arc();
        self.runtime.block_on(
            workspace
                .file_history()
                .list_history(project_id, folder_id, rel_path),
        )
    }

    /// Preview one stored version against the current file on disk.
    pub fn file_history_snapshot_view(
        &self,
        project_id: &ProjectId,
        snapshot_id: &FileSnapshotId,
        max_text_bytes: Option<usize>,
    ) -> Result<SnapshotView, AppHostError> {
        let workspace = self.host.workspace_arc();
        let max_text_bytes = max_text_bytes.unwrap_or(DEFAULT_SNAPSHOT_VIEW_TEXT_BYTES);
        self.runtime
            .block_on(workspace.file_history().snapshot_view(
                project_id,
                snapshot_id,
                max_text_bytes,
            ))
    }

    /// Restore one stored version into its workspace folder. Refuses when the
    /// active project moved on, so a stale panel can never mutate another project.
    pub fn file_history_restore_snapshot(
        &self,
        project_id: &ProjectId,
        snapshot_id: &FileSnapshotId,
    ) -> Result<RestoreOutcome, AppHostError> {
        if self.active_project_id() != *project_id {
            return Err(bridge_error(
                "PROJECT_CHANGED",
                "Project changed. Reopen file history.",
            ));
        }
        let workspace = self.host.workspace_arc();
        self.runtime.block_on(workspace.file_history().restore_file(
            project_id,
            snapshot_id,
            Some(CommandActor::new(CommandActorKind::Human)),
        ))
    }

    /// Pin or unpin one stored version so history cleanup keeps it.
    pub fn file_history_set_pinned(
        &self,
        project_id: &ProjectId,
        snapshot_id: &FileSnapshotId,
        pinned: bool,
    ) -> Result<FileSnapshotRecord, AppHostError> {
        let workspace = self.host.workspace_arc();
        self.runtime.block_on(
            workspace
                .file_history()
                .set_pinned(project_id, snapshot_id, pinned),
        )
    }

    /// Run a synchronous manual scan of the active workspace folders.
    pub fn file_history_scan_now(
        &self,
        project_id: &ProjectId,
    ) -> Result<FileHistoryScanStatus, AppHostError> {
        if self.active_project_id() != *project_id {
            return Err(bridge_error(
                "PROJECT_CHANGED",
                "Project changed. Reopen file history.",
            ));
        }
        self.runtime.block_on(
            self.host
                .file_history_scan_project(project_id.as_str(), Some(false)),
        )
    }

    // ─── Mod manager facade ────────────────────────────────────────

    pub fn mods_list(&self) -> ModListResponseDto {
        self.host.mods_list()
    }

    pub fn ensure_mods_dir(&self) -> Result<PathBuf, AppHostError> {
        self.host.ensure_mods_dir()
    }

    pub fn mods_preview_archive(&self, path: &str) -> Result<ModInstallPreviewDto, AppHostError> {
        self.host.mods_preview_archive(path)
    }

    pub fn mods_preview_directory(&self, path: &str) -> Result<ModInstallPreviewDto, AppHostError> {
        self.host.mods_preview_directory(path)
    }

    pub fn mods_inspect(&self, path: &str) -> Result<ModInstallPreviewDto, AppHostError> {
        if Path::new(path).is_dir() {
            self.mods_preview_directory(path)
        } else {
            self.mods_preview_archive(path)
        }
    }

    pub fn mods_install_archive(
        &self,
        path: &str,
        consent_granted: bool,
        consent_permission_expansion: bool,
        enabled: bool,
        agent_visible_operations: Vec<String>,
    ) -> Result<ModEntryDto, AppHostError> {
        self.runtime.block_on(self.host.mods_install_archive(
            path,
            consent_granted,
            consent_permission_expansion,
            enabled,
            agent_visible_operations,
        ))
    }

    pub fn mods_install_directory(
        &self,
        path: &str,
        consent_granted: bool,
        consent_permission_expansion: bool,
        enabled: bool,
        agent_visible_operations: Vec<String>,
    ) -> Result<ModEntryDto, AppHostError> {
        self.runtime.block_on(self.host.mods_install_directory(
            path,
            consent_granted,
            consent_permission_expansion,
            enabled,
            agent_visible_operations,
        ))
    }

    pub fn mods_install(
        &self,
        path: &str,
        consent_granted: bool,
        consent_permission_expansion: bool,
        enabled: bool,
        agent_visible_operations: Vec<String>,
    ) -> Result<ModEntryDto, AppHostError> {
        if Path::new(path).is_dir() {
            self.mods_install_directory(
                path,
                consent_granted,
                consent_permission_expansion,
                enabled,
                agent_visible_operations,
            )
        } else {
            self.mods_install_archive(
                path,
                consent_granted,
                consent_permission_expansion,
                enabled,
                agent_visible_operations,
            )
        }
    }

    pub fn mods_set_enabled(
        &self,
        mod_id: &str,
        enabled: bool,
    ) -> Result<ModEntryDto, AppHostError> {
        self.runtime
            .block_on(self.host.mods_set_enabled(mod_id, enabled))
    }

    pub fn mods_set_agent_visibility(
        &self,
        mod_id: &str,
        operations: Vec<String>,
    ) -> Result<ModEntryDto, AppHostError> {
        self.runtime
            .block_on(self.host.mods_set_agent_visibility(mod_id, operations))
    }

    pub fn mods_reload_local(
        &self,
        mod_id: &str,
        consent_permission_expansion: bool,
    ) -> Result<ModEntryDto, AppHostError> {
        self.runtime.block_on(
            self.host
                .mods_reload_local(mod_id, consent_permission_expansion),
        )
    }

    pub fn mods_uninstall(&self, mod_id: &str, remove_files: bool) -> Result<(), AppHostError> {
        self.runtime
            .block_on(self.host.mods_uninstall(mod_id, remove_files))
    }

    pub fn mods_runtime_env(&self) -> ModRuntimeEnvironmentDto {
        self.host.mods_runtime_status()
    }

    pub fn mods_uv_bootstrap(
        &self,
        archive_url: Option<&str>,
        expected_sha256: Option<&str>,
    ) -> Result<ModRuntimeEnvironmentDto, AppHostError> {
        self.runtime
            .block_on(self.host.mods_uv_bootstrap(archive_url, expected_sha256))
    }

    pub fn mods_sources_list(&self) -> Result<ModSourcesListDto, AppHostError> {
        self.host.mods_sources_list()
    }

    pub fn mods_sources_add(
        &self,
        name: &str,
        url: &str,
        public_key_ed25519: Option<&str>,
    ) -> Result<ThirdPartySourceDto, AppHostError> {
        self.host.mods_sources_add(name, url, public_key_ed25519)
    }

    pub fn mods_sources_set_enabled(
        &self,
        source_id: &str,
        enabled: bool,
    ) -> Result<ThirdPartySourceDto, AppHostError> {
        self.host.mods_sources_set_enabled(source_id, enabled)
    }

    pub fn mods_sources_remove(&self, source_id: &str) -> Result<(), AppHostError> {
        self.host.mods_sources_remove(source_id)
    }

    // ─── Script approval facade ─────────────────────────────────────

    pub fn script_approvals_snapshot(&self) -> Result<ScriptApprovalsSnapshotDto, AppHostError> {
        let project_id = self.host.active_project_id();
        self.runtime
            .block_on(self.host.script_approvals_snapshot(project_id.as_str()))
    }

    pub fn script_approve_execution(
        &self,
        exec_digest: &str,
    ) -> Result<ScriptApprovalsSnapshotDto, AppHostError> {
        let project_id = self.host.active_project_id();
        self.runtime.block_on(
            self.host
                .script_approve_execution(project_id.as_str(), exec_digest),
        )
    }

    pub fn script_dismiss_execution(
        &self,
        exec_digest: &str,
    ) -> Result<ScriptApprovalsSnapshotDto, AppHostError> {
        let project_id = self.host.active_project_id();
        self.runtime.block_on(
            self.host
                .script_dismiss_execution(project_id.as_str(), exec_digest),
        )
    }

    pub fn script_revoke_execution(
        &self,
        exec_digest: &str,
    ) -> Result<ScriptApprovalsSnapshotDto, AppHostError> {
        let project_id = self.host.active_project_id();
        self.runtime.block_on(
            self.host
                .script_revoke_execution(project_id.as_str(), exec_digest),
        )
    }

    pub fn script_approve_online_prepare(
        &self,
        env_hash: &str,
    ) -> Result<ScriptApprovalsSnapshotDto, AppHostError> {
        let project_id = self.host.active_project_id();
        self.runtime.block_on(
            self.host
                .script_approve_online_prepare(project_id.as_str(), env_hash),
        )
    }

    pub fn script_dismiss_online_prepare(
        &self,
        env_hash: &str,
    ) -> Result<ScriptApprovalsSnapshotDto, AppHostError> {
        let project_id = self.host.active_project_id();
        self.runtime.block_on(
            self.host
                .script_dismiss_online_prepare(project_id.as_str(), env_hash),
        )
    }

    pub fn subscribe_events(&self) -> EventReceiver {
        self.host.subscribe_events()
    }

    pub fn snapshot_blocking(&self) -> Result<BoardSnapshotData, AppHostError> {
        self.snapshot_for(self.host.active_project_id())
    }

    pub fn snapshot_for(&self, project_id: ProjectId) -> Result<BoardSnapshotData, AppHostError> {
        let workspace = self.host.workspace_arc();
        let (doc, (can_undo, can_redo)) = self.runtime.block_on(async {
            let doc = workspace.board_service().snapshot(&project_id).await?;
            let history = workspace
                .board_service()
                .history_availability(&project_id)
                .await?;
            Ok::<_, AppHostError>((doc, history))
        })?;
        Ok(BoardSnapshotData::from_doc(&doc, can_undo, can_redo))
    }

    pub fn add_note(&self, x: i64, y: i64, content: String) -> Result<(), AppHostError> {
        self.add_note_sized(x, y, 280, 140, content)
    }

    pub fn add_note_sized(
        &self,
        x: i64,
        y: i64,
        width: i64,
        height: i64,
        content: String,
    ) -> Result<(), AppHostError> {
        let cmd = BoardCommand::AddItem {
            item_id: self.next_item_id("note"),
            kind: BoardItemKind::Note { content },
            position: BoardItemPosition::new(x, y),
            size: BoardItemSize::new(width.max(160) as u64, height.max(100) as u64),
        };
        self.apply_commands_blocking(vec![cmd])
    }

    #[allow(dead_code)]
    pub fn move_item(&self, item_id: BoardItemId, x: i64, y: i64) -> Result<(), AppHostError> {
        self.move_items(vec![(item_id, x, y)])
    }

    /// Move multiple board items atomically in one `CommandBatch`.
    pub fn move_items(&self, moves: Vec<(BoardItemId, i64, i64)>) -> Result<(), AppHostError> {
        if moves.is_empty() {
            return Ok(());
        }
        let commands = moves
            .into_iter()
            .map(|(item_id, x, y)| BoardCommand::MoveItem {
                item_id,
                position: BoardItemPosition::new(x, y),
            })
            .collect();
        self.apply_commands_blocking(commands)
    }

    /// Bind delayed writes to the project and snapshot displayed at submission.
    pub fn update_note(
        &self,
        project: &ProjectId,
        version: u64,
        item_id: BoardItemId,
        content: String,
    ) -> Result<(), AppHostError> {
        let cmd = BoardCommand::UpdateNote { item_id, content };
        self.runtime
            .block_on(self.host.workspace_arc().board_service().apply_commands(
                project,
                &Self::human_context(),
                Some(mera_core::model::DocumentVersion::new(version)),
                vec![cmd],
            ))?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn remove_item(&self, item_id: BoardItemId) -> Result<(), AppHostError> {
        self.remove_items(vec![item_id])
    }

    /// Remove multiple board items atomically in one `CommandBatch`.
    pub fn remove_items(&self, item_ids: Vec<BoardItemId>) -> Result<(), AppHostError> {
        if item_ids.is_empty() {
            return Ok(());
        }
        let commands = item_ids
            .into_iter()
            .map(|item_id| BoardCommand::RemoveItem { item_id })
            .collect();
        self.apply_commands_blocking(commands)
    }

    /// Resolve an asset id against the active project store (falling back to
    /// the global library store) without blocking the UI render thread.
    pub fn resolve_asset_blocking(&self, asset_id: &str) -> AssetResolution {
        let Ok(id) = AssetId::try_new(asset_id) else {
            return AssetResolution::Missing;
        };
        let project_id = self.host.active_project_id();
        let workspace = self.host.workspace_arc();

        self.runtime.block_on(async move {
            let project_dir = workspace.config().paths().project_dir(project_id.as_str());
            let project_store = AssetStore::new(&project_dir);

            let resolved: Option<(PathBuf, AssetRecord)> = match project_store.get_asset(&id).await
            {
                Ok(Some(rec)) => Some((project_store.content_path(&rec.hash), rec)),
                _ => {
                    let lib_store = workspace.library_service().asset_store();
                    match lib_store.get_asset(&id).await {
                        Ok(Some(rec)) => Some((lib_store.content_path(&rec.hash), rec)),
                        _ => None,
                    }
                }
            };

            let Some((path, record)) = resolved else {
                return AssetResolution::Missing;
            };

            let Ok(meta) = tokio::fs::metadata(&path).await else {
                return AssetResolution::Missing;
            };
            if !meta.is_file() {
                return AssetResolution::Missing;
            }

            if record.media_type.starts_with("image/") {
                return AssetResolution::Image {
                    path,
                    media_type: record.media_type,
                    size: record.size,
                };
            }

            if record.media_type.starts_with("text/") || record.media_type == "application/json" {
                let snippet = read_text_preview(&path, 512).await;
                return AssetResolution::Text {
                    snippet,
                    media_type: record.media_type,
                    size: record.size,
                };
            }

            AssetResolution::Other {
                media_type: record.media_type,
                size: record.size,
            }
        })
    }

    /// Resolve a collection summary and up to 4 preview slot asset ids.
    pub fn resolve_collection_blocking(
        &self,
        collection_id: &str,
    ) -> Option<CollectionSummaryInfo> {
        let col_id = CollectionId::try_new(collection_id).ok()?;
        let project_id = self.host.active_project_id();
        let workspace = self.host.workspace_arc();

        self.runtime.block_on(async move {
            let doc = workspace
                .collection_service()
                .snapshot(&project_id, &col_id)
                .await
                .ok()?;
            let preview_asset_ids = doc
                .slots()
                .iter()
                .take(4)
                .map(|slot| slot.asset.as_str().to_owned())
                .collect();
            Some(CollectionSummaryInfo {
                name: doc.name().to_owned(),
                slot_count: doc.slots().len(),
                preview_asset_ids,
            })
        })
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
        self.undo_entry(None)
    }

    pub fn undo_entry(
        &self,
        expected: Option<mera_core::model::HistoryEntryId>,
    ) -> Result<bool, AppHostError> {
        let project_id = self.host.active_project_id();
        let workspace = self.host.workspace_arc();
        let res = self.runtime.block_on(workspace.board_service().undo(
            &project_id,
            CommandActor::new(CommandActorKind::Human),
            expected.as_ref(),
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

    pub fn start_agent(
        &self,
        project: ProjectId,
        action: AgentAction,
        topic: Option<String>,
        folder: Option<WorkspaceFolder>,
        access: Access,
    ) -> Result<Turn, &'static str> {
        let mut settings = Settings::desktop(self.app_data_dir.clone())?;
        settings.folder = folder;
        settings.access = access;
        let mut active = self.agent_turn.lock().expect("agent turn");
        if let Some((_, done)) = active.as_ref()
            && !done.is_cancelled()
        {
            return Err("Wait for the previous turn to finish closing.");
        }
        let stop = CancellationToken::new();
        let _runtime = self.runtime.enter();
        let turn = self.agent.request_in_topic(
            Arc::new(self.host.clone()),
            project,
            settings,
            action,
            stop.clone(),
            topic,
        );
        *active = Some((stop, turn.settled.clone()));
        Ok(turn)
    }

    pub fn agent_activity(
        &self,
    ) -> tokio::sync::watch::Receiver<mera_agent_adapter::acp::Activity> {
        self.agent.activity()
    }

    pub fn disconnect_agent(&self) {
        self.agent.disconnect();
    }

    pub fn stop_agent(&self) {
        self.disconnect_agent();
        if let Some((stop, _)) = self.agent_turn.lock().expect("agent turn").as_ref() {
            stop.cancel();
        }
    }

    /// Stop the agent before the MCP adapter and registered mods.
    pub fn shutdown(&self) {
        let current = self.agent_turn.lock().expect("agent turn").take();
        self.runtime.block_on(async {
            if let Some((stop, done)) = current {
                stop.cancel();
                let _ = tokio::time::timeout(std::time::Duration::from_secs(22), done.cancelled())
                    .await;
            }
            self.agent.shutdown().await;
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, self.mcp_adapter.shutdown()).await;
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, self.host.shutdown()).await;
        });
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn apply_commands_blocking(
        &self,
        commands: Vec<BoardCommand>,
    ) -> Result<(), AppHostError> {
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

fn bridge_error(code: &str, message: impl Into<String>) -> AppHostError {
    AppHostError::Diagnostic(Box::new(Diagnostic::new(
        DiagnosticId::new(format!("gpui_bridge:{code}")),
        DiagnosticCode::new(format!("GPUI_BRIDGE/{code}")),
        DiagnosticSeverity::Error,
        DiagnosticSourceName::new("gpui_bridge"),
        message,
        DiagnosticTarget::new(DiagnosticTargetDomain::new("gpui_bridge")),
    )))
}

/// Generate a safe ASCII project id derived from `name` that does not collide with `existing`.
pub fn slugify_project_id(name: &str, existing: &[ProjectDto]) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() || slug == "." || slug == ".." {
        slug = format!("project-{}", jiff::Timestamp::now().as_millisecond());
    }
    let mut candidate = slug.clone();
    let mut suffix = 2usize;
    while existing.iter().any(|p| p.id == candidate) {
        candidate = format!("{slug}-{suffix}");
        suffix += 1;
    }
    candidate
}

/// Result of a storage-preflighted write.
///
/// Either the preflight requires an explicit user confirmation (nothing has been
/// written yet) or the write completed and carries its original payload.
#[derive(Debug, Clone, PartialEq)]
pub enum PreflightGate<T> {
    /// Confirmation required; nothing was written.
    NeedsConfirm(StoragePreflightResultDto),
    /// Write completed with its unchanged result payload.
    Completed(T),
}

/// A storage-budget warning raised by preflight, awaiting an explicit user choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageConfirmRequest {
    /// Source paths the user asked to import; replayed verbatim on Continue.
    pub paths: Vec<PathBuf>,
    /// Preflight result explaining why confirmation is required.
    pub result: StoragePreflightResultDto,
}

impl StorageConfirmRequest {
    pub fn new(paths: Vec<PathBuf>, result: StoragePreflightResultDto) -> Self {
        Self { paths, result }
    }

    /// Explicit warning text: why confirmation is needed, how much is written,
    /// and the projected total against the configured limit.
    pub fn warning(&self) -> String {
        let r = &self.result;
        let headline = match r.reason {
            Some(StoragePreflightReason::OverBudget) => {
                "Storage is already over the configured budget."
            }
            Some(StoragePreflightReason::WouldExceedBudget) => {
                "This import would exceed the configured storage budget."
            }
            Some(StoragePreflightReason::BelowDiskFloor) => {
                "Free disk space is already below the 10% safety floor."
            }
            None => "Storage preflight requires your confirmation.",
        };
        let projected = match r.limit_bytes {
            Some(limit) => format!(
                "Projected total {} of {} limit.",
                crate::panels::format_bytes(r.projected_total_bytes),
                crate::panels::format_bytes(limit),
            ),
            None => format!(
                "Projected total {}.",
                crate::panels::format_bytes(r.projected_total_bytes),
            ),
        };
        format!(
            "{headline} Importing {} file(s) adds {} \u{b7} {projected} \u{2014} Continue to write, or Cancel to write nothing.",
            self.paths.len(),
            crate::panels::format_bytes(r.estimated_bytes),
        )
    }
}

/// Pure state machine for the storage-confirm prompt shown before a gated import.
///
/// Mirrors the agent panel's approval slot: every offered prompt gets a fresh
/// generation id, so a callback from a superseded prompt (duplicate click, newer
/// import, project switch) is ignored instead of writing with a stale decision.
#[derive(Debug, Default)]
pub struct StorageConfirmSlot {
    pending: Option<(u64, StorageConfirmRequest)>,
    next_id: u64,
}

impl StorageConfirmSlot {
    /// Offer a confirmation prompt, replacing any pending one; returns its generation id.
    pub fn offer(&mut self, request: StorageConfirmRequest) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        self.pending = Some((id, request));
        id
    }

    /// The pending prompt and its generation id, if any.
    pub fn pending(&self) -> Option<(u64, &StorageConfirmRequest)> {
        self.pending.as_ref().map(|(id, req)| (*id, req))
    }

    /// Resolve the pending prompt `id`: `Some(true)` for Continue, `Some(false)`
    /// for Cancel, and `None` when `id` is stale or already resolved. The prompt
    /// is cleared either way, so a duplicate callback can never write twice.
    pub fn decide(&mut self, id: u64, confirm: bool) -> Option<bool> {
        if self
            .pending
            .as_ref()
            .is_some_and(|(pending_id, _)| *pending_id == id)
        {
            self.pending = None;
            return Some(confirm);
        }
        None
    }

    /// Drop any pending prompt (e.g. project switch); returns whether one was pending.
    pub fn cancel(&mut self) -> bool {
        self.pending.take().is_some()
    }

    /// Whether a prompt is awaiting a decision.
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectAssetItem {
    pub preview: Option<PathBuf>,
    pub id: String,
    pub name: String,
    pub media_type: String,
    pub size: u64,
    #[allow(dead_code)]
    pub origin: String,
    #[allow(dead_code)]
    pub library_item: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionSlotItem {
    pub slot_id: String,
    pub asset_id: String,
    pub stale_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionDetail {
    pub id: String,
    pub name: String,
    pub version: u64,
    pub slots: Vec<CollectionSlotItem>,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetResolution {
    Image {
        path: PathBuf,
        media_type: String,
        size: u64,
    },
    Text {
        snippet: String,
        media_type: String,
        size: u64,
    },
    Other {
        media_type: String,
        size: u64,
    },
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionSummaryInfo {
    pub name: String,
    pub slot_count: usize,
    pub preview_asset_ids: Vec<String>,
}

async fn read_text_preview(path: &PathBuf, max_bytes: usize) -> String {
    let Ok(file) = tokio::fs::File::open(path).await else {
        return String::new();
    };
    let mut buf = Vec::with_capacity(max_bytes);
    let mut limited = file.take(max_bytes as u64);
    if limited.read_to_end(&mut buf).await.is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[derive(Debug, Clone)]
pub struct BoardSnapshotData {
    pub version: u64,
    pub items: Vec<BoardItem>,
    pub can_undo: bool,
    pub can_redo: bool,
}

impl BoardSnapshotData {
    pub fn from_doc(doc: &BoardDocument, can_undo: bool, can_redo: bool) -> Self {
        let mut items: Vec<BoardItem> = doc.items().values().cloned().collect();
        items.sort_by_key(|item| (item.z(), item.id().as_str().to_owned()));
        Self {
            version: doc.version().get(),
            items,
            can_undo,
            can_redo,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mera_agent_adapter::{AgentAdapter, ConnectionRegistry, HostContext};
    use mera_core::event::Event;

    #[test]
    fn note_rejects_stale_and_deleted_targets_and_reopens() {
        let temp = tempfile::tempdir().unwrap();
        let open = || HostBridge::bootstrap(temp.path().to_owned()).unwrap();
        let bridge = open();
        let project = bridge.active_project_id();
        let before = bridge.snapshot_blocking().unwrap();
        let id = before.items[0].id().clone();
        let save = |v, text: &str| bridge.update_note(&project, v, id.clone(), text.to_owned());
        save(before.version, "雨夜分镜").unwrap();
        assert!(save(before.version, "stale").is_err());
        let after = bridge.snapshot_blocking().unwrap();
        bridge.remove_item(id.clone()).unwrap();
        assert!(save(after.version, "deleted").is_err());
        assert!(bridge.undo().unwrap());
        bridge.shutdown();
        drop(bridge);
        let reopened = open();
        let board = reopened.snapshot_blocking().unwrap();
        let note = board.items.iter().find(|i| i.id() == &id).unwrap();
        assert_eq!(crate::state::note_preview(note), "雨夜分镜");
        reopened.shutdown();
    }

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

        // Batch move + batch remove roundtrip
        let moved_ids: Vec<(BoardItemId, i64, i64)> = after_redo
            .items
            .iter()
            .map(|item| {
                (
                    item.id().clone(),
                    item.position().x + 50,
                    item.position().y + 30,
                )
            })
            .collect();
        bridge.move_items(moved_ids).expect("batch move");
        let after_batch_move = bridge.snapshot_blocking().expect("after batch move");
        assert!(after_batch_move.can_undo);
        assert!(!after_batch_move.can_redo);

        let all_ids: Vec<BoardItemId> = after_batch_move
            .items
            .iter()
            .map(|item| item.id().clone())
            .collect();
        bridge.remove_items(all_ids).expect("batch remove");
        let after_batch_remove = bridge.snapshot_blocking().expect("after batch remove");
        assert!(after_batch_remove.items.is_empty());

        // Single atomic undo restores all 3 items.
        assert!(bridge.undo().expect("undo batch remove"));
        let restored = bridge.snapshot_blocking().expect("restored");
        assert_eq!(restored.items.len(), 3);
        assert!(restored.can_undo);
        assert!(restored.can_redo);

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

    #[test]
    fn bridge_project_create_rename_switch_and_delete_roundtrip() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");

        // Cannot delete the last remaining project.
        assert!(bridge.delete_project("default").is_err());

        let projects = bridge.list_projects().expect("list initial");
        let slug = slugify_project_id("Studio Alpha!", &projects);
        assert_eq!(slug, "studio-alpha");

        let created = bridge
            .create_project(
                slug.clone(),
                ProjectMetadataInputDto {
                    name: "Studio Alpha".to_owned(),
                    description: "Initial description".to_owned(),
                    created_at: None,
                    updated_at: None,
                },
            )
            .expect("create project");
        assert_eq!(created.id, "studio-alpha");
        assert_eq!(created.name, "Studio Alpha");

        // Collision slug generates -2 suffix.
        let all_projects = bridge.list_projects().expect("list after create");
        assert_eq!(
            slugify_project_id("Studio Alpha", &all_projects),
            "studio-alpha-2"
        );

        // Rename / update metadata.
        let updated = bridge
            .update_project(
                "studio-alpha",
                ProjectMetadataInputDto {
                    name: "Studio Alpha v2".to_owned(),
                    description: "Renamed".to_owned(),
                    created_at: None,
                    updated_at: None,
                },
            )
            .expect("update project");
        assert_eq!(updated.name, "Studio Alpha v2");
        assert_eq!(updated.description, "Renamed");

        // Switch to studio-alpha, add a note, then delete it and verify fallback to default.
        bridge
            .set_active_project("studio-alpha")
            .expect("switch to studio-alpha");
        assert_eq!(bridge.active_project_id().as_str(), "studio-alpha");
        assert!(bridge.snapshot_blocking().expect("snap").items.is_empty());

        bridge
            .add_note(100, 100, "Alpha note".to_owned())
            .expect("add note");
        assert_eq!(bridge.snapshot_blocking().expect("snap").items.len(), 1);

        bridge
            .delete_project("studio-alpha")
            .expect("delete studio-alpha");
        assert_eq!(bridge.active_project_id().as_str(), "default");
        assert_eq!(
            bridge
                .snapshot_blocking()
                .expect("default snap")
                .items
                .len(),
            2
        );

        bridge.shutdown();
    }

    #[test]
    fn delayed_import_and_placement_target_the_initiating_project() {
        let temp = tempfile::tempdir().unwrap();
        let host = HostBridge::bootstrap(temp.path().to_owned()).unwrap();
        let source = host.active_project_id();
        let path = temp.path().join("delayed.txt");
        std::fs::write(&path, b"private brief").unwrap();
        host.create_project(
            "other".into(),
            ProjectMetadataInputDto {
                name: "Other".into(),
                description: String::new(),
                created_at: None,
                updated_at: None,
            },
        )
        .unwrap();
        host.set_active_project("other").unwrap();
        let current = host.active_project_id();
        let ids = host.import_project_assets(&source, vec![path]).unwrap();
        let placed = host
            .place_asset_on_board(&source, AssetId::new(&ids[0]), 120, 240)
            .unwrap();
        assert_eq!(host.active_project_id(), current);
        assert!(host.list_project_assets(&current).unwrap().is_empty());
        assert!(host.snapshot_blocking().unwrap().items.is_empty());
        assert_eq!(
            host.list_project_assets(&source).unwrap()[0].name,
            "delayed.txt"
        );
        assert!(
            host.snapshot_for(source)
                .unwrap()
                .items
                .iter()
                .any(|i| i.id() == &placed)
        );
        host.shutdown();
    }

    #[test]
    fn bridge_asset_import_and_library_add_list_place_onto_board() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");

        let sample_txt = temp.path().join("brief.txt");
        std::fs::write(&sample_txt, b"creative brief content").expect("write sample");

        // Project asset import -> list -> place on board.
        let imported_ids = bridge
            .import_project_assets(&bridge.active_project_id(), vec![sample_txt.clone()])
            .expect("import project asset");
        assert_eq!(imported_ids.len(), 1);

        let project_assets = bridge
            .list_project_assets(&bridge.active_project_id())
            .expect("list project assets");
        assert_eq!(project_assets.len(), 1);
        assert_eq!(project_assets[0].id, imported_ids[0]);
        assert_eq!(project_assets[0].name, "brief.txt");

        let asset_id = AssetId::try_new(&imported_ids[0]).expect("valid asset id");
        bridge
            .place_asset_on_board(&bridge.active_project_id(), asset_id, 320, 240)
            .expect("place project asset");
        let after_asset_place = bridge.snapshot_blocking().expect("board after asset place");
        assert!(after_asset_place.items.iter().any(|item| matches!(
            item.kind(),
            BoardItemKind::AssetRef { artifact_id } if artifact_id.as_str() == imported_ids[0]
        )));

        // Global library add -> list -> place onto board via library.place.
        let lib_file = temp.path().join("palette.json");
        std::fs::write(&lib_file, b"{\"accent\":\"#4b6f5b\"}").expect("write lib json");
        let add_res = bridge
            .add_library_files(vec![lib_file])
            .expect("add to library");
        assert_eq!(add_res.items.len(), 1);
        let lib_item_id = add_res.items[0].id.as_str().to_owned();

        let listed = bridge
            .list_library_items(Some("palette".to_owned()), None)
            .expect("list library filtered");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id.as_str(), lib_item_id);

        let place_output = bridge
            .place_library_items_on_board(
                &bridge.active_project_id(),
                vec![lib_item_id],
                500,
                300,
                None,
            )
            .expect("place library item");
        let placed_board_id = place_output.as_str();
        let after_lib_place = bridge
            .snapshot_blocking()
            .expect("board after library place");
        assert!(
            after_lib_place
                .items
                .iter()
                .any(|item| item.id().as_str() == placed_board_id)
        );

        bridge.shutdown();
    }

    #[test]
    fn bridge_collection_create_inspect_and_place_onto_board() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");

        let img_a = temp.path().join("a.txt");
        let img_b = temp.path().join("b.txt");
        std::fs::write(&img_a, b"asset a").expect("write a");
        std::fs::write(&img_b, b"asset b").expect("write b");

        let imported = bridge
            .import_project_assets(&bridge.active_project_id(), vec![img_a, img_b])
            .expect("import assets");
        assert_eq!(imported.len(), 2);

        let created = bridge
            .create_collection("Moodboard".to_owned(), imported.clone())
            .expect("create collection");
        let col_id_str = created
            .get("collection_id")
            .and_then(|v| v.as_str())
            .expect("collection_id")
            .to_owned();

        let list = bridge.list_collections().expect("list collections");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id.as_str(), col_id_str);
        assert_eq!(list[0].name, "Moodboard");
        assert_eq!(list[0].slot_count, 2);

        let detail = bridge
            .get_collection(&col_id_str)
            .expect("get collection detail");
        assert_eq!(detail.slots.len(), 2);
        assert_eq!(detail.slots[0].asset_id, imported[0]);
        assert_eq!(detail.slots[1].asset_id, imported[1]);

        let before_count = bridge.snapshot_blocking().expect("before").items.len();
        let col_id = CollectionId::try_new(&col_id_str).expect("valid col id");
        bridge
            .place_collection_on_board(col_id, 600, 400)
            .expect("place collection");
        let after = bridge.snapshot_blocking().expect("after");
        assert_eq!(after.items.len(), before_count + 1);
        assert_eq!(
            after
                .items
                .iter()
                .filter(|item| matches!(
                    item.kind(),
                    BoardItemKind::Collection { collection_id } if collection_id.as_str() == col_id_str
                ))
                .count(),
            2
        );

        bridge.shutdown();
    }

    #[test]
    fn bridge_storage_status_and_operations_list() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");

        let status = bridge.storage_status().expect("storage status");
        assert!(status.disk_total_bytes.unwrap_or(0) > 0);
        assert!(!status.projects.is_empty());

        let preflight = bridge
            .storage_preflight_write(StorageWriteKind::Library, 1024, Vec::new())
            .expect("preflight");
        assert_eq!(preflight.estimated_bytes, 1024);

        let clean = bridge.storage_clean_cache().expect("clean cache");
        assert_eq!(clean.deleted_files, 0);

        let ops = bridge.list_operations().expect("list operations");
        assert!(ops.iter().any(|op| op.spec.name == "asset.list"));
        assert!(ops.iter().any(|op| op.spec.name == "library.place"));
        assert!(ops.iter().any(|op| op.spec.name == "collection.create"));

        bridge.shutdown();
    }

    #[test]
    fn bridge_mods_list_runtime_env_and_sources_roundtrip() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");

        let mods_dir = bridge.ensure_mods_dir().expect("ensure mods dir");
        assert!(mods_dir.is_dir());
        assert_eq!(mods_dir, bridge.mods_root());

        let initial_list = bridge.mods_list();
        assert_eq!(initial_list.mods_root, mods_dir.display().to_string());
        assert!(initial_list.mods.is_empty());

        let runtime_env = bridge.mods_runtime_env();
        assert!(!runtime_env.sandbox_backend.is_empty());
        assert!(!runtime_env.uv.managed_dir.is_empty());

        let initial_sources = bridge.mods_sources_list().expect("list initial sources");
        assert!(!initial_sources.official_url.is_empty());
        assert!(initial_sources.third_party.is_empty());

        let added = bridge
            .mods_sources_add("Community Studio", "https://example.com/mods.json", None)
            .expect("add third-party source");
        assert_eq!(added.name, "Community Studio");
        assert_eq!(added.url, "https://example.com/mods.json");
        assert!(added.enabled);
        assert!(!added.has_public_key);

        let after_add = bridge.mods_sources_list().expect("list after add");
        assert_eq!(after_add.third_party.len(), 1);
        assert_eq!(after_add.third_party[0].id, added.id);

        let disabled = bridge
            .mods_sources_set_enabled(&added.id, false)
            .expect("disable source");
        assert!(!disabled.enabled);

        bridge
            .mods_sources_remove(&added.id)
            .expect("remove source");
        let after_remove = bridge.mods_sources_list().expect("list after remove");
        assert!(after_remove.third_party.is_empty());

        bridge.shutdown();
    }

    #[test]
    fn bridge_script_approvals_snapshot_approve_and_revoke_roundtrip() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");

        let snap = bridge
            .script_approvals_snapshot()
            .expect("initial script approvals snapshot");
        assert_eq!(snap.project_id, "default");
        assert!(!snap.sandbox_backend.is_empty());
        assert!(snap.pending_executions.is_empty());
        assert!(snap.pending_online_prepares.is_empty());
        assert!(snap.approved_executions.is_empty());

        let digest = "a".repeat(64);
        let after_approve = bridge
            .script_approve_execution(&digest)
            .expect("approve execution digest");
        assert_eq!(after_approve.approved_executions.len(), 1);
        assert_eq!(after_approve.approved_executions[0].exec_digest, digest);

        // Switching to a second project isolates per-project approvals.
        bridge
            .create_project(
                "other-proj".to_owned(),
                ProjectMetadataInputDto {
                    name: "Other Project".to_owned(),
                    description: String::new(),
                    created_at: None,
                    updated_at: None,
                },
            )
            .expect("create other project");
        bridge
            .set_active_project("other-proj")
            .expect("switch to other-proj");
        let other_snap = bridge
            .script_approvals_snapshot()
            .expect("other project snapshot");
        assert_eq!(other_snap.project_id, "other-proj");
        assert!(other_snap.approved_executions.is_empty());

        bridge
            .set_active_project("default")
            .expect("switch back to default");
        let after_revoke = bridge
            .script_revoke_execution(&digest)
            .expect("revoke execution digest");
        assert!(after_revoke.approved_executions.is_empty());

        bridge.shutdown();
    }

    /// The `text-mod` binary this checkout built, so the smoke test drives the
    /// real bundled mod rather than a fixture.
    fn locate_built_text_mod() -> Option<PathBuf> {
        if let Some(explicit) = std::env::var_os("MERA_TEST_TEXT_MOD_BIN") {
            let path = PathBuf::from(explicit);
            return path.is_file().then_some(path);
        }
        let file_name = format!("text-mod{}", std::env::consts::EXE_SUFFIX);
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            candidates.extend(exe.ancestors().skip(1).map(|dir| dir.join(&file_name)));
        }
        if let Some(target_dir) = std::env::var_os("CARGO_TARGET_DIR") {
            for profile in ["debug", "release"] {
                candidates.push(PathBuf::from(&target_dir).join(profile).join(&file_name));
            }
        }
        let target = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("target");
        for profile in ["debug", "release"] {
            candidates.push(target.join(profile).join(&file_name));
        }
        candidates.into_iter().find(|candidate| candidate.is_file())
    }

    /// A packaged shell keeps both executables in one directory: bootstrap
    /// against a staged `text-mod` sibling with no `MERA_TEXT_MOD` set, then
    /// drive the human board, the MCP projection and an Agent operator call.
    #[test]
    fn bundled_text_mod_smoke_covers_human_board_mcp_projection_and_operator_action() {
        let Some(built_text_mod) = locate_built_text_mod() else {
            eprintln!(
                "skipping bundled text-mod smoke: no built `text-mod` binary; \
                 run `cargo build -p text-mod` or set MERA_TEST_TEXT_MOD_BIN"
            );
            return;
        };

        let temp = tempfile::tempdir().expect("tempdir");
        let packaged_dir = temp.path().join("Mera.app").join("Contents").join("MacOS");
        std::fs::create_dir_all(&packaged_dir).expect("create packaged dir");
        std::fs::copy(
            &built_text_mod,
            packaged_dir.join(format!("text-mod{}", std::env::consts::EXE_SUFFIX)),
        )
        .expect("stage sibling text-mod");

        let bridge = HostBridge::bootstrap_packaged(temp.path().join("workspace"), &packaged_dir)
            .expect("bootstrap with a sibling text-mod");

        // 1. The bundled mod is discovered and its operations reach the table.
        let listed_mods = bridge.mods_list();
        assert!(
            listed_mods.mods.iter().any(|entry| entry.id == "text"),
            "bundled text mod is listed: {:?}",
            listed_mods
                .mods
                .iter()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>()
        );
        let operations = bridge.list_operations().expect("list operations");
        let mut text_operations: Vec<&str> = operations
            .iter()
            .filter(|info| info.spec.name.starts_with("text."))
            .map(|info| info.spec.name.as_str())
            .collect();
        text_operations.sort_unstable();
        assert_eq!(
            text_operations,
            vec![
                "text.inspect",
                "text.join",
                "text.normalize",
                "text.replace",
                "text.split",
                "text.template"
            ]
        );

        // A human operator call runs through the bundled mod process.
        let human_call = bridge
            .invoke_operation(
                "text.normalize".to_owned(),
                serde_json::json!({ "text": "Hello,   world!\r\n" }),
            )
            .expect("human text.normalize");
        assert_eq!(
            human_call.output["text"],
            serde_json::json!("Hello, world!\n")
        );

        // 2. Human board edits and undo/redo work beside the bundled mod.
        let seeded = bridge.snapshot_blocking().expect("seeded snapshot");
        assert_eq!(seeded.items.len(), 2, "expected 2 seeded notes");
        bridge
            .add_note(140, 180, "Human edit beside the bundled mod".to_owned())
            .expect("add note");
        let after_add = bridge.snapshot_blocking().expect("after add");
        assert_eq!(after_add.items.len(), 3);
        assert!(after_add.can_undo);
        assert!(bridge.undo().expect("undo"));
        assert_eq!(
            bridge.snapshot_blocking().expect("after undo").items.len(),
            2
        );
        assert!(bridge.redo().expect("redo"));
        assert_eq!(
            bridge.snapshot_blocking().expect("after redo").items.len(),
            3
        );

        // 3. The same host and operation table project as MCP tools.
        let host_context: Arc<dyn HostContext> = Arc::new(bridge.desktop_host().clone());
        let projection =
            mera_agent_adapter::projection::project(&operations).expect("project MCP tools");
        assert_eq!(
            projection.operation_for("text__normalize"),
            Some("text.normalize")
        );
        assert!(
            projection
                .tools()
                .iter()
                .any(|tool| tool.name == "text__normalize"),
            "text__normalize is projected as a tool"
        );

        // The HTTP listener needs loopback binds, which a restricted sandbox
        // can refuse; the projection and Agent call below still stand alone.
        match bridge.runtime().block_on(AgentAdapter::start(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            Arc::clone(&host_context),
            Arc::new(ConnectionRegistry::new()),
        )) {
            Ok(adapter) => {
                assert_ne!(
                    adapter.local_addr().port(),
                    0,
                    "the MCP adapter binds an ephemeral loopback port"
                );
                bridge.runtime().block_on(adapter.shutdown());
            }
            Err(error) => {
                eprintln!("MCP loopback listener unavailable in this environment: {error:?}")
            }
        }

        // The adapter invokes operations as its bound Agent actor; this replays
        // that call path against the same workspace and bundled mod.
        let project_id = bridge.active_project_id();
        let agent_call = bridge
            .runtime()
            .block_on(host_context.workspace().operation_service().invoke(
                &project_id,
                mera_app_host::InvokeRequest {
                    name: "text.normalize".to_owned(),
                    input: serde_json::json!({ "text": "Agent  operator\r\n" }),
                    context: OperationContext::new(
                        CommandActor::new(CommandActorKind::Agent).with_id("smoke-agent-token"),
                        CommandProvenance::Direct,
                    ),
                    cancel: mera_core::task::CancelToken::new(),
                    run: None,
                    input_sources: Default::default(),
                },
            ))
            .expect("agent text.normalize");
        assert_eq!(
            agent_call.output["text"],
            serde_json::json!("Agent operator\n")
        );
        assert_eq!(
            bridge
                .snapshot_blocking()
                .expect("board after agent call")
                .items
                .len(),
            3,
            "the text operation leaves the board untouched"
        );

        bridge.shutdown();
    }

    fn write_sized_file(path: &std::path::Path, bytes: usize) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture dir");
        }
        std::fs::write(path, vec![0x5Au8; bytes]).expect("write fixture");
    }

    /// Bootstrap a bridge whose storage budget is already exceeded, so any
    /// large-enough import requires confirmation.
    fn over_budget_bridge(temp: &tempfile::TempDir) -> Arc<HostBridge> {
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");
        let before = bridge.storage_status().expect("storage status");
        assert!(
            before.total_bytes > 0,
            "fresh workspace must account at least its project files"
        );
        let limit = (before.total_bytes / 2).max(1);
        let after = bridge
            .storage_set_budget(Some(limit))
            .expect("set tight budget");
        assert_eq!(after.limit_bytes, Some(limit));
        assert!(after.over_budget, "half the accounted usage is over budget");
        bridge
    }

    #[test]
    fn storage_confirm_slot_ignores_stale_and_duplicate_decisions() {
        let preflight = StoragePreflightResultDto {
            requires_confirm: true,
            reason: Some(StoragePreflightReason::OverBudget),
            projected_total_bytes: 30 * 1024 * 1024,
            limit_bytes: Some(10 * 1024 * 1024),
            available_bytes: Some(1024),
            estimated_bytes: 20 * 1024 * 1024,
            current_total_bytes: 10 * 1024 * 1024,
            disk_floor_bytes: Some(0),
            over_budget: true,
            would_exceed_budget: true,
            below_disk_floor: false,
            would_drop_below_disk_floor: false,
        };
        let request =
            |name: &str| StorageConfirmRequest::new(vec![PathBuf::from(name)], preflight.clone());

        let mut slot = StorageConfirmSlot::default();
        assert!(!slot.is_pending());
        let first = slot.offer(request("first.bin"));
        assert!(slot.is_pending());

        // A newer prompt supersedes the first; the stale generation is ignored.
        let second = slot.offer(request("second.bin"));
        assert_ne!(first, second);
        assert_eq!(
            slot.pending().map(|(id, r)| (id, r.paths.clone())),
            Some((second, vec![PathBuf::from("second.bin")]))
        );
        assert_eq!(
            slot.decide(first, true),
            None,
            "stale confirm must not write"
        );
        assert_eq!(slot.pending().map(|(id, _)| id), Some(second));

        // Cancel resolves once and clears the prompt; a duplicate click is ignored.
        assert_eq!(slot.decide(second, false), Some(false));
        assert_eq!(slot.decide(second, true), None);
        assert!(!slot.is_pending());

        // Offer -> continue resolves once; duplicates cannot write twice.
        let third = slot.offer(request("third.bin"));
        assert_eq!(slot.decide(third, true), Some(true));
        assert_eq!(slot.decide(third, true), None);
        assert!(!slot.is_pending());

        // Project switches drop a pending prompt entirely.
        slot.offer(request("fourth.bin"));
        assert!(slot.cancel());
        assert!(!slot.cancel());
        assert!(!slot.is_pending());
    }

    #[test]
    fn storage_confirm_warning_names_reason_and_projected_total() {
        let mut preflight = StoragePreflightResultDto {
            requires_confirm: true,
            reason: Some(StoragePreflightReason::WouldExceedBudget),
            projected_total_bytes: 60 * 1024 * 1024,
            limit_bytes: Some(50 * 1024 * 1024),
            available_bytes: Some(1024),
            estimated_bytes: 11 * 1024 * 1024,
            current_total_bytes: 49 * 1024 * 1024,
            disk_floor_bytes: Some(0),
            over_budget: false,
            would_exceed_budget: true,
            below_disk_floor: false,
            would_drop_below_disk_floor: false,
        };
        let request = StorageConfirmRequest::new(
            vec![PathBuf::from("a.bin"), PathBuf::from("b.bin")],
            preflight.clone(),
        );
        let warning = request.warning();
        assert!(
            warning.contains("exceed the configured storage budget"),
            "{warning}"
        );
        assert!(warning.contains("2 file(s)"), "{warning}");
        assert!(warning.contains("11.0 MiB"), "{warning}");
        assert!(warning.contains("50.0 MiB"), "{warning}");
        assert!(warning.contains("Cancel"), "{warning}");

        preflight.reason = Some(StoragePreflightReason::BelowDiskFloor);
        let floor_warning =
            StorageConfirmRequest::new(vec![PathBuf::from("c.bin")], preflight).warning();
        assert!(
            floor_warning.contains("10% safety floor"),
            "{floor_warning}"
        );
    }

    #[test]
    fn preflighted_project_asset_import_blocks_until_confirmed_and_records_storage() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = over_budget_bridge(&temp);
        let project = bridge.active_project_id();
        let eleven_mib = 11 * 1024 * 1024;
        let source = temp.path().join("big-import.bin");
        write_sized_file(&source, eleven_mib);

        let before = bridge.storage_status().expect("status before import");

        // Over budget and over the 10 MiB library threshold: blocks until confirmed.
        let blocked = bridge
            .import_project_assets_preflighted(&project, vec![source.clone()], false)
            .expect("preflighted import");
        let PreflightGate::NeedsConfirm(result) = blocked else {
            panic!("over-budget import must require confirmation, got {blocked:?}");
        };
        assert!(result.requires_confirm);
        assert_eq!(result.reason, Some(StoragePreflightReason::OverBudget));
        assert_eq!(result.estimated_bytes, eleven_mib as u64);
        assert!(result.projected_total_bytes > result.current_total_bytes);

        // Cancel writes nothing: no asset record, no content file, no accounting change.
        assert!(
            bridge
                .list_project_assets(&project)
                .expect("list assets")
                .is_empty(),
            "cancel must not import any asset"
        );
        let after_block = bridge.storage_status().expect("status after block");
        assert_eq!(after_block.total_bytes, before.total_bytes);
        assert_eq!(
            after_block.categories.projects_total_bytes,
            before.categories.projects_total_bytes
        );

        // Confirmed import runs the unchanged path and records project storage.
        let imported = bridge
            .import_project_assets_preflighted(&project, vec![source], true)
            .expect("confirmed import");
        let PreflightGate::Completed(ids) = imported else {
            panic!("confirmed import must complete, got {imported:?}");
        };
        assert_eq!(ids.len(), 1);
        assert_eq!(
            bridge.list_project_assets(&project).expect("assets").len(),
            1
        );
        let after_confirm = bridge.storage_status().expect("status after confirm");
        assert!(
            after_confirm.categories.projects_total_bytes
                >= before.categories.projects_total_bytes + eleven_mib as u64,
            "confirmed import must record project storage: {} -> {}",
            before.categories.projects_total_bytes,
            after_confirm.categories.projects_total_bytes
        );
        assert_eq!(
            after_confirm.categories.library_bytes, before.categories.library_bytes,
            "project import must not charge the library category"
        );

        // Policy preserved: a small import stays below the 10 MiB library threshold
        // and completes without confirmation even while over budget.
        let small = temp.path().join("small-import.txt");
        write_sized_file(&small, 512);
        let gated = bridge
            .import_project_assets_preflighted(&project, vec![small], false)
            .expect("small import");
        assert!(
            matches!(gated, PreflightGate::Completed(_)),
            "small import below the threshold must not prompt, got {gated:?}"
        );
        assert_eq!(
            bridge.list_project_assets(&project).expect("assets").len(),
            2
        );

        bridge.shutdown();
    }

    #[test]
    fn preflighted_library_add_blocks_until_confirmed_and_records_storage() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = over_budget_bridge(&temp);
        let eleven_mib = 11 * 1024 * 1024;
        let source = temp.path().join("library-big.bin");
        write_sized_file(&source, eleven_mib);

        let before = bridge.storage_status().expect("status before add");

        let blocked = bridge
            .add_library_files_preflighted(vec![source.clone()], false)
            .expect("preflighted library add");
        let PreflightGate::NeedsConfirm(result) = blocked else {
            panic!("over-budget library add must require confirmation, got {blocked:?}");
        };
        assert!(result.requires_confirm);
        assert_eq!(result.reason, Some(StoragePreflightReason::OverBudget));
        assert_eq!(result.estimated_bytes, eleven_mib as u64);

        // Cancel writes nothing: library stays empty and accounting is untouched.
        assert!(
            bridge
                .list_library_items(None, None)
                .expect("list library")
                .is_empty(),
            "cancel must not add any library item"
        );
        let after_block = bridge.storage_status().expect("status after block");
        assert_eq!(after_block.total_bytes, before.total_bytes);
        assert_eq!(
            after_block.categories.library_bytes,
            before.categories.library_bytes
        );

        // Confirmed add runs the unchanged path and records library storage.
        let added = bridge
            .add_library_files_preflighted(vec![source], true)
            .expect("confirmed library add");
        let PreflightGate::Completed(result) = added else {
            panic!("confirmed add must complete, got {added:?}");
        };
        assert_eq!(result.items.len(), 1);
        assert!(!result.items[0].deduplicated);
        assert_eq!(
            bridge.list_library_items(None, None).expect("list").len(),
            1
        );
        let after_confirm = bridge.storage_status().expect("status after confirm");
        assert!(
            after_confirm.categories.library_bytes
                >= before.categories.library_bytes + eleven_mib as u64,
            "confirmed add must record library storage: {} -> {}",
            before.categories.library_bytes,
            after_confirm.categories.library_bytes
        );
        assert_eq!(
            after_confirm.categories.projects_total_bytes, before.categories.projects_total_bytes,
            "library add must not charge the projects category"
        );

        bridge.shutdown();
    }

    #[test]
    fn storage_budget_editing_updates_status_and_preserves_category_breakdown() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");

        let initial = bridge.storage_status().expect("initial status");
        assert!(initial.limit_bytes.is_none());
        assert_eq!(initial.total_bytes, initial.categories.total_bytes());
        assert!(initial.projects.iter().any(|p| p.project_id == "default"));
        let projects_before: Vec<(String, u64)> = initial
            .projects
            .iter()
            .map(|p| (p.project_id.clone(), p.total_bytes))
            .collect();

        // Editing the budget updates the limit and over-budget flag...
        let roomy_limit = (initial.total_bytes * 2).max(1024);
        let roomy = bridge
            .storage_set_budget(Some(roomy_limit))
            .expect("set roomy budget");
        assert_eq!(roomy.limit_bytes, Some(roomy_limit));
        assert!(!roomy.over_budget);
        // ...while the category usage display data stays intact.
        assert_eq!(roomy.categories, initial.categories);
        assert_eq!(roomy.total_bytes, initial.total_bytes);
        assert_eq!(
            roomy
                .projects
                .iter()
                .map(|p| (p.project_id.clone(), p.total_bytes))
                .collect::<Vec<_>>(),
            projects_before
        );

        let tight = bridge
            .storage_set_budget(Some(1))
            .expect("set tight budget");
        assert_eq!(tight.limit_bytes, Some(1));
        assert!(tight.over_budget);
        assert_eq!(tight.total_bytes, tight.categories.total_bytes());
        assert!(tight.total_bytes > 0, "category usage is still reported");

        let cleared = bridge.storage_set_budget(None).expect("clear budget");
        assert!(cleared.limit_bytes.is_none());
        assert!(!cleared.over_budget);
        assert_eq!(cleared.total_bytes, cleared.categories.total_bytes());
        assert!(cleared.categories.projects_total_bytes > 0);

        bridge.shutdown();
    }

    /// Trash mover that records what rollback would have trashed instead of
    /// touching the real OS trash, so bridge tests stay hermetic.
    #[derive(Debug, Default)]
    struct RecordingTrash {
        trashed: std::sync::Mutex<Vec<PathBuf>>,
    }

    impl RecordingTrash {
        fn trashed_paths(&self) -> Vec<PathBuf> {
            self.trashed.lock().expect("trash lock").clone()
        }
    }

    impl mera_app_host::file_history::TrashMover for RecordingTrash {
        fn move_to_trash(&self, path: &std::path::Path) -> Result<(), String> {
            self.trashed
                .lock()
                .map_err(|_| "trash lock poisoned".to_owned())?
                .push(path.to_path_buf());
            if path.is_dir() {
                std::fs::remove_dir_all(path).map_err(|err| err.to_string())
            } else {
                std::fs::remove_file(path).map_err(|err| err.to_string())
            }
        }
    }

    #[test]
    fn file_history_turns_rollback_and_snapshot_views_roundtrip() {
        use mera_app_host::file_history::{
            DiffLineKind, FileEntryKind, SnapshotSource, TurnOutcome,
        };

        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");
        let workspace = bridge.desktop_host().workspace_arc();
        let project = bridge.active_project_id();

        let folder_root = temp.path().join("workspace-docs");
        std::fs::create_dir_all(&folder_root).expect("create workspace folder");
        let folder_root =
            std::fs::canonicalize(&folder_root).expect("canonicalize workspace folder");
        let notes = folder_root.join("notes.md");
        let added = folder_root.join("draft.txt");
        std::fs::write(&notes, "line one\nline two\n").expect("seed notes");

        let folder = bridge
            .runtime()
            .block_on(
                workspace
                    .project_service()
                    .add_folder(&project, &folder_root),
            )
            .expect("add workspace folder");
        let folder_id = folder.id().clone();
        assert_eq!(bridge.project_folders(&project).expect("folders").len(), 1);

        let trash = Arc::new(RecordingTrash::default());
        workspace.file_history().set_trash_mover(trash.clone());

        let turn_id = "turn-bridge-test-1";
        let started = bridge
            .runtime()
            .block_on(workspace.file_history().begin_turn(
                &project,
                Some("topic-bridge".to_owned()),
                Some(turn_id.to_owned()),
                Some(CommandActor::new(CommandActorKind::Human)),
            ))
            .expect("begin turn");
        assert_eq!(started.id, turn_id);
        assert!(
            started.baseline_complete,
            "baseline scan must complete before the turn: {}",
            started.incomplete_reason().unwrap_or_default()
        );

        // A Bash-like turn: edit a markdown file and create a new file.
        std::fs::write(&notes, "line one\nchanged line\n").expect("edit notes");
        std::fs::write(&added, "new file\n").expect("create draft");
        let finished = bridge
            .runtime()
            .block_on(workspace.file_history().finish_turn(
                &project,
                turn_id,
                TurnOutcome::Completed,
            ))
            .expect("finish turn");
        assert!(
            finished.restorable_now(),
            "finished turn must be restorable"
        );
        assert_eq!(finished.changes.len(), 2, "one modified + one added file");
        assert!(finished.rolled_back_at.is_none());

        let turns = bridge
            .file_history_list_turns(&project, Some(10))
            .expect("list turns");
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].id, turn_id);
        let fetched = bridge
            .file_history_get_turn(&project, turn_id)
            .expect("get turn")
            .expect("turn exists");
        assert_eq!(fetched.id, turn_id);
        assert!(
            bridge
                .file_history_get_turn(&project, "turn-missing")
                .expect("missing turn")
                .is_none()
        );

        let files = bridge
            .file_history_list_files(&project)
            .expect("list files");
        let notes_row = files
            .iter()
            .find(|file| file.rel_path == "notes.md")
            .expect("notes.md history");
        assert_eq!(notes_row.folder_id, folder_id);
        assert_eq!(notes_row.latest_kind, FileEntryKind::File);
        assert_eq!(notes_row.latest_source, SnapshotSource::TurnEnd);
        assert!(!notes_row.latest_oversized);
        assert!(files.iter().any(|file| file.rel_path == "draft.txt"));

        let versions = bridge
            .file_history_list_versions(&project, Some(&folder_id), Some("notes.md"))
            .expect("versions");
        assert!(versions.len() >= 2, "turn start and turn end records exist");
        let newest = versions.first().expect("newest version").clone();
        let oldest = versions.last().expect("oldest version").clone();
        assert!(
            newest.recorded_at.as_str() >= oldest.recorded_at.as_str(),
            "versions are newest first"
        );

        let newest_view = bridge
            .file_history_snapshot_view(&project, &newest.id, None)
            .expect("newest view");
        assert!(newest_view.unavailable_reason.is_none());
        assert_eq!(
            newest_view.text.as_deref(),
            Some("line one\nchanged line\n")
        );
        assert!(!newest_view.current_missing);
        assert_eq!(
            newest_view.current_text.as_deref(),
            Some("line one\nchanged line\n")
        );

        let oldest_view = bridge
            .file_history_snapshot_view(&project, &oldest.id, None)
            .expect("oldest view");
        assert_eq!(oldest_view.text.as_deref(), Some("line one\nline two\n"));
        assert!(
            oldest_view
                .diff
                .iter()
                .any(|line| line.kind == DiffLineKind::Added && line.text == "changed line"),
            "diff reports the edited line as added"
        );
        assert!(
            oldest_view
                .diff
                .iter()
                .any(|line| line.kind == DiffLineKind::Removed && line.text == "line two"),
            "diff reports the replaced line as removed"
        );

        // Pinning keeps the version flagged in later listings.
        let pinned = bridge
            .file_history_set_pinned(&project, &oldest.id, true)
            .expect("pin version");
        assert!(pinned.pinned);

        // Missing ids fail loudly instead of returning empty previews.
        let missing_snapshot = FileSnapshotId::new("missing-snapshot");
        assert!(
            bridge
                .file_history_snapshot_view(&project, &missing_snapshot, None)
                .is_err()
        );
        assert!(
            bridge
                .file_history_prepare_turn_rollback(&project, "turn-missing")
                .is_err()
        );

        // Manual scan is available for the active project.
        let scan = bridge.file_history_scan_now(&project).expect("manual scan");
        assert_eq!(scan.project_id, project);

        // A stale panel cannot mutate a project that is no longer active.
        bridge
            .create_project(
                "other-project".to_owned(),
                ProjectMetadataInputDto {
                    name: "Other Project".to_owned(),
                    description: String::new(),
                    created_at: None,
                    updated_at: None,
                },
            )
            .expect("create other project");
        bridge
            .set_active_project("other-project")
            .expect("switch project");
        let mismatch = bridge
            .file_history_apply_turn_rollback(&project, turn_id, "plan-missing", false)
            .expect_err("stale apply must fail");
        assert!(
            mismatch.to_string().contains("Project changed"),
            "{mismatch}"
        );
        let restore_mismatch = bridge
            .file_history_restore_snapshot(&project, &oldest.id)
            .expect_err("stale restore must fail");
        assert!(
            restore_mismatch.to_string().contains("Project changed"),
            "{restore_mismatch}"
        );
        let scan_mismatch = bridge
            .file_history_scan_now(&project)
            .expect_err("stale scan must fail");
        assert!(
            scan_mismatch.to_string().contains("Project changed"),
            "{scan_mismatch}"
        );
        assert_eq!(
            std::fs::read_to_string(&notes).expect("notes on disk"),
            "line one\nchanged line\n",
            "stale requests must not mutate the workspace"
        );
        assert!(added.exists(), "stale requests must not remove added files");
        bridge
            .set_active_project(DEFAULT_PROJECT_ID)
            .expect("switch back");

        // Preview + apply restores the baseline and moves the added file aside.
        let preview = bridge
            .file_history_prepare_turn_rollback(&project, turn_id)
            .expect("preview");
        assert_eq!(preview.turn_id, turn_id);
        assert_eq!(preview.project_id, project);
        assert!(preview.restorable, "blockers: {:?}", preview.blockers);
        assert!(
            preview.blockers.is_empty(),
            "blockers: {:?}",
            preview.blockers
        );
        assert!(
            preview.conflicts.is_empty(),
            "conflicts: {:?}",
            preview.conflicts
        );
        assert_eq!(preview.changes.len(), 2);
        assert!(!preview.plan_id.is_empty());
        let outcome = bridge
            .file_history_apply_turn_rollback(&project, turn_id, &preview.plan_id, false)
            .expect("apply rollback");
        assert_eq!(outcome.turn_id, turn_id);
        assert_eq!(
            std::fs::read_to_string(&notes).expect("restored notes"),
            "line one\nline two\n"
        );
        assert!(
            !added.exists(),
            "the added file leaves the workspace through the trash mover"
        );
        assert_eq!(
            trash.trashed_paths(),
            vec![added.clone()],
            "rollback routes added files through the trash mover"
        );
        let rolled = bridge
            .file_history_get_turn(&project, turn_id)
            .expect("turn after rollback")
            .expect("turn exists");
        assert!(
            rolled.rolled_back_at.is_some(),
            "rollback is recorded on the turn"
        );

        // Single-file restore of the modified version still round-trips.
        let restored = bridge
            .file_history_restore_snapshot(&project, &newest.id)
            .expect("restore snapshot");
        assert_eq!(restored.rel_path, "notes.md");
        assert_eq!(restored.restored_snapshot_id, newest.id);
        assert_eq!(
            std::fs::read_to_string(&notes).expect("restored notes"),
            "line one\nchanged line\n"
        );

        bridge.shutdown();
    }
}
