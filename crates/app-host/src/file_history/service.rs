use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use mera_config::AppPaths;
use mera_core::command::CommandActor;
use mera_core::event::Timestamp;
use mera_core::model::{FileSnapshotId, ProjectId, WorkspaceFolderId};
use mera_core::task::CancelToken;
use tokio::sync::Mutex as AsyncMutex;

use super::acp::{AcpWriteOutcome, acp_write_text_file_sync};
use super::recovery::{FileHistoryRecoveryHook, clean_project_history_sync};
use super::restore::restore_snapshot_sync;
use super::rollback::{
    DEFAULT_ROLLBACK_PLAN_TTL, RollbackPlan, TurnRollbackOutcome, TurnRollbackPreview,
    apply_turn_rollback_sync, prepare_turn_rollback_sync,
};
use super::scanner::{scan_project_sync, snapshot_single_file_sync};
use super::store::{
    append_index_lines_sync, read_ignore_rules_sync, read_index_records_sync,
    write_ignore_rules_sync,
};
use super::turn::{
    ActiveTurn, TurnOutcome, WorkspaceTurnRecord, begin_turn_sync, compare_timestamps,
    finish_turn_sync, generate_turn_id, normalize_running, read_turn_record_sync,
    read_turn_records_sync, validate_turn_id,
};
use super::types::{
    DEFAULT_MAX_FILE_BYTES, FileHistoryCleanOutcome, FileHistoryScanStatus, FileSnapshotRecord,
    IndexLine, RestoreOutcome, ScanOptions, ScanPhase, ScanSummary, SnapshotSource,
    SystemTrashMover, TrashMover, file_history_caller_error, normalize_rel_path,
};
use super::view::{FileHistoryFileSummary, SnapshotView, list_files_sync, snapshot_view_sync};
use crate::project_service::ProjectService;
use crate::storage_budget::{RecoveryHook, StorageBudgetService};
use crate::{AppHostError, AppHostResult};

struct ProjectScanSlot {
    status: Arc<Mutex<FileHistoryScanStatus>>,
    active_cancel: Mutex<Option<CancelToken>>,
}

impl ProjectScanSlot {
    fn new(project_id: ProjectId) -> Self {
        Self {
            status: Arc::new(Mutex::new(FileHistoryScanStatus::idle(project_id))),
            active_cancel: Mutex::new(None),
        }
    }
}

/// Host-side service managing per-project workspace file history, incremental
/// scanning, single-file restore, ignore rules, and protected reclamation.
pub struct FileHistoryService {
    paths: AppPaths,
    project_service: Arc<ProjectService>,
    max_file_bytes: AtomicU64,
    trash_mover: RwLock<Arc<dyn TrashMover>>,
    storage_budget: RwLock<Option<Arc<StorageBudgetService>>>,
    project_locks: RwLock<HashMap<ProjectId, Arc<AsyncMutex<()>>>>,
    scan_slots: RwLock<HashMap<ProjectId, Arc<ProjectScanSlot>>>,
    active_turns: RwLock<HashMap<(ProjectId, String), ActiveTurn>>,
    turn_scan_cancels: Mutex<HashMap<(ProjectId, String), CancelToken>>,
    rollback_plans: Mutex<HashMap<String, RollbackPlan>>,
    rollback_plan_ttl: RwLock<Duration>,
}

impl std::fmt::Debug for FileHistoryService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileHistoryService")
            .field("paths", &self.paths)
            .field(
                "max_file_bytes",
                &self.max_file_bytes.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl FileHistoryService {
    pub fn new(paths: AppPaths, project_service: Arc<ProjectService>) -> Self {
        Self {
            paths,
            project_service,
            max_file_bytes: AtomicU64::new(DEFAULT_MAX_FILE_BYTES),
            trash_mover: RwLock::new(Arc::new(SystemTrashMover)),
            storage_budget: RwLock::new(None),
            project_locks: RwLock::new(HashMap::new()),
            scan_slots: RwLock::new(HashMap::new()),
            active_turns: RwLock::new(HashMap::new()),
            turn_scan_cancels: Mutex::new(HashMap::new()),
            rollback_plans: Mutex::new(HashMap::new()),
            rollback_plan_ttl: RwLock::new(DEFAULT_ROLLBACK_PLAN_TTL),
        }
    }

    #[must_use]
    pub fn with_max_file_bytes(self, max_file_bytes: u64) -> Self {
        self.set_max_file_bytes(max_file_bytes);
        self
    }

    pub fn set_max_file_bytes(&self, max_file_bytes: u64) {
        self.max_file_bytes.store(max_file_bytes, Ordering::Relaxed);
    }

    #[must_use]
    pub fn with_trash_mover(self, trash_mover: Arc<dyn TrashMover>) -> Self {
        self.set_trash_mover(trash_mover);
        self
    }

    pub fn set_trash_mover(&self, trash_mover: Arc<dyn TrashMover>) {
        *self
            .trash_mover
            .write()
            .expect("file history trash mover lock poisoned") = trash_mover;
    }

    pub fn set_storage_budget(&self, storage_budget: Arc<StorageBudgetService>) {
        *self
            .storage_budget
            .write()
            .expect("file history storage_budget slot poisoned") = Some(storage_budget);
    }

    /// Override the rollback preview plan lifetime (tests use short TTLs).
    pub fn set_rollback_plan_ttl(&self, ttl: Duration) {
        *self
            .rollback_plan_ttl
            .write()
            .expect("file history rollback plan ttl lock poisoned") = ttl;
    }

    fn active_turn_ids(&self, project_id: &ProjectId) -> HashSet<String> {
        self.active_turns
            .read()
            .expect("file history active turns poisoned")
            .keys()
            .filter(|(project, _)| project == project_id)
            .map(|(_, turn_id)| turn_id.clone())
            .collect()
    }

    pub fn recovery_hook(self: &Arc<Self>) -> Arc<dyn RecoveryHook> {
        Arc::new(FileHistoryRecoveryHook::new(Arc::clone(self)))
    }

    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    pub(crate) fn project_lock(&self, project_id: &ProjectId) -> Arc<AsyncMutex<()>> {
        if let Some(lock) = self
            .project_locks
            .read()
            .expect("file history project locks poisoned")
            .get(project_id)
            .cloned()
        {
            return lock;
        }
        let mut guard = self
            .project_locks
            .write()
            .expect("file history project locks poisoned");
        guard
            .entry(project_id.clone())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    fn scan_slot(&self, project_id: &ProjectId) -> Arc<ProjectScanSlot> {
        if let Some(slot) = self
            .scan_slots
            .read()
            .expect("file history scan slots poisoned")
            .get(project_id)
            .cloned()
        {
            return slot;
        }
        let mut guard = self
            .scan_slots
            .write()
            .expect("file history scan slots poisoned");
        guard
            .entry(project_id.clone())
            .or_insert_with(|| Arc::new(ProjectScanSlot::new(project_id.clone())))
            .clone()
    }

    fn history_dir(&self, project_id: &ProjectId) -> std::path::PathBuf {
        self.paths.project_history_dir(project_id.as_str())
    }

    fn storage_budget_opt(&self) -> Option<Arc<StorageBudgetService>> {
        self.storage_budget
            .read()
            .expect("file history storage_budget slot poisoned")
            .as_ref()
            .cloned()
    }

    async fn is_under_pressure(&self) -> bool {
        match self.storage_budget_opt() {
            Some(budget) => budget.is_under_pressure().await,
            None => false,
        }
    }

    /// Pressure that may suppress *turn boundary* capture.
    ///
    /// A turn boundary is a durability contract, not an opportunistic scan: the
    /// turn record is persisted with `end_complete = true` and must leave the
    /// file history's newest version at the state the turn actually produced.
    /// Only the user's configured storage cap may suppress that capture. The live
    /// disk-floor guard is a host environment signal, not a history cap: on a host
    /// volume that happens to sit below the floor, degrading turn boundaries would
    /// silently keep reporting the pre-turn content as the newest version for every
    /// turn. Disk-floor relief belongs to the reclamation job.
    ///
    /// Observable contract: `TurnStart`/`TurnEnd` capture is suppressed only when
    /// an explicitly configured budget cap is actually exceeded. Disk-floor-only
    /// pressure never suppresses a turn boundary, while opportunistic
    /// [`Self::scan_project`]/manual snapshot capture stays fully budget-aware via
    /// [`Self::is_under_pressure`].
    async fn is_turn_under_pressure(&self) -> bool {
        let Some(budget) = self.storage_budget_opt() else {
            return false;
        };
        // One accounting source only: `status()` derives `over_budget` from the
        // same total it reports, calibrating once first if this budget service has
        // never been calibrated. A budget that cannot be read must not degrade the
        // turn record.
        matches!(budget.status().await, Ok(status) if status.over_budget)
    }

    pub(crate) fn record_history_added(&self, project_id: &ProjectId, bytes: u64) {
        if bytes > 0
            && let Some(budget) = self.storage_budget_opt()
        {
            budget.record_project_history_added(project_id.as_str(), bytes);
        }
    }

    pub(crate) fn record_history_removed(&self, project_id: &ProjectId, bytes: u64) {
        if bytes > 0
            && let Some(budget) = self.storage_budget_opt()
        {
            budget.record_project_history_removed(project_id.as_str(), bytes);
        }
    }

    /// Scan every workspace folder of `project_id` and record changed/new/deleted files.
    pub async fn scan_project(
        &self,
        project_id: &ProjectId,
        options: ScanOptions,
    ) -> AppHostResult<ScanSummary> {
        let project = self.project_service.load_project(project_id).await?;
        let folders = project.folders().to_vec();
        let slot = self.scan_slot(project_id);
        let started_at = jiff::Timestamp::now().to_string();

        {
            let mut active = slot
                .active_cancel
                .lock()
                .expect("scan active_cancel lock poisoned");
            *active = Some(options.cancel.clone());
        }
        {
            let mut status = slot.status.lock().expect("scan status lock poisoned");
            *status = FileHistoryScanStatus {
                project_id: project_id.clone(),
                phase: ScanPhase::Scanning,
                ready: false,
                visited_files: 0,
                hashed_files: 0,
                recorded_snapshots: 0,
                skipped_ignored: 0,
                skipped_oversized: 0,
                skipped_over_budget: 0,
                deleted_files: 0,
                cancelled: false,
                error: None,
                started_at: Some(started_at.clone()),
                finished_at: None,
            };
        }

        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let under_pressure = self.is_under_pressure().await;
        let max_file_bytes = self.max_file_bytes.load(Ordering::Relaxed);
        let history_dir = self.history_dir(project_id);
        let live_status = Arc::clone(&slot.status);
        let options_for_task = options.clone();

        let join_res = tokio::task::spawn_blocking(move || {
            scan_project_sync(
                &history_dir,
                &folders,
                max_file_bytes,
                under_pressure,
                &options_for_task,
                Some(&live_status),
            )
        })
        .await;

        {
            let mut active = slot
                .active_cancel
                .lock()
                .expect("scan active_cancel lock poisoned");
            *active = None;
        }

        let finished_at = jiff::Timestamp::now().to_string();
        match join_res {
            Ok(Ok(summary)) => {
                self.record_history_added(project_id, summary.added_blob_bytes);
                let mut status = slot.status.lock().expect("scan status lock poisoned");
                status.phase = if summary.cancelled {
                    ScanPhase::Cancelled
                } else {
                    ScanPhase::Ready
                };
                status.ready = !summary.cancelled;
                status.visited_files = summary.visited_files;
                status.hashed_files = summary.hashed_files;
                status.recorded_snapshots = summary.recorded_snapshots;
                status.skipped_ignored = summary.skipped_ignored;
                status.skipped_oversized = summary.skipped_oversized;
                status.skipped_over_budget = summary.skipped_over_budget;
                status.deleted_files = summary.deleted_files;
                status.cancelled = summary.cancelled;
                status.finished_at = Some(finished_at);
                Ok(summary)
            }
            Ok(Err(err)) => {
                let mut status = slot.status.lock().expect("scan status lock poisoned");
                status.phase = ScanPhase::Failed;
                status.ready = false;
                status.error = Some(err.to_string());
                status.finished_at = Some(finished_at);
                Err(err)
            }
            Err(join_err) => {
                let err = AppHostError::Io {
                    path: self.history_dir(project_id),
                    message: format!("file history scan task panicked: {join_err}"),
                };
                let mut status = slot.status.lock().expect("scan status lock poisoned");
                status.phase = ScanPhase::Failed;
                status.ready = false;
                status.error = Some(err.to_string());
                status.finished_at = Some(finished_at);
                Err(err)
            }
        }
    }

    /// Start an asynchronous background scan for `project_id` and return immediately
    /// with the live [`FileHistoryScanStatus`].
    pub async fn start_background_scan(
        self: &Arc<Self>,
        project_id: &ProjectId,
        options: ScanOptions,
    ) -> AppHostResult<FileHistoryScanStatus> {
        self.project_service.load_project(project_id).await?;
        let slot = self.scan_slot(project_id);

        {
            let active = slot
                .active_cancel
                .lock()
                .expect("scan active_cancel lock poisoned");
            if active.is_some() {
                let status = slot.status.lock().expect("scan status lock poisoned");
                return Ok(status.clone());
            }
        }

        let started_at = jiff::Timestamp::now().to_string();
        {
            let mut active = slot
                .active_cancel
                .lock()
                .expect("scan active_cancel lock poisoned");
            *active = Some(options.cancel.clone());
        }
        let initial_status = {
            let mut status = slot.status.lock().expect("scan status lock poisoned");
            *status = FileHistoryScanStatus {
                project_id: project_id.clone(),
                phase: ScanPhase::Scanning,
                ready: false,
                visited_files: 0,
                hashed_files: 0,
                recorded_snapshots: 0,
                skipped_ignored: 0,
                skipped_oversized: 0,
                skipped_over_budget: 0,
                deleted_files: 0,
                cancelled: false,
                error: None,
                started_at: Some(started_at),
                finished_at: None,
            };
            status.clone()
        };

        let svc = Arc::clone(self);
        let pid = project_id.clone();
        tokio::spawn(async move {
            let _ = svc.scan_project(&pid, options).await;
        });

        Ok(initial_status)
    }

    /// Return the latest [`FileHistoryScanStatus`] for `project_id`.
    pub fn scan_status(&self, project_id: &ProjectId) -> FileHistoryScanStatus {
        let slot = self.scan_slot(project_id);
        let guard = slot.status.lock().expect("scan status lock poisoned");
        guard.clone()
    }

    /// Cancel an active scan for `project_id`, returning whether an active scan was signalled.
    pub fn cancel_scan(&self, project_id: &ProjectId) -> bool {
        let slot = self.scan_slot(project_id);
        let guard = slot
            .active_cancel
            .lock()
            .expect("scan active_cancel lock poisoned");
        if let Some(token) = guard.as_ref() {
            token.cancel();
            true
        } else {
            false
        }
    }

    /// Cancel the in-flight boundary scan of one turn, returning whether a turn
    /// scan token was registered and signalled.
    pub fn cancel_turn_scan(&self, project_id: &ProjectId, turn_id: &str) -> bool {
        let guard = self
            .turn_scan_cancels
            .lock()
            .expect("file history turn scan cancels poisoned");
        if let Some(token) = guard.get(&(project_id.clone(), turn_id.to_owned())) {
            token.cancel();
            true
        } else {
            false
        }
    }

    /// Capture a single-file snapshot (manual, ACP write, etc.).
    #[allow(clippy::too_many_arguments)]
    pub async fn snapshot_file(
        &self,
        project_id: &ProjectId,
        folder_id: &WorkspaceFolderId,
        rel_path: &str,
        source: SnapshotSource,
        turn_id: Option<String>,
        actor: Option<CommandActor>,
        note: Option<String>,
        pinned: bool,
    ) -> AppHostResult<Option<FileSnapshotRecord>> {
        let project = self.project_service.load_project(project_id).await?;
        let folder = project
            .folders()
            .iter()
            .find(|f| f.id() == folder_id)
            .cloned()
            .ok_or_else(|| {
                file_history_caller_error(
                    "UNKNOWN_FOLDER",
                    format!("unknown workspace folder `{folder_id}` in project `{project_id}`"),
                )
            })?;

        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let under_pressure = self.is_under_pressure().await;
        let max_file_bytes = self.max_file_bytes.load(Ordering::Relaxed);
        let history_dir = self.history_dir(project_id);
        let raw_rel = rel_path.to_owned();
        let options = ScanOptions {
            source,
            turn_id,
            actor,
            note,
            pinned,
            cancel: CancelToken::new(),
        };

        let (record, added_bytes) = tokio::task::spawn_blocking(move || {
            snapshot_single_file_sync(
                &history_dir,
                &folder,
                &raw_rel,
                max_file_bytes,
                under_pressure,
                &options,
            )
        })
        .await
        .map_err(|err| AppHostError::Io {
            path: self.history_dir(project_id),
            message: format!("snapshot task panicked: {err}"),
        })??;

        self.record_history_added(project_id, added_bytes);
        Ok(record)
    }

    /// List snapshot records for `project_id`, optionally filtered by `folder_id` and `rel_path`,
    /// ordered newest-first.
    pub async fn list_history(
        &self,
        project_id: &ProjectId,
        folder_id: Option<&WorkspaceFolderId>,
        rel_path: Option<&str>,
    ) -> AppHostResult<Vec<FileSnapshotRecord>> {
        self.project_service.load_project(project_id).await?;
        let normalized_rel = match rel_path {
            Some(raw) => Some(normalize_rel_path(raw)?),
            None => None,
        };
        let folder_filter = folder_id.cloned();
        let history_dir = self.history_dir(project_id);

        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;

        tokio::task::spawn_blocking(move || {
            let mut records = read_index_records_sync(&history_dir)?;
            records.retain(|rec| {
                let folder_ok = folder_filter
                    .as_ref()
                    .is_none_or(|fid| &rec.folder_id == fid);
                let path_ok = normalized_rel.as_ref().is_none_or(|rp| &rec.rel_path == rp);
                folder_ok && path_ok
            });
            records.reverse();
            Ok(records)
        })
        .await
        .map_err(|err| AppHostError::Io {
            path: self.history_dir(project_id),
            message: format!("list history task panicked: {err}"),
        })?
    }

    /// Toggle `pinned` status on an existing snapshot record by appending a `SetPin` event.
    pub async fn set_pinned(
        &self,
        project_id: &ProjectId,
        snapshot_id: &FileSnapshotId,
        pinned: bool,
    ) -> AppHostResult<FileSnapshotRecord> {
        self.project_service.load_project(project_id).await?;
        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let history_dir = self.history_dir(project_id);
        let target_id = snapshot_id.clone();

        tokio::task::spawn_blocking(move || {
            let records = read_index_records_sync(&history_dir)?;
            let mut found = records
                .into_iter()
                .find(|r| r.id == target_id)
                .ok_or_else(|| {
                    file_history_caller_error(
                        "SNAPSHOT_NOT_FOUND",
                        format!("unknown file snapshot `{target_id}`"),
                    )
                })?;

            let updated_at = Timestamp::new(jiff::Timestamp::now().to_string());
            append_index_lines_sync(
                &history_dir,
                &[IndexLine::SetPin {
                    id: target_id,
                    pinned,
                    updated_at,
                }],
            )?;
            found.pinned = pinned;
            Ok(found)
        })
        .await
        .map_err(|err| AppHostError::Io {
            path: self.history_dir(project_id),
            message: format!("set_pinned task panicked: {err}"),
        })?
    }

    /// Restore a single snapshot back into its workspace folder, capturing a `PreRestore`
    /// snapshot of the current on-disk state first so the restore itself can be undone.
    pub async fn restore_file(
        &self,
        project_id: &ProjectId,
        snapshot_id: &FileSnapshotId,
        actor: Option<CommandActor>,
    ) -> AppHostResult<RestoreOutcome> {
        let project = self.project_service.load_project(project_id).await?;
        let folders = project.folders().to_vec();
        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;

        let history_dir = self.history_dir(project_id);
        let snap_id = snapshot_id.clone();
        let max_file_bytes = self.max_file_bytes.load(Ordering::Relaxed);
        let trash_mover = self
            .trash_mover
            .read()
            .expect("file history trash mover lock poisoned")
            .clone();

        let (outcome, added_bytes) = tokio::task::spawn_blocking(move || {
            restore_snapshot_sync(
                &history_dir,
                &folders,
                &snap_id,
                max_file_bytes,
                actor,
                trash_mover.as_ref(),
            )
        })
        .await
        .map_err(|err| AppHostError::Io {
            path: self.history_dir(project_id),
            message: format!("restore file task panicked: {err}"),
        })??;

        self.record_history_added(project_id, added_bytes);
        Ok(outcome)
    }

    /// Read the per-project `ignore.txt` rules.
    pub async fn get_ignore_rules(&self, project_id: &ProjectId) -> AppHostResult<String> {
        self.project_service.load_project(project_id).await?;
        let history_dir = self.history_dir(project_id);
        tokio::task::spawn_blocking(move || read_ignore_rules_sync(&history_dir))
            .await
            .map_err(|err| AppHostError::Io {
                path: self.history_dir(project_id),
                message: format!("read ignore rules task panicked: {err}"),
            })?
    }

    /// Validate and save the per-project `ignore.txt` rules.
    pub async fn set_ignore_rules(&self, project_id: &ProjectId, rules: &str) -> AppHostResult<()> {
        self.project_service.load_project(project_id).await?;
        let history_dir = self.history_dir(project_id);
        let rules_owned = rules.to_owned();
        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        tokio::task::spawn_blocking(move || write_ignore_rules_sync(&history_dir, &rules_owned))
            .await
            .map_err(|err| AppHostError::Io {
                path: self.history_dir(project_id),
                message: format!("write ignore rules task panicked: {err}"),
            })?
    }

    /// Remove all unprotected history records for `project_id`, compact `index.jsonl`,
    /// collect orphan blobs, and update storage accounting.
    pub async fn clean_project_history(
        &self,
        project_id: &ProjectId,
    ) -> AppHostResult<FileHistoryCleanOutcome> {
        self.project_service.load_project(project_id).await?;
        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let pid = project_id.clone();
        let history_dir = self.history_dir(project_id);

        let outcome =
            tokio::task::spawn_blocking(move || clean_project_history_sync(&pid, &history_dir))
                .await
                .map_err(|err| AppHostError::Io {
                    path: self.history_dir(project_id),
                    message: format!("clean project history task panicked: {err}"),
                })??;

        self.record_history_removed(project_id, outcome.freed_bytes);
        Ok(outcome)
    }

    /// Begin a workspace turn: capture a complete `TurnStart` baseline scan and
    /// persist a `Running` turn record. A failed baseline scan persists a terminal
    /// non-restorable record and returns `Ok` with `baseline_complete == false`.
    pub async fn begin_turn(
        &self,
        project_id: &ProjectId,
        topic_id: Option<String>,
        turn_id: Option<String>,
        actor: Option<CommandActor>,
    ) -> AppHostResult<WorkspaceTurnRecord> {
        self.begin_turn_inner(project_id, topic_id, turn_id, actor, CancelToken::new())
            .await
    }

    /// Like [`Self::begin_turn`], but the baseline scan also observes `cancel`,
    /// so a caller can stop a long baseline scan. A cancelled baseline persists
    /// a non-restorable cancelled start-scan record.
    pub async fn begin_turn_with_cancel(
        &self,
        project_id: &ProjectId,
        topic_id: Option<String>,
        turn_id: Option<String>,
        actor: Option<CommandActor>,
        cancel: CancelToken,
    ) -> AppHostResult<WorkspaceTurnRecord> {
        self.begin_turn_inner(project_id, topic_id, turn_id, actor, cancel)
            .await
    }

    async fn begin_turn_inner(
        &self,
        project_id: &ProjectId,
        topic_id: Option<String>,
        turn_id: Option<String>,
        actor: Option<CommandActor>,
        cancel: CancelToken,
    ) -> AppHostResult<WorkspaceTurnRecord> {
        let supplied_turn_id = turn_id.is_some();
        let turn_id = match turn_id {
            Some(id) => {
                validate_turn_id(&id)?;
                id
            }
            None => generate_turn_id(),
        };

        // Resolved before the project lock: `status()` may run a one-time full
        // calibration scan, which must not block other file-history calls.
        let under_pressure = self.is_turn_under_pressure().await;

        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let project = self.project_service.load_project(project_id).await?;
        let folders = project.folders().to_vec();
        let history_dir = self.history_dir(project_id);
        let max_file_bytes = self.max_file_bytes.load(Ordering::Relaxed);
        let active_ids = self.active_turn_ids(project_id);
        let project_id_owned = project_id.clone();
        let turn_id_for_task = turn_id.clone();
        let cancel_for_task = cancel.clone();

        self.turn_scan_cancels
            .lock()
            .expect("file history turn scan cancels poisoned")
            .insert((project_id.clone(), turn_id.clone()), cancel);

        let join_res = tokio::task::spawn_blocking(move || {
            if active_ids.contains(&turn_id_for_task)
                || read_turn_record_sync(&history_dir, &turn_id_for_task)?.is_some()
            {
                let detail = if supplied_turn_id {
                    format!(
                        "turn `{turn_id_for_task}` already exists in project `{project_id_owned}`"
                    )
                } else {
                    format!(
                        "generated turn id `{turn_id_for_task}` collided in project `{project_id_owned}`; retry"
                    )
                };
                return Err(file_history_caller_error(
                    "TURN_ID_CONFLICT",
                    format!("TURN_ID_CONFLICT: {detail}"),
                ));
            }
            begin_turn_sync(
                &history_dir,
                &project_id_owned,
                topic_id,
                turn_id_for_task,
                actor,
                &folders,
                max_file_bytes,
                under_pressure,
                cancel_for_task,
            )
        })
        .await;

        self.turn_scan_cancels
            .lock()
            .expect("file history turn scan cancels poisoned")
            .remove(&(project_id.clone(), turn_id.clone()));

        let (record, baseline, added_bytes) = join_res.map_err(|err| AppHostError::Io {
            path: self.history_dir(project_id),
            message: format!("begin turn task panicked: {err}"),
        })??;

        self.record_history_added(project_id, added_bytes);
        if let Some(baseline) = baseline {
            self.active_turns
                .write()
                .expect("file history active turns poisoned")
                .insert((project_id.clone(), record.id.clone()), baseline);
        }
        Ok(record)
    }

    /// Finish a workspace turn: run the `TurnEnd` boundary scan, diff against the
    /// captured baseline, persist the terminal record, and drop the active baseline.
    /// Already-terminal turns are returned unchanged for idempotency.
    pub async fn finish_turn(
        &self,
        project_id: &ProjectId,
        turn_id: &str,
        outcome: TurnOutcome,
    ) -> AppHostResult<WorkspaceTurnRecord> {
        if outcome == TurnOutcome::Running {
            return Err(file_history_caller_error(
                "INVALID_TURN_OUTCOME",
                "finish_turn requires a terminal outcome",
            ));
        }

        // Resolved before the project lock: `status()` may run a one-time full
        // calibration scan, which must not block other file-history calls.
        let under_pressure = self.is_turn_under_pressure().await;

        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let current_folders = self
            .project_service
            .load_project(project_id)
            .await
            .ok()
            .map(|project| project.folders().to_vec());
        let baseline = self
            .active_turns
            .read()
            .expect("file history active turns poisoned")
            .get(&(project_id.clone(), turn_id.to_owned()))
            .cloned();
        let history_dir = self.history_dir(project_id);
        let max_file_bytes = self.max_file_bytes.load(Ordering::Relaxed);
        let turn_id_owned = turn_id.to_owned();
        let cancel = CancelToken::new();
        self.turn_scan_cancels
            .lock()
            .expect("file history turn scan cancels poisoned")
            .insert((project_id.clone(), turn_id_owned.clone()), cancel.clone());

        let join_res = tokio::task::spawn_blocking(move || {
            finish_turn_sync(
                &history_dir,
                &turn_id_owned,
                outcome,
                current_folders.as_deref(),
                baseline,
                max_file_bytes,
                under_pressure,
                cancel,
            )
        })
        .await;

        // Always drop the scan token and the in-memory baseline after the spawn
        // result, even when `finish_turn_sync` fails or the turn is missing, so
        // `list_turns` immediately normalizes a persisted `Running` record.
        self.turn_scan_cancels
            .lock()
            .expect("file history turn scan cancels poisoned")
            .remove(&(project_id.clone(), turn_id.to_owned()));
        self.active_turns
            .write()
            .expect("file history active turns poisoned")
            .remove(&(project_id.clone(), turn_id.to_owned()));

        let (record, added_bytes) = join_res.map_err(|err| AppHostError::Io {
            path: self.history_dir(project_id),
            message: format!("finish turn task panicked: {err}"),
        })??;

        self.record_history_added(project_id, added_bytes);
        Ok(record)
    }

    /// List persisted turn records newest-first, normalizing stale `Running` records
    /// (no in-memory active turn) to `Interrupted`.
    pub async fn list_turns(
        &self,
        project_id: &ProjectId,
        limit: Option<usize>,
    ) -> AppHostResult<Vec<WorkspaceTurnRecord>> {
        self.project_service.load_project(project_id).await?;
        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let active_ids = self.active_turn_ids(project_id);
        let history_dir = self.history_dir(project_id);

        tokio::task::spawn_blocking(move || {
            let mut records = read_turn_records_sync(&history_dir)?;
            for record in &mut records {
                normalize_running(record, &active_ids);
            }
            let mut indexed: Vec<(usize, WorkspaceTurnRecord)> =
                records.into_iter().enumerate().collect();
            indexed.sort_by(|(index_a, a), (index_b, b)| {
                compare_timestamps(&b.started_at, &a.started_at).then_with(|| index_b.cmp(index_a))
            });
            let mut out: Vec<WorkspaceTurnRecord> =
                indexed.into_iter().map(|(_, record)| record).collect();
            if let Some(limit) = limit {
                out.truncate(limit);
            }
            Ok(out)
        })
        .await
        .map_err(|err| AppHostError::Io {
            path: self.history_dir(project_id),
            message: format!("list turns task panicked: {err}"),
        })?
    }

    /// Fetch one persisted turn record, normalizing stale `Running` records.
    pub async fn get_turn(
        &self,
        project_id: &ProjectId,
        turn_id: &str,
    ) -> AppHostResult<Option<WorkspaceTurnRecord>> {
        self.project_service.load_project(project_id).await?;
        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let active_ids = self.active_turn_ids(project_id);
        let history_dir = self.history_dir(project_id);
        let turn_id = turn_id.to_owned();

        tokio::task::spawn_blocking(move || {
            let mut record = read_turn_record_sync(&history_dir, &turn_id)?;
            if let Some(record) = record.as_mut() {
                normalize_running(record, &active_ids);
            }
            Ok(record)
        })
        .await
        .map_err(|err| AppHostError::Io {
            path: self.history_dir(project_id),
            message: format!("get turn task panicked: {err}"),
        })?
    }

    /// Preview a whole-turn rollback without mutating the workspace, storing a
    /// short-lived plan that [`Self::apply_turn_rollback`] validates.
    pub async fn prepare_turn_rollback(
        &self,
        project_id: &ProjectId,
        turn_id: &str,
    ) -> AppHostResult<TurnRollbackPreview> {
        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let project = self.project_service.load_project(project_id).await?;
        let folders = project.folders().to_vec();
        let history_dir = self.history_dir(project_id);
        let max_file_bytes = self.max_file_bytes.load(Ordering::Relaxed);
        let plan_ttl = *self
            .rollback_plan_ttl
            .read()
            .expect("file history rollback plan ttl lock poisoned");
        let active_ids = self.active_turn_ids(project_id);
        let project_id_owned = project_id.clone();
        let turn_id_owned = turn_id.to_owned();

        let (preview, plan) = tokio::task::spawn_blocking(move || {
            prepare_turn_rollback_sync(
                &history_dir,
                &project_id_owned,
                &turn_id_owned,
                &folders,
                max_file_bytes,
                plan_ttl,
                &active_ids,
            )
        })
        .await
        .map_err(|err| AppHostError::Io {
            path: self.history_dir(project_id),
            message: format!("prepare turn rollback task panicked: {err}"),
        })??;

        self.rollback_plans
            .lock()
            .expect("file history rollback plans poisoned")
            .insert(plan.plan_id.clone(), plan);
        Ok(preview)
    }

    /// Apply a prepared whole-turn rollback. Human-only: not exposed through the
    /// operation service. Single-use on success.
    pub async fn apply_turn_rollback(
        &self,
        project_id: &ProjectId,
        turn_id: &str,
        plan_id: &str,
        confirm_conflicts: bool,
        actor: Option<CommandActor>,
    ) -> AppHostResult<TurnRollbackOutcome> {
        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let plan = {
            let plans = self
                .rollback_plans
                .lock()
                .expect("file history rollback plans poisoned");
            match plans.get(plan_id) {
                Some(plan) if &plan.project_id == project_id && plan.turn_id == turn_id => {
                    plan.clone()
                }
                _ => {
                    return Err(file_history_caller_error(
                        "TURN_PLAN_INVALID",
                        format!(
                            "TURN_PLAN_INVALID: rollback plan `{plan_id}` is not valid for turn `{turn_id}`"
                        ),
                    ));
                }
            }
        };
        if Instant::now() >= plan.expires_at {
            self.rollback_plans
                .lock()
                .expect("file history rollback plans poisoned")
                .remove(plan_id);
            return Err(file_history_caller_error(
                "TURN_PLAN_EXPIRED",
                format!(
                    "TURN_PLAN_EXPIRED: rollback plan `{plan_id}` has expired; prepare a new preview"
                ),
            ));
        }

        let project = match self.project_service.load_project(project_id).await {
            Ok(project) => project,
            Err(err) => {
                return Err(file_history_caller_error(
                    "TURN_ROLLBACK_BLOCKED",
                    format!("TURN_ROLLBACK_BLOCKED: project `{project_id}` is unavailable: {err}"),
                ));
            }
        };
        let folders = project.folders().to_vec();
        let history_dir = self.history_dir(project_id);
        let max_file_bytes = self.max_file_bytes.load(Ordering::Relaxed);
        let trash_mover = self
            .trash_mover
            .read()
            .expect("file history trash mover lock poisoned")
            .clone();
        let active_ids = self.active_turn_ids(project_id);
        let turn_id_owned = turn_id.to_owned();

        let (outcome, added_bytes) = tokio::task::spawn_blocking(move || {
            apply_turn_rollback_sync(
                &history_dir,
                &turn_id_owned,
                &plan,
                confirm_conflicts,
                actor,
                &folders,
                max_file_bytes,
                trash_mover.as_ref(),
                &active_ids,
            )
        })
        .await
        .map_err(|err| AppHostError::Io {
            path: self.history_dir(project_id),
            message: format!("apply turn rollback task panicked: {err}"),
        })??;

        self.record_history_added(project_id, added_bytes);
        self.rollback_plans
            .lock()
            .expect("file history rollback plans poisoned")
            .remove(plan_id);
        Ok(outcome)
    }

    /// Write a text file on behalf of an ACP client, capturing prior content as an
    /// `AcpWrite` snapshot before the atomic write.
    pub async fn acp_write_text_file(
        &self,
        project_id: &ProjectId,
        folder_id: &WorkspaceFolderId,
        rel_path: &str,
        content: &str,
        turn_id: Option<String>,
        actor: Option<CommandActor>,
    ) -> AppHostResult<AcpWriteOutcome> {
        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let project = self.project_service.load_project(project_id).await?;
        let folder = project
            .folders()
            .iter()
            .find(|folder| folder.id() == folder_id)
            .cloned()
            .ok_or_else(|| {
                file_history_caller_error(
                    "UNKNOWN_FOLDER",
                    format!("unknown workspace folder `{folder_id}` in project `{project_id}`"),
                )
            })?;
        let history_dir = self.history_dir(project_id);
        let max_file_bytes = self.max_file_bytes.load(Ordering::Relaxed);
        let rel_path = rel_path.to_owned();
        let content = content.to_owned();

        let (outcome, added_bytes) = tokio::task::spawn_blocking(move || {
            acp_write_text_file_sync(
                &history_dir,
                &folder,
                &rel_path,
                &content,
                turn_id,
                actor,
                max_file_bytes,
            )
        })
        .await
        .map_err(|err| AppHostError::Io {
            path: self.history_dir(project_id),
            message: format!("acp write task panicked: {err}"),
        })??;

        self.record_history_added(project_id, added_bytes);
        Ok(outcome)
    }

    /// List distinct `(folder, rel_path)` history summaries sorted by path.
    pub async fn list_files(
        &self,
        project_id: &ProjectId,
        folder_id: Option<&WorkspaceFolderId>,
    ) -> AppHostResult<Vec<FileHistoryFileSummary>> {
        self.project_service.load_project(project_id).await?;
        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let history_dir = self.history_dir(project_id);
        let folder_filter = folder_id.cloned();

        tokio::task::spawn_blocking(move || list_files_sync(&history_dir, folder_filter.as_ref()))
            .await
            .map_err(|err| AppHostError::Io {
                path: self.history_dir(project_id),
                message: format!("list files task panicked: {err}"),
            })?
    }

    /// View one snapshot with optional current-file text and line diff.
    pub async fn snapshot_view(
        &self,
        project_id: &ProjectId,
        snapshot_id: &FileSnapshotId,
        max_text_bytes: usize,
    ) -> AppHostResult<SnapshotView> {
        let project = self.project_service.load_project(project_id).await?;
        let folders = project.folders().to_vec();
        let lock = self.project_lock(project_id);
        let _guard = lock.lock().await;
        let history_dir = self.history_dir(project_id);
        let max_file_bytes = self.max_file_bytes.load(Ordering::Relaxed);
        let snapshot_id = snapshot_id.clone();

        tokio::task::spawn_blocking(move || {
            snapshot_view_sync(
                &history_dir,
                &folders,
                &snapshot_id,
                max_text_bytes,
                max_file_bytes,
            )
        })
        .await
        .map_err(|err| AppHostError::Io {
            path: self.history_dir(project_id),
            message: format!("snapshot view task panicked: {err}"),
        })?
    }
}
