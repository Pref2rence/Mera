//! Persisted workspace turn records: boundary scans, baseline capture, diffing,
//! and append-only persistence in `history/turns.jsonl`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use mera_core::command::CommandActor;
use mera_core::model::{FileSnapshotId, ProjectId, WorkspaceFolderId};
use mera_core::project::WorkspaceFolder;
use mera_core::task::CancelToken;
use serde::{Deserialize, Serialize};

use super::scanner::scan_project_detailed_sync;
use super::store::{read_index_records_sync, terminate_partial_line_sync};
use super::types::{
    FileEntryKind, FileSnapshotRecord, ScanOptions, SnapshotSource, file_history_caller_error,
    file_history_internal_error,
};
use crate::AppHostResult;

/// Lifecycle outcome of a workspace turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Running,
    Completed,
    Cancelled,
    Failed,
    Interrupted,
}

impl TurnOutcome {
    #[must_use]
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// Completeness of a scan taken at a turn boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnScanState {
    NotRun,
    Complete,
    Cancelled,
    Failed,
}

/// How one workspace path changed over a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnChangeKind {
    Modified,
    Added,
    Deleted,
    TypeChanged,
}

/// Recorded state of one filesystem entry at a turn boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEntryState {
    pub kind: FileEntryKind,
    pub hash: Option<String>,
    pub size: u64,
    pub symlink_target: Option<String>,
    pub oversized: bool,
}

impl TurnEntryState {}

/// One path changed during a turn with before/after states and snapshot ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnFileChange {
    pub folder_id: WorkspaceFolderId,
    pub rel_path: String,
    pub change: TurnChangeKind,
    pub before: Option<TurnEntryState>,
    pub after: Option<TurnEntryState>,
    pub before_snapshot_id: Option<FileSnapshotId>,
    pub after_snapshot_id: Option<FileSnapshotId>,
}

/// Identity of one workspace folder captured at turn start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnFolderRef {
    pub id: WorkspaceFolderId,
    pub path: String,
}

/// A workspace directory that was removed or created during a turn.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TurnDirRef {
    pub folder_id: WorkspaceFolderId,
    pub rel_path: String,
}

/// Persisted record of one agent/human turn boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceTurnRecord {
    pub id: String,
    pub project_id: ProjectId,
    pub topic_id: Option<String>,
    pub actor: Option<CommandActor>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub outcome: TurnOutcome,
    pub start_scan: TurnScanState,
    pub end_scan: TurnScanState,
    pub baseline_complete: bool,
    pub end_complete: bool,
    pub folders: Vec<TurnFolderRef>,
    pub changes: Vec<TurnFileChange>,
    pub removed_dirs: Vec<TurnDirRef>,
    pub created_dirs: Vec<TurnDirRef>,
    pub rolled_back_at: Option<String>,
    pub note: Option<String>,
}

impl WorkspaceTurnRecord {
    /// Whether the whole turn can be rolled back now: terminal non-interrupted outcome
    /// with complete baseline and end scans, not already rolled back.
    #[must_use]
    pub fn restorable_now(&self) -> bool {
        self.rolled_back_at.is_none()
            && self.outcome.is_terminal()
            && !matches!(self.outcome, TurnOutcome::Interrupted)
            && self.baseline_complete
            && self.end_complete
    }

    /// The primary reason the turn is not restorable, as a stable blocker code.
    #[must_use]
    pub fn incomplete_reason(&self) -> Option<String> {
        if self.restorable_now() {
            return None;
        }
        self.blocker_codes().into_iter().next()
    }

    #[must_use]
    pub(crate) fn blocker_codes(&self) -> Vec<String> {
        let mut codes = Vec::new();
        match self.outcome {
            TurnOutcome::Running => codes.push("TURN_INCOMPLETE".to_owned()),
            TurnOutcome::Interrupted => codes.push("TURN_INTERRUPTED".to_owned()),
            TurnOutcome::Completed | TurnOutcome::Cancelled | TurnOutcome::Failed => {}
        }
        if !self.baseline_complete {
            codes.push(match self.start_scan {
                TurnScanState::Cancelled => "BASELINE_SCAN_CANCELLED".to_owned(),
                _ => "BASELINE_SCAN_FAILED".to_owned(),
            });
        }
        if !self.end_complete && !matches!(self.outcome, TurnOutcome::Running) {
            codes.push(match self.end_scan {
                TurnScanState::Cancelled => "END_SCAN_CANCELLED".to_owned(),
                _ => "END_SCAN_FAILED".to_owned(),
            });
        }
        if self.rolled_back_at.is_some() {
            codes.push("TURN_ALREADY_ROLLED_BACK".to_owned());
        }
        codes
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum TurnLine {
    TurnRecord(Box<WorkspaceTurnRecord>),
}

/// In-memory baseline captured at turn start for one workspace folder.
#[derive(Debug, Clone)]
pub(crate) struct ActiveFolderBaseline {
    pub folder_id: WorkspaceFolderId,
    pub entries: BTreeMap<String, TurnEntryState>,
    pub dirs: BTreeSet<String>,
}

/// In-memory baseline for a turn that has begun but not finished.
#[derive(Debug, Clone, Default)]
pub(crate) struct ActiveTurn {
    pub folders: Vec<ActiveFolderBaseline>,
}

pub(crate) fn compare_timestamps(a: &str, b: &str) -> std::cmp::Ordering {
    match (a.parse::<jiff::Timestamp>(), b.parse::<jiff::Timestamp>()) {
        (Ok(ta), Ok(tb)) => ta.cmp(&tb),
        _ => a.cmp(b),
    }
}

pub(crate) fn turns_path(history_dir: &Path) -> std::path::PathBuf {
    history_dir.join("turns.jsonl")
}

pub(crate) fn generate_turn_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = jiff::Timestamp::now().as_nanosecond();
    format!("turn-{nanos:x}-{nonce:x}")
}

pub(crate) fn append_turn_record_sync(
    history_dir: &Path,
    record: &WorkspaceTurnRecord,
) -> AppHostResult<()> {
    let path = turns_path(history_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| crate::AppHostError::Io {
            path: parent.to_path_buf(),
            message: err.to_string(),
        })?;
    }

    let mut payload = serde_json::to_string(&TurnLine::TurnRecord(Box::new(record.clone())))
        .map_err(|err| {
            file_history_internal_error(
                "SERIALIZATION",
                format!("failed to encode turn record: {err}"),
            )
        })?;
    payload.push('\n');

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)
        .map_err(|err| crate::AppHostError::Io {
            path: path.clone(),
            message: err.to_string(),
        })?;
    terminate_partial_line_sync(&mut file, &path)?;
    file.write_all(payload.as_bytes())
        .map_err(|err| crate::AppHostError::Io {
            path: path.clone(),
            message: err.to_string(),
        })?;
    file.flush().map_err(|err| crate::AppHostError::Io {
        path,
        message: err.to_string(),
    })?;
    Ok(())
}

/// Read `turns.jsonl` and return the latest record per turn id in first-insertion
/// order. Torn trailing lines and unparseable lines are ignored.
pub(crate) fn read_turn_records_sync(
    history_dir: &Path,
) -> AppHostResult<Vec<WorkspaceTurnRecord>> {
    let path = turns_path(history_dir);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = std::fs::read_to_string(&path).map_err(|err| crate::AppHostError::Io {
        path: path.clone(),
        message: err.to_string(),
    })?;
    let completed = match content.rfind('\n') {
        Some(last_nl) => &content[..=last_nl],
        None => "",
    };

    let mut order: Vec<String> = Vec::new();
    let mut latest: HashMap<String, WorkspaceTurnRecord> = HashMap::new();
    for line in completed.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<TurnLine>(trimmed) else {
            continue;
        };
        match entry {
            TurnLine::TurnRecord(record) => {
                let record = *record;
                if !latest.contains_key(&record.id) {
                    order.push(record.id.clone());
                }
                latest.insert(record.id.clone(), record);
            }
        }
    }

    Ok(order
        .into_iter()
        .filter_map(|id| latest.remove(&id))
        .collect())
}

pub(crate) fn read_turn_record_sync(
    history_dir: &Path,
    turn_id: &str,
) -> AppHostResult<Option<WorkspaceTurnRecord>> {
    Ok(read_turn_records_sync(history_dir)?
        .into_iter()
        .find(|record| record.id == turn_id))
}

/// Normalize a persisted `Running` record to `Interrupted` when no in-memory
/// active turn exists for it (service restart or crash).
pub(crate) fn normalize_running(
    record: &mut WorkspaceTurnRecord,
    active_turn_ids: &HashSet<String>,
) {
    if record.outcome == TurnOutcome::Running && !active_turn_ids.contains(&record.id) {
        record.outcome = TurnOutcome::Interrupted;
    }
}

pub(crate) fn validate_turn_id(turn_id: &str) -> AppHostResult<()> {
    if turn_id.is_empty() {
        return Err(file_history_caller_error(
            "INVALID_TURN_ID",
            "turn id must not be empty",
        ));
    }
    Ok(())
}

fn new_turn_record(
    project_id: &ProjectId,
    topic_id: Option<String>,
    actor: Option<CommandActor>,
    turn_id: String,
    started_at: String,
    folders: &[WorkspaceFolder],
) -> WorkspaceTurnRecord {
    WorkspaceTurnRecord {
        id: turn_id,
        project_id: project_id.clone(),
        topic_id,
        actor,
        started_at,
        finished_at: None,
        outcome: TurnOutcome::Running,
        start_scan: TurnScanState::NotRun,
        end_scan: TurnScanState::NotRun,
        baseline_complete: false,
        end_complete: false,
        folders: folders
            .iter()
            .map(|folder| TurnFolderRef {
                id: folder.id().clone(),
                path: folder.path().to_owned(),
            })
            .collect(),
        changes: Vec::new(),
        removed_dirs: Vec::new(),
        created_dirs: Vec::new(),
        rolled_back_at: None,
        note: None,
    }
}

fn persist_failed_begin(
    history_dir: &Path,
    record: &mut WorkspaceTurnRecord,
    start_scan: TurnScanState,
    note: String,
) -> AppHostResult<()> {
    record.outcome = TurnOutcome::Failed;
    record.start_scan = start_scan;
    record.end_scan = TurnScanState::NotRun;
    record.baseline_complete = false;
    record.end_complete = false;
    record.finished_at = Some(jiff::Timestamp::now().to_string());
    record.note = Some(note);
    append_turn_record_sync(history_dir, record)
}

/// Run a complete `TurnStart` boundary scan and persist the turn baseline.
#[allow(clippy::too_many_arguments)]
pub(crate) fn begin_turn_sync(
    history_dir: &Path,
    project_id: &ProjectId,
    topic_id: Option<String>,
    turn_id: String,
    actor: Option<CommandActor>,
    folders: &[WorkspaceFolder],
    max_file_bytes: u64,
    under_pressure: bool,
    cancel: CancelToken,
) -> AppHostResult<(WorkspaceTurnRecord, Option<ActiveTurn>, u64)> {
    let started_at = jiff::Timestamp::now().to_string();
    let mut record = new_turn_record(
        project_id,
        topic_id,
        actor.clone(),
        turn_id.clone(),
        started_at,
        folders,
    );

    if folders.is_empty() {
        record.start_scan = TurnScanState::Complete;
        record.baseline_complete = true;
        append_turn_record_sync(history_dir, &record)?;
        return Ok((record, Some(ActiveTurn::default()), 0));
    }

    let options = ScanOptions {
        source: SnapshotSource::TurnStart,
        turn_id: Some(turn_id),
        actor,
        note: None,
        pinned: false,
        cancel,
    };
    let scan = match scan_project_detailed_sync(
        history_dir,
        folders,
        max_file_bytes,
        under_pressure,
        &options,
        None,
        true,
    ) {
        Ok(scan) => scan,
        Err(err) => {
            persist_failed_begin(
                history_dir,
                &mut record,
                TurnScanState::Failed,
                format!("start scan failed: {err}"),
            )?;
            return Ok((record, None, 0));
        }
    };
    let added_bytes = scan.summary.added_blob_bytes;

    if scan.summary.cancelled {
        persist_failed_begin(
            history_dir,
            &mut record,
            TurnScanState::Cancelled,
            "start scan was cancelled".to_owned(),
        )?;
        return Ok((record, None, added_bytes));
    }

    if !scan.missing_folders.is_empty() {
        let missing: Vec<String> = scan
            .missing_folders
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect();
        persist_failed_begin(
            history_dir,
            &mut record,
            TurnScanState::Failed,
            format!(
                "workspace folder root is missing or not a directory: {}",
                missing.join(", ")
            ),
        )?;
        return Ok((record, None, added_bytes));
    }

    let mut baseline_folders = Vec::with_capacity(folders.len());
    for folder in folders {
        let state = scan.states.get(folder.id()).cloned().unwrap_or_default();
        baseline_folders.push(ActiveFolderBaseline {
            folder_id: folder.id().clone(),
            entries: state.entries,
            dirs: state.dirs,
        });
    }

    record.start_scan = TurnScanState::Complete;
    record.baseline_complete = true;
    append_turn_record_sync(history_dir, &record)?;
    Ok((
        record,
        Some(ActiveTurn {
            folders: baseline_folders,
        }),
        added_bytes,
    ))
}

fn finalize_incomplete(
    history_dir: &Path,
    record: &mut WorkspaceTurnRecord,
    outcome: TurnOutcome,
    end_scan: TurnScanState,
    note: String,
) -> AppHostResult<()> {
    record.outcome = outcome;
    record.end_scan = end_scan;
    record.end_complete = false;
    record.finished_at = Some(jiff::Timestamp::now().to_string());
    record.changes.clear();
    record.removed_dirs.clear();
    record.created_dirs.clear();
    record.note = Some(note);
    append_turn_record_sync(history_dir, record)
}

fn classify_change(
    before: Option<&TurnEntryState>,
    after: Option<&TurnEntryState>,
) -> Option<(
    TurnChangeKind,
    Option<TurnEntryState>,
    Option<TurnEntryState>,
)> {
    match (before, after) {
        (None, None) => None,
        (None, Some(after)) => Some((TurnChangeKind::Added, None, Some(after.clone()))),
        (Some(before), None) => Some((TurnChangeKind::Deleted, Some(before.clone()), None)),
        (Some(before), Some(after)) => {
            if before.kind != after.kind {
                return Some((
                    TurnChangeKind::TypeChanged,
                    Some(before.clone()),
                    Some(after.clone()),
                ));
            }
            let same = match before.kind {
                FileEntryKind::File => {
                    before.oversized == after.oversized
                        && before.size == after.size
                        && (before.oversized || before.hash == after.hash)
                }
                FileEntryKind::Symlink => before.symlink_target == after.symlink_target,
                FileEntryKind::Deleted => true,
            };
            if same {
                None
            } else {
                Some((
                    TurnChangeKind::Modified,
                    Some(before.clone()),
                    Some(after.clone()),
                ))
            }
        }
    }
}

fn entry_matches_record(state: &TurnEntryState, record: &FileSnapshotRecord) -> bool {
    record.kind == state.kind
        && record.hash == state.hash
        && record.size == state.size
        && record.oversized == state.oversized
        && record.symlink_target == state.symlink_target
}

fn resolve_before_snapshot_id(
    records: &[FileSnapshotRecord],
    turn_id: &str,
    change: &TurnFileChange,
) -> Option<FileSnapshotId> {
    let before = change.before.as_ref()?;
    let matches = |record: &FileSnapshotRecord| {
        record.folder_id == change.folder_id
            && record.rel_path == change.rel_path
            && entry_matches_record(before, record)
    };
    if let Some(record) = records.iter().rev().find(|record| {
        record.source == SnapshotSource::TurnStart
            && record.turn_id.as_deref() == Some(turn_id)
            && matches(record)
    }) {
        return Some(record.id.clone());
    }
    records
        .iter()
        .rev()
        .find(|record| record.source == SnapshotSource::TurnStart && matches(record))
        .map(|record| record.id.clone())
}

fn resolve_after_snapshot_id(
    records: &[FileSnapshotRecord],
    turn_id: &str,
    change: &TurnFileChange,
) -> Option<FileSnapshotId> {
    let after = change.after.as_ref()?;
    let matches = |record: &FileSnapshotRecord| {
        record.folder_id == change.folder_id
            && record.rel_path == change.rel_path
            && entry_matches_record(after, record)
    };
    if let Some(record) = records.iter().rev().find(|record| {
        record.source == SnapshotSource::TurnEnd
            && record.turn_id.as_deref() == Some(turn_id)
            && matches(record)
    }) {
        return Some(record.id.clone());
    }
    records
        .iter()
        .rev()
        .find(|record| {
            matches!(
                record.source,
                SnapshotSource::TurnEnd | SnapshotSource::TurnStart
            ) && matches(record)
        })
        .map(|record| record.id.clone())
}

/// Diff the in-memory baseline against the end boundary scan state.
fn diff_against_baseline(
    folders: &[WorkspaceFolder],
    baseline: &ActiveTurn,
    end_states: &BTreeMap<WorkspaceFolderId, super::scanner::ScannedFolderState>,
) -> (Vec<TurnFileChange>, Vec<TurnDirRef>, Vec<TurnDirRef>) {
    let baseline_by_folder: BTreeMap<&WorkspaceFolderId, &ActiveFolderBaseline> = baseline
        .folders
        .iter()
        .map(|folder| (&folder.folder_id, folder))
        .collect();
    let empty_dirs: BTreeSet<String> = BTreeSet::new();
    let empty_entries: BTreeMap<String, TurnEntryState> = BTreeMap::new();

    let mut changes: Vec<TurnFileChange> = Vec::new();
    let mut removed_dirs: Vec<TurnDirRef> = Vec::new();
    let mut created_dirs: Vec<TurnDirRef> = Vec::new();

    for folder in folders {
        let baseline_folder = baseline_by_folder.get(folder.id());
        let before_entries = baseline_folder.map_or(&empty_entries, |folder| &folder.entries);
        let before_dirs = baseline_folder.map_or(&empty_dirs, |folder| &folder.dirs);
        let end_state = end_states.get(folder.id());

        let mut paths: BTreeSet<&String> = BTreeSet::new();
        paths.extend(before_entries.keys());
        if let Some(end_state) = end_state {
            paths.extend(end_state.entries.keys());
        }
        for rel_path in paths {
            let before = before_entries.get(rel_path);
            let after = end_state.and_then(|state| state.entries.get(rel_path));
            if let Some((kind, before_state, after_state)) = classify_change(before, after) {
                changes.push(TurnFileChange {
                    folder_id: folder.id().clone(),
                    rel_path: rel_path.clone(),
                    change: kind,
                    before: before_state,
                    after: after_state,
                    before_snapshot_id: None,
                    after_snapshot_id: None,
                });
            }
        }

        if let Some(end_state) = end_state {
            for dir in before_dirs.difference(&end_state.dirs) {
                removed_dirs.push(TurnDirRef {
                    folder_id: folder.id().clone(),
                    rel_path: dir.clone(),
                });
            }
            for dir in end_state.dirs.difference(before_dirs) {
                created_dirs.push(TurnDirRef {
                    folder_id: folder.id().clone(),
                    rel_path: dir.clone(),
                });
            }
        }
    }

    (changes, removed_dirs, created_dirs)
}

/// Run the `TurnEnd` boundary scan, diff against the captured baseline, and persist
/// the terminal turn record.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_turn_sync(
    history_dir: &Path,
    turn_id: &str,
    outcome: TurnOutcome,
    current_folders: Option<&[WorkspaceFolder]>,
    baseline: Option<ActiveTurn>,
    max_file_bytes: u64,
    under_pressure: bool,
    cancel: CancelToken,
) -> AppHostResult<(WorkspaceTurnRecord, u64)> {
    let mut record = read_turn_record_sync(history_dir, turn_id)?.ok_or_else(|| {
        file_history_caller_error(
            "TURN_NOT_FOUND",
            format!("TURN_NOT_FOUND: unknown turn `{turn_id}`"),
        )
    })?;
    if record.outcome.is_terminal() {
        return Ok((record, 0));
    }

    let Some(baseline) = baseline else {
        finalize_incomplete(
            history_dir,
            &mut record,
            TurnOutcome::Interrupted,
            TurnScanState::Failed,
            "turn ended without an active baseline (service restarted or crashed)".to_owned(),
        )?;
        return Ok((record, 0));
    };

    let Some(folders) = current_folders else {
        finalize_incomplete(
            history_dir,
            &mut record,
            outcome,
            TurnScanState::Failed,
            "project is no longer available".to_owned(),
        )?;
        return Ok((record, 0));
    };

    let recorded_folders: BTreeSet<(String, String)> = record
        .folders
        .iter()
        .map(|folder| (folder.id.as_str().to_owned(), folder.path.clone()))
        .collect();
    let current_folder_refs: BTreeSet<(String, String)> = folders
        .iter()
        .map(|folder| (folder.id().as_str().to_owned(), folder.path().to_owned()))
        .collect();
    if recorded_folders != current_folder_refs {
        finalize_incomplete(
            history_dir,
            &mut record,
            outcome,
            TurnScanState::Failed,
            "workspace folders changed during the turn".to_owned(),
        )?;
        return Ok((record, 0));
    }

    let options = ScanOptions {
        source: SnapshotSource::TurnEnd,
        turn_id: Some(record.id.clone()),
        actor: record.actor.clone(),
        note: None,
        pinned: false,
        cancel,
    };
    let scan = match scan_project_detailed_sync(
        history_dir,
        folders,
        max_file_bytes,
        under_pressure,
        &options,
        None,
        true,
    ) {
        Ok(scan) => scan,
        Err(err) => {
            finalize_incomplete(
                history_dir,
                &mut record,
                outcome,
                TurnScanState::Failed,
                format!("end scan failed: {err}"),
            )?;
            return Ok((record, 0));
        }
    };
    let added_bytes = scan.summary.added_blob_bytes;

    if scan.summary.cancelled {
        finalize_incomplete(
            history_dir,
            &mut record,
            outcome,
            TurnScanState::Cancelled,
            "end scan was cancelled".to_owned(),
        )?;
        return Ok((record, added_bytes));
    }

    if !scan.missing_folders.is_empty() {
        let missing: Vec<String> = scan
            .missing_folders
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect();
        finalize_incomplete(
            history_dir,
            &mut record,
            outcome,
            TurnScanState::Failed,
            format!(
                "workspace folder root is missing or not a directory: {}",
                missing.join(", ")
            ),
        )?;
        return Ok((record, added_bytes));
    }

    let (mut changes, removed_dirs, created_dirs) =
        diff_against_baseline(folders, &baseline, &scan.states);
    if !changes.is_empty() {
        let index_records = read_index_records_sync(history_dir)?;
        for change in &mut changes {
            change.before_snapshot_id =
                resolve_before_snapshot_id(&index_records, &record.id, change);
            change.after_snapshot_id = if under_pressure {
                None
            } else {
                resolve_after_snapshot_id(&index_records, &record.id, change)
            };
        }
    }

    record.outcome = outcome;
    record.finished_at = Some(jiff::Timestamp::now().to_string());
    record.end_scan = TurnScanState::Complete;
    record.end_complete = true;
    record.changes = changes;
    record.removed_dirs = removed_dirs;
    record.created_dirs = created_dirs;
    append_turn_record_sync(history_dir, &record)?;
    Ok((record, added_bytes))
}
