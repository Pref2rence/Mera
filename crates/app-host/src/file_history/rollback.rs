//! Whole-turn rollback: preview analysis, conflict detection, plan handling, and
//! safe workspace mutation for human-initiated turn rollback.
//!
//! PreRestore snapshots cover every changed file and symlink path. Directory-only
//! mutations have no snapshot kind: a removed directory's pre-state is recorded
//! in the turn record's `removed_dirs` list and reversed by recreating it, and a
//! created directory is pruned when empty.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mera_core::command::CommandActor;
use mera_core::model::{FileSnapshotId, ProjectId, WorkspaceFolderId};
use mera_core::project::WorkspaceFolder;
use serde::{Deserialize, Serialize};

use super::restore::{
    atomic_restore_blob_to_workspace, capture_pre_restore_record, create_symlink_sync,
    restore_snapshot_sync,
};
use super::scanner::{ensure_directory_sync, ensure_parent_dirs_sync, verify_mutation_path_sync};
use super::store::{
    append_index_lines_sync, blob_path, read_scan_state_sync, stream_hash_and_size_sync,
    write_scan_state_sync,
};
use super::turn::{
    TurnDirRef, TurnEntryState, WorkspaceTurnRecord, append_turn_record_sync, normalize_running,
    read_turn_record_sync,
};
use super::types::{
    CachedFileState, FileEntryKind, FileSnapshotRecord, IndexLine, ScanStateDoc, TrashMover,
    file_history_caller_error, file_history_internal_error, metadata_mtime, normalize_rel_path,
    verified_workspace_folder_root,
};
use crate::{AppHostError, AppHostResult};

/// Default lifetime of a prepared rollback plan (5 minutes).
pub(crate) const DEFAULT_ROLLBACK_PLAN_TTL: Duration = Duration::from_secs(300);

/// Action that rolling back one change performs on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnRollbackAction {
    RestoreFile,
    RestoreSymlink,
    RemoveAdded,
}

/// Conflict between the state expected after the turn and the current disk state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnConflict {
    pub folder_id: WorkspaceFolderId,
    pub rel_path: String,
    pub reason: String,
    pub expected_after: Option<TurnEntryState>,
    pub current: Option<TurnEntryState>,
}

/// One planned rollback change with its baseline snapshot reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRollbackChange {
    pub folder_id: WorkspaceFolderId,
    pub rel_path: String,
    pub action: TurnRollbackAction,
    pub before: Option<TurnEntryState>,
    pub after: Option<TurnEntryState>,
    pub conflict: Option<TurnConflict>,
    pub before_snapshot_id: Option<FileSnapshotId>,
}

/// Preview of a whole-turn rollback, including blockers and conflicts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRollbackPreview {
    pub turn_id: String,
    pub project_id: ProjectId,
    pub plan_id: String,
    pub expires_at: String,
    pub restorable: bool,
    pub blockers: Vec<String>,
    pub conflicts: Vec<TurnConflict>,
    pub changes: Vec<TurnRollbackChange>,
    pub created_dirs: Vec<TurnDirRef>,
    pub removed_dirs: Vec<TurnDirRef>,
}

/// Path touched by a rollback.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TurnRollbackPath {
    pub folder_id: WorkspaceFolderId,
    pub rel_path: String,
}

/// Result of an applied whole-turn rollback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRollbackOutcome {
    pub turn_id: String,
    pub plan_id: String,
    pub restored: Vec<TurnRollbackPath>,
    pub trashed: Vec<TurnRollbackPath>,
    pub pre_restore_snapshot_ids: Vec<FileSnapshotId>,
    pub rolled_back_at: String,
}

/// Pending rollback plan held in service memory until applied or expired.
#[derive(Debug, Clone)]
pub(crate) struct RollbackPlan {
    pub plan_id: String,
    pub project_id: ProjectId,
    pub turn_id: String,
    pub expires_at: Instant,
    pub conflict_fingerprints: BTreeMap<(WorkspaceFolderId, String), Option<TurnEntryState>>,
}

#[derive(Debug, Clone)]
struct ResolvedFolder {
    root: PathBuf,
    canonical_root: PathBuf,
}

struct RollbackAnalysis {
    blockers: Vec<String>,
    conflicts: Vec<TurnConflict>,
    changes: Vec<TurnRollbackChange>,
    current_states: BTreeMap<(WorkspaceFolderId, String), Option<TurnEntryState>>,
    folder_roots: BTreeMap<WorkspaceFolderId, ResolvedFolder>,
    created_dirs: Vec<TurnDirRef>,
    removed_dirs: Vec<TurnDirRef>,
}

fn generate_plan_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = jiff::Timestamp::now().as_nanosecond();
    format!("plan-{nanos:x}-{nonce:x}")
}

pub(crate) fn blocker_from_path_error(err: &AppHostError) -> String {
    if let AppHostError::Diagnostic(diagnostic) = err {
        let raw = diagnostic.code().as_str();
        let short = raw.rsplit('/').next().unwrap_or(raw);
        let short = short
            .strip_prefix("CALLER_")
            .or_else(|| short.strip_prefix("INTERNAL_"))
            .unwrap_or(short);
        format!("{short}: {}", diagnostic.message())
    } else {
        format!("PATH_ERROR: {err}")
    }
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn symlink_target_escapes(canonical_root: &Path, rel_path: &str, link_target: &str) -> bool {
    let target = Path::new(link_target);
    let resolved = if target.is_absolute() {
        target.to_path_buf()
    } else {
        let parent = canonical_root
            .join(rel_path)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| canonical_root.to_path_buf());
        parent.join(target)
    };
    if let Ok(canonical) = std::fs::canonicalize(&resolved) {
        return !canonical.starts_with(canonical_root);
    }
    !normalize_lexically(&resolved).starts_with(canonical_root)
}

enum InspectedCurrent {
    Absent,
    Entry(TurnEntryState),
    Directory,
    Unsupported,
}

fn inspect_current_state(
    target: &Path,
    rel_path: &str,
    max_file_bytes: u64,
) -> Result<InspectedCurrent, String> {
    match std::fs::symlink_metadata(target) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(InspectedCurrent::Absent),
        Err(err) => Err(format!(
            "CURRENT_STATE_UNREADABLE: `{rel_path}` could not be inspected: {err}"
        )),
        Ok(meta) => {
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                let link_target = std::fs::read_link(target).map_err(|err| {
                    format!(
                        "CURRENT_STATE_UNREADABLE: `{rel_path}` symlink could not be read: {err}"
                    )
                })?;
                Ok(InspectedCurrent::Entry(TurnEntryState {
                    kind: FileEntryKind::Symlink,
                    hash: None,
                    size: 0,
                    symlink_target: Some(link_target.to_string_lossy().into_owned()),
                    oversized: false,
                }))
            } else if meta.is_dir() {
                Ok(InspectedCurrent::Directory)
            } else if meta.is_file() {
                let size = meta.len();
                if size > max_file_bytes {
                    Ok(InspectedCurrent::Entry(TurnEntryState {
                        kind: FileEntryKind::File,
                        hash: None,
                        size,
                        symlink_target: None,
                        oversized: true,
                    }))
                } else {
                    let (hash, actual_size) = stream_hash_and_size_sync(target).map_err(|err| {
                        format!("CURRENT_STATE_UNREADABLE: `{rel_path}` could not be hashed: {err}")
                    })?;
                    Ok(InspectedCurrent::Entry(TurnEntryState {
                        kind: FileEntryKind::File,
                        hash: Some(hash),
                        size: actual_size,
                        symlink_target: None,
                        oversized: false,
                    }))
                }
            } else {
                Ok(InspectedCurrent::Unsupported)
            }
        }
    }
}

fn conflict_reason(
    current: Option<&TurnEntryState>,
    expected_after: Option<&TurnEntryState>,
) -> Option<&'static str> {
    match (current, expected_after) {
        (None, None) => None,
        (None, Some(_)) => Some("deleted_after_turn"),
        (Some(_), None) => Some("created_after_turn"),
        (Some(current), Some(expected)) => {
            if current.kind != expected.kind {
                return Some("type_changed");
            }
            let same = match current.kind {
                FileEntryKind::Symlink => current.symlink_target == expected.symlink_target,
                FileEntryKind::File => {
                    if current.oversized != expected.oversized {
                        false
                    } else if current.oversized {
                        current.size == expected.size
                    } else {
                        current.hash == expected.hash && current.size == expected.size
                    }
                }
                FileEntryKind::Deleted => true,
            };
            if same {
                None
            } else {
                Some("changed_after_turn")
            }
        }
    }
}

fn validate_dir_ref(
    dir: &TurnDirRef,
    resolved_folders: &BTreeMap<WorkspaceFolderId, ResolvedFolder>,
    must_be_dir_or_absent: bool,
) -> Result<(), String> {
    let Some(folder) = resolved_folders.get(&dir.folder_id) else {
        return Err(format!(
            "FOLDER_REVOKED: workspace folder `{}` is no longer attached to the project",
            dir.folder_id
        ));
    };
    let rel_path =
        normalize_rel_path(&dir.rel_path).map_err(|err| blocker_from_path_error(&err))?;
    verify_mutation_path_sync(&folder.root, &folder.canonical_root, &rel_path)
        .map_err(|err| blocker_from_path_error(&err))?;
    let target = folder.root.join(&rel_path);
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "SYMLINK_ESCAPE: directory path `{rel_path}` is a symlink"
        )),
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) if must_be_dir_or_absent => Err(format!(
            "TARGET_NOT_DIRECTORY: `{rel_path}` is not a directory"
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!(
            "CURRENT_STATE_UNREADABLE: `{rel_path}` could not be inspected: {err}"
        )),
    }
}

fn analyze_rollback(
    history_dir: &Path,
    record: &WorkspaceTurnRecord,
    folders: &[WorkspaceFolder],
    max_file_bytes: u64,
) -> RollbackAnalysis {
    let mut blockers: Vec<String> = Vec::new();
    let mut conflicts: Vec<TurnConflict> = Vec::new();
    let mut changes: Vec<TurnRollbackChange> = Vec::new();
    let mut current_states: BTreeMap<(WorkspaceFolderId, String), Option<TurnEntryState>> =
        BTreeMap::new();
    let mut folder_roots: BTreeMap<WorkspaceFolderId, ResolvedFolder> = BTreeMap::new();
    let created_dirs = record.created_dirs.clone();
    let removed_dirs = record.removed_dirs.clone();

    if !record.restorable_now() {
        blockers.extend(record.blocker_codes());
        return RollbackAnalysis {
            blockers,
            conflicts,
            changes,
            current_states,
            folder_roots,
            created_dirs,
            removed_dirs,
        };
    }

    for recorded in &record.folders {
        let Some(folder) = folders.iter().find(|folder| folder.id() == &recorded.id) else {
            blockers.push(format!(
                "FOLDER_REVOKED: workspace folder `{}` is no longer attached to the project",
                recorded.id
            ));
            continue;
        };
        if folder.path() != recorded.path {
            blockers.push(format!(
                "FOLDER_RELINKED: workspace folder `{}` moved from `{}` to `{}`",
                recorded.id,
                recorded.path,
                folder.path()
            ));
            continue;
        }
        let root = PathBuf::from(folder.path());
        match verified_workspace_folder_root(folder) {
            Ok(verified_root) => {
                folder_roots.insert(
                    recorded.id.clone(),
                    ResolvedFolder {
                        root,
                        canonical_root: verified_root,
                    },
                );
            }
            Err(err) => blockers.push(blocker_from_path_error(&err)),
        }
    }

    if !blockers.is_empty() {
        return RollbackAnalysis {
            blockers,
            conflicts,
            changes,
            current_states,
            folder_roots,
            created_dirs,
            removed_dirs,
        };
    }

    for dir in &record.removed_dirs {
        if let Err(problem) = validate_dir_ref(dir, &folder_roots, true) {
            blockers.push(problem);
        }
    }
    for dir in &record.created_dirs {
        if let Err(problem) = validate_dir_ref(dir, &folder_roots, false) {
            blockers.push(problem);
        }
    }

    for change in &record.changes {
        let rel_path = match normalize_rel_path(&change.rel_path) {
            Ok(rel_path) => rel_path,
            Err(err) => {
                blockers.push(blocker_from_path_error(&err));
                continue;
            }
        };
        let Some(folder) = folder_roots.get(&change.folder_id) else {
            blockers.push(format!(
                "FOLDER_REVOKED: workspace folder `{}` is no longer attached to the project",
                change.folder_id
            ));
            continue;
        };

        let action = match &change.before {
            None => TurnRollbackAction::RemoveAdded,
            Some(before) => match before.kind {
                FileEntryKind::Symlink => {
                    if before.symlink_target.is_none() {
                        blockers.push(format!(
                            "SYMLINK_TARGET_MISSING: baseline symlink `{rel_path}` has no recorded target"
                        ));
                    }
                    TurnRollbackAction::RestoreSymlink
                }
                FileEntryKind::File => {
                    if before.oversized {
                        blockers.push(format!(
                            "OVERSIZED_NOT_RESTORABLE: baseline file `{rel_path}` exceeded the size limit and has no stored content"
                        ));
                    } else {
                        let blob_ok = before
                            .hash
                            .as_deref()
                            .is_some_and(|hash| blob_path(history_dir, hash).is_file());
                        if !blob_ok {
                            blockers.push(format!(
                                "BLOB_MISSING: baseline content for `{rel_path}` is missing from the history store"
                            ));
                        }
                    }
                    TurnRollbackAction::RestoreFile
                }
                FileEntryKind::Deleted => {
                    blockers.push(format!(
                        "INVALID_BASELINE: `{rel_path}` baseline entry is marked deleted"
                    ));
                    TurnRollbackAction::RestoreFile
                }
            },
        };

        let target = folder.root.join(&rel_path);
        let boundary_ok =
            match verify_mutation_path_sync(&folder.root, &folder.canonical_root, &rel_path) {
                Ok(()) => true,
                Err(err) => {
                    blockers.push(blocker_from_path_error(&err));
                    false
                }
            };

        let mut inspect_ok = false;
        let mut current_state: Option<TurnEntryState> = None;
        if boundary_ok {
            match inspect_current_state(&target, &rel_path, max_file_bytes) {
                Ok(InspectedCurrent::Absent) => {
                    inspect_ok = true;
                    current_state = None;
                }
                Ok(InspectedCurrent::Entry(state)) => {
                    inspect_ok = true;
                    if state.kind == FileEntryKind::Symlink
                        && let Some(link_target) = state.symlink_target.as_deref()
                        && symlink_target_escapes(&folder.canonical_root, &rel_path, link_target)
                    {
                        blockers.push(format!(
                            "SYMLINK_ESCAPE: `{rel_path}` is a symlink pointing outside the workspace folder"
                        ));
                    }
                    current_state = Some(state);
                }
                Ok(InspectedCurrent::Directory) => {
                    blockers.push(format!(
                        "TARGET_IS_DIRECTORY: `{rel_path}` is currently a directory"
                    ));
                }
                Ok(InspectedCurrent::Unsupported) => {
                    blockers.push(format!(
                        "UNSUPPORTED_ENTRY: `{rel_path}` is neither a regular file nor a symlink"
                    ));
                }
                Err(problem) => blockers.push(problem),
            }
        }

        let mut per_change_conflict = None;
        if inspect_ok {
            let expected_after = change.after.as_ref();
            if let Some(reason) = conflict_reason(current_state.as_ref(), expected_after) {
                let conflict = TurnConflict {
                    folder_id: change.folder_id.clone(),
                    rel_path: rel_path.clone(),
                    reason: reason.to_owned(),
                    expected_after: expected_after.cloned(),
                    current: current_state.clone(),
                };
                conflicts.push(conflict.clone());
                per_change_conflict = Some(conflict);
            }
            current_states.insert(
                (change.folder_id.clone(), rel_path.clone()),
                current_state.clone(),
            );
        }

        changes.push(TurnRollbackChange {
            folder_id: change.folder_id.clone(),
            rel_path,
            action,
            before: change.before.clone(),
            after: change.after.clone(),
            conflict: per_change_conflict,
            before_snapshot_id: change.before_snapshot_id.clone(),
        });
    }

    RollbackAnalysis {
        blockers,
        conflicts,
        changes,
        current_states,
        folder_roots,
        created_dirs,
        removed_dirs,
    }
}

fn expires_at_text(ttl: Duration) -> String {
    let now_ms = jiff::Timestamp::now().as_millisecond();
    let ttl_ms = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX / 2);
    jiff::Timestamp::from_millisecond(now_ms.saturating_add(ttl_ms))
        .unwrap_or_else(|_| jiff::Timestamp::now())
        .to_string()
}

/// Prepare a rollback preview and pending plan. Only reads disk state; never mutates.
pub(crate) fn prepare_turn_rollback_sync(
    history_dir: &Path,
    project_id: &ProjectId,
    turn_id: &str,
    folders: &[WorkspaceFolder],
    max_file_bytes: u64,
    plan_ttl: Duration,
    active_turn_ids: &HashSet<String>,
) -> AppHostResult<(TurnRollbackPreview, RollbackPlan)> {
    let mut record = read_turn_record_sync(history_dir, turn_id)?.ok_or_else(|| {
        file_history_caller_error(
            "TURN_NOT_FOUND",
            format!("TURN_NOT_FOUND: unknown turn `{turn_id}`"),
        )
    })?;
    normalize_running(&mut record, active_turn_ids);

    let analysis = analyze_rollback(history_dir, &record, folders, max_file_bytes);
    let mut conflict_fingerprints = BTreeMap::new();
    for conflict in &analysis.conflicts {
        let key = (conflict.folder_id.clone(), conflict.rel_path.clone());
        let fingerprint = analysis.current_states.get(&key).cloned().unwrap_or(None);
        conflict_fingerprints.insert(key, fingerprint);
    }

    let plan_id = generate_plan_id();
    let expires_text = expires_at_text(plan_ttl);
    let expires_at = Instant::now() + plan_ttl;
    let preview = TurnRollbackPreview {
        turn_id: record.id.clone(),
        project_id: project_id.clone(),
        plan_id: plan_id.clone(),
        expires_at: expires_text.clone(),
        restorable: analysis.blockers.is_empty(),
        blockers: analysis.blockers.clone(),
        conflicts: analysis.conflicts.clone(),
        changes: analysis.changes.clone(),
        created_dirs: analysis.created_dirs.clone(),
        removed_dirs: analysis.removed_dirs.clone(),
    };
    let plan = RollbackPlan {
        plan_id,
        project_id: project_id.clone(),
        turn_id: record.id.clone(),
        expires_at,
        conflict_fingerprints,
    };
    Ok((preview, plan))
}

fn ensure_parent_dirs(scan_state: &mut ScanStateDoc, folder_key: &str, rel_path: &str) {
    let segments: Vec<&str> = rel_path.split('/').collect();
    for end in 1..segments.len() {
        let prefix = segments[..end].join("/");
        scan_state
            .dirs
            .entry(folder_key.to_owned())
            .or_default()
            .insert(prefix);
    }
}

fn ensure_dir_chain(scan_state: &mut ScanStateDoc, folder_key: &str, rel_path: &str) {
    let segments: Vec<&str> = rel_path.split('/').collect();
    for end in 1..=segments.len() {
        let prefix = segments[..end].join("/");
        scan_state
            .dirs
            .entry(folder_key.to_owned())
            .or_default()
            .insert(prefix);
    }
}

fn dir_depth(rel_path: &str) -> usize {
    rel_path.matches('/').count()
}

/// Apply a prepared rollback plan. All safety checks rerun fresh under the project lock.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_turn_rollback_sync(
    history_dir: &Path,
    turn_id: &str,
    plan: &RollbackPlan,
    confirm_conflicts: bool,
    actor: Option<CommandActor>,
    folders: &[WorkspaceFolder],
    max_file_bytes: u64,
    trash_mover: &dyn TrashMover,
    active_turn_ids: &HashSet<String>,
) -> AppHostResult<(TurnRollbackOutcome, u64)> {
    let mut record = read_turn_record_sync(history_dir, turn_id)?.ok_or_else(|| {
        file_history_caller_error(
            "TURN_NOT_FOUND",
            format!("TURN_NOT_FOUND: unknown turn `{turn_id}`"),
        )
    })?;
    normalize_running(&mut record, active_turn_ids);

    let analysis = analyze_rollback(history_dir, &record, folders, max_file_bytes);
    if !analysis.blockers.is_empty() {
        return Err(file_history_caller_error(
            "TURN_ROLLBACK_BLOCKED",
            format!(
                "TURN_ROLLBACK_BLOCKED: turn `{turn_id}` cannot be rolled back: {}",
                analysis.blockers.join("; ")
            ),
        ));
    }

    if !analysis.conflicts.is_empty() {
        if !confirm_conflicts {
            let paths: Vec<&str> = analysis
                .conflicts
                .iter()
                .map(|conflict| conflict.rel_path.as_str())
                .collect();
            return Err(file_history_caller_error(
                "CONFLICT_REQUIRES_CONFIRMATION",
                format!(
                    "CONFLICT_REQUIRES_CONFIRMATION: {} path(s) changed after the turn: {}",
                    paths.len(),
                    paths.join(", ")
                ),
            ));
        }
        for conflict in &analysis.conflicts {
            let key = (conflict.folder_id.clone(), conflict.rel_path.clone());
            let Some(preview_fingerprint) = plan.conflict_fingerprints.get(&key) else {
                return Err(file_history_caller_error(
                    "CONFLICT_REQUIRES_CONFIRMATION",
                    format!(
                        "CONFLICT_REQUIRES_CONFIRMATION: new conflict on `{}` was not part of the preview",
                        conflict.rel_path
                    ),
                ));
            };
            let current_fingerprint = analysis.current_states.get(&key).cloned().unwrap_or(None);
            if preview_fingerprint != &current_fingerprint {
                return Err(file_history_caller_error(
                    "CONFLICT_CHANGED_AGAIN",
                    format!(
                        "CONFLICT_CHANGED_AGAIN: `{}` changed again after the rollback preview",
                        conflict.rel_path
                    ),
                ));
            }
        }
    }

    // Fail-safe preflight: verify every baseline blob, target boundary/state
    // and trash move before anything on disk or in history is touched.
    preflight_rollback_sync(history_dir, &analysis, trash_mover)?;

    // Capture PreRestore records for every affected path before touching the workspace.
    let note = Some(format!("turn rollback {turn_id}"));
    let mut pre_restore_records = Vec::new();
    let mut pre_restore_snapshot_ids = Vec::new();
    let mut added_blob_bytes = 0u64;
    for change in &analysis.changes {
        let folder = folders
            .iter()
            .find(|folder| folder.id() == &change.folder_id)
            .ok_or_else(|| {
                file_history_caller_error(
                    "FOLDER_REVOKED",
                    format!(
                        "workspace folder `{}` is no longer attached to the project",
                        change.folder_id
                    ),
                )
            })?;
        let resolved = &analysis.folder_roots[&change.folder_id];
        let target = resolved.root.join(&change.rel_path);
        let (record, added) = capture_pre_restore_record(
            history_dir,
            folder,
            &change.rel_path,
            &target,
            max_file_bytes,
            actor.clone(),
            note.clone(),
        )?;
        added_blob_bytes = added_blob_bytes.saturating_add(added);
        pre_restore_snapshot_ids.push(record.id.clone());
        pre_restore_records.push(record);
    }
    if !pre_restore_records.is_empty() {
        let lines: Vec<IndexLine> = pre_restore_records
            .iter()
            .cloned()
            .map(|record| IndexLine::Snapshot(Box::new(record)))
            .collect();
        append_index_lines_sync(history_dir, &lines)?;
    }

    let mut scan_state = read_scan_state_sync(history_dir);
    let mut restored: Vec<TurnRollbackPath> = Vec::new();
    let mut trashed: Vec<TurnRollbackPath> = Vec::new();
    let mut applied_pre_restore_indices: Vec<usize> = Vec::new();
    let mut recreated_dirs: Vec<PathBuf> = Vec::new();

    // Phase 1: baseline file and symlink restores. Any failure here reverts the
    // restores already applied through their captured PreRestore snapshots.
    for (index, change) in analysis.changes.iter().enumerate() {
        if change.action == TurnRollbackAction::RemoveAdded {
            continue;
        }
        let resolved = &analysis.folder_roots[&change.folder_id];
        let rollback_path = TurnRollbackPath {
            folder_id: change.folder_id.clone(),
            rel_path: change.rel_path.clone(),
        };
        applied_pre_restore_indices.push(index);
        let outcome = match change.action {
            TurnRollbackAction::RestoreFile => {
                apply_restore_file_change(history_dir, resolved, change, &mut scan_state)
            }
            TurnRollbackAction::RestoreSymlink => {
                apply_restore_symlink_change(resolved, change, &mut scan_state, trash_mover)
            }
            TurnRollbackAction::RemoveAdded => Ok(false),
        };
        match outcome {
            Ok(moved_to_trash) => {
                if moved_to_trash {
                    trashed.push(rollback_path.clone());
                }
                restored.push(rollback_path);
            }
            Err(err) => {
                compensate_applied_restores(
                    history_dir,
                    folders,
                    &pre_restore_records,
                    &applied_pre_restore_indices,
                    max_file_bytes,
                    actor.clone(),
                    trash_mover,
                );
                remove_recreated_dirs(&mut recreated_dirs);
                return Err(err);
            }
        }
    }

    // Phase 2: recreate directories removed during the turn. Directory-only
    // changes have no PreRestore snapshot kind; their pre-state lives in the
    // turn record's `removed_dirs`/`created_dirs` lists and is reversed here.
    for dir in &analysis.removed_dirs {
        let resolved = &analysis.folder_roots[&dir.folder_id];
        let target = resolved.root.join(&dir.rel_path);
        let existed = std::fs::symlink_metadata(&target).is_ok();
        if let Err(err) =
            ensure_directory_sync(&resolved.root, &resolved.canonical_root, &dir.rel_path)
        {
            compensate_applied_restores(
                history_dir,
                folders,
                &pre_restore_records,
                &applied_pre_restore_indices,
                max_file_bytes,
                actor.clone(),
                trash_mover,
            );
            remove_recreated_dirs(&mut recreated_dirs);
            return Err(err);
        }
        if !existed {
            recreated_dirs.push(target);
        }
        ensure_dir_chain(&mut scan_state, dir.folder_id.as_str(), &dir.rel_path);
    }

    // Phase 3: move files added during the turn to trash last. A failure here
    // can leave the restored baseline plus a partially trashed batch; the turn
    // is not marked rolled back and the error is returned for the user to see.
    for change in &analysis.changes {
        if change.action != TurnRollbackAction::RemoveAdded {
            continue;
        }
        let resolved = &analysis.folder_roots[&change.folder_id];
        match apply_remove_added_change(resolved, change, &mut scan_state, trash_mover) {
            Ok(true) => trashed.push(TurnRollbackPath {
                folder_id: change.folder_id.clone(),
                rel_path: change.rel_path.clone(),
            }),
            Ok(false) => {}
            Err(err) => return Err(err),
        }
    }

    let mut prune_dirs = analysis.created_dirs.clone();
    prune_dirs.sort_by_key(|dir| std::cmp::Reverse(dir_depth(&dir.rel_path)));
    for dir in prune_dirs {
        let Some(resolved) = analysis.folder_roots.get(&dir.folder_id) else {
            continue;
        };
        let target = resolved.root.join(&dir.rel_path);
        let folder_key = dir.folder_id.as_str().to_owned();
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {
                let empty = std::fs::read_dir(&target)
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(false);
                if empty
                    && std::fs::remove_dir(&target).is_ok()
                    && let Some(dirs) = scan_state.dirs.get_mut(&folder_key)
                {
                    dirs.remove(&dir.rel_path);
                }
            }
            Ok(_) => {}
            Err(_) => {
                if let Some(dirs) = scan_state.dirs.get_mut(&folder_key) {
                    dirs.remove(&dir.rel_path);
                }
            }
        }
    }

    let rolled_back_at = jiff::Timestamp::now().to_string();
    record.rolled_back_at = Some(rolled_back_at.clone());
    write_scan_state_sync(history_dir, &scan_state)?;
    append_turn_record_sync(history_dir, &record)?;

    Ok((
        TurnRollbackOutcome {
            turn_id: record.id,
            plan_id: plan.plan_id.clone(),
            restored,
            trashed,
            pre_restore_snapshot_ids,
            rolled_back_at,
        },
        added_blob_bytes,
    ))
}

/// Verify every mutation of a rollback before the workspace or history index
/// is touched: baseline blobs, strict path boundaries, target states, and trash
/// availability for every path the rollback will move to trash.
fn preflight_rollback_sync(
    history_dir: &Path,
    analysis: &RollbackAnalysis,
    trash_mover: &dyn TrashMover,
) -> AppHostResult<()> {
    let blocked = |problem: String| {
        file_history_caller_error(
            "TURN_ROLLBACK_BLOCKED",
            format!("TURN_ROLLBACK_BLOCKED: {problem}"),
        )
    };
    let trash_check = |target: &Path| {
        trash_mover.check_move_to_trash(target).map_err(|err| {
            file_history_internal_error(
                "TRASH_FAILED",
                format!(
                    "TRASH_FAILED: trash preflight refused `{}`: {err}",
                    target.display()
                ),
            )
        })
    };

    for change in &analysis.changes {
        let Some(resolved) = analysis.folder_roots.get(&change.folder_id) else {
            return Err(blocked(format!(
                "FOLDER_REVOKED: workspace folder `{}` is no longer attached to the project",
                change.folder_id
            )));
        };
        verify_mutation_path_sync(&resolved.root, &resolved.canonical_root, &change.rel_path)
            .map_err(|err| blocked(blocker_from_path_error(&err)))?;
        let target = resolved.root.join(&change.rel_path);
        match change.action {
            TurnRollbackAction::RestoreFile => {
                let Some(before) = change.before.as_ref() else {
                    return Err(blocked(format!(
                        "INVALID_BASELINE: `{}` has no baseline",
                        change.rel_path
                    )));
                };
                let Some(hash) = before.hash.as_deref() else {
                    return Err(blocked(format!(
                        "BLOB_MISSING: baseline content for `{}` has no hash",
                        change.rel_path
                    )));
                };
                if !blob_path(history_dir, hash).is_file() {
                    return Err(blocked(format!(
                        "BLOB_MISSING: baseline blob `{hash}` for `{}` is missing from history store",
                        change.rel_path
                    )));
                }
                if let Ok(meta) = std::fs::symlink_metadata(&target)
                    && !meta.file_type().is_symlink()
                    && meta.is_dir()
                {
                    return Err(blocked(format!(
                        "TARGET_IS_DIRECTORY: cannot restore file over directory `{}`",
                        target.display()
                    )));
                }
            }
            TurnRollbackAction::RestoreSymlink => {
                let Some(before) = change.before.as_ref() else {
                    return Err(blocked(format!(
                        "INVALID_BASELINE: `{}` has no baseline",
                        change.rel_path
                    )));
                };
                if before.symlink_target.is_none() {
                    return Err(blocked(format!(
                        "SYMLINK_TARGET_MISSING: baseline symlink `{}` has no recorded target",
                        change.rel_path
                    )));
                }
                if let Ok(meta) = std::fs::symlink_metadata(&target) {
                    if !meta.file_type().is_symlink() && meta.is_dir() {
                        return Err(blocked(format!(
                            "TARGET_IS_DIRECTORY: cannot restore symlink over directory `{}`",
                            target.display()
                        )));
                    }
                    if !meta.file_type().is_symlink() {
                        // Restoring the symlink moves the current regular file to trash.
                        trash_check(&target)?;
                    }
                }
            }
            TurnRollbackAction::RemoveAdded => {
                trash_check(&target)?;
                if let Ok(meta) = std::fs::symlink_metadata(&target)
                    && !meta.file_type().is_symlink()
                    && meta.is_dir()
                {
                    return Err(blocked(format!(
                        "TARGET_IS_DIRECTORY: cannot trash directory `{}` as an added file",
                        target.display()
                    )));
                }
            }
        }
    }

    for dir in analysis
        .removed_dirs
        .iter()
        .chain(analysis.created_dirs.iter())
    {
        let Some(resolved) = analysis.folder_roots.get(&dir.folder_id) else {
            return Err(blocked(format!(
                "FOLDER_REVOKED: workspace folder `{}` is no longer attached to the project",
                dir.folder_id
            )));
        };
        let rel_path = normalize_rel_path(&dir.rel_path)
            .map_err(|err| blocked(blocker_from_path_error(&err)))?;
        verify_mutation_path_sync(&resolved.root, &resolved.canonical_root, &rel_path)
            .map_err(|err| blocked(blocker_from_path_error(&err)))?;
    }
    Ok(())
}

fn apply_restore_file_change(
    history_dir: &Path,
    resolved: &ResolvedFolder,
    change: &TurnRollbackChange,
    scan_state: &mut ScanStateDoc,
) -> AppHostResult<bool> {
    let before = change.before.as_ref().ok_or_else(|| {
        file_history_internal_error(
            "INVALID_CHANGE",
            format!("restore-file change `{}` has no baseline", change.rel_path),
        )
    })?;
    let hash = before.hash.as_deref().ok_or_else(|| {
        file_history_caller_error(
            "BLOB_MISSING",
            format!(
                "BLOB_MISSING: baseline content for `{}` has no hash",
                change.rel_path
            ),
        )
    })?;
    let blob = blob_path(history_dir, hash);
    if !blob.is_file() {
        return Err(file_history_caller_error(
            "BLOB_MISSING",
            format!(
                "BLOB_MISSING: baseline blob `{hash}` for `{}` is missing from history store",
                change.rel_path
            ),
        ));
    }
    let target = resolved.root.join(&change.rel_path);
    ensure_parent_dirs_sync(&resolved.root, &resolved.canonical_root, &change.rel_path)?;
    if let Ok(meta) = std::fs::symlink_metadata(&target)
        && !meta.file_type().is_symlink()
        && meta.is_dir()
    {
        return Err(file_history_caller_error(
            "TARGET_IS_DIRECTORY",
            format!(
                "TARGET_IS_DIRECTORY: cannot restore file over directory `{}`",
                target.display()
            ),
        ));
    }
    atomic_restore_blob_to_workspace(&blob, &target)?;
    let meta = std::fs::symlink_metadata(&target).map_err(|err| AppHostError::Io {
        path: target.clone(),
        message: err.to_string(),
    })?;
    let (mtime_secs, mtime_nanos) = metadata_mtime(&meta);
    let folder_key = change.folder_id.as_str().to_owned();
    scan_state
        .entries
        .entry(folder_key.clone())
        .or_default()
        .insert(
            change.rel_path.clone(),
            CachedFileState {
                kind: FileEntryKind::File,
                size: meta.len(),
                mtime_secs,
                mtime_nanos,
                hash: before.hash.clone(),
                oversized: false,
                symlink_target: None,
            },
        );
    ensure_parent_dirs(scan_state, &folder_key, &change.rel_path);
    Ok(false)
}

fn apply_restore_symlink_change(
    resolved: &ResolvedFolder,
    change: &TurnRollbackChange,
    scan_state: &mut ScanStateDoc,
    trash_mover: &dyn TrashMover,
) -> AppHostResult<bool> {
    let before = change.before.as_ref().ok_or_else(|| {
        file_history_internal_error(
            "INVALID_CHANGE",
            format!(
                "restore-symlink change `{}` has no baseline",
                change.rel_path
            ),
        )
    })?;
    let link_target = before.symlink_target.as_deref().ok_or_else(|| {
        file_history_caller_error(
            "SYMLINK_TARGET_MISSING",
            format!(
                "SYMLINK_TARGET_MISSING: baseline symlink `{}` has no recorded target",
                change.rel_path
            ),
        )
    })?;
    let target = resolved.root.join(&change.rel_path);
    ensure_parent_dirs_sync(&resolved.root, &resolved.canonical_root, &change.rel_path)?;
    let mut moved_to_trash = false;
    match std::fs::symlink_metadata(&target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                std::fs::remove_file(&target).map_err(|err| AppHostError::Io {
                    path: target.clone(),
                    message: err.to_string(),
                })?;
            } else if meta.is_dir() {
                return Err(file_history_caller_error(
                    "TARGET_IS_DIRECTORY",
                    format!(
                        "TARGET_IS_DIRECTORY: cannot restore symlink over directory `{}`",
                        target.display()
                    ),
                ));
            } else {
                trash_mover.move_to_trash(&target).map_err(|err| {
                    file_history_internal_error(
                        "TRASH_FAILED",
                        format!("failed to move `{}` to trash: {err}", target.display()),
                    )
                })?;
                moved_to_trash = true;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(AppHostError::Io {
                path: target.clone(),
                message: err.to_string(),
            });
        }
    }
    create_symlink_sync(link_target, &target)?;
    let meta = std::fs::symlink_metadata(&target).map_err(|err| AppHostError::Io {
        path: target.clone(),
        message: err.to_string(),
    })?;
    let (mtime_secs, mtime_nanos) = metadata_mtime(&meta);
    let folder_key = change.folder_id.as_str().to_owned();
    scan_state
        .entries
        .entry(folder_key.clone())
        .or_default()
        .insert(
            change.rel_path.clone(),
            CachedFileState {
                kind: FileEntryKind::Symlink,
                size: 0,
                mtime_secs,
                mtime_nanos,
                hash: None,
                oversized: false,
                symlink_target: Some(link_target.to_owned()),
            },
        );
    ensure_parent_dirs(scan_state, &folder_key, &change.rel_path);
    Ok(moved_to_trash)
}

fn apply_remove_added_change(
    resolved: &ResolvedFolder,
    change: &TurnRollbackChange,
    scan_state: &mut ScanStateDoc,
    trash_mover: &dyn TrashMover,
) -> AppHostResult<bool> {
    let target = resolved.root.join(&change.rel_path);
    let folder_key = change.folder_id.as_str().to_owned();
    match std::fs::symlink_metadata(&target) {
        Ok(meta) => {
            if !meta.file_type().is_symlink() && meta.is_dir() {
                return Err(file_history_caller_error(
                    "TARGET_IS_DIRECTORY",
                    format!(
                        "TARGET_IS_DIRECTORY: cannot trash directory `{}` as an added file",
                        target.display()
                    ),
                ));
            }
            trash_mover.move_to_trash(&target).map_err(|err| {
                file_history_internal_error(
                    "TRASH_FAILED",
                    format!("failed to move `{}` to trash: {err}", target.display()),
                )
            })?;
            if let Some(entries) = scan_state.entries.get_mut(&folder_key) {
                entries.remove(&change.rel_path);
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Some(entries) = scan_state.entries.get_mut(&folder_key) {
                entries.remove(&change.rel_path);
            }
            Ok(false)
        }
        Err(err) => Err(AppHostError::Io {
            path: target,
            message: err.to_string(),
        }),
    }
}

/// Best-effort revert of already-applied restore mutations through the
/// PreRestore snapshots captured for those exact paths, newest first.
#[allow(clippy::too_many_arguments)]
fn compensate_applied_restores(
    history_dir: &Path,
    folders: &[WorkspaceFolder],
    pre_restore_records: &[FileSnapshotRecord],
    applied_indices: &[usize],
    max_file_bytes: u64,
    actor: Option<CommandActor>,
    trash_mover: &dyn TrashMover,
) {
    for index in applied_indices.iter().rev() {
        let Some(pre_restore) = pre_restore_records.get(*index) else {
            continue;
        };
        let _ = restore_snapshot_sync(
            history_dir,
            folders,
            &pre_restore.id,
            max_file_bytes,
            actor.clone(),
            trash_mover,
        );
    }
}

fn remove_recreated_dirs(recreated: &mut Vec<PathBuf>) {
    recreated.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for path in recreated.drain(..) {
        let _ = std::fs::remove_dir(&path);
    }
}
