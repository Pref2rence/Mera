mod desktop_host;
mod event_bridge;
mod mcp_dev;

use desktop_host::DesktopHostState;
use mera_app_host::{
    AppHostError, AppHostErrorCode, AssetStore, FileHistoryScanStatus, FileSnapshotRecord,
    InvokeResult, OperationInfo, RestoreOutcome, default_data_path,
    dto::{
        HealthResponse, ModBrowseResponseDto, ModDownloadTaskDto, ModEntryDto,
        ModInstallPreviewDto, ModListResponseDto, ModRuntimeEnvironmentDto, ModSourcesListDto,
        ScriptApprovalsSnapshotDto, StorageCleanResultDto, StoragePreflightResultDto,
        StorageStatusDto, StorageWriteKind, ThirdPartySourceDto,
    },
    resolve_app_data_dir, resolve_mods_dir,
};
use mera_core::event::Event;
use mera_core::project::WorkspaceFolder;
use serde::Serialize;
use tauri::{Manager, ipc::Channel};

#[derive(Debug, Clone, Serialize)]
struct TauriCommandError {
    code: AppHostErrorCode,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<serde_json::Value>,
}

impl TauriCommandError {
    fn bootstrap(message: impl Into<String>) -> Self {
        Self {
            code: AppHostErrorCode::BootstrapFailed,
            message: message.into(),
            details: None,
        }
    }

    #[allow(dead_code)]
    fn command(message: impl Into<String>) -> Self {
        Self {
            code: AppHostErrorCode::CommandFailed,
            message: message.into(),
            details: None,
        }
    }
}

impl std::fmt::Display for TauriCommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for TauriCommandError {}

fn app_host_command_error(error: AppHostError) -> TauriCommandError {
    TauriCommandError {
        code: error.code(),
        message: error.to_string(),
        details: error.details(),
    }
}

// ─── Existing commands ───────────────────────────────────────────

#[tauri::command]
fn health(state: tauri::State<'_, DesktopHostState>) -> Result<HealthResponse, TauriCommandError> {
    Ok(state.health())
}

// ─── Project / board surface (AR-39) ───────────────────────────────

#[tauri::command]
async fn list_projects(
    state: tauri::State<'_, DesktopHostState>,
) -> Result<Vec<mera_app_host::dto::ProjectDto>, TauriCommandError> {
    state.list_projects().await.map_err(app_host_command_error)
}

#[tauri::command]
async fn create_project(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    metadata: mera_app_host::dto::ProjectMetadataInputDto,
) -> Result<mera_app_host::dto::ProjectDto, TauriCommandError> {
    state
        .create_project(project_id, metadata)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn load_project(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
) -> Result<mera_app_host::dto::ProjectDto, TauriCommandError> {
    state
        .load_project(&project_id)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn update_project(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    metadata: mera_app_host::dto::ProjectMetadataInputDto,
) -> Result<mera_app_host::dto::ProjectDto, TauriCommandError> {
    state
        .update_project(&project_id, metadata)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn delete_project(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
) -> Result<(), TauriCommandError> {
    state
        .delete_project(&project_id)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn set_active_project(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
) -> Result<mera_app_host::dto::ProjectDto, TauriCommandError> {
    state
        .set_active_project(&project_id)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn subscribe_events(
    state: tauri::State<'_, DesktopHostState>,
    channel: Channel<Event>,
) -> Result<(), TauriCommandError> {
    state.subscribe_events(channel);
    Ok(())
}

#[tauri::command]
async fn board_snapshot(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
) -> Result<mera_app_host::dto::BoardSnapshotDto, TauriCommandError> {
    state
        .board_snapshot(&project_id)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn preview_board_commands(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    command_batch: serde_json::Value,
) -> Result<mera_app_host::dto::BoardCommandResultDto, TauriCommandError> {
    state
        .preview_board_commands(&project_id, command_batch)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn apply_board_commands(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    command_batch: serde_json::Value,
) -> Result<mera_app_host::dto::BoardCommandResultDto, TauriCommandError> {
    state
        .apply_board_commands(&project_id, command_batch)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn undo_board(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    expected_entry_id: Option<String>,
) -> Result<Option<mera_app_host::dto::BoardCommandResultDto>, TauriCommandError> {
    state
        .undo_board(&project_id, expected_entry_id.as_deref())
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn redo_board(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    expected_entry_id: Option<String>,
) -> Result<Option<mera_app_host::dto::BoardCommandResultDto>, TauriCommandError> {
    state
        .redo_board(&project_id, expected_entry_id.as_deref())
        .await
        .map_err(app_host_command_error)
}

// ─── Operation commands (W-a) ────────────────────────────────────────────────

#[tauri::command]
async fn op_list(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
) -> Result<Vec<OperationInfo>, TauriCommandError> {
    state
        .op_list(&project_id)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn op_invoke(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    name: String,
    input: serde_json::Value,
) -> Result<InvokeResult, TauriCommandError> {
    state
        .op_invoke(&project_id, name, input)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn op_preview(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    name: String,
    input: serde_json::Value,
    preview_key: String,
) -> Result<serde_json::Value, TauriCommandError> {
    state
        .op_preview(&project_id, name, input, preview_key)
        .await
        .map_err(app_host_command_error)
}

/// Cancel an in-flight `op_preview` by its key. Unknown keys are a no-op.
#[tauri::command]
async fn op_preview_cancel(
    state: tauri::State<'_, DesktopHostState>,
    preview_key: String,
) -> Result<(), TauriCommandError> {
    state
        .op_preview_cancel(&preview_key)
        .await
        .map_err(app_host_command_error)
}

// ─── Mod manager commands (M2) ──────────────────────────────────

#[tauri::command]
fn mods_list(
    state: tauri::State<'_, DesktopHostState>,
) -> Result<ModListResponseDto, TauriCommandError> {
    Ok(state.mods_list())
}

#[tauri::command]
fn mods_open_dir(state: tauri::State<'_, DesktopHostState>) -> Result<(), TauriCommandError> {
    state.mods_open_dir().map_err(app_host_command_error)
}

#[tauri::command]
fn mods_preview_archive(
    state: tauri::State<'_, DesktopHostState>,
    path: String,
) -> Result<ModInstallPreviewDto, TauriCommandError> {
    state
        .mods_preview_archive(&path)
        .map_err(app_host_command_error)
}

#[tauri::command]
fn mods_preview_directory(
    state: tauri::State<'_, DesktopHostState>,
    path: String,
) -> Result<ModInstallPreviewDto, TauriCommandError> {
    state
        .mods_preview_directory(&path)
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn mods_install_archive(
    state: tauri::State<'_, DesktopHostState>,
    path: String,
    consent_granted: bool,
    consent_permission_expansion: bool,
    enabled: bool,
    agent_visible_operations: Vec<String>,
) -> Result<ModEntryDto, TauriCommandError> {
    state
        .mods_install_archive(
            &path,
            consent_granted,
            consent_permission_expansion,
            enabled,
            agent_visible_operations,
        )
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn mods_install_directory(
    state: tauri::State<'_, DesktopHostState>,
    path: String,
    consent_granted: bool,
    consent_permission_expansion: bool,
    enabled: bool,
    agent_visible_operations: Vec<String>,
) -> Result<ModEntryDto, TauriCommandError> {
    state
        .mods_install_directory(
            &path,
            consent_granted,
            consent_permission_expansion,
            enabled,
            agent_visible_operations,
        )
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn mods_set_enabled(
    state: tauri::State<'_, DesktopHostState>,
    mod_id: String,
    enabled: bool,
) -> Result<ModEntryDto, TauriCommandError> {
    state
        .mods_set_enabled(&mod_id, enabled)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn mods_set_agent_visibility(
    state: tauri::State<'_, DesktopHostState>,
    mod_id: String,
    operations: Vec<String>,
) -> Result<ModEntryDto, TauriCommandError> {
    state
        .mods_set_agent_visibility(&mod_id, operations)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn mods_reload_local(
    state: tauri::State<'_, DesktopHostState>,
    mod_id: String,
    consent_permission_expansion: bool,
) -> Result<ModEntryDto, TauriCommandError> {
    state
        .mods_reload_local(&mod_id, consent_permission_expansion)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn mods_uninstall(
    state: tauri::State<'_, DesktopHostState>,
    mod_id: String,
    remove_files: bool,
) -> Result<(), TauriCommandError> {
    state
        .mods_uninstall(&mod_id, remove_files)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
fn mods_sources_list(
    state: tauri::State<'_, DesktopHostState>,
) -> Result<ModSourcesListDto, TauriCommandError> {
    state.mods_sources_list().map_err(app_host_command_error)
}

#[tauri::command]
fn mods_sources_add(
    state: tauri::State<'_, DesktopHostState>,
    name: String,
    url: String,
    public_key_ed25519: Option<String>,
) -> Result<ThirdPartySourceDto, TauriCommandError> {
    state
        .mods_sources_add(&name, &url, public_key_ed25519.as_deref())
        .map_err(app_host_command_error)
}

#[tauri::command]
fn mods_sources_set_enabled(
    state: tauri::State<'_, DesktopHostState>,
    source_id: String,
    enabled: bool,
) -> Result<ThirdPartySourceDto, TauriCommandError> {
    state
        .mods_sources_set_enabled(&source_id, enabled)
        .map_err(app_host_command_error)
}

#[tauri::command]
fn mods_sources_remove(
    state: tauri::State<'_, DesktopHostState>,
    source_id: String,
) -> Result<(), TauriCommandError> {
    state
        .mods_sources_remove(&source_id)
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn mods_browse(
    state: tauri::State<'_, DesktopHostState>,
    source_id: Option<String>,
    force_refresh: bool,
) -> Result<ModBrowseResponseDto, TauriCommandError> {
    state
        .mods_browse(source_id.as_deref(), force_refresh)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn mods_download_start(
    state: tauri::State<'_, DesktopHostState>,
    source_id: String,
    mod_id: String,
    version: Option<String>,
) -> Result<ModDownloadTaskDto, TauriCommandError> {
    state
        .mods_download_start(&source_id, &mod_id, version.as_deref())
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
fn mods_download_status(
    state: tauri::State<'_, DesktopHostState>,
    task_id: String,
) -> Result<ModDownloadTaskDto, TauriCommandError> {
    state
        .mods_download_status(&task_id)
        .map_err(app_host_command_error)
}

#[tauri::command]
fn mods_download_cancel(
    state: tauri::State<'_, DesktopHostState>,
    task_id: String,
) -> Result<ModDownloadTaskDto, TauriCommandError> {
    state
        .mods_download_cancel(&task_id)
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn mods_download_confirm_install(
    state: tauri::State<'_, DesktopHostState>,
    task_id: String,
    consent_permission_expansion: bool,
    agent_visible_operations: Vec<String>,
) -> Result<ModEntryDto, TauriCommandError> {
    state
        .mods_download_confirm_install(
            &task_id,
            consent_permission_expansion,
            agent_visible_operations,
        )
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
fn mods_runtime_status(
    state: tauri::State<'_, DesktopHostState>,
) -> Result<ModRuntimeEnvironmentDto, TauriCommandError> {
    Ok(state.mods_runtime_status())
}

#[tauri::command]
async fn mods_uv_bootstrap(
    state: tauri::State<'_, DesktopHostState>,
    archive_url: Option<String>,
    expected_sha256: Option<String>,
) -> Result<ModRuntimeEnvironmentDto, TauriCommandError> {
    state
        .mods_uv_bootstrap(archive_url.as_deref(), expected_sha256.as_deref())
        .await
        .map_err(app_host_command_error)
}

// ─── Storage budget commands ────────────────────────────────────

#[tauri::command]
async fn storage_status(
    state: tauri::State<'_, DesktopHostState>,
) -> Result<StorageStatusDto, TauriCommandError> {
    state.storage_status().await.map_err(app_host_command_error)
}

#[tauri::command]
async fn storage_set_budget(
    state: tauri::State<'_, DesktopHostState>,
    limit_bytes: Option<u64>,
) -> Result<StorageStatusDto, TauriCommandError> {
    state
        .storage_set_budget(limit_bytes)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn storage_dismiss_nudge(
    state: tauri::State<'_, DesktopHostState>,
) -> Result<StorageStatusDto, TauriCommandError> {
    state
        .storage_dismiss_nudge()
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn storage_clean_cache(
    state: tauri::State<'_, DesktopHostState>,
) -> Result<StorageCleanResultDto, TauriCommandError> {
    state
        .storage_clean_cache()
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn storage_clean_project_history(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
) -> Result<StorageCleanResultDto, TauriCommandError> {
    state
        .storage_clean_project_history(&project_id)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn storage_preflight_write(
    state: tauri::State<'_, DesktopHostState>,
    kind: StorageWriteKind,
    estimated_bytes: u64,
    paths: Option<Vec<std::path::PathBuf>>,
) -> Result<StoragePreflightResultDto, TauriCommandError> {
    state
        .storage_preflight_write(kind, estimated_bytes, paths.unwrap_or_default())
        .await
        .map_err(app_host_command_error)
}

// ─── File history & workspace folder commands ────────────────────

#[tauri::command]
async fn file_history_scan_project(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    background: Option<bool>,
) -> Result<FileHistoryScanStatus, TauriCommandError> {
    state
        .file_history_scan_project(&project_id, background)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn file_history_scan_status(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
) -> Result<FileHistoryScanStatus, TauriCommandError> {
    state
        .file_history_scan_status(&project_id)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn file_history_cancel_scan(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
) -> Result<bool, TauriCommandError> {
    state
        .file_history_cancel_scan(&project_id)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn file_history_snapshot_file(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    folder_id: String,
    rel_path: String,
    note: Option<String>,
    pinned: Option<bool>,
) -> Result<Option<FileSnapshotRecord>, TauriCommandError> {
    state
        .file_history_snapshot_file(&project_id, &folder_id, &rel_path, note, pinned)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn file_history_list(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    folder_id: Option<String>,
    rel_path: Option<String>,
) -> Result<Vec<FileSnapshotRecord>, TauriCommandError> {
    state
        .file_history_list(&project_id, folder_id.as_deref(), rel_path.as_deref())
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn file_history_set_pinned(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    snapshot_id: String,
    pinned: bool,
) -> Result<FileSnapshotRecord, TauriCommandError> {
    state
        .file_history_set_pinned(&project_id, &snapshot_id, pinned)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn file_history_restore_file(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    snapshot_id: String,
) -> Result<RestoreOutcome, TauriCommandError> {
    state
        .file_history_restore_file(&project_id, &snapshot_id)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn file_history_get_ignore_rules(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
) -> Result<String, TauriCommandError> {
    state
        .file_history_get_ignore_rules(&project_id)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn file_history_set_ignore_rules(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    rules: String,
) -> Result<(), TauriCommandError> {
    state
        .file_history_set_ignore_rules(&project_id, &rules)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn project_relink_folder(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    folder_id: String,
    new_path: String,
) -> Result<WorkspaceFolder, TauriCommandError> {
    state
        .project_relink_folder(&project_id, &folder_id, &new_path)
        .await
        .map_err(app_host_command_error)
}

// ─── Script approval commands ───────────────────────────────────

#[tauri::command]
async fn script_approvals_snapshot(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
) -> Result<ScriptApprovalsSnapshotDto, TauriCommandError> {
    state
        .script_approvals_snapshot(&project_id)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn script_approve_execution(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    exec_digest: String,
) -> Result<ScriptApprovalsSnapshotDto, TauriCommandError> {
    state
        .script_approve_execution(&project_id, &exec_digest)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn script_dismiss_execution(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    exec_digest: String,
) -> Result<ScriptApprovalsSnapshotDto, TauriCommandError> {
    state
        .script_dismiss_execution(&project_id, &exec_digest)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn script_revoke_execution(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    exec_digest: String,
) -> Result<ScriptApprovalsSnapshotDto, TauriCommandError> {
    state
        .script_revoke_execution(&project_id, &exec_digest)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn script_approve_online_prepare(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    env_hash: String,
) -> Result<ScriptApprovalsSnapshotDto, TauriCommandError> {
    state
        .script_approve_online_prepare(&project_id, &env_hash)
        .await
        .map_err(app_host_command_error)
}

#[tauri::command]
async fn script_dismiss_online_prepare(
    state: tauri::State<'_, DesktopHostState>,
    project_id: String,
    env_hash: String,
) -> Result<ScriptApprovalsSnapshotDto, TauriCommandError> {
    state
        .script_dismiss_online_prepare(&project_id, &env_hash)
        .await
        .map_err(app_host_command_error)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ParsedAssetUri {
    Asset { project: String, asset_id: String },
    Library { asset_id: String },
    Preview { key: String, relative_path: String },
}

fn parse_path_segments(path: &str) -> Result<ParsedAssetUri, String> {
    let trimmed = path.trim_start_matches('/');
    if let Some((first, rest)) = trimmed.split_once('/') {
        if first == "preview" {
            if let Some((key, rel)) = rest.split_once('/') {
                let key = key.trim();
                let rel = rel.trim_start_matches('/');
                if key.is_empty() || rel.is_empty() {
                    return Err("missing preview key or relative path".to_string());
                }
                if !mera_app_host::is_valid_preview_key(key) {
                    return Err(format!("invalid preview key: {key}"));
                }
                return Ok(ParsedAssetUri::Preview {
                    key: key.to_string(),
                    relative_path: rel.to_string(),
                });
            } else {
                return Err("missing relative path in preview URI".to_string());
            }
        } else if first == "library" {
            let asset_id = rest.trim_matches('/');
            if asset_id.is_empty() {
                return Err("missing asset id".to_string());
            }
            if mera_core::model::AssetId::try_new(asset_id).is_err() {
                return Err(format!("invalid asset id: {asset_id}"));
            }
            return Ok(ParsedAssetUri::Library {
                asset_id: asset_id.to_string(),
            });
        } else {
            let asset_id = rest.trim_matches('/');
            if first.is_empty() || asset_id.is_empty() {
                return Err("missing project or asset id".to_string());
            }
            if mera_core::model::ProjectId::try_new(first).is_err() {
                return Err(format!("invalid project id: {first}"));
            }
            if mera_core::model::AssetId::try_new(asset_id).is_err() {
                return Err(format!("invalid asset id: {asset_id}"));
            }
            return Ok(ParsedAssetUri::Asset {
                project: first.to_string(),
                asset_id: asset_id.to_string(),
            });
        }
    }
    Err("missing project or asset id".to_string())
}

pub(crate) fn parse_asset_uri(uri: &tauri::http::Uri) -> Result<ParsedAssetUri, String> {
    let scheme = uri.scheme_str().unwrap_or_default();
    let host = uri.host();
    let path = uri.path();

    let is_custom_scheme = scheme == "mera-asset";
    let is_localhost_http =
        (scheme == "http" || scheme == "https") && host == Some("mera-asset.localhost");

    if !is_custom_scheme && !is_localhost_http {
        return Err(format!("invalid mera-asset URI: {uri}"));
    }

    if is_localhost_http {
        return parse_path_segments(path).map_err(|_| format!("invalid mera-asset URI: {uri}"));
    }

    if host == Some("library") {
        let asset_id = path.trim_matches('/');
        if asset_id.is_empty() {
            return Err("missing asset id".to_string());
        }
        if mera_core::model::AssetId::try_new(asset_id).is_err() {
            return Err(format!("invalid asset id: {asset_id}"));
        }
        return Ok(ParsedAssetUri::Library {
            asset_id: asset_id.to_string(),
        });
    }

    if host == Some("preview") {
        let trimmed_path = path.trim_start_matches('/');
        if let Some((key, rel)) = trimmed_path.split_once('/') {
            let key = key.trim();
            let rel = rel.trim_start_matches('/');
            if key.is_empty() || rel.is_empty() {
                return Err("missing preview key or relative path".to_string());
            }
            if !mera_app_host::is_valid_preview_key(key) {
                return Err(format!("invalid preview key: {key}"));
            }
            return Ok(ParsedAssetUri::Preview {
                key: key.to_string(),
                relative_path: rel.to_string(),
            });
        } else {
            return Err("missing relative path in preview URI".to_string());
        }
    }

    if let Some(host_str) = host
        && !host_str.is_empty()
        && host_str != "localhost"
    {
        let asset_id = path.trim_matches('/');
        if asset_id.is_empty() {
            return Err("missing asset id".to_string());
        }
        if mera_core::model::ProjectId::try_new(host_str).is_err() {
            return Err(format!("invalid project id: {host_str}"));
        }
        if mera_core::model::AssetId::try_new(asset_id).is_err() {
            return Err(format!("invalid asset id: {asset_id}"));
        }
        return Ok(ParsedAssetUri::Asset {
            project: host_str.to_string(),
            asset_id: asset_id.to_string(),
        });
    }

    parse_path_segments(path).map_err(|_| format!("invalid mera-asset URI: {uri}"))
}

fn add_cors_if_allowed(
    mut builder: tauri::http::response::Builder,
    origin: Option<&str>,
) -> tauri::http::response::Builder {
    const ALLOWED_ORIGINS: &[&str] = &[
        "tauri://localhost",
        "http://tauri.localhost",
        "https://tauri.localhost",
        "http://localhost:1420",
    ];
    builder = builder.header("Vary", "Origin");
    if let Some(orig) = origin
        && ALLOWED_ORIGINS.contains(&orig)
    {
        builder = builder.header("Access-Control-Allow-Origin", orig);
    }
    builder
}

pub(crate) fn handle_asset_uri_request(
    state: &DesktopHostState,
    uri: &tauri::http::Uri,
    origin: Option<&str>,
) -> tauri::http::Response<Vec<u8>> {
    let parsed = match parse_asset_uri(uri) {
        Ok(p) => p,
        Err(err) => {
            return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                .status(tauri::http::StatusCode::BAD_REQUEST)
                .header("Content-Type", "text/plain")
                .body(err.into_bytes())
                .unwrap_or_default();
        }
    };

    match parsed {
        ParsedAssetUri::Asset { project, asset_id } => {
            let id = match mera_core::model::AssetId::try_new(&asset_id) {
                Ok(id) => id,
                Err(_) => {
                    return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                        .status(tauri::http::StatusCode::BAD_REQUEST)
                        .header("Content-Type", "text/plain")
                        .body(b"invalid asset id".to_vec())
                        .unwrap_or_default();
                }
            };
            let project_id = match state.require_project_sync(&project) {
                Ok(id) => id,
                Err(AppHostError::UnknownProject { .. }) => {
                    return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                        .status(tauri::http::StatusCode::NOT_FOUND)
                        .header("Content-Type", "text/plain")
                        .body(b"project not found".to_vec())
                        .unwrap_or_default();
                }
                Err(_) => {
                    return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                        .status(tauri::http::StatusCode::BAD_REQUEST)
                        .header("Content-Type", "text/plain")
                        .body(b"invalid project id".to_vec())
                        .unwrap_or_default();
                }
            };
            let workspace = state.workspace_arc();
            let project_dir = workspace.config().paths().project_dir(project_id.as_str());
            let store = AssetStore::new(&project_dir);
            let record = match store.get_asset_sync(&id) {
                Ok(Some(r)) => r,
                Ok(None) => {
                    return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                        .status(tauri::http::StatusCode::NOT_FOUND)
                        .header("Content-Type", "text/plain")
                        .body(b"asset not found".to_vec())
                        .unwrap_or_default();
                }
                Err(e) => {
                    return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                        .status(tauri::http::StatusCode::INTERNAL_SERVER_ERROR)
                        .header("Content-Type", "text/plain")
                        .body(e.message().as_bytes().to_vec())
                        .unwrap_or_default();
                }
            };

            let file_path = store.content_path(&record.hash);
            let bytes = match std::fs::read(&file_path) {
                Ok(b) => b,
                Err(e) => {
                    return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                        .status(tauri::http::StatusCode::NOT_FOUND)
                        .header("Content-Type", "text/plain")
                        .body(format!("asset content file not found: {e}").into_bytes())
                        .unwrap_or_default();
                }
            };

            add_cors_if_allowed(tauri::http::Response::builder(), origin)
                .status(tauri::http::StatusCode::OK)
                .header("Content-Type", record.media_type)
                .header("Content-Length", record.size.to_string())
                .body(bytes)
                .unwrap_or_default()
        }
        ParsedAssetUri::Library { asset_id } => {
            let id = match mera_core::model::AssetId::try_new(&asset_id) {
                Ok(id) => id,
                Err(_) => {
                    return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                        .status(tauri::http::StatusCode::BAD_REQUEST)
                        .header("Content-Type", "text/plain")
                        .body(b"invalid asset id".to_vec())
                        .unwrap_or_default();
                }
            };
            let workspace = state.workspace_arc();
            let store = workspace.library_service().asset_store();
            let record = match store.get_asset_sync(&id) {
                Ok(Some(r)) => r,
                Ok(None) => {
                    return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                        .status(tauri::http::StatusCode::NOT_FOUND)
                        .header("Content-Type", "text/plain")
                        .body(b"asset not found".to_vec())
                        .unwrap_or_default();
                }
                Err(e) => {
                    return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                        .status(tauri::http::StatusCode::INTERNAL_SERVER_ERROR)
                        .header("Content-Type", "text/plain")
                        .body(e.message().as_bytes().to_vec())
                        .unwrap_or_default();
                }
            };

            let file_path = store.content_path(&record.hash);
            let bytes = match std::fs::read(&file_path) {
                Ok(b) => b,
                Err(e) => {
                    return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                        .status(tauri::http::StatusCode::NOT_FOUND)
                        .header("Content-Type", "text/plain")
                        .body(format!("asset content file not found: {e}").into_bytes())
                        .unwrap_or_default();
                }
            };

            add_cors_if_allowed(tauri::http::Response::builder(), origin)
                .status(tauri::http::StatusCode::OK)
                .header("Content-Type", record.media_type)
                .header("Content-Length", record.size.to_string())
                .body(bytes)
                .unwrap_or_default()
        }
        ParsedAssetUri::Preview { key, relative_path } => {
            if !mera_app_host::is_valid_preview_key(&key) {
                return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                    .status(tauri::http::StatusCode::BAD_REQUEST)
                    .header("Content-Type", "text/plain")
                    .body(b"invalid preview key".to_vec())
                    .unwrap_or_default();
            }

            let workspace = state.workspace_arc();
            let file_path = match workspace
                .operation_service()
                .resolve_preview_file(&key, &relative_path)
            {
                Ok(p) => p,
                Err(e) => {
                    let is_bad_request = match &e {
                        AppHostError::Diagnostic(d) => {
                            d.code().as_str().contains("INVALID_PREVIEW_KEY")
                        }
                        _ => e.to_string().contains("preview key"),
                    };
                    let is_forbidden = match &e {
                        AppHostError::Diagnostic(d) => {
                            let code = d.code().as_str();
                            code.contains("ESCAPE") || code.contains("SYMLINK")
                        }
                        _ => false,
                    } || {
                        let msg = e.to_string();
                        msg.contains("symlink")
                            || msg.contains("escape")
                            || msg.contains("relative")
                    };
                    let status = if is_bad_request {
                        tauri::http::StatusCode::BAD_REQUEST
                    } else if is_forbidden {
                        tauri::http::StatusCode::FORBIDDEN
                    } else {
                        tauri::http::StatusCode::NOT_FOUND
                    };
                    return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                        .status(status)
                        .header("Content-Type", "text/plain")
                        .body(e.to_string().into_bytes())
                        .unwrap_or_default();
                }
            };

            let bytes = match std::fs::read(&file_path) {
                Ok(b) => b,
                Err(e) => {
                    return add_cors_if_allowed(tauri::http::Response::builder(), origin)
                        .status(tauri::http::StatusCode::NOT_FOUND)
                        .header("Content-Type", "text/plain")
                        .body(format!("preview file not found: {e}").into_bytes())
                        .unwrap_or_default();
                }
            };

            let media_type = mera_app_host::resolve_media_type(&file_path, None);
            add_cors_if_allowed(tauri::http::Response::builder(), origin)
                .status(tauri::http::StatusCode::OK)
                .header("Content-Type", media_type)
                .header("Content-Length", bytes.len().to_string())
                // A preview key is reused, so the same URL can name different
                // bytes after a re-preview.
                .header("Cache-Control", "no-store")
                .body(bytes)
                .unwrap_or_default()
        }
    }
}

/// Deadline for stopping child worker and mod processes on exit.
const EXIT_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Drive `future` to completion on Tauri's async runtime from the synchronous
/// exit callback, giving up after `timeout`.
///
/// The exit callback runs on the UI thread with no Tokio context, so it must
/// go through Tauri's runtime instead of `tokio::runtime::Handle::current()`.
/// Returning at the deadline keeps a stuck child process from blocking the
/// application forever, and the timeout is enforced by the runtime.
fn block_on_with_timeout<F>(future: F, timeout: std::time::Duration) -> bool
where
    F: std::future::Future<Output = ()>,
{
    tauri::async_runtime::block_on(
        async move { tokio::time::timeout(timeout, future).await.is_ok() },
    )
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    match tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .register_uri_scheme_protocol("mera-asset", |ctx, req| {
            let app_handle = ctx.app_handle();
            let state = app_handle.state::<DesktopHostState>();
            let origin = req
                .headers()
                .get(tauri::http::header::ORIGIN)
                .and_then(|v| v.to_str().ok());
            handle_asset_uri_request(&state, req.uri(), origin)
        })
        .setup(|app| {
            let default_app_data_dir = app
                .path()
                .app_data_dir()
                .map_err(|error| TauriCommandError::bootstrap(error.to_string()))?;
            let app_data_env = std::env::var_os("MERA_APP_DATA_DIR");
            let app_data_dir = resolve_app_data_dir(app_data_env.as_deref(), default_app_data_dir)
                .map_err(TauriCommandError::bootstrap)?;
            let data_path = default_data_path(&app_data_dir);
            let home_dir = app.path().home_dir().ok().or_else(std::env::home_dir);
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(std::path::Path::to_path_buf));
            let local_app_data_dir = std::env::var_os("LOCALAPPDATA")
                .map(std::path::PathBuf::from)
                .or_else(|| app.path().local_data_dir().ok());
            let (mods_dir, mods_warning) = resolve_mods_dir(
                std::env::var_os("MERA_MODS_DIR").as_deref(),
                app_data_env.is_some(),
                &app_data_dir,
                home_dir.as_deref(),
                exe_dir.as_deref(),
                local_app_data_dir.as_deref(),
            )
            .map_err(TauriCommandError::bootstrap)?;
            if let Some(warning) = mods_warning {
                eprintln!("[mera] {warning}");
            }
            let state = tauri::async_runtime::block_on(DesktopHostState::bootstrap_with_roots(
                &app_data_dir,
                &data_path,
                &mods_dir,
            ))
            .map_err(|error| TauriCommandError::bootstrap(error.to_string()))?;
            app.manage(state);
            let adapter_state = tauri::async_runtime::block_on(mcp_dev::start(app.handle()));
            app.manage(adapter_state);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // Existing commands
            health,
            // Project / board commands (AR-39)
            list_projects,
            create_project,
            load_project,
            update_project,
            delete_project,
            set_active_project,
            subscribe_events,
            board_snapshot,
            preview_board_commands,
            apply_board_commands,
            undo_board,
            redo_board,
            // Operation commands (W-a)
            op_list,
            op_invoke,
            op_preview,
            op_preview_cancel,
            // Mod manager commands (M2 & M3)
            mods_list,
            mods_open_dir,
            mods_preview_archive,
            mods_preview_directory,
            mods_install_archive,
            mods_install_directory,
            mods_set_enabled,
            mods_set_agent_visibility,
            mods_reload_local,
            mods_uninstall,
            mods_sources_list,
            mods_sources_add,
            mods_sources_set_enabled,
            mods_sources_remove,
            mods_browse,
            mods_download_start,
            mods_download_status,
            mods_download_cancel,
            mods_download_confirm_install,
            mods_runtime_status,
            mods_uv_bootstrap,
            // Storage budget commands
            storage_status,
            storage_set_budget,
            storage_dismiss_nudge,
            storage_clean_cache,
            storage_clean_project_history,
            storage_preflight_write,
            // File history & workspace folder commands
            file_history_scan_project,
            file_history_scan_status,
            file_history_cancel_scan,
            file_history_snapshot_file,
            file_history_list,
            file_history_set_pinned,
            file_history_restore_file,
            file_history_get_ignore_rules,
            file_history_set_ignore_rules,
            project_relink_folder,
            // Script approval commands
            script_approvals_snapshot,
            script_approve_execution,
            script_dismiss_execution,
            script_revoke_execution,
            script_approve_online_prepare,
            script_dismiss_online_prepare,
        ])
        .build(tauri::generate_context!())
    {
        Ok(app) => app.run(|app_handle, event| {
            if let tauri::RunEvent::ExitRequested { .. } = event {
                let adapter_state = app_handle.state::<mcp_dev::AgentAdapterState>();
                if !block_on_with_timeout(adapter_state.shutdown(), EXIT_SHUTDOWN_TIMEOUT) {
                    eprintln!("[mera] MCP dev connection shutdown timed out after 5s; continuing");
                }
                let state = app_handle.state::<DesktopHostState>();
                if !block_on_with_timeout(state.shutdown(), EXIT_SHUTDOWN_TIMEOUT) {
                    eprintln!("[tauri] worker and mod shutdown timed out after 5s; exiting");
                    std::process::exit(1);
                }
            }
        }),
        Err(error) => {
            eprintln!("[mera] failed to build the application: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::desktop_host::DesktopHostState;
    use super::{TauriCommandError, app_host_command_error, block_on_with_timeout};
    use mera_app_host::default_data_path;
    use mera_app_host::dto::HealthDto;

    fn temp_dir(prefix: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("mera-tauri-host-{prefix}-{nonce}"))
    }

    #[test]
    fn exit_shutdown_completes_without_a_tokio_context() {
        let base_path = temp_dir("exit-shutdown");
        let state = tauri::async_runtime::block_on(DesktopHostState::bootstrap(&base_path))
            .expect("desktop host state should bootstrap");

        // The Tauri exit callback runs on the UI thread with no Tokio context,
        // outside any runtime. Driving shutdown through the same helper must
        // complete without panicking, and a repeated call stays cheap.
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "the test must start outside a Tokio context, like the exit callback"
        );
        assert!(
            block_on_with_timeout(state.shutdown(), std::time::Duration::from_secs(5)),
            "shutdown should finish before the deadline"
        );
        assert!(
            block_on_with_timeout(state.shutdown(), std::time::Duration::from_secs(5)),
            "a repeated shutdown should also finish"
        );

        let _ = std::fs::remove_dir_all(&base_path);
    }

    #[test]
    fn exit_shutdown_returns_at_the_deadline() {
        let deadline = std::time::Duration::from_millis(10);
        let started = std::time::Instant::now();
        assert!(
            !block_on_with_timeout(std::future::pending(), deadline),
            "an unfinished shutdown must report the deadline"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= deadline,
            "the deadline must be honored, not bypassed; returned after {elapsed:?}"
        );
        assert!(
            elapsed < deadline + std::time::Duration::from_secs(1),
            "the exit callback must return close to the deadline; took {elapsed:?}"
        );
    }

    #[test]
    fn project_board_surface_is_project_scoped() {
        let base_path = temp_dir("project-board-surface");
        let state = tauri::async_runtime::block_on(DesktopHostState::bootstrap(&base_path))
            .expect("desktop host state should bootstrap");
        let metadata = mera_app_host::dto::ProjectMetadataInputDto {
            name: "Project A".to_owned(),
            description: "A project".to_owned(),
            created_at: Some("2026-08-20T00:00:00Z".to_owned()),
            updated_at: Some("2026-08-20T00:00:00Z".to_owned()),
        };
        tauri::async_runtime::block_on(
            state.create_project("project-a".to_owned(), metadata.clone()),
        )
        .expect("project A creates");
        tauri::async_runtime::block_on(state.create_project("project-b".to_owned(), metadata))
            .expect("project B creates");
        let board = tauri::async_runtime::block_on(state.board_snapshot("project-a"))
            .expect("project A board loads");
        assert_eq!(board.project_id, "project-a");
        assert_eq!(board.version, 0);
        tauri::async_runtime::block_on(state.delete_project("project-a"))
            .expect("project A deletes");
        assert!(!base_path.join("projects/project-a").exists());
        assert!(tauri::async_runtime::block_on(state.load_project("project-a")).is_err());
        assert!(tauri::async_runtime::block_on(state.board_snapshot("project-a")).is_err());
        let _ = std::fs::remove_dir_all(&base_path);
    }
    #[test]
    fn default_data_path_uses_app_data_data_child() {
        let app_data_dir = temp_dir("app-data");

        assert_eq!(default_data_path(&app_data_dir), app_data_dir.join("data"));
    }

    #[test]
    fn desktop_host_bootstrap_creates_workspace_layout_and_health() {
        let base_path = temp_dir("bootstrap");
        let state = tauri::async_runtime::block_on(DesktopHostState::bootstrap(&base_path))
            .expect("desktop host state should bootstrap");

        assert_eq!(state.workspace_base_path(), base_path);
        assert!(base_path.join("models").is_dir());
        assert!(base_path.join("input").is_dir());
        assert!(base_path.join("output").is_dir());
        assert!(base_path.join("workflows").is_dir());
        assert!(base_path.join("config").is_dir());

        let health = state.health();
        assert_eq!(health.workspace, "mera-tauri-host");
        assert_eq!(health.kernel, HealthDto::Available);

        let _ = std::fs::remove_dir_all(&base_path);
    }

    // ─── BE-31 structured error payload tests ────────────────────

    #[test]
    fn command_error_serializes_structured_payload() {
        let error = TauriCommandError::command("boom");
        let value = serde_json::to_value(&error).expect("serialize");
        assert_eq!(value["code"], "command_failed");
        assert_eq!(value["message"], "boom");
        assert!(
            value.get("details").is_none(),
            "details should be omitted when absent"
        );
    }

    #[test]
    fn bootstrap_error_serializes_with_bootstrap_code() {
        let error = TauriCommandError::bootstrap("setup failed");
        let value = serde_json::to_value(&error).expect("serialize");
        assert_eq!(value["code"], "bootstrap_failed");
    }

    #[test]
    fn app_host_errors_map_to_structured_codes() {
        use mera_app_host::AppHostError;
        use mera_app_host::AppHostErrorCode;
        use mera_core::model::ProjectId;

        let error = AppHostError::UnknownProject {
            project_id: ProjectId::new("missing-proj"),
        };
        let mapped = app_host_command_error(error);
        assert_eq!(mapped.code, AppHostErrorCode::NotFound);
        assert_eq!(
            mapped.details.as_ref().expect("project details")["project_id"],
            "missing-proj"
        );

        let mapped = app_host_command_error(AppHostError::ProjectIdPathUnsafe {
            project_id: "../bad".to_owned(),
        });
        assert_eq!(mapped.code, AppHostErrorCode::PermissionDenied);
    }
    // ─── W-a operation & asset URI tests ─────────────────────────────────────────

    #[test]
    fn parse_asset_uri_validates_and_parses() {
        use super::{ParsedAssetUri, parse_asset_uri};

        // Project asset URI
        let uri: tauri::http::Uri = "mera-asset://my-project/asset-123".parse().unwrap();
        assert_eq!(
            parse_asset_uri(&uri).unwrap(),
            ParsedAssetUri::Asset {
                project: "my-project".to_string(),
                asset_id: "asset-123".to_string(),
            }
        );

        // Preview URI
        let uri: tauri::http::Uri = "mera-asset://preview/key-1/sub/image.png".parse().unwrap();
        assert_eq!(
            parse_asset_uri(&uri).unwrap(),
            ParsedAssetUri::Preview {
                key: "key-1".to_string(),
                relative_path: "sub/image.png".to_string(),
            }
        );

        // Another valid project URI
        let uri: tauri::http::Uri = "mera-asset://another-project/asset-456".parse().unwrap();
        assert_eq!(
            parse_asset_uri(&uri).unwrap(),
            ParsedAssetUri::Asset {
                project: "another-project".to_string(),
                asset_id: "asset-456".to_string(),
            }
        );

        // Windows/Android forms
        let uri: tauri::http::Uri = "http://mera-asset.localhost/my-project/asset-123"
            .parse()
            .unwrap();
        assert_eq!(
            parse_asset_uri(&uri).unwrap(),
            ParsedAssetUri::Asset {
                project: "my-project".to_string(),
                asset_id: "asset-123".to_string(),
            }
        );

        let uri: tauri::http::Uri = "https://mera-asset.localhost/my-project/asset-123"
            .parse()
            .unwrap();
        assert_eq!(
            parse_asset_uri(&uri).unwrap(),
            ParsedAssetUri::Asset {
                project: "my-project".to_string(),
                asset_id: "asset-123".to_string(),
            }
        );

        let uri: tauri::http::Uri = "http://mera-asset.localhost/preview/key-1/sub/image.png"
            .parse()
            .unwrap();
        assert_eq!(
            parse_asset_uri(&uri).unwrap(),
            ParsedAssetUri::Preview {
                key: "key-1".to_string(),
                relative_path: "sub/image.png".to_string(),
            }
        );

        let uri: tauri::http::Uri = "https://mera-asset.localhost/preview/key-1/sub/image.png"
            .parse()
            .unwrap();
        assert_eq!(
            parse_asset_uri(&uri).unwrap(),
            ParsedAssetUri::Preview {
                key: "key-1".to_string(),
                relative_path: "sub/image.png".to_string(),
            }
        );

        let uri: tauri::http::Uri = "mera-asset://localhost/my-project/asset-123"
            .parse()
            .unwrap();
        assert_eq!(
            parse_asset_uri(&uri).unwrap(),
            ParsedAssetUri::Asset {
                project: "my-project".to_string(),
                asset_id: "asset-123".to_string(),
            }
        );

        // Global library asset URI forms
        let uri: tauri::http::Uri = "mera-asset://library/asset-123".parse().unwrap();
        assert_eq!(
            parse_asset_uri(&uri).unwrap(),
            ParsedAssetUri::Library {
                asset_id: "asset-123".to_string(),
            }
        );

        let uri: tauri::http::Uri = "mera-asset://localhost/library/asset-123".parse().unwrap();
        assert_eq!(
            parse_asset_uri(&uri).unwrap(),
            ParsedAssetUri::Library {
                asset_id: "asset-123".to_string(),
            }
        );

        let uri: tauri::http::Uri = "http://mera-asset.localhost/library/asset-123"
            .parse()
            .unwrap();
        assert_eq!(
            parse_asset_uri(&uri).unwrap(),
            ParsedAssetUri::Library {
                asset_id: "asset-123".to_string(),
            }
        );

        let uri: tauri::http::Uri = "https://mera-asset.localhost/library/asset-123"
            .parse()
            .unwrap();
        assert_eq!(
            parse_asset_uri(&uri).unwrap(),
            ParsedAssetUri::Library {
                asset_id: "asset-123".to_string(),
            }
        );

        // Missing / invalid library asset id
        let uri: tauri::http::Uri = "mera-asset://library/".parse().unwrap();
        assert!(parse_asset_uri(&uri).is_err());

        let uri: tauri::http::Uri = "mera-asset://library/nested/asset".parse().unwrap();
        assert!(parse_asset_uri(&uri).is_err());

        let uri: tauri::http::Uri = "http://mera-asset.localhost/library/nested/asset"
            .parse()
            .unwrap();
        assert!(parse_asset_uri(&uri).is_err());

        // Invalid scheme / host
        let uri: tauri::http::Uri = "http://localhost/asset-123".parse().unwrap();
        assert!(parse_asset_uri(&uri).is_err());

        let uri: tauri::http::Uri = "http://other.localhost/my-project/asset-123"
            .parse()
            .unwrap();
        assert!(parse_asset_uri(&uri).is_err());

        // Missing relative path for preview
        let uri: tauri::http::Uri = "mera-asset://preview/key-only".parse().unwrap();
        assert!(parse_asset_uri(&uri).is_err());

        let uri: tauri::http::Uri = "http://mera-asset.localhost/preview/key-only"
            .parse()
            .unwrap();
        assert!(parse_asset_uri(&uri).is_err());
    }

    #[test]
    fn op_commands_and_asset_uri_protocol_serving() {
        use super::{ParsedAssetUri, handle_asset_uri_request, parse_asset_uri};
        use mera_app_host::dto::ProjectMetadataInputDto;

        let base_path = temp_dir("desktop-ops");
        let state = tauri::async_runtime::block_on(DesktopHostState::bootstrap(&base_path))
            .expect("desktop host state should bootstrap");

        // 1. op_list returns kernel ops including asset.import
        let ops =
            tauri::async_runtime::block_on(state.op_list("default")).expect("op_list succeeds");
        assert!(ops.iter().any(|op| op.spec.name == "asset.import"));

        // Create a test project
        let project_dto = tauri::async_runtime::block_on(state.create_project(
            "test-op-proj".to_string(),
            ProjectMetadataInputDto {
                name: "Test Op Proj".to_string(),
                description: "desc".to_string(),
                created_at: None,
                updated_at: None,
            },
        ))
        .expect("create project");
        assert_eq!(project_dto.id, "test-op-proj");

        // 2. Prepare an input file and invoke asset.import
        let input_path = base_path.join("sample.txt");
        std::fs::write(&input_path, b"hello asset uri").unwrap();

        let invoke_res = tauri::async_runtime::block_on(state.op_invoke(
            "test-op-proj",
            "asset.import".to_string(),
            serde_json::json!({ "paths": [input_path.to_str().unwrap()] }),
        ))
        .expect("op_invoke asset.import succeeds");

        // Actor must be Human
        assert_eq!(
            invoke_res.step.context.actor().kind(),
            mera_core::command::CommandActorKind::Human
        );

        let asset_id = invoke_res.output["assets"][0].as_str().unwrap();

        // 3. Test mera-asset://<project>/<asset id>
        let asset_uri: tauri::http::Uri = format!("mera-asset://test-op-proj/{asset_id}")
            .parse()
            .unwrap();
        let resp = handle_asset_uri_request(&state, &asset_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::OK);
        assert_eq!(resp.headers().get("Content-Type").unwrap(), "text/plain");
        assert_eq!(resp.body(), b"hello asset uri");

        // 4. Test 404 for nonexistent asset
        let missing_uri: tauri::http::Uri = "mera-asset://test-op-proj/asset-nonexistent"
            .parse()
            .unwrap();
        let resp = handle_asset_uri_request(&state, &missing_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::NOT_FOUND);

        // 5. Test 404 for unknown project
        let unknown_proj_uri: tauri::http::Uri = format!("mera-asset://unknown-proj/{asset_id}")
            .parse()
            .unwrap();
        let resp = handle_asset_uri_request(&state, &unknown_proj_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::NOT_FOUND);

        // 5b. Test 400 for malformed asset id, project id, or preview key
        let bad_asset_uri: tauri::http::Uri = "mera-asset://test-op-proj/sub/nested/asset"
            .parse()
            .unwrap();
        let resp = handle_asset_uri_request(&state, &bad_asset_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::BAD_REQUEST);

        let bad_proj_uri: tauri::http::Uri = format!("mera-asset://../{asset_id}").parse().unwrap();
        let resp = handle_asset_uri_request(&state, &bad_proj_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::BAD_REQUEST);

        let bad_preview_uri: tauri::http::Uri = "mera-asset://preview/../escape/preview.png"
            .parse()
            .unwrap();
        let resp = handle_asset_uri_request(&state, &bad_preview_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::BAD_REQUEST);

        // 6. Test preview serving
        let preview_key = "test-preview-key";
        let workspace = state.workspace_arc();
        let preview_dir = workspace
            .operation_service()
            .preview_dir(preview_key)
            .unwrap();
        std::fs::create_dir_all(&preview_dir).unwrap();
        let preview_file = preview_dir.join("preview.png");
        std::fs::write(&preview_file, b"\x89PNG\r\n\x1a\n").unwrap();

        let preview_uri: tauri::http::Uri =
            format!("mera-asset://preview/{preview_key}/preview.png")
                .parse()
                .unwrap();
        let resp = handle_asset_uri_request(&state, &preview_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::OK);
        assert_eq!(resp.headers().get("Content-Type").unwrap(), "image/png");
        assert_eq!(resp.headers().get("Cache-Control").unwrap(), "no-store");
        assert_eq!(resp.body(), b"\x89PNG\r\n\x1a\n");

        // 6b. The cache-busting query is ignored by the parser and still served
        let preview_uri_busted: tauri::http::Uri =
            format!("mera-asset://preview/{preview_key}/preview.png?v=7")
                .parse()
                .unwrap();
        assert_eq!(
            parse_asset_uri(&preview_uri_busted).unwrap(),
            ParsedAssetUri::Preview {
                key: preview_key.to_string(),
                relative_path: "preview.png".to_string(),
            }
        );
        let resp = handle_asset_uri_request(&state, &preview_uri_busted, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::OK);
        assert_eq!(resp.body(), b"\x89PNG\r\n\x1a\n");

        // 7. Test preview symlink rejection (forbidden)
        #[cfg(unix)]
        {
            let symlink_path = preview_dir.join("sym.png");
            let _ = std::os::unix::fs::symlink(&preview_file, &symlink_path);
            let sym_uri: tauri::http::Uri = format!("mera-asset://preview/{preview_key}/sym.png")
                .parse()
                .unwrap();
            let resp = handle_asset_uri_request(&state, &sym_uri, None);
            assert_eq!(resp.status(), tauri::http::StatusCode::FORBIDDEN);
        }

        // 8. Test Windows/Android localhost URI forms
        let win_asset_uri: tauri::http::Uri =
            format!("http://mera-asset.localhost/test-op-proj/{asset_id}")
                .parse()
                .unwrap();
        let resp = handle_asset_uri_request(&state, &win_asset_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::OK);
        assert_eq!(resp.body(), b"hello asset uri");

        let win_preview_uri: tauri::http::Uri =
            format!("http://mera-asset.localhost/preview/{preview_key}/preview.png")
                .parse()
                .unwrap();
        let resp = handle_asset_uri_request(&state, &win_preview_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::OK);
        assert_eq!(resp.body(), b"\x89PNG\r\n\x1a\n");

        // 9. Test CORS origin echo only for exact allowed origins
        let allowed_origins = [
            "tauri://localhost",
            "http://tauri.localhost",
            "https://tauri.localhost",
            "http://localhost:1420",
        ];
        for origin in allowed_origins {
            let resp = handle_asset_uri_request(&state, &asset_uri, Some(origin));
            assert_eq!(resp.status(), tauri::http::StatusCode::OK);
            assert_eq!(
                resp.headers().get("Access-Control-Allow-Origin").unwrap(),
                origin
            );
            assert_eq!(resp.headers().get("Vary").unwrap(), "Origin");
        }

        // Disallowed origins must not get Access-Control-Allow-Origin
        let disallowed_origins = [
            "http://evil.com",
            "http://localhost:3000",
            "*",
            "https://mera.app",
        ];
        for origin in disallowed_origins {
            let resp = handle_asset_uri_request(&state, &asset_uri, Some(origin));
            assert_eq!(resp.status(), tauri::http::StatusCode::OK);
            assert!(resp.headers().get("Access-Control-Allow-Origin").is_none());
            assert_eq!(resp.headers().get("Vary").unwrap(), "Origin");
        }

        // None origin must not get Access-Control-Allow-Origin
        let resp = handle_asset_uri_request(&state, &asset_uri, None);
        assert!(resp.headers().get("Access-Control-Allow-Origin").is_none());
        assert_eq!(resp.headers().get("Vary").unwrap(), "Origin");

        // 10. Test global library asset serving
        let lib_file = base_path.join("lib_sample.txt");
        std::fs::write(&lib_file, b"library asset content").unwrap();

        let lib_add_res = tauri::async_runtime::block_on(state.op_invoke(
            "test-op-proj",
            "library.add".to_string(),
            serde_json::json!({ "paths": [lib_file.to_str().unwrap()] }),
        ))
        .expect("library.add succeeds");
        let lib_asset_id = lib_add_res.output["items"][0]["id"].as_str().unwrap();

        // 10a. Custom scheme mera-asset://library/<id>
        let lib_uri: tauri::http::Uri = format!("mera-asset://library/{lib_asset_id}")
            .parse()
            .unwrap();
        let resp = handle_asset_uri_request(&state, &lib_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::OK);
        assert_eq!(resp.headers().get("Content-Type").unwrap(), "text/plain");
        assert_eq!(resp.body(), b"library asset content");

        // 10b. Localhost forms
        let lib_local_uri: tauri::http::Uri =
            format!("mera-asset://localhost/library/{lib_asset_id}")
                .parse()
                .unwrap();
        let resp = handle_asset_uri_request(&state, &lib_local_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::OK);
        assert_eq!(resp.body(), b"library asset content");

        let lib_win_uri: tauri::http::Uri =
            format!("http://mera-asset.localhost/library/{lib_asset_id}")
                .parse()
                .unwrap();
        let resp = handle_asset_uri_request(&state, &lib_win_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::OK);
        assert_eq!(resp.body(), b"library asset content");

        // 10c. Nonexistent library asset returns 404
        let lib_missing_uri: tauri::http::Uri =
            "mera-asset://library/asset-nonexistent".parse().unwrap();
        let resp = handle_asset_uri_request(&state, &lib_missing_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::NOT_FOUND);

        // 10d. Removed but not yet purged library asset is still served
        tauri::async_runtime::block_on(state.op_invoke(
            "test-op-proj",
            "library.remove".to_string(),
            serde_json::json!({ "ids": [lib_asset_id] }),
        ))
        .expect("library.remove succeeds");
        let resp = handle_asset_uri_request(&state, &lib_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::OK);
        assert_eq!(resp.body(), b"library asset content");

        // 10e. Purged library asset returns 404
        tauri::async_runtime::block_on(state.op_invoke(
            "test-op-proj",
            "library.purge".to_string(),
            serde_json::json!({}),
        ))
        .expect("library.purge succeeds");
        let resp = handle_asset_uri_request(&state, &lib_uri, None);
        assert_eq!(resp.status(), tauri::http::StatusCode::NOT_FOUND);

        // 11. Test reserved project IDs "library" and "preview" are rejected
        let res = tauri::async_runtime::block_on(state.create_project(
            "library".to_string(),
            ProjectMetadataInputDto {
                name: "Library Project".to_string(),
                description: "".to_string(),
                created_at: None,
                updated_at: None,
            },
        ));
        assert!(res.is_err());

        let res = tauri::async_runtime::block_on(state.create_project(
            "preview".to_string(),
            ProjectMetadataInputDto {
                name: "Preview Project".to_string(),
                description: "".to_string(),
                created_at: None,
                updated_at: None,
            },
        ));
        assert!(res.is_err());

        let _ = std::fs::remove_dir_all(&base_path);
        let _ = std::fs::remove_dir_all(&preview_dir);
    }

    #[test]
    fn desktop_mod_commands_list_preview_and_guard_consent() {
        let base_path = temp_dir("desktop-mods");
        let state = tauri::async_runtime::block_on(DesktopHostState::bootstrap(&base_path))
            .expect("desktop host state should bootstrap");

        // 1. Initially empty mods list carries the isolated mods_root.
        let list = state.mods_list();
        assert!(list.mods.is_empty());
        assert!(list.mods_root.ends_with("mods"));

        // 2. Prepare an unpacked mod directory for static preview & consent check.
        let dev_dir = base_path.join("sample-dev-mod");
        std::fs::create_dir_all(dev_dir.join("bin")).unwrap();
        std::fs::write(dev_dir.join("bin/sample"), b"placeholder").unwrap();
        std::fs::write(
            dev_dir.join("mod-package.json"),
            serde_json::json!({
                "schema_version": 1,
                "id": "sample_ext",
                "version": "0.1.0",
                "target": "noarch",
                "api": "0.1",
                "entrypoint": { "kind": "binary", "path": "bin/sample" },
                "permissions": { "recommended_agent_operations": ["sample_ext.run"] }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dev_dir.join("manifest.json"),
            serde_json::json!({
                "id": "sample_ext",
                "name": "Sample Ext",
                "version": "0.1.0",
                "api": "0.1",
                "operations": [{
                    "name": "sample_ext.run",
                    "description": "Run sample",
                    "input_schema": { "type": "object", "properties": {} },
                    "output_schema": { "type": "object", "properties": {} },
                    "annotations": {
                        "read_only": false,
                        "destructive": false,
                        "idempotent": false,
                        "open_world": false,
                        "deterministic": true
                    }
                }],
                "events": []
            })
            .to_string(),
        )
        .unwrap();

        let preview = state
            .mods_preview_directory(dev_dir.to_str().unwrap())
            .expect("static directory preview succeeds");
        assert_eq!(preview.id, "sample_ext");
        assert!(preview.requires_explicit_consent);
        assert!(preview.operations[0].recommended_for_agent);

        let unconsented = tauri::async_runtime::block_on(state.mods_install_directory(
            dev_dir.to_str().unwrap(),
            false,
            false,
            true,
            vec![],
        ))
        .expect_err("missing consent must be rejected");
        assert_eq!(
            unconsented.code(),
            mera_app_host::AppHostErrorCode::PermissionDenied
        );

        let unknown_toggle =
            tauri::async_runtime::block_on(state.mods_set_enabled("missing_mod", true))
                .expect_err("unknown mod toggle must fail");
        assert_eq!(
            unknown_toggle.code(),
            mera_app_host::AppHostErrorCode::NotFound
        );

        // 3. M3 remote sources, runtime status, and download cancel guards.
        let sources_initial = state.mods_sources_list().expect("sources list");
        assert!(sources_initial.third_party.is_empty());

        let bad_source = state
            .mods_sources_add("Insecure", "http://example.com/index.json", None)
            .expect_err("non-loopback http source must be rejected");
        assert_eq!(
            bad_source.code(),
            mera_app_host::AppHostErrorCode::CommandFailed
        );

        let added_src = state
            .mods_sources_add("Community", "https://example.com/index.json", None)
            .expect("valid https source added");
        let disabled_src = state
            .mods_sources_set_enabled(&added_src.id, false)
            .expect("disable source");
        assert!(!disabled_src.enabled);
        state
            .mods_sources_remove(&added_src.id)
            .expect("remove source");

        let runtime = state.mods_runtime_status();
        assert!(!runtime.sandbox_backend.is_empty());
        #[cfg(target_os = "macos")]
        {
            assert_eq!(runtime.sandbox_backend, "seatbelt");
            assert!(runtime.sandbox_enforced);
        }
        assert!(state.mods_download_cancel("missing-task").is_err());

        let _ = std::fs::remove_dir_all(&base_path);
    }

    #[test]
    fn storage_budget_host_commands_and_data_root_wiring() {
        use mera_app_host::dto::{StoragePreflightReason, StorageWriteKind};
        use mera_app_host::storage_budget::PREFLIGHT_LIBRARY_THRESHOLD_BYTES;

        let root = temp_dir("storage-budget");
        let app_data_dir = root.join("app-data");
        let data_path = default_data_path(&app_data_dir);
        let mods_dir = app_data_dir.join("mods");

        assert_eq!(data_path, app_data_dir.join("data"));

        let state = tauri::async_runtime::block_on(DesktopHostState::bootstrap_with_disk_space(
            &app_data_dir,
            &data_path,
            &mods_dir,
            100 * 1024 * 1024 * 1024,
            200 * 1024 * 1024 * 1024,
        ))
        .expect("bootstrap_with_disk_space should succeed");

        // Seed worker binary under <app_data_dir>/workers/installed and cache under <data>/tmp.
        let worker_bin_dir = app_data_dir.join("workers/installed/burn-wgpu/bin");
        std::fs::create_dir_all(&worker_bin_dir).expect("create worker dir");
        std::fs::write(worker_bin_dir.join("worker"), vec![0u8; 4096]).expect("write worker");

        let tmp_cache_dir = data_path.join("tmp/job-1");
        std::fs::create_dir_all(&tmp_cache_dir).expect("create tmp cache dir");
        std::fs::write(tmp_cache_dir.join("scratch.bin"), vec![1u8; 8192])
            .expect("write tmp cache");

        let model_dir = data_path.join("models/test-model");
        std::fs::create_dir_all(&model_dir).expect("create model dir");
        std::fs::write(model_dir.join("weights.bin"), vec![2u8; 16_384])
            .expect("write model weights");

        tauri::async_runtime::block_on(state.workspace_arc().storage_budget().calibrate())
            .expect("calibrate should succeed");

        let status = tauri::async_runtime::block_on(state.storage_status())
            .expect("storage_status should succeed");
        assert_eq!(status.limit_bytes, None);
        assert!(!status.over_budget);
        assert!(!status.nudge_dismissed);
        assert!(status.categories.workers_bytes >= 4096);
        assert!(status.categories.cache_bytes >= 8192);
        assert!(status.categories.models_bytes >= 16_384);

        // Verify camelCase JSON contract expected by the UI.
        let status_json = serde_json::to_value(&status).expect("serialize status");
        assert!(status_json.get("totalBytes").is_some());
        assert!(status_json.get("limitBytes").is_some());
        assert!(status_json.get("diskFloorRatio").is_some());
        assert!(status_json.get("overBudget").is_some());
        assert!(status_json.get("belowDiskFloor").is_some());
        assert!(status_json.get("showFiftyGbNudge").is_some());
        assert!(status_json.get("nudgeDismissed").is_some());
        assert!(status_json.get("scanRunning").is_some());
        assert!(status_json["categories"].get("libraryBytes").is_some());
        assert!(status_json["categories"].get("workersBytes").is_some());

        // Zero budget is rejected as a structured command error.
        let zero_err = tauri::async_runtime::block_on(state.storage_set_budget(Some(0)))
            .expect_err("limit_bytes=Some(0) must be rejected");
        let mapped_err = app_host_command_error(zero_err);
        assert_eq!(
            mapped_err.code,
            mera_app_host::AppHostErrorCode::CommandFailed
        );

        // Setting a tight budget below current usage triggers automatic cache recovery.
        let tight_limit = status.categories.models_bytes + status.categories.workers_bytes;
        let after_budget =
            tauri::async_runtime::block_on(state.storage_set_budget(Some(tight_limit)))
                .expect("storage_set_budget should succeed");
        assert_eq!(after_budget.limit_bytes, Some(tight_limit));
        assert!(
            !tmp_cache_dir.exists(),
            "tmp cache should be auto-reclaimed"
        );
        assert!(after_budget.over_budget);

        // Preflight while already over budget reports OverBudget for model/worker/mod writes.
        let over_preflight = tauri::async_runtime::block_on(state.storage_preflight_write(
            StorageWriteKind::Model,
            1024,
            vec![],
        ))
        .expect("over-budget model preflight should succeed");
        assert!(over_preflight.requires_confirm);
        assert_eq!(
            over_preflight.reason,
            Some(StoragePreflightReason::OverBudget)
        );

        // Re-seed cache and verify manual storage_clean_cache.
        std::fs::create_dir_all(&tmp_cache_dir).expect("recreate tmp cache dir");
        std::fs::write(tmp_cache_dir.join("scratch2.bin"), vec![3u8; 2048])
            .expect("write tmp cache 2");
        let clean_res = tauri::async_runtime::block_on(state.storage_clean_cache())
            .expect("storage_clean_cache should succeed");
        assert!(clean_res.freed_bytes >= 2048);
        assert!(clean_res.deleted_files >= 1);
        let clean_json = serde_json::to_value(&clean_res).expect("serialize clean result");
        assert!(clean_json.get("freedBytes").is_some());
        assert!(clean_json.get("status").is_some());

        // Dismissing nudge persists nudge_dismissed = true.
        let after_nudge = tauri::async_runtime::block_on(state.storage_dismiss_nudge())
            .expect("storage_dismiss_nudge should succeed");
        assert!(after_nudge.nudge_dismissed);

        // Set budget just above current usage so small writes pass and larger writes trigger WouldExceedBudget.
        let headroom_limit = clean_res.status.total_bytes + 4096;
        let under_budget =
            tauri::async_runtime::block_on(state.storage_set_budget(Some(headroom_limit)))
                .expect("storage_set_budget with headroom should succeed");
        assert!(!under_budget.over_budget);

        let model_preflight = tauri::async_runtime::block_on(state.storage_preflight_write(
            StorageWriteKind::Model,
            8192,
            vec![],
        ))
        .expect("model preflight should succeed");
        assert!(model_preflight.requires_confirm);
        assert_eq!(
            model_preflight.reason,
            Some(StoragePreflightReason::WouldExceedBudget)
        );
        let preflight_json =
            serde_json::to_value(&model_preflight).expect("serialize preflight result");
        assert!(preflight_json.get("requiresConfirm").is_some());
        assert!(preflight_json.get("projectedTotalBytes").is_some());

        // Preflight: small library write (<= 10 MiB) is never interrupted even when exceeding budget.
        let small_lib_preflight = tauri::async_runtime::block_on(state.storage_preflight_write(
            StorageWriteKind::Library,
            8192,
            vec![],
        ))
        .expect("small library preflight should succeed");
        assert!(!small_lib_preflight.requires_confirm);

        // Preflight: large library file passed via `paths` (> 10 MiB) triggers confirmation.
        let large_asset_path = root.join("large-upload.bin");
        let large_file = std::fs::File::create(&large_asset_path).expect("create large file");
        large_file
            .set_len(PREFLIGHT_LIBRARY_THRESHOLD_BYTES + 1024)
            .expect("set large file len");
        let large_lib_preflight = tauri::async_runtime::block_on(state.storage_preflight_write(
            StorageWriteKind::Library,
            0,
            vec![large_asset_path],
        ))
        .expect("large library preflight should succeed");
        assert!(large_lib_preflight.requires_confirm);

        // Clear budget back to unlimited.
        let unlimited = tauri::async_runtime::block_on(state.storage_set_budget(None))
            .expect("clearing budget to None should succeed");
        assert_eq!(unlimited.limit_bytes, None);

        tauri::async_runtime::block_on(state.shutdown());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn desktop_file_history_and_relink_commands_and_op_list_security() {
        let root = temp_dir("desktop-file-history");
        let app_data_dir = root.join("app-data");
        let data_path = default_data_path(&app_data_dir);
        let mods_dir = app_data_dir.join("mods");
        let folder_dir = root.join("user-workspace");
        let moved_dir = root.join("user-workspace-moved");
        std::fs::create_dir_all(&folder_dir).expect("create workspace folder");
        std::fs::write(folder_dir.join("note.txt"), b"v1").expect("write note");

        let state = tauri::async_runtime::block_on(DesktopHostState::bootstrap_with_disk_space(
            &app_data_dir,
            &data_path,
            &mods_dir,
            100 * 1024 * 1024 * 1024,
            200 * 1024 * 1024 * 1024,
        ))
        .expect("bootstrap_with_disk_space should succeed");

        // Agent-visible op_list must contain NO file_history/restore/storage ops.
        let ops = tauri::async_runtime::block_on(state.op_list("default")).expect("op_list");
        assert!(
            !ops.iter().any(|op| {
                let n = &op.spec.name;
                n.contains("file_history") || n.contains("restore") || n.contains("storage")
            }),
            "file history / restore / storage operations must not appear in op_list"
        );

        let add_res = tauri::async_runtime::block_on(state.op_invoke(
            "default",
            "project.add_folder".to_owned(),
            serde_json::json!({ "path": folder_dir.to_str().unwrap() }),
        ))
        .expect("add_folder succeeds");
        let folder_id = add_res.output["folder"]["id"]
            .as_str()
            .expect("folder id")
            .to_owned();

        let status =
            tauri::async_runtime::block_on(state.file_history_scan_project("default", None))
                .expect("scan_project succeeds");
        assert!(status.ready);
        assert_eq!(status.visited_files, 1);

        std::fs::write(folder_dir.join("note.txt"), b"v2").expect("overwrite note");
        let snap_v2 = tauri::async_runtime::block_on(state.file_history_snapshot_file(
            "default",
            &folder_id,
            "note.txt",
            Some("manual v2".to_owned()),
            Some(false),
        ))
        .expect("snapshot_file succeeds")
        .expect("snapshot recorded");

        let pinned = tauri::async_runtime::block_on(state.file_history_set_pinned(
            "default",
            snap_v2.id.as_str(),
            true,
        ))
        .expect("set_pinned succeeds");
        assert!(pinned.pinned);

        let list = tauri::async_runtime::block_on(state.file_history_list(
            "default",
            Some(&folder_id),
            Some("note.txt"),
        ))
        .expect("list succeeds");
        assert_eq!(list.len(), 2);

        // Relink moved folder and restore v1 into the moved path.
        std::fs::rename(&folder_dir, &moved_dir).expect("move folder");
        let relinked = tauri::async_runtime::block_on(state.project_relink_folder(
            "default",
            &folder_id,
            moved_dir.to_str().unwrap(),
        ))
        .expect("relink succeeds");
        assert_eq!(relinked.id().as_str(), folder_id);

        let v1_rec = list.last().expect("oldest snapshot");
        let restored = tauri::async_runtime::block_on(
            state.file_history_restore_file("default", v1_rec.id.as_str()),
        )
        .expect("restore succeeds");
        assert_eq!(std::fs::read(moved_dir.join("note.txt")).unwrap(), b"v1");
        assert_ne!(restored.pre_restore_snapshot_id, v1_rec.id);

        // Clean project history keeps pinned & removes unprotected.
        let clean = tauri::async_runtime::block_on(state.storage_clean_project_history("default"))
            .expect("storage_clean_project_history succeeds");
        assert!(
            clean
                .status
                .projects
                .iter()
                .any(|p| p.project_id == "default")
        );

        tauri::async_runtime::block_on(state.shutdown());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn script_approval_commands_roundtrip() {
        let root = temp_dir("script-approvals");
        let state = tauri::async_runtime::block_on(DesktopHostState::bootstrap(&root))
            .expect("bootstrap succeeds");

        let initial = tauri::async_runtime::block_on(state.script_approvals_snapshot("default"))
            .expect("initial snapshot succeeds");
        assert_eq!(initial.project_id, "default");
        assert!(!initial.sandbox_backend.is_empty());
        assert!(initial.pending_executions.is_empty());
        assert!(initial.pending_online_prepares.is_empty());
        assert!(initial.approved_executions.is_empty());

        let digest = "a".repeat(64);
        let after_approve =
            tauri::async_runtime::block_on(state.script_approve_execution("default", &digest))
                .expect("approve execution succeeds");
        assert_eq!(after_approve.approved_executions.len(), 1);
        assert_eq!(after_approve.approved_executions[0].exec_digest, digest);

        let after_revoke =
            tauri::async_runtime::block_on(state.script_revoke_execution("default", &digest))
                .expect("revoke execution succeeds");
        assert!(after_revoke.approved_executions.is_empty());

        let env_hash = "b".repeat(64);
        let after_online = tauri::async_runtime::block_on(
            state.script_approve_online_prepare("default", &env_hash),
        )
        .expect("approve online prepare succeeds");
        assert!(after_online.pending_online_prepares.is_empty());

        let after_dismiss_exec =
            tauri::async_runtime::block_on(state.script_dismiss_execution("default", &digest))
                .expect("dismiss execution succeeds");
        assert!(after_dismiss_exec.pending_executions.is_empty());

        let after_dismiss_online = tauri::async_runtime::block_on(
            state.script_dismiss_online_prepare("default", &env_hash),
        )
        .expect("dismiss online prepare succeeds");
        assert!(after_dismiss_online.pending_online_prepares.is_empty());

        let err =
            tauri::async_runtime::block_on(state.script_approvals_snapshot("nonexistent-project"))
                .expect_err("unknown project should fail");
        assert!(matches!(
            err,
            mera_app_host::AppHostError::UnknownProject { .. }
        ));

        tauri::async_runtime::block_on(state.shutdown());
        let _ = std::fs::remove_dir_all(&root);
    }
}
