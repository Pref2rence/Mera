use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mera_app_host::{
    AppHostResult, DiskSpaceInfo, DiskSpaceProvider, FileEntryKind, FileHistoryFileSummary,
    ModStorePaths, ScanOptions, SnapshotSource, StorageBudgetService, StorageCategory, TrashMover,
    TurnChangeKind, TurnOutcome, TurnRollbackAction, TurnScanState, WorkerStoragePaths,
    WorkspaceHost, WorkspaceHostBuilder, WorkspaceScope, diff_lines,
};
use mera_config::{AppConfig, AppPaths, StorageBudgetConfig};
use mera_core::command::{CommandActor, CommandActorKind};
use mera_core::event::Timestamp;
use mera_core::model::{ProjectId, WorkspaceFolderId};
use mera_core::project::ProjectMetadata;
use mera_core::task::CancelToken;
use tempfile::tempdir;

#[derive(Debug)]
struct PlentyDiskSpace;

impl DiskSpaceProvider for PlentyDiskSpace {
    fn disk_space(&self, _path: &Path) -> AppHostResult<DiskSpaceInfo> {
        Ok(DiskSpaceInfo {
            available_bytes: 100 * 1024 * 1024 * 1024,
            total_bytes: 200 * 1024 * 1024 * 1024,
        })
    }
}

async fn build_host(scope: &str, data_root: &Path) -> WorkspaceHost {
    WorkspaceHostBuilder::new(WorkspaceScope::new(scope), data_root)
        .disk_space_provider(Arc::new(PlentyDiskSpace))
        .build()
        .await
        .unwrap()
}

/// Host volume with free space below the 10% disk floor, so the storage budget
/// service reports pressure even with no configured budget limit.
#[derive(Debug)]
struct TightDiskSpace;

impl DiskSpaceProvider for TightDiskSpace {
    fn disk_space(&self, _path: &Path) -> AppHostResult<DiskSpaceInfo> {
        Ok(DiskSpaceInfo {
            available_bytes: 5 * 1024 * 1024 * 1024,
            total_bytes: 200 * 1024 * 1024 * 1024,
        })
    }
}

async fn build_host_on_disk(
    scope: &str,
    data_root: &Path,
    disk: Arc<dyn DiskSpaceProvider>,
) -> WorkspaceHost {
    let host = WorkspaceHostBuilder::new(WorkspaceScope::new(scope), data_root)
        .disk_space_provider(disk)
        .build()
        .await
        .unwrap();
    // Settle the background startup recovery before creating turns so it cannot
    // race with assertions on newly recorded TurnEnd snapshots under TightDiskSpace.
    host.storage_budget()
        .startup_calibrate_and_recover()
        .await
        .unwrap();
    host
}

#[derive(Debug, Default)]
struct RecordingTrashMover {
    trashed: Mutex<Vec<PathBuf>>,
}

impl RecordingTrashMover {
    fn take(&self) -> Vec<PathBuf> {
        std::mem::take(&mut *self.trashed.lock().unwrap())
    }
}

impl TrashMover for RecordingTrashMover {
    fn move_to_trash(&self, path: &Path) -> Result<(), String> {
        self.trashed.lock().unwrap().push(path.to_path_buf());
        let meta = std::fs::symlink_metadata(path).map_err(|err| err.to_string())?;
        if meta.file_type().is_dir() {
            std::fs::remove_dir_all(path).map_err(|err| err.to_string())
        } else {
            std::fs::remove_file(path).map_err(|err| err.to_string())
        }
    }
}

/// Trash mover that refuses both the preflight check and the actual move.
#[derive(Debug)]
struct FailingTrashMover;

impl TrashMover for FailingTrashMover {
    fn move_to_trash(&self, path: &Path) -> Result<(), String> {
        Err(format!("trash refused `{}`", path.display()))
    }

    fn check_move_to_trash(&self, path: &Path) -> Result<(), String> {
        Err(format!("trash refused `{}`", path.display()))
    }
}

/// Restores a directory's previous mode when dropped, so chmod-based tests
/// always clean up after themselves.
#[cfg(unix)]
struct DirPermGuard {
    path: PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl DirPermGuard {
    fn new(path: &Path, mode: u32) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let previous = std::fs::metadata(path).unwrap().permissions().mode();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        Self {
            path: path.to_path_buf(),
            mode: previous,
        }
    }
}

#[cfg(unix)]
impl Drop for DirPermGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
    }
}

fn collect_relative_tree(root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let file_type = entry.file_type().unwrap();
            out.insert(rel.clone());
            if !file_type.is_symlink() && file_type.is_dir() {
                stack.push((entry.path(), rel));
            }
        }
    }
    out
}

fn human_actor() -> CommandActor {
    CommandActor::new(CommandActorKind::Human).with_id("tester")
}

fn agent_actor() -> CommandActor {
    CommandActor::new(CommandActorKind::Agent).with_id("tars")
}

fn error_text(err: &mera_app_host::AppHostError) -> String {
    format!("{err} | {err:?}")
}

async fn begin_and_finish(
    host: &WorkspaceHost,
    project_id: &ProjectId,
    mutate: impl FnOnce(),
) -> String {
    let begin = host
        .file_history()
        .begin_turn(
            project_id,
            Some("topic".to_owned()),
            None,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(
        begin.baseline_complete,
        "begin baseline complete: {begin:?}"
    );
    mutate();
    let finished = host
        .file_history()
        .finish_turn(project_id, &begin.id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert!(finished.restorable_now(), "turn restorable: {finished:?}");
    begin.id
}

#[tokio::test]
async fn bash_like_turn_rollback_restores_tree_and_records_pre_restore() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-turns");
    std::fs::create_dir_all(workspace_dir.join("sub")).unwrap();

    let doc_path = workspace_dir.join("doc.md");
    let doc_baseline = b"# Title\n\nline two\n".to_vec();
    std::fs::write(&doc_path, &doc_baseline).unwrap();

    let docx_path = workspace_dir.join("report.docx");
    let docx_baseline = b"PK\x03\x04\x00\x00docx-baseline\x00\x01\x02".to_vec();
    std::fs::write(&docx_path, &docx_baseline).unwrap();

    let sub_one_path = workspace_dir.join("sub/one.txt");
    let sub_one_baseline = b"nested one".to_vec();
    std::fs::write(&sub_one_path, &sub_one_baseline).unwrap();
    let sub_two_path = workspace_dir.join("sub/two.bin");
    let sub_two_baseline = vec![0u8, 1, 2, 3, 4, 5, 0, 9];
    std::fs::write(&sub_two_path, &sub_two_baseline).unwrap();

    let baseline_tree = collect_relative_tree(&workspace_dir);
    assert_eq!(
        baseline_tree,
        BTreeSet::from([
            "doc.md".to_owned(),
            "report.docx".to_owned(),
            "sub".to_owned(),
            "sub/one.txt".to_owned(),
            "sub/two.bin".to_owned(),
        ])
    );

    let host = build_host("fh-turns-bash", &data_root).await;
    let trash = Arc::new(RecordingTrashMover::default());
    host.file_history().set_trash_mover(trash.clone());
    let project_id = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();
    let canonical_root = std::fs::canonicalize(&workspace_dir).unwrap();

    let begin = host
        .file_history()
        .begin_turn(
            &project_id,
            Some("topic-1".to_owned()),
            None,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert_eq!(begin.outcome, TurnOutcome::Running);
    assert_eq!(begin.start_scan, TurnScanState::Complete);
    assert!(begin.baseline_complete);
    assert!(!begin.restorable_now());
    assert_eq!(begin.topic_id.as_deref(), Some("topic-1"));
    assert!(begin.id.starts_with("turn-"));
    let turn_id = begin.id.clone();

    // Bash-like turn: modify text, overwrite binary, delete subdir, create file.
    std::fs::write(&doc_path, b"# Title\n\nchanged during turn\n").unwrap();
    std::fs::write(&docx_path, b"PK\x03\x04\x00\x00docx-turn\x00\xff\x00").unwrap();
    std::fs::remove_dir_all(workspace_dir.join("sub")).unwrap();
    let new_file_path = workspace_dir.join("new-created.txt");
    std::fs::write(&new_file_path, b"created by agent").unwrap();

    let finished = host
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(finished.outcome, TurnOutcome::Completed);
    assert_eq!(finished.end_scan, TurnScanState::Complete);
    assert!(finished.end_complete);
    assert!(finished.restorable_now());
    assert!(finished.incomplete_reason().is_none());

    let kinds: BTreeMap<&str, TurnChangeKind> = finished
        .changes
        .iter()
        .map(|change| (change.rel_path.as_str(), change.change))
        .collect();
    assert_eq!(kinds.get("doc.md"), Some(&TurnChangeKind::Modified));
    assert_eq!(kinds.get("report.docx"), Some(&TurnChangeKind::Modified));
    assert_eq!(kinds.get("sub/one.txt"), Some(&TurnChangeKind::Deleted));
    assert_eq!(kinds.get("sub/two.bin"), Some(&TurnChangeKind::Deleted));
    assert_eq!(kinds.get("new-created.txt"), Some(&TurnChangeKind::Added));
    assert!(
        finished
            .removed_dirs
            .iter()
            .any(|dir| dir.folder_id == *folder.id() && dir.rel_path == "sub")
    );

    let doc_change = finished
        .changes
        .iter()
        .find(|change| change.rel_path == "doc.md")
        .unwrap();
    assert!(doc_change.before.is_some());
    assert!(doc_change.after.is_some());
    assert!(doc_change.before_snapshot_id.is_some());
    assert!(doc_change.after_snapshot_id.is_some());

    // Preview reports no blockers and no conflicts.
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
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
    assert_eq!(preview.turn_id, turn_id);
    assert_eq!(preview.project_id, project_id);
    assert!(!preview.plan_id.is_empty());
    assert!(!preview.expires_at.is_empty());
    let doc_plan = preview
        .changes
        .iter()
        .find(|change| change.rel_path == "doc.md")
        .unwrap();
    assert_eq!(doc_plan.action, TurnRollbackAction::RestoreFile);
    assert!(doc_plan.before_snapshot_id.is_some());
    let added_plan = preview
        .changes
        .iter()
        .find(|change| change.rel_path == "new-created.txt")
        .unwrap();
    assert_eq!(added_plan.action, TurnRollbackAction::RemoveAdded);

    let outcome = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            false,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert_eq!(outcome.turn_id, turn_id);
    assert_eq!(outcome.plan_id, preview.plan_id);
    assert!(!outcome.rolled_back_at.is_empty());
    for path in ["doc.md", "report.docx", "sub/one.txt", "sub/two.bin"] {
        assert!(
            outcome.restored.iter().any(|entry| entry.rel_path == path),
            "restored list must include {path}: {:?}",
            outcome.restored
        );
    }
    assert!(
        outcome
            .trashed
            .iter()
            .any(|entry| entry.rel_path == "new-created.txt")
    );
    assert!(!outcome.pre_restore_snapshot_ids.is_empty());

    // Byte-identical restore and baseline tree with no extra files/dirs.
    assert_eq!(std::fs::read(&doc_path).unwrap(), doc_baseline);
    assert_eq!(std::fs::read(&docx_path).unwrap(), docx_baseline);
    assert_eq!(std::fs::read(&sub_one_path).unwrap(), sub_one_baseline);
    assert_eq!(std::fs::read(&sub_two_path).unwrap(), sub_two_baseline);
    assert_eq!(collect_relative_tree(&workspace_dir), baseline_tree);
    assert_eq!(trash.take(), vec![canonical_root.join("new-created.txt")]);

    // PreRestore records exist with the rollback note and are restorable (undo).
    let history = host
        .file_history()
        .list_history(&project_id, Some(folder.id()), Some("doc.md"))
        .await
        .unwrap();
    let pre_restore = history
        .iter()
        .find(|record| record.source == SnapshotSource::PreRestore)
        .expect("doc.md pre-restore record");
    assert_eq!(
        pre_restore.note.as_deref(),
        Some(format!("turn rollback {turn_id}").as_str())
    );
    host.file_history()
        .restore_file(&project_id, &pre_restore.id, Some(human_actor()))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(&doc_path).unwrap(),
        b"# Title\n\nchanged during turn\n"
    );

    // Turn record persists rolled_back_at, list_turns returns newest-first.
    let after = host
        .file_history()
        .get_turn(&project_id, &turn_id)
        .await
        .unwrap()
        .expect("turn record");
    assert!(after.rolled_back_at.is_some());
    let listed = host
        .file_history()
        .list_turns(&project_id, None)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, turn_id);

    // Human-only: no turn rollback operation is exposed to agents.
    let ops = host.operation_service().list(&project_id).await;
    for op in &ops {
        assert!(
            !op.spec.name.contains("turn") && !op.spec.name.contains("rollback"),
            "human-only rollback leaked to operation table: {}",
            op.spec.name
        );
    }
}

#[tokio::test]
async fn rollback_conflicts_require_confirmation_and_detect_changed_again() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-conflicts");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    std::fs::write(&doc, b"baseline").unwrap();

    let host = build_host("fh-turns-conflicts", &data_root).await;
    let trash = Arc::new(RecordingTrashMover::default());
    host.file_history().set_trash_mover(trash.clone());
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let turn_id = begin_and_finish(&host, &project_id, || {
        std::fs::write(&doc, b"turn content").unwrap();
    })
    .await;

    // Human edit after the turn produces a changed_after_turn conflict.
    std::fs::write(&doc, b"human edit 1").unwrap();
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);
    assert_eq!(preview.conflicts.len(), 1);
    assert_eq!(preview.conflicts[0].rel_path, "doc.md");
    assert_eq!(preview.conflicts[0].reason, "changed_after_turn");
    assert!(preview.conflicts[0].expected_after.is_some());
    assert!(preview.conflicts[0].current.is_some());
    let change = preview
        .changes
        .iter()
        .find(|change| change.rel_path == "doc.md")
        .unwrap();
    assert!(change.conflict.is_some());

    // Unconfirmed apply must fail without mutating anything.
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            false,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("CONFLICT_REQUIRES_CONFIRMATION"),
        "expected CONFLICT_REQUIRES_CONFIRMATION, got {}",
        error_text(&err)
    );
    assert_eq!(std::fs::read(&doc).unwrap(), b"human edit 1");

    // Editing again after the preview invalidates the confirmed apply.
    std::fs::write(&doc, b"human edit 2").unwrap();
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("CONFLICT_CHANGED_AGAIN"),
        "expected CONFLICT_CHANGED_AGAIN, got {}",
        error_text(&err)
    );
    assert_eq!(std::fs::read(&doc).unwrap(), b"human edit 2");

    // Fresh preview sees the latest edit; confirmed apply succeeds and is single-use.
    let preview_two = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert_eq!(preview_two.conflicts.len(), 1);
    let outcome = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview_two.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(
        outcome
            .restored
            .iter()
            .any(|entry| entry.rel_path == "doc.md")
    );
    assert_eq!(std::fs::read(&doc).unwrap(), b"baseline");
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview_two.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("TURN_PLAN_INVALID"));

    // New conflict after a clean preview is refused even with confirmation.
    let turn_two = begin_and_finish(&host, &project_id, || {
        std::fs::write(&doc, b"turn two content").unwrap();
    })
    .await;
    let clean_preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_two)
        .await
        .unwrap();
    assert!(clean_preview.conflicts.is_empty());
    assert!(clean_preview.blockers.is_empty());
    std::fs::write(&doc, b"human edit after preview").unwrap();
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_two,
            &clean_preview.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("CONFLICT_REQUIRES_CONFIRMATION"),
        "expected CONFLICT_REQUIRES_CONFIRMATION, got {}",
        error_text(&err)
    );
    assert_eq!(std::fs::read(&doc).unwrap(), b"human edit after preview");

    // A brand new conflict on another path (deleted added file) also needs a new preview.
    let added_path = workspace_dir.join("added.txt");
    let turn_three = begin_and_finish(&host, &project_id, || {
        std::fs::write(&doc, b"turn three content").unwrap();
        std::fs::write(&added_path, b"added during turn").unwrap();
    })
    .await;
    let preview_three = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_three)
        .await
        .unwrap();
    assert!(preview_three.blockers.is_empty());
    // Edit the tracked doc (known conflict) and delete the added file (new conflict).
    std::fs::write(&doc, b"human edit three").unwrap();
    let preview_three_conf = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_three)
        .await
        .unwrap();
    assert_eq!(preview_three_conf.conflicts.len(), 1);
    std::fs::remove_file(&added_path).unwrap();
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_three,
            &preview_three_conf.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("CONFLICT_REQUIRES_CONFIRMATION"),
        "expected CONFLICT_REQUIRES_CONFIRMATION for new conflict, got {}",
        error_text(&err)
    );
    assert_eq!(std::fs::read(&doc).unwrap(), b"human edit three");
    assert!(!added_path.exists());
}

#[tokio::test]
async fn rollback_blocks_revoked_folder_and_preserves_workspace() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-revoked");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    std::fs::write(&doc, b"baseline").unwrap();

    let host = build_host("fh-turns-revoked", &data_root).await;
    let project_id = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();
    let turn_id = begin_and_finish(&host, &project_id, || {
        std::fs::write(&doc, b"turn content").unwrap();
    })
    .await;

    host.project_service()
        .remove_folder(&project_id, folder.id())
        .await
        .unwrap();

    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(!preview.restorable);
    assert!(
        preview
            .blockers
            .iter()
            .any(|blocker| blocker.contains("FOLDER_REVOKED")),
        "blockers: {:?}",
        preview.blockers
    );
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("FOLDER_REVOKED"));
    assert_eq!(std::fs::read(&doc).unwrap(), b"turn content");
}

#[cfg(unix)]
#[tokio::test]
async fn rollback_blocks_escaping_symlinks_target_directory_and_plan_expiry() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-escape");
    let outside_dir = temp.path().join("outside");
    std::fs::create_dir_all(workspace_dir.join("dir")).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("secret.txt"), b"outside secret").unwrap();

    let doc = workspace_dir.join("doc.md");
    std::fs::write(&doc, b"baseline").unwrap();
    let inner = workspace_dir.join("dir/inner.txt");
    std::fs::write(&inner, b"inner baseline").unwrap();

    let host = build_host("fh-turns-escape", &data_root).await;
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();
    let turn_id = begin_and_finish(&host, &project_id, || {
        std::fs::write(&doc, b"turn doc").unwrap();
        std::fs::write(&inner, b"inner turn").unwrap();
    })
    .await;

    // Escaping target symlink.
    std::fs::remove_file(&doc).unwrap();
    std::os::unix::fs::symlink(outside_dir.join("secret.txt"), &doc).unwrap();
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(!preview.restorable);
    assert!(
        preview
            .blockers
            .iter()
            .any(|blocker| blocker.contains("SYMLINK_ESCAPE")),
        "blockers: {:?}",
        preview.blockers
    );
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("TURN_ROLLBACK_BLOCKED"));
    assert_eq!(
        std::fs::read(outside_dir.join("secret.txt")).unwrap(),
        b"outside secret"
    );
    assert!(
        std::fs::symlink_metadata(&doc)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Escaping intermediate symlink.
    std::fs::remove_file(&doc).unwrap();
    std::fs::write(&doc, b"turn doc").unwrap();
    std::fs::remove_dir_all(workspace_dir.join("dir")).unwrap();
    std::os::unix::fs::symlink(&outside_dir, workspace_dir.join("dir")).unwrap();
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(!preview.restorable);
    assert!(
        preview
            .blockers
            .iter()
            .any(|blocker| blocker.contains("SYMLINK_ESCAPE")),
        "blockers: {:?}",
        preview.blockers
    );
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("TURN_ROLLBACK_BLOCKED"));
    assert!(!outside_dir.join("inner.txt").exists());

    // Target is a directory.
    std::fs::remove_file(workspace_dir.join("dir")).unwrap();
    std::fs::create_dir_all(workspace_dir.join("dir")).unwrap();
    std::fs::write(&inner, b"inner turn").unwrap();
    std::fs::remove_file(&doc).unwrap();
    std::fs::create_dir_all(workspace_dir.join("doc.md")).unwrap();
    std::fs::write(workspace_dir.join("doc.md/inside.txt"), b"dir content").unwrap();
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(!preview.restorable);
    assert!(
        preview
            .blockers
            .iter()
            .any(|blocker| blocker.contains("TARGET_IS_DIRECTORY")),
        "blockers: {:?}",
        preview.blockers
    );
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("TARGET_IS_DIRECTORY"));
    assert_eq!(
        std::fs::read(workspace_dir.join("doc.md/inside.txt")).unwrap(),
        b"dir content"
    );

    // Plan expiry with a short TTL leaves the workspace unchanged.
    std::fs::remove_dir_all(workspace_dir.join("doc.md")).unwrap();
    std::fs::write(&doc, b"turn doc").unwrap();
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);
    host.file_history()
        .set_rollback_plan_ttl(Duration::from_millis(20));
    let expiring = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(expiring.restorable);
    tokio::time::sleep(Duration::from_millis(60)).await;
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &expiring.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("TURN_PLAN_EXPIRED"),
        "expected TURN_PLAN_EXPIRED, got {}",
        error_text(&err)
    );
    assert_eq!(std::fs::read(&doc).unwrap(), b"turn doc");
    assert_eq!(std::fs::read(&inner).unwrap(), b"inner turn");
}

#[tokio::test]
async fn rollback_blocks_missing_baseline_blob_after_cleanup() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-clean");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    std::fs::write(&doc, b"baseline-v0").unwrap();

    let host = build_host("fh-turns-clean", &data_root).await;
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let turn_one = begin_and_finish(&host, &project_id, || {
        std::fs::write(&doc, b"turn-one-v1").unwrap();
    })
    .await;
    let _turn_two = begin_and_finish(&host, &project_id, || {
        std::fs::write(&doc, b"turn-two-v2").unwrap();
    })
    .await;

    // Cleanup keeps only the latest TurnStart (turn two) and drops turn one's baseline blob.
    let clean = host
        .file_history()
        .clean_project_history(&project_id)
        .await
        .unwrap();
    assert!(clean.removed_records > 0 || clean.removed_blobs > 0);

    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_one)
        .await
        .unwrap();
    assert!(!preview.restorable);
    assert!(
        preview
            .blockers
            .iter()
            .any(|blocker| blocker.contains("BLOB_MISSING")),
        "blockers: {:?}",
        preview.blockers
    );
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_one,
            &preview.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("BLOB_MISSING"));
    assert_eq!(std::fs::read(&doc).unwrap(), b"turn-two-v2");
}

#[tokio::test]
async fn rollback_blocks_oversized_baseline() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-oversized");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let big = workspace_dir.join("big.bin");
    std::fs::write(&big, vec![0x11u8; 100]).unwrap();

    let host = build_host("fh-turns-oversized", &data_root).await;
    host.file_history().set_max_file_bytes(64);
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let begin = host
        .file_history()
        .begin_turn(&project_id, None, None, Some(human_actor()))
        .await
        .unwrap();
    assert!(begin.baseline_complete);
    let turn_id = begin.id.clone();
    std::fs::write(&big, vec![0x22u8; 120]).unwrap();
    let finished = host
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert!(finished.restorable_now());
    assert_eq!(finished.changes.len(), 1);
    assert_eq!(finished.changes[0].change, TurnChangeKind::Modified);
    assert!(finished.changes[0].before.as_ref().unwrap().oversized);
    assert!(finished.changes[0].after.as_ref().unwrap().oversized);

    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(!preview.restorable);
    assert!(
        preview
            .blockers
            .iter()
            .any(|blocker| blocker.contains("OVERSIZED_NOT_RESTORABLE")),
        "blockers: {:?}",
        preview.blockers
    );
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("OVERSIZED_NOT_RESTORABLE"));
    assert_eq!(std::fs::read(&big).unwrap(), vec![0x22u8; 120]);
}

#[tokio::test]
async fn incomplete_turn_normalizes_interrupted_and_refuses_rollback() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-incomplete");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    std::fs::write(&doc, b"baseline").unwrap();

    let host_one = build_host("fh-turns-incomplete-1", &data_root).await;
    let project_id = ProjectId::new("default");
    host_one
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let begin = host_one
        .file_history()
        .begin_turn(&project_id, None, Some("turn-crash".to_owned()), None)
        .await
        .unwrap();
    assert!(begin.baseline_complete);
    let turn_id = begin.id.clone();
    std::fs::write(&doc, b"in-flight").unwrap();

    // A new service on the same paths has no active in-memory baseline.
    let host_two = build_host("fh-turns-incomplete-2", &data_root).await;
    let turns = host_two
        .file_history()
        .list_turns(&project_id, None)
        .await
        .unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].id, turn_id);
    assert_eq!(turns[0].outcome, TurnOutcome::Interrupted);
    assert!(!turns[0].restorable_now());
    assert!(turns[0].incomplete_reason().is_some());

    let fetched = host_two
        .file_history()
        .get_turn(&project_id, &turn_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.outcome, TurnOutcome::Interrupted);

    let preview = host_two
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(!preview.restorable);
    assert!(
        preview
            .blockers
            .iter()
            .any(|blocker| blocker.contains("TURN_INTERRUPTED")),
        "blockers: {:?}",
        preview.blockers
    );
    assert!(preview.changes.is_empty());
    let err = host_two
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("TURN_INTERRUPTED"));
    assert_eq!(std::fs::read(&doc).unwrap(), b"in-flight");

    // Finishing the orphaned turn persists Interrupted, not a restorable record.
    let finished = host_two
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(finished.outcome, TurnOutcome::Interrupted);
    assert!(!finished.end_complete);
    assert!(!finished.restorable_now());
    assert!(finished.changes.is_empty());
    let listed = host_two
        .file_history()
        .list_turns(&project_id, None)
        .await
        .unwrap();
    assert_eq!(listed[0].outcome, TurnOutcome::Interrupted);

    // Unknown turn ids return TURN_NOT_FOUND for rollback and finish.
    let missing = host_two
        .file_history()
        .prepare_turn_rollback(&project_id, "turn-missing")
        .await
        .unwrap_err();
    assert!(
        error_text(&missing).contains("TURN_NOT_FOUND"),
        "expected TURN_NOT_FOUND, got {}",
        error_text(&missing)
    );
    let missing_finish = host_two
        .file_history()
        .finish_turn(&project_id, "turn-missing", TurnOutcome::Completed)
        .await
        .unwrap_err();
    assert!(
        error_text(&missing_finish).contains("TURN_NOT_FOUND"),
        "expected TURN_NOT_FOUND, got {}",
        error_text(&missing_finish)
    );
}

#[tokio::test]
async fn concurrent_apply_and_restore_are_serialized() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-concurrent");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    std::fs::write(&doc, b"baseline").unwrap();

    let host = build_host("fh-turns-concurrent", &data_root).await;
    let project_id = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();
    let turn_id = begin_and_finish(&host, &project_id, || {
        std::fs::write(&doc, b"turn content").unwrap();
    })
    .await;
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);

    let post_snapshot = host
        .file_history()
        .snapshot_file(
            &project_id,
            folder.id(),
            "doc.md",
            SnapshotSource::Manual,
            None,
            Some(human_actor()),
            Some("post-turn".to_owned()),
            false,
        )
        .await
        .unwrap()
        .expect("post snapshot");

    let file_history = host.file_history().clone();
    let pid_a = project_id.clone();
    let pid_b = project_id.clone();
    let turn_a = turn_id.clone();
    let plan_a = preview.plan_id.clone();
    let snap_b = post_snapshot.id.clone();

    let apply_task = {
        let file_history = file_history.clone();
        async move {
            file_history
                .apply_turn_rollback(&pid_a, &turn_a, &plan_a, false, Some(human_actor()))
                .await
        }
    };
    let restore_task = {
        let file_history = file_history.clone();
        async move {
            file_history
                .restore_file(&pid_b, &snap_b, Some(human_actor()))
                .await
        }
    };
    let (apply_res, restore_res) = tokio::join!(apply_task, restore_task);
    assert!(apply_res.is_ok(), "apply failed: {apply_res:?}");
    assert!(restore_res.is_ok(), "restore failed: {restore_res:?}");

    let final_bytes = std::fs::read(&doc).unwrap();
    assert!(
        final_bytes == b"baseline" || final_bytes == b"turn content",
        "workspace corrupted: {final_bytes:?}"
    );
    let after = host
        .file_history()
        .get_turn(&project_id, &turn_id)
        .await
        .unwrap()
        .unwrap();
    assert!(after.rolled_back_at.is_some());
}

#[tokio::test]
async fn acp_write_records_pre_write_snapshots_and_rejects_unsafe_targets() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-acp");
    let outside_dir = temp.path().join("outside-acp");
    std::fs::create_dir_all(workspace_dir.join("sub")).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("secret.txt"), b"outside secret").unwrap();

    let note = workspace_dir.join("note.txt");
    std::fs::write(&note, b"original").unwrap();

    let host = build_host("fh-turns-acp", &data_root).await;
    let project_id = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();
    let agent = agent_actor();

    let first = host
        .file_history()
        .acp_write_text_file(
            &project_id,
            folder.id(),
            "note.txt",
            "first write",
            Some("turn-acp".to_owned()),
            Some(agent.clone()),
        )
        .await
        .unwrap();
    assert!(!first.created);
    assert_eq!(first.rel_path, "note.txt");
    assert_eq!(first.written_bytes, "first write".len() as u64);
    assert_eq!(first.folder_id, *folder.id());
    let pre_one = first.pre_write_snapshot.expect("pre-write snapshot");
    assert_eq!(pre_one.source, SnapshotSource::AcpWrite);
    assert_eq!(pre_one.turn_id.as_deref(), Some("turn-acp"));
    assert_eq!(
        pre_one.actor.as_ref().and_then(|actor| actor.id()),
        Some("tars")
    );
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "first write");

    let second = host
        .file_history()
        .acp_write_text_file(
            &project_id,
            folder.id(),
            "note.txt",
            "second write",
            Some("turn-acp".to_owned()),
            Some(agent.clone()),
        )
        .await
        .unwrap();
    assert!(!second.created);
    let pre_two = second
        .pre_write_snapshot
        .expect("second pre-write snapshot");
    assert_ne!(pre_one.hash, pre_two.hash);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "second write");

    let history = host
        .file_history()
        .list_history(&project_id, Some(folder.id()), Some("note.txt"))
        .await
        .unwrap();
    let acp_records: Vec<_> = history
        .iter()
        .filter(|record| record.source == SnapshotSource::AcpWrite)
        .collect();
    assert_eq!(acp_records.len(), 2);
    for record in &acp_records {
        assert_eq!(record.turn_id.as_deref(), Some("turn-acp"));
        let actor = record.actor.as_ref().expect("actor recorded");
        assert_eq!(actor.kind(), CommandActorKind::Agent);
        assert_eq!(actor.id(), Some("tars"));
    }

    // Restoring each snapshot restores the content from before that write.
    host.file_history()
        .restore_file(&project_id, &pre_one.id, Some(human_actor()))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "original");
    host.file_history()
        .restore_file(&project_id, &pre_two.id, Some(human_actor()))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "first write");

    // New file creation records no pre-write snapshot.
    let created = host
        .file_history()
        .acp_write_text_file(
            &project_id,
            folder.id(),
            "fresh/nested.md",
            "hello nested",
            None,
            None,
        )
        .await
        .unwrap();
    assert!(created.created);
    assert!(created.pre_write_snapshot.is_none());
    assert_eq!(
        std::fs::read_to_string(workspace_dir.join("fresh/nested.md")).unwrap(),
        "hello nested"
    );

    // Outside relative path is rejected.
    let err = host
        .file_history()
        .acp_write_text_file(
            &project_id,
            folder.id(),
            "../escape.txt",
            "nope",
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("INVALID_REL_PATH"));
    assert!(!temp.path().join("escape.txt").exists());

    // Directory target is rejected.
    let err = host
        .file_history()
        .acp_write_text_file(&project_id, folder.id(), "sub", "nope", None, None)
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("TARGET_IS_DIRECTORY"));

    // Revoked folder id is rejected.
    let revoked = WorkspaceFolderId::new("folder-revoked");
    let err = host
        .file_history()
        .acp_write_text_file(&project_id, &revoked, "note.txt", "nope", None, None)
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("UNKNOWN_FOLDER"));

    #[cfg(unix)]
    {
        // Escaping intermediate symlink is rejected and never followed.
        std::os::unix::fs::symlink(&outside_dir, workspace_dir.join("escape")).unwrap();
        let err = host
            .file_history()
            .acp_write_text_file(
                &project_id,
                folder.id(),
                "escape/pwn.txt",
                "nope",
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            error_text(&err).contains("SYMLINK_ESCAPE"),
            "expected SYMLINK_ESCAPE, got {}",
            error_text(&err)
        );
        assert!(!outside_dir.join("pwn.txt").exists());

        // Target symlink is rejected and never followed.
        let link_path = workspace_dir.join("link.txt");
        std::os::unix::fs::symlink(outside_dir.join("secret.txt"), &link_path).unwrap();
        let err = host
            .file_history()
            .acp_write_text_file(&project_id, folder.id(), "link.txt", "nope", None, None)
            .await
            .unwrap_err();
        assert!(
            error_text(&err).contains("TARGET_IS_SYMLINK"),
            "expected TARGET_IS_SYMLINK, got {}",
            error_text(&err)
        );
        assert_eq!(
            std::fs::read(outside_dir.join("secret.txt")).unwrap(),
            b"outside secret"
        );
        assert!(
            std::fs::symlink_metadata(&link_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
}

#[tokio::test]
async fn list_files_snapshot_view_and_diff_lines() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-view");
    std::fs::create_dir_all(&workspace_dir).unwrap();

    let text = workspace_dir.join("text.md");
    std::fs::write(&text, b"line1\nline2\n").unwrap();
    let binary = workspace_dir.join("binary.bin");
    std::fs::write(&binary, [0xffu8, 0xfe, 0x80, 0x00]).unwrap();
    let big = workspace_dir.join("big.bin");
    std::fs::write(&big, vec![0x33u8; 100]).unwrap();
    let gone = workspace_dir.join("gone.md");
    std::fs::write(&gone, b"will be deleted\n").unwrap();

    let host = build_host("fh-turns-view", &data_root).await;
    host.file_history().set_max_file_bytes(64);
    let project_id = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let snap_text = host
        .file_history()
        .snapshot_file(
            &project_id,
            folder.id(),
            "text.md",
            SnapshotSource::Manual,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap()
        .unwrap();
    std::fs::write(&text, b"line1\nline2 changed\nline3\n").unwrap();
    let snap_text_two = host
        .file_history()
        .snapshot_file(
            &project_id,
            folder.id(),
            "text.md",
            SnapshotSource::Manual,
            None,
            None,
            Some("second".to_owned()),
            false,
        )
        .await
        .unwrap()
        .unwrap();
    let snap_binary = host
        .file_history()
        .snapshot_file(
            &project_id,
            folder.id(),
            "binary.bin",
            SnapshotSource::Manual,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap()
        .unwrap();
    let snap_big = host
        .file_history()
        .snapshot_file(
            &project_id,
            folder.id(),
            "big.bin",
            SnapshotSource::Manual,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(snap_big.oversized);

    let _snap_gone = host
        .file_history()
        .snapshot_file(
            &project_id,
            folder.id(),
            "gone.md",
            SnapshotSource::Manual,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap()
        .unwrap();
    std::fs::remove_file(&gone).unwrap();
    host.file_history()
        .scan_project(&project_id, ScanOptions::for_source(SnapshotSource::Manual))
        .await
        .unwrap();
    let deleted_record = host
        .file_history()
        .list_history(&project_id, Some(folder.id()), Some("gone.md"))
        .await
        .unwrap()
        .into_iter()
        .find(|record| record.kind == FileEntryKind::Deleted)
        .expect("deleted record");

    // list_files returns distinct sorted summaries with counts and latest record.
    let files: Vec<FileHistoryFileSummary> = host
        .file_history()
        .list_files(&project_id, Some(folder.id()))
        .await
        .unwrap();
    let names: Vec<&str> = files.iter().map(|file| file.rel_path.as_str()).collect();
    assert_eq!(names, vec!["big.bin", "binary.bin", "gone.md", "text.md"]);
    let text_summary = files
        .iter()
        .find(|file| file.rel_path == "text.md")
        .unwrap();
    assert_eq!(text_summary.version_count, 2);
    assert_eq!(text_summary.pinned_count, 0);
    assert_eq!(text_summary.latest_source, SnapshotSource::Manual);
    assert_eq!(text_summary.latest_kind, FileEntryKind::File);
    assert!(!text_summary.latest_recorded_at.is_empty());
    let big_summary = files
        .iter()
        .find(|file| file.rel_path == "big.bin")
        .unwrap();
    assert!(big_summary.latest_oversized);
    let gone_summary = files
        .iter()
        .find(|file| file.rel_path == "gone.md")
        .unwrap();
    assert_eq!(gone_summary.latest_kind, FileEntryKind::Deleted);
    let other_folder = host
        .file_history()
        .list_files(&project_id, Some(&WorkspaceFolderId::new("folder-other")))
        .await
        .unwrap();
    assert!(other_folder.is_empty());

    // Text snapshot view with live current text and diff.
    let view = host
        .file_history()
        .snapshot_view(&project_id, &snap_text.id, 1024)
        .await
        .unwrap();
    assert_eq!(view.record.id, snap_text.id);
    assert_eq!(view.text.as_deref(), Some("line1\nline2\n"));
    assert!(view.unavailable_reason.is_none());
    assert_eq!(
        view.current_text.as_deref(),
        Some("line1\nline2 changed\nline3\n")
    );
    assert!(view.current_available);
    assert!(!view.current_missing);
    assert_eq!(
        view.diff,
        diff_lines("line1\nline2\n", "line1\nline2 changed\nline3\n")
    );
    assert!(
        view.diff.iter().any(|line| {
            line.kind == mera_app_host::DiffLineKind::Equal && line.text == "line1"
        })
    );
    assert!(
        view.diff.iter().any(|line| {
            line.kind == mera_app_host::DiffLineKind::Added && line.text == "line3"
        })
    );

    // Deleted snapshot: empty old text; current absent then re-created.
    let deleted_view = host
        .file_history()
        .snapshot_view(&project_id, &deleted_record.id, 1024)
        .await
        .unwrap();
    assert!(deleted_view.text.is_none());
    assert!(deleted_view.unavailable_reason.is_none());
    assert!(deleted_view.current_missing);
    assert!(!deleted_view.current_available);
    assert!(deleted_view.diff.is_empty());
    std::fs::write(&gone, b"new content\n").unwrap();
    let deleted_current = host
        .file_history()
        .snapshot_view(&project_id, &deleted_record.id, 1024)
        .await
        .unwrap();
    assert_eq!(
        deleted_current.current_text.as_deref(),
        Some("new content\n")
    );
    assert!(deleted_current.current_available);
    assert_eq!(
        deleted_current.diff,
        vec![mera_app_host::TextDiffLine {
            kind: mera_app_host::DiffLineKind::Added,
            old_line: None,
            new_line: Some(1),
            text: "new content".to_owned(),
        }]
    );

    // Oversized snapshot and current file.
    let big_view = host
        .file_history()
        .snapshot_view(&project_id, &snap_big.id, 1024)
        .await
        .unwrap();
    assert!(big_view.text.is_none());
    assert_eq!(
        big_view.unavailable_reason.as_deref(),
        Some("OVERSIZED_NOT_RESTORABLE")
    );
    assert!(big_view.current_text.is_none());
    assert!(!big_view.current_available);
    assert!(!big_view.current_missing);
    assert!(big_view.diff.is_empty());

    // Binary content.
    let binary_view = host
        .file_history()
        .snapshot_view(&project_id, &snap_binary.id, 1024)
        .await
        .unwrap();
    assert!(binary_view.text.is_none());
    assert_eq!(
        binary_view.unavailable_reason.as_deref(),
        Some("BINARY_CONTENT")
    );

    // Text too large.
    let too_large = host
        .file_history()
        .snapshot_view(&project_id, &snap_text.id, 4)
        .await
        .unwrap();
    assert!(too_large.text.is_none());
    assert_eq!(
        too_large.unavailable_reason.as_deref(),
        Some("TEXT_TOO_LARGE")
    );
    assert!(too_large.current_text.is_none());
    assert!(!too_large.current_available);

    // Current file missing.
    std::fs::remove_file(&text).unwrap();
    let missing = host
        .file_history()
        .snapshot_view(&project_id, &snap_text_two.id, 1024)
        .await
        .unwrap();
    assert_eq!(
        missing.text.as_deref(),
        Some("line1\nline2 changed\nline3\n")
    );
    assert!(missing.current_missing);
    assert!(!missing.current_available);
    assert!(missing.current_text.is_none());
    assert!(missing.diff.is_empty());

    // Missing blob.
    let hash = snap_binary.hash.as_deref().unwrap();
    let blob = data_root
        .join("projects/default/history/blobs")
        .join(&hash[..2])
        .join(hash);
    assert!(blob.is_file());
    std::fs::remove_file(&blob).unwrap();
    let missing_blob = host
        .file_history()
        .snapshot_view(&project_id, &snap_binary.id, 1024)
        .await
        .unwrap();
    assert!(missing_blob.text.is_none());
    assert_eq!(
        missing_blob.unavailable_reason.as_deref(),
        Some("BLOB_MISSING")
    );

    // Unknown snapshot id is an error, not a panic.
    let unknown = host
        .file_history()
        .snapshot_view(
            &project_id,
            &mera_core::model::FileSnapshotId::new("snap-unknown"),
            1024,
        )
        .await
        .unwrap_err();
    assert!(error_text(&unknown).contains("SNAPSHOT_NOT_FOUND"));

    // diff_lines LCS behavior and bounded fallback.
    let diff = diff_lines("a\nb\nc\n", "a\nb changed\nc\nd\n");
    let rendered: Vec<(mera_app_host::DiffLineKind, Option<u32>, Option<u32>, &str)> = diff
        .iter()
        .map(|line| (line.kind, line.old_line, line.new_line, line.text.as_str()))
        .collect();
    assert_eq!(
        rendered,
        vec![
            (mera_app_host::DiffLineKind::Equal, Some(1), Some(1), "a"),
            (mera_app_host::DiffLineKind::Removed, Some(2), None, "b"),
            (
                mera_app_host::DiffLineKind::Added,
                None,
                Some(2),
                "b changed"
            ),
            (mera_app_host::DiffLineKind::Equal, Some(3), Some(3), "c"),
            (mera_app_host::DiffLineKind::Added, None, Some(4), "d"),
        ]
    );
    let big_old: String = (0..=mera_app_host::DIFF_MAX_LINES)
        .map(|index| format!("line-{index}\n"))
        .collect();
    let fallback = diff_lines(&big_old, "new\n");
    assert_eq!(fallback.len(), mera_app_host::DIFF_MAX_LINES + 1 + 1);
    assert!(
        fallback[..mera_app_host::DIFF_MAX_LINES + 1]
            .iter()
            .all(|line| line.kind == mera_app_host::DiffLineKind::Removed)
    );
    assert_eq!(
        fallback.last().unwrap().kind,
        mera_app_host::DiffLineKind::Added
    );
}

#[tokio::test]
async fn storage_pressure_still_detects_changes_and_rollback_restores_baseline() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-pressure");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    let baseline = b"baseline-content\n".to_vec();
    std::fs::write(&doc, &baseline).unwrap();

    let host = build_host("fh-turns-pressure", &data_root).await;
    let project_id = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let begin = host
        .file_history()
        .begin_turn(&project_id, None, None, Some(human_actor()))
        .await
        .unwrap();
    assert!(begin.baseline_complete);
    let turn_id = begin.id.clone();

    std::fs::write(&doc, b"changed-under-pressure\n").unwrap();

    host.storage_budget().calibrate().await.unwrap();
    host.storage_budget().set_budget(Some(1)).await.unwrap();
    assert!(host.storage_budget().is_under_pressure().await);

    let finished = host
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(finished.outcome, TurnOutcome::Completed);
    assert!(finished.end_complete);
    assert_eq!(finished.changes.len(), 1, "changes: {:?}", finished.changes);
    let change = &finished.changes[0];
    assert_eq!(change.rel_path, "doc.md");
    assert_eq!(change.change, TurnChangeKind::Modified);
    let after = change.after.as_ref().expect("after state recorded");
    assert!(
        after.hash.is_some(),
        "hash must be computed even without a stored blob"
    );
    assert!(
        change.after_snapshot_id.is_none(),
        "suppressed TurnEnd blob must not resolve an after snapshot id"
    );
    let history = host
        .file_history()
        .list_history(&project_id, Some(folder.id()), Some("doc.md"))
        .await
        .unwrap();
    assert!(
        !history
            .iter()
            .any(|record| record.source == SnapshotSource::TurnEnd),
        "TurnEnd blob must have been suppressed under pressure"
    );

    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);
    assert!(preview.conflicts.is_empty());
    let outcome = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            false,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(
        outcome
            .restored
            .iter()
            .any(|entry| entry.rel_path == "doc.md")
    );
    assert_eq!(std::fs::read(&doc).unwrap(), baseline);
}

/// A standalone budget service that has never been calibrated, so its cached
/// accounting still reports zero bytes until the first `status()` call scans disk.
async fn uncalibrated_budget_service(
    budget_root: &Path,
) -> (Arc<StorageBudgetService>, Arc<AppConfig>, AppPaths) {
    let app_paths = AppPaths::new(budget_root.join("data"));
    app_paths.ensure_all().await.unwrap();
    let config = Arc::new(AppConfig::new(app_paths.clone()));
    let service = Arc::new(StorageBudgetService::with_disk_space_provider(
        Arc::clone(&config),
        WorkerStoragePaths::new(budget_root.join("app-data")),
        ModStorePaths::new(budget_root.join("app-data")),
        Arc::new(PlentyDiskSpace),
    ));
    (service, config, app_paths)
}

/// Persist an explicit budget cap without going through `set_budget`, which
/// would calibrate the service and hide the uncalibrated state under test.
async fn set_explicit_cap_without_calibrating(config: &AppConfig, limit_bytes: u64) {
    config
        .config::<StorageBudgetConfig>()
        .unwrap()
        .update(|doc| {
            doc.limit_bytes = Some(limit_bytes);
        })
        .await
        .unwrap();
}

/// An uncalibrated budget service whose explicitly configured cap is already
/// exceeded must still suppress the `TurnEnd` capture. The pressure decision has
/// exactly one accounting source (`status()`), so a service that has not
/// calibrated yet cannot let a suppressed turn boundary through.
#[tokio::test]
async fn uncalibrated_over_budget_service_suppresses_turn_end_capture() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-uncalibrated-cap");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    let baseline = b"baseline-content\n".to_vec();
    std::fs::write(&doc, &baseline).unwrap();

    let host = build_host("fh-turns-uncalibrated-cap", &data_root).await;
    let project_id = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let begin = host
        .file_history()
        .begin_turn(&project_id, None, None, Some(human_actor()))
        .await
        .unwrap();
    assert!(begin.baseline_complete, "begin: {begin:?}");
    let turn_id = begin.id.clone();

    std::fs::write(&doc, b"changed-over-cap\n").unwrap();

    let (service, config, app_paths) =
        uncalibrated_budget_service(&temp.path().join("budget")).await;
    std::fs::write(app_paths.models_dir().join("seed.bin"), b"over-cap-seed").unwrap();
    set_explicit_cap_without_calibrating(&config, 1).await;
    // Stale cached accounting sees nothing yet, so this side of the budget still
    // says "no pressure"; only reading the real total reveals the exceeded cap.
    assert!(
        !service.is_under_pressure().await,
        "cached accounting cannot see the uncalibrated total"
    );
    host.file_history().set_storage_budget(Arc::clone(&service));

    let finished = host
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(finished.outcome, TurnOutcome::Completed);
    assert!(finished.end_complete);
    assert_eq!(finished.changes.len(), 1, "changes: {:?}", finished.changes);
    let change = &finished.changes[0];
    assert_eq!(change.rel_path, "doc.md");
    assert_eq!(change.change, TurnChangeKind::Modified);
    let after = change.after.as_ref().expect("after state recorded");
    assert!(
        after.hash.is_some(),
        "hash is computed without a stored blob"
    );
    assert!(
        change.after_snapshot_id.is_none(),
        "an exceeded explicit cap must suppress the TurnEnd blob: {change:?}"
    );
    let history = host
        .file_history()
        .list_history(&project_id, Some(folder.id()), Some("doc.md"))
        .await
        .unwrap();
    assert!(
        !history
            .iter()
            .any(|record| record.source == SnapshotSource::TurnEnd),
        "TurnEnd blob must have been suppressed: {history:?}"
    );

    // After that one calibration both the cached total and `status()` agree that
    // the explicit cap is exceeded.
    let status = service.status().await.unwrap();
    assert!(status.over_budget, "status: {status:?}");
    assert!(service.is_under_pressure().await);

    // The suppressed TurnEnd blob still leaves the turn restorable from baseline.
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);
    let outcome = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            false,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(
        outcome
            .restored
            .iter()
            .any(|entry| entry.rel_path == "doc.md")
    );
    assert_eq!(std::fs::read(&doc).unwrap(), baseline);
}

/// The mirror case: a stale cached total that exceeds the configured cap must not
/// suppress turn-boundary capture when the real, post-calibration total is below
/// the cap. `over_budget` from `status()` is the single authority.
#[tokio::test]
async fn stale_cached_total_over_cap_does_not_suppress_turn_end_capture() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-stale-cache");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    std::fs::write(&doc, b"baseline-content\n").unwrap();

    let host = build_host("fh-turns-stale-cache", &data_root).await;
    let project_id = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let begin = host
        .file_history()
        .begin_turn(&project_id, None, None, Some(human_actor()))
        .await
        .unwrap();
    assert!(begin.baseline_complete, "begin: {begin:?}");
    let turn_id = begin.id.clone();

    std::fs::write(&doc, b"changed-below-cap\n").unwrap();

    let (service, config, _app_paths) =
        uncalibrated_budget_service(&temp.path().join("budget")).await;
    // Inflated incremental accounting with no matching bytes on disk, plus a cap
    // far above the real (empty) managed roots.
    service.record_added(StorageCategory::Models, 1_000_000);
    set_explicit_cap_without_calibrating(&config, 100_000).await;
    assert!(
        service.is_under_pressure().await,
        "the stale cached total alone reports pressure"
    );
    host.file_history().set_storage_budget(Arc::clone(&service));

    let finished = host
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert!(finished.restorable_now(), "turn restorable: {finished:?}");
    assert_eq!(finished.changes.len(), 1, "changes: {:?}", finished.changes);
    let change = &finished.changes[0];
    assert_eq!(change.rel_path, "doc.md");
    assert!(
        change.after_snapshot_id.is_some(),
        "a stale cached total must not suppress the TurnEnd blob: {change:?}"
    );
    let history = host
        .file_history()
        .list_history(&project_id, Some(folder.id()), Some("doc.md"))
        .await
        .unwrap();
    let newest = history.first().expect("doc.md version history");
    assert_eq!(newest.source, SnapshotSource::TurnEnd, "newest: {newest:?}");
    let view = host
        .file_history()
        .snapshot_view(&project_id, &newest.id, 1024)
        .await
        .unwrap();
    assert_eq!(view.text.as_deref(), Some("changed-below-cap\n"));

    // The one-time calibration performed by the turn boundary decision leaves the
    // service calibrated and below the explicit cap.
    let status = service.status().await.unwrap();
    assert!(status.last_calibrated_at.is_some());
    assert!(!status.over_budget, "status: {status:?}");
    assert!(!service.is_under_pressure().await);
}

/// A host volume below the disk floor must not silently degrade turn boundaries:
/// the end-of-turn observation is the newest version of each changed file, and
/// only the user's configured budget cap may suppress that capture.
#[tokio::test]
async fn disk_floor_pressure_preserves_turn_end_records_and_after_snapshots() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-disk-floor");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let workspace_dir = std::fs::canonicalize(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    let baseline = b"line one\nline two\n".to_vec();
    std::fs::write(&doc, &baseline).unwrap();

    let host =
        build_host_on_disk("fh-turns-disk-floor", &data_root, Arc::new(TightDiskSpace)).await;
    let project_id = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    // Pressure comes from the host disk floor alone; no budget limit is configured.
    assert!(host.storage_budget().is_under_pressure().await);
    let status = host.storage_budget().status().await.unwrap();
    assert!(status.below_disk_floor);
    assert!(!status.over_budget);

    let begin = host
        .file_history()
        .begin_turn(&project_id, None, None, Some(human_actor()))
        .await
        .unwrap();
    assert!(begin.baseline_complete, "begin: {begin:?}");
    let turn_id = begin.id.clone();

    let changed = b"line one\nchanged line\n".to_vec();
    std::fs::write(&doc, &changed).unwrap();
    let added = workspace_dir.join("draft.txt");
    std::fs::write(&added, b"new file\n").unwrap();

    let finished = host
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert!(finished.restorable_now(), "turn restorable: {finished:?}");
    assert_eq!(finished.changes.len(), 2, "changes: {:?}", finished.changes);
    for change in &finished.changes {
        assert!(
            change.after_snapshot_id.is_some(),
            "the disk floor must not suppress a turn-end snapshot: {change:?}"
        );
    }

    // The end-of-turn observation is the newest recorded version of the file.
    let history = host
        .file_history()
        .list_history(&project_id, Some(folder.id()), Some("doc.md"))
        .await
        .unwrap();
    let newest = history.first().expect("doc.md version history");
    assert_eq!(
        newest.source,
        SnapshotSource::TurnEnd,
        "newest record: {newest:?}"
    );
    assert!(
        newest.recorded_at.as_str() >= history.last().unwrap().recorded_at.as_str(),
        "versions are newest first: {history:?}"
    );
    let view = host
        .file_history()
        .snapshot_view(&project_id, &newest.id, 1024)
        .await
        .unwrap();
    assert_eq!(view.text.as_deref(), Some("line one\nchanged line\n"));

    let files = host
        .file_history()
        .list_files(&project_id, Some(folder.id()))
        .await
        .unwrap();
    let doc_summary = files
        .iter()
        .find(|file| file.rel_path == "doc.md")
        .expect("doc.md summary");
    assert_eq!(doc_summary.latest_source, SnapshotSource::TurnEnd);
    assert_eq!(doc_summary.latest_kind, FileEntryKind::File);
    let added_summary = files
        .iter()
        .find(|file| file.rel_path == "draft.txt")
        .expect("draft.txt summary");
    assert_eq!(added_summary.latest_source, SnapshotSource::TurnEnd);

    // Opportunistic scans on the same host stay suppressed by the disk floor.
    let scratch = workspace_dir.join("scratch.txt");
    std::fs::write(&scratch, b"scratch content\n").unwrap();
    let scan = host
        .file_history()
        .scan_project(&project_id, ScanOptions::for_source(SnapshotSource::Manual))
        .await
        .unwrap();
    assert!(scan.skipped_over_budget > 0, "scan summary: {scan:?}");
    let after_scan = host
        .file_history()
        .list_history(&project_id, None, Some("scratch.txt"))
        .await
        .unwrap();
    assert!(
        after_scan.is_empty(),
        "a manual scan under disk pressure records nothing: {after_scan:?}"
    );

    // The recorded turn still rolls back to the baseline and trashes the added file.
    let trash = Arc::new(RecordingTrashMover::default());
    host.file_history().set_trash_mover(trash.clone());
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);
    assert!(
        preview.conflicts.is_empty(),
        "conflicts: {:?}",
        preview.conflicts
    );
    let outcome = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            false,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(
        outcome
            .restored
            .iter()
            .any(|entry| entry.rel_path == "doc.md")
    );
    assert_eq!(std::fs::read(&doc).unwrap(), baseline);
    assert!(!added.exists(), "rollback removes the file the turn added");
    assert_eq!(trash.take(), vec![added.clone()]);
}

/// The same disk-floor case across consecutive turns, a deleted file and two
/// workspace folders: every turn end stays the newest source for its files.
#[tokio::test]
async fn disk_floor_pressure_keeps_turn_end_latest_source_across_turns_and_deletions() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let first_dir = temp.path().join("workspace-first");
    let second_dir = temp.path().join("workspace-second");
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::create_dir_all(&second_dir).unwrap();
    let doc = first_dir.join("doc.md");
    std::fs::write(&doc, b"turn zero\n").unwrap();
    let gone = second_dir.join("gone.md");
    std::fs::write(&gone, b"deleted during turn one\n").unwrap();

    let host = build_host_on_disk(
        "fh-turns-disk-floor-two",
        &data_root,
        Arc::new(TightDiskSpace),
    )
    .await;
    let project_id = ProjectId::new("default");
    let first = host
        .project_service()
        .add_folder(&project_id, &first_dir)
        .await
        .unwrap();
    let second = host
        .project_service()
        .add_folder(&project_id, &second_dir)
        .await
        .unwrap();
    assert!(host.storage_budget().is_under_pressure().await);

    let begin_one = host
        .file_history()
        .begin_turn(
            &project_id,
            Some("topic-one".to_owned()),
            Some("turn-one".to_owned()),
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(begin_one.baseline_complete, "begin one: {begin_one:?}");
    std::fs::write(&doc, b"turn one\n").unwrap();
    std::fs::remove_file(&gone).unwrap();
    let finished_one = host
        .file_history()
        .finish_turn(&project_id, "turn-one", TurnOutcome::Completed)
        .await
        .unwrap();
    assert!(finished_one.restorable_now(), "turn one: {finished_one:?}");
    assert_eq!(
        finished_one.changes.len(),
        2,
        "changes: {:?}",
        finished_one.changes
    );
    let modified = finished_one
        .changes
        .iter()
        .find(|change| change.rel_path == "doc.md")
        .expect("doc.md change");
    assert_eq!(modified.change, TurnChangeKind::Modified);
    assert!(
        modified.after_snapshot_id.is_some(),
        "turn-end doc.md snapshot: {modified:?}"
    );
    let deleted = finished_one
        .changes
        .iter()
        .find(|change| change.rel_path == "gone.md")
        .expect("gone.md change");
    assert_eq!(deleted.change, TurnChangeKind::Deleted);
    assert!(
        deleted.before_snapshot_id.is_some(),
        "turn-start gone.md baseline: {deleted:?}"
    );

    let first_files = host
        .file_history()
        .list_files(&project_id, Some(first.id()))
        .await
        .unwrap();
    let doc_summary = first_files
        .iter()
        .find(|file| file.rel_path == "doc.md")
        .expect("doc.md summary");
    assert_eq!(doc_summary.latest_source, SnapshotSource::TurnEnd);
    let second_files = host
        .file_history()
        .list_files(&project_id, Some(second.id()))
        .await
        .unwrap();
    let gone_summary = second_files
        .iter()
        .find(|file| file.rel_path == "gone.md")
        .expect("gone.md summary");
    assert_eq!(gone_summary.latest_source, SnapshotSource::TurnEnd);
    assert_eq!(gone_summary.latest_kind, FileEntryKind::Deleted);

    // A second turn on the same file leaves its own end state on top.
    let begin_two = host
        .file_history()
        .begin_turn(
            &project_id,
            Some("topic-two".to_owned()),
            Some("turn-two".to_owned()),
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(begin_two.baseline_complete, "begin two: {begin_two:?}");
    std::fs::write(&doc, b"turn two\n").unwrap();
    let finished_two = host
        .file_history()
        .finish_turn(&project_id, "turn-two", TurnOutcome::Completed)
        .await
        .unwrap();
    assert!(finished_two.restorable_now(), "turn two: {finished_two:?}");
    assert_eq!(
        finished_two.changes.len(),
        1,
        "changes: {:?}",
        finished_two.changes
    );
    assert!(
        finished_two.changes[0].after_snapshot_id.is_some(),
        "turn-end snapshot: {:?}",
        finished_two.changes
    );

    let history = host
        .file_history()
        .list_history(&project_id, Some(first.id()), Some("doc.md"))
        .await
        .unwrap();
    let sources: Vec<SnapshotSource> = history.iter().map(|record| record.source).collect();
    assert_eq!(
        sources,
        vec![
            SnapshotSource::TurnEnd,
            SnapshotSource::TurnStart,
            SnapshotSource::TurnEnd,
            SnapshotSource::TurnStart,
        ],
        "one turn-start/turn-end pair per turn, newest first: {history:?}"
    );
    let newest_view = host
        .file_history()
        .snapshot_view(&project_id, &history[0].id, 1024)
        .await
        .unwrap();
    assert_eq!(newest_view.text.as_deref(), Some("turn two\n"));
    let files = host
        .file_history()
        .list_files(&project_id, Some(first.id()))
        .await
        .unwrap();
    let doc_summary = files
        .iter()
        .find(|file| file.rel_path == "doc.md")
        .expect("doc.md summary");
    assert_eq!(doc_summary.latest_source, SnapshotSource::TurnEnd);
    assert_eq!(doc_summary.version_count, 4);
}

#[tokio::test]
async fn rollback_recreates_removed_empty_dirs_and_prunes_created_dirs() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-dirs");
    std::fs::create_dir_all(workspace_dir.join("emptydir")).unwrap();
    let keep = workspace_dir.join("keep.md");
    std::fs::write(&keep, b"keep baseline").unwrap();
    let baseline_tree = collect_relative_tree(&workspace_dir);

    let host = build_host("fh-turns-dirs", &data_root).await;
    let trash = Arc::new(RecordingTrashMover::default());
    host.file_history().set_trash_mover(trash.clone());
    let project_id = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let begin = host
        .file_history()
        .begin_turn(&project_id, None, None, Some(human_actor()))
        .await
        .unwrap();
    let turn_id = begin.id.clone();

    std::fs::remove_dir(workspace_dir.join("emptydir")).unwrap();
    std::fs::create_dir_all(workspace_dir.join("createdempty")).unwrap();
    std::fs::create_dir_all(workspace_dir.join("newdir")).unwrap();
    std::fs::write(workspace_dir.join("newdir/held.txt"), b"held during turn").unwrap();
    std::fs::write(&keep, b"keep changed").unwrap();

    let finished = host
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert!(finished.restorable_now());
    assert!(
        finished
            .removed_dirs
            .iter()
            .any(|dir| dir.folder_id == *folder.id() && dir.rel_path == "emptydir")
    );
    assert!(
        finished
            .created_dirs
            .iter()
            .any(|dir| dir.rel_path == "createdempty")
    );
    assert!(
        finished
            .created_dirs
            .iter()
            .any(|dir| dir.rel_path == "newdir")
    );

    // A human file inside a created dir keeps that dir non-empty after rollback.
    std::fs::write(workspace_dir.join("newdir/human.txt"), b"human file").unwrap();

    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);
    assert!(preview.conflicts.is_empty());

    let outcome = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            false,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(
        outcome
            .trashed
            .iter()
            .any(|entry| entry.rel_path == "newdir/held.txt")
    );
    assert!(
        outcome
            .restored
            .iter()
            .any(|entry| entry.rel_path == "keep.md")
    );
    assert_eq!(std::fs::read(&keep).unwrap(), b"keep baseline");
    assert!(workspace_dir.join("emptydir").is_dir());
    assert!(!workspace_dir.join("createdempty").exists());
    assert!(workspace_dir.join("newdir/human.txt").is_file());
    assert!(!workspace_dir.join("newdir/held.txt").exists());

    let mut expected = baseline_tree;
    expected.insert("newdir".to_owned());
    expected.insert("newdir/human.txt".to_owned());
    assert_eq!(collect_relative_tree(&workspace_dir), expected);
}

#[tokio::test]
async fn empty_turn_without_folders_is_restorable_and_noop() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");

    let host = build_host("fh-turns-empty", &data_root).await;
    let project_id = ProjectId::new("default");
    // Ensure the default project exists but has no workspace folders.
    host.project_service()
        .create_project(
            ProjectId::new("empty-project"),
            ProjectMetadata::new(
                "Empty",
                "no folders",
                Timestamp::new("2026-01-01T00:00:00Z"),
                Timestamp::new("2026-01-01T00:00:00Z"),
            ),
        )
        .await
        .unwrap();

    let begin = host
        .file_history()
        .begin_turn(&ProjectId::new("empty-project"), None, None, None)
        .await
        .unwrap();
    assert!(begin.baseline_complete);
    assert_eq!(begin.start_scan, TurnScanState::Complete);
    assert!(begin.folders.is_empty());
    let finished = host
        .file_history()
        .finish_turn(
            &ProjectId::new("empty-project"),
            &begin.id,
            TurnOutcome::Completed,
        )
        .await
        .unwrap();
    assert!(finished.restorable_now());
    assert_eq!(finished.end_scan, TurnScanState::Complete);
    assert!(finished.changes.is_empty());

    let preview = host
        .file_history()
        .prepare_turn_rollback(&ProjectId::new("empty-project"), &begin.id)
        .await
        .unwrap();
    assert!(preview.restorable);
    assert!(preview.blockers.is_empty());
    assert!(preview.changes.is_empty());
    let outcome = host
        .file_history()
        .apply_turn_rollback(
            &ProjectId::new("empty-project"),
            &begin.id,
            &preview.plan_id,
            false,
            None,
        )
        .await
        .unwrap();
    assert!(outcome.restored.is_empty());
    assert!(outcome.trashed.is_empty());
    assert!(!outcome.rolled_back_at.is_empty());
    let _ = project_id;
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_type_and_target_changes_roll_back() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-symlinks");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    std::fs::write(&doc, b"doc").unwrap();
    let regular = workspace_dir.join("regular.txt");
    std::fs::write(&regular, b"regular baseline").unwrap();
    let link_to_file = workspace_dir.join("link-to-file");
    symlink("doc.md", &link_to_file).unwrap();
    let target_link = workspace_dir.join("target-link");
    symlink("doc.md", &target_link).unwrap();

    let host = build_host("fh-turns-symlink", &data_root).await;
    let trash = Arc::new(RecordingTrashMover::default());
    host.file_history().set_trash_mover(trash.clone());
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let begin = host
        .file_history()
        .begin_turn(&project_id, None, None, Some(human_actor()))
        .await
        .unwrap();
    let turn_id = begin.id.clone();

    // Symlink -> regular file (TypeChanged).
    std::fs::remove_file(&link_to_file).unwrap();
    std::fs::write(&link_to_file, b"now a regular file").unwrap();
    // Regular file -> symlink (TypeChanged).
    std::fs::remove_file(&regular).unwrap();
    symlink("doc.md", &regular).unwrap();
    // Symlink target change (Modified).
    std::fs::remove_file(&target_link).unwrap();
    symlink("dangling.md", &target_link).unwrap();

    let finished = host
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert!(finished.restorable_now(), "finished: {finished:?}");
    let kinds: BTreeMap<&str, TurnChangeKind> = finished
        .changes
        .iter()
        .map(|change| (change.rel_path.as_str(), change.change))
        .collect();
    assert_eq!(
        kinds.get("link-to-file"),
        Some(&TurnChangeKind::TypeChanged)
    );
    assert_eq!(kinds.get("regular.txt"), Some(&TurnChangeKind::TypeChanged));
    assert_eq!(kinds.get("target-link"), Some(&TurnChangeKind::Modified));

    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);
    assert!(
        preview.conflicts.is_empty(),
        "conflicts: {:?}",
        preview.conflicts
    );
    let actions: BTreeMap<&str, TurnRollbackAction> = preview
        .changes
        .iter()
        .map(|change| (change.rel_path.as_str(), change.action))
        .collect();
    assert_eq!(
        actions.get("link-to-file"),
        Some(&TurnRollbackAction::RestoreSymlink)
    );
    assert_eq!(
        actions.get("regular.txt"),
        Some(&TurnRollbackAction::RestoreFile)
    );
    assert_eq!(
        actions.get("target-link"),
        Some(&TurnRollbackAction::RestoreSymlink)
    );

    let outcome = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            false,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(
        outcome
            .restored
            .iter()
            .any(|entry| entry.rel_path == "link-to-file")
    );
    assert!(
        outcome
            .restored
            .iter()
            .any(|entry| entry.rel_path == "regular.txt")
    );
    assert!(
        outcome
            .restored
            .iter()
            .any(|entry| entry.rel_path == "target-link")
    );
    assert!(
        outcome
            .trashed
            .iter()
            .any(|entry| entry.rel_path == "link-to-file")
    );

    let link_meta = std::fs::symlink_metadata(&link_to_file).unwrap();
    assert!(link_meta.file_type().is_symlink());
    assert_eq!(
        std::fs::read_link(&link_to_file).unwrap().to_string_lossy(),
        "doc.md"
    );
    assert_eq!(std::fs::read(&regular).unwrap(), b"regular baseline");
    let target_meta = std::fs::symlink_metadata(&target_link).unwrap();
    assert!(target_meta.file_type().is_symlink());
    assert_eq!(
        std::fs::read_link(&target_link).unwrap().to_string_lossy(),
        "doc.md"
    );
    assert_eq!(std::fs::read(&doc).unwrap(), b"doc");
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_subdirectory_fails_turn_boundary_scans() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-unreadable");
    let locked = workspace_dir.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(workspace_dir.join("doc.md"), b"doc baseline").unwrap();
    std::fs::write(locked.join("secret.txt"), b"locked").unwrap();

    let host = build_host("fh-turns-unreadable", &data_root).await;
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    // Running as root ignores directory mode bits; skip when the lock is ineffective.
    let begin = {
        let _guard = DirPermGuard::new(&locked, 0o000);
        if std::fs::read_dir(&locked).is_ok() {
            return;
        }
        host.file_history()
            .begin_turn(
                &project_id,
                None,
                Some("turn-unreadable".to_owned()),
                Some(human_actor()),
            )
            .await
            .unwrap()
    };
    assert_eq!(begin.outcome, TurnOutcome::Failed);
    assert_eq!(begin.start_scan, TurnScanState::Failed);
    assert!(!begin.baseline_complete);
    assert!(!begin.end_complete);
    assert!(!begin.restorable_now());
    assert!(
        begin
            .incomplete_reason()
            .unwrap_or_default()
            .contains("BASELINE_SCAN_FAILED"),
        "reason: {:?}",
        begin.incomplete_reason()
    );

    // End boundary scans are equally strict: an unreadable subdirectory marks
    // the turn end scan failed instead of silently dropping its files.
    let begin = host
        .file_history()
        .begin_turn(&project_id, None, None, Some(human_actor()))
        .await
        .unwrap();
    assert!(begin.baseline_complete, "begin: {begin:?}");
    let turn_id = begin.id.clone();
    let finished = {
        let _guard = DirPermGuard::new(&locked, 0o000);
        host.file_history()
            .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
            .await
            .unwrap()
    };
    assert_eq!(finished.end_scan, TurnScanState::Failed);
    assert!(!finished.end_complete);
    assert!(!finished.restorable_now());
    assert!(
        finished
            .incomplete_reason()
            .unwrap_or_default()
            .contains("END_SCAN_FAILED"),
        "reason: {:?}",
        finished.incomplete_reason()
    );
}

#[tokio::test]
async fn rollback_trash_preflight_refusal_leaves_workspace_unchanged() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-trash-refuse");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    std::fs::write(&doc, b"baseline").unwrap();
    let added = workspace_dir.join("added.txt");

    let host = build_host("fh-turns-trash-refuse", &data_root).await;
    host.file_history()
        .set_trash_mover(Arc::new(FailingTrashMover));
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let turn_id = begin_and_finish(&host, &project_id, || {
        std::fs::write(&doc, b"turn content").unwrap();
        std::fs::write(&added, b"added content").unwrap();
    })
    .await;
    let before_tree = collect_relative_tree(&workspace_dir);
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);
    let history_before = host
        .file_history()
        .list_history(&project_id, None, None)
        .await
        .unwrap()
        .len();

    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            false,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("TRASH_FAILED"),
        "expected TRASH_FAILED, got {}",
        error_text(&err)
    );
    // Nothing was mutated and no PreRestore record was appended: the refusal
    // happened in the preflight pass before any workspace write.
    assert_eq!(std::fs::read(&doc).unwrap(), b"turn content");
    assert_eq!(std::fs::read(&added).unwrap(), b"added content");
    assert_eq!(collect_relative_tree(&workspace_dir), before_tree);
    let after = host
        .file_history()
        .get_turn(&project_id, &turn_id)
        .await
        .unwrap()
        .unwrap();
    assert!(after.rolled_back_at.is_none());
    let history_after = host
        .file_history()
        .list_history(&project_id, None, None)
        .await
        .unwrap()
        .len();
    assert_eq!(
        history_after, history_before,
        "refused preflight must not capture PreRestore snapshots"
    );

    // The same plan still applies once trash availability is restored.
    host.file_history()
        .set_trash_mover(Arc::new(RecordingTrashMover::default()));
    let outcome = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            false,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(
        outcome
            .trashed
            .iter()
            .any(|entry| entry.rel_path == "added.txt")
    );
    assert_eq!(std::fs::read(&doc).unwrap(), b"baseline");
    assert!(!added.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn rollback_restore_failure_compensates_already_applied_restores() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-compensate");
    let locked = workspace_dir.join("locked");
    std::fs::create_dir_all(workspace_dir.join("alpha")).unwrap();
    std::fs::create_dir_all(&locked).unwrap();
    let alpha = workspace_dir.join("alpha/a.txt");
    let beta = locked.join("b.txt");
    std::fs::write(&alpha, b"a baseline").unwrap();
    std::fs::write(&beta, b"b baseline").unwrap();

    let host = build_host("fh-turns-compensate", &data_root).await;
    let trash = Arc::new(RecordingTrashMover::default());
    host.file_history().set_trash_mover(trash);
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let turn_id = begin_and_finish(&host, &project_id, || {
        std::fs::write(&alpha, b"a turn").unwrap();
        std::fs::write(&beta, b"b turn").unwrap();
    })
    .await;
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);

    // Skip when mode bits are ineffective (root).
    let writable = {
        let _guard = DirPermGuard::new(&locked, 0o500);
        std::fs::File::create(locked.join(".probe")).is_ok()
    };
    if writable {
        let _ = std::fs::remove_file(locked.join(".probe"));
        return;
    }

    let result = {
        let _guard = DirPermGuard::new(&locked, 0o500);
        host.file_history()
            .apply_turn_rollback(
                &project_id,
                &turn_id,
                &preview.plan_id,
                false,
                Some(human_actor()),
            )
            .await
    };
    assert!(result.is_err(), "restore into a read-only dir must fail");
    // First restore (alpha) was applied and then reverted through its captured
    // PreRestore snapshot; the failing path keeps its pre-apply content.
    assert_eq!(std::fs::read(&alpha).unwrap(), b"a turn");
    assert_eq!(std::fs::read(&beta).unwrap(), b"b turn");
    let after = host
        .file_history()
        .get_turn(&project_id, &turn_id)
        .await
        .unwrap()
        .unwrap();
    assert!(after.rolled_back_at.is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn internal_symlinked_parent_blocks_rollback_restore_and_acp_writes() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-inner-link");
    let outside_dir = temp.path().join("outside-inner-link");
    let inner_dir = workspace_dir.join("dir");
    std::fs::create_dir_all(&inner_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    let inner = inner_dir.join("inner.txt");
    std::fs::write(&inner, b"inner baseline").unwrap();

    let host = build_host("fh-turns-inner-link", &data_root).await;
    host.file_history()
        .set_trash_mover(Arc::new(RecordingTrashMover::default()));
    let project_id = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();
    let snap = host
        .file_history()
        .snapshot_file(
            &project_id,
            folder.id(),
            "dir/inner.txt",
            SnapshotSource::Manual,
            None,
            Some(human_actor()),
            None,
            false,
        )
        .await
        .unwrap()
        .unwrap();

    let begin = host
        .file_history()
        .begin_turn(&project_id, None, None, Some(human_actor()))
        .await
        .unwrap();
    let turn_id = begin.id.clone();
    std::fs::write(&inner, b"inner turn").unwrap();
    let finished = host
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert!(finished.restorable_now(), "finished: {finished:?}");

    // Replace the tracked directory with an internal symlink to a real dir that
    // holds the same post-turn content: the old non-escaping check allowed it.
    let real_dir = workspace_dir.join("real");
    std::fs::create_dir_all(&real_dir).unwrap();
    std::fs::write(real_dir.join("inner.txt"), b"inner turn").unwrap();
    std::fs::remove_dir_all(&inner_dir).unwrap();
    symlink("real", &inner_dir).unwrap();

    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(!preview.restorable);
    assert!(
        preview
            .blockers
            .iter()
            .any(|blocker| blocker.contains("TARGET_PARENT_SYMLINK")
                || blocker.contains("SYMLINK_ESCAPE")),
        "blockers: {:?}",
        preview.blockers
    );
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("TURN_ROLLBACK_BLOCKED"));
    assert_eq!(
        std::fs::read(real_dir.join("inner.txt")).unwrap(),
        b"inner turn"
    );

    // Single-file restore refuses the internal symlinked parent too.
    let err = host
        .file_history()
        .restore_file(&project_id, &snap.id, Some(human_actor()))
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("TARGET_PARENT_SYMLINK"),
        "expected TARGET_PARENT_SYMLINK, got {}",
        error_text(&err)
    );
    assert_eq!(
        std::fs::read(real_dir.join("inner.txt")).unwrap(),
        b"inner turn"
    );

    // ACP write refuses the symlinked parent and creates no directories under it.
    let err = host
        .file_history()
        .acp_write_text_file(
            &project_id,
            folder.id(),
            "dir/nested/new.txt",
            "nope",
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("TARGET_PARENT_SYMLINK"),
        "expected TARGET_PARENT_SYMLINK, got {}",
        error_text(&err)
    );
    assert!(!real_dir.join("nested").exists());
    assert!(!real_dir.join("nested/new.txt").exists());
    assert!(!workspace_dir.join("dir/nested").exists());

    // An escaping symlinked parent is still rejected and no outside dirs are created.
    symlink(&outside_dir, workspace_dir.join("escape")).unwrap();
    let err = host
        .file_history()
        .acp_write_text_file(
            &project_id,
            folder.id(),
            "escape/newdir/new.txt",
            "nope",
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("SYMLINK_ESCAPE"),
        "expected SYMLINK_ESCAPE, got {}",
        error_text(&err)
    );
    assert!(!outside_dir.join("newdir").exists());

    // Snapshot view does not read current content through the symlinked parent.
    let view = host
        .file_history()
        .snapshot_view(&project_id, &snap.id, 1024)
        .await
        .unwrap();
    assert!(!view.current_available);
    assert!(view.current_text.is_none());
    assert!(!view.current_missing);
}

#[tokio::test]
async fn rolled_back_turn_cannot_be_prepared_or_applied_again() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-rolled-back");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    std::fs::write(&doc, b"baseline").unwrap();

    let host = build_host("fh-turns-rolled-back", &data_root).await;
    host.file_history()
        .set_trash_mover(Arc::new(RecordingTrashMover::default()));
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let turn_id = begin_and_finish(&host, &project_id, || {
        std::fs::write(&doc, b"turn content").unwrap();
    })
    .await;
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);
    let outcome = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            false,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read(&doc).unwrap(), b"baseline");

    let stored = host
        .file_history()
        .get_turn(&project_id, &turn_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.rolled_back_at.as_deref(),
        Some(outcome.rolled_back_at.as_str())
    );
    assert!(!stored.restorable_now());

    let second_preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(!second_preview.restorable);
    assert!(
        second_preview
            .blockers
            .iter()
            .any(|blocker| blocker.contains("TURN_ALREADY_ROLLED_BACK")),
        "blockers: {:?}",
        second_preview.blockers
    );
    assert!(second_preview.changes.is_empty());

    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &second_preview.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("TURN_ROLLBACK_BLOCKED"));
    assert!(
        error_text(&err).contains("TURN_ALREADY_ROLLED_BACK"),
        "expected TURN_ALREADY_ROLLED_BACK, got {}",
        error_text(&err)
    );
    assert_eq!(std::fs::read(&doc).unwrap(), b"baseline");
    let after = host
        .file_history()
        .get_turn(&project_id, &turn_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after.rolled_back_at.as_deref(),
        Some(outcome.rolled_back_at.as_str())
    );
}

#[cfg(unix)]
#[tokio::test]
async fn finish_turn_error_drops_active_baseline_and_lists_interrupted() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-finish-err");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    std::fs::write(workspace_dir.join("doc.md"), b"baseline").unwrap();

    let host = build_host("fh-turns-finish-err", &data_root).await;
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();
    let begin = host
        .file_history()
        .begin_turn(&project_id, None, Some("turn-finish-err".to_owned()), None)
        .await
        .unwrap();
    assert!(begin.baseline_complete);
    let turn_id = begin.id.clone();

    let turns_path = data_root.join("projects/default/history/turns.jsonl");
    assert!(turns_path.is_file(), "turns file: {}", turns_path.display());
    let original = std::fs::metadata(&turns_path).unwrap().permissions();
    std::fs::set_permissions(&turns_path, std::fs::Permissions::from_mode(0o444)).unwrap();
    if std::fs::OpenOptions::new()
        .append(true)
        .open(&turns_path)
        .is_ok()
    {
        std::fs::set_permissions(&turns_path, original).unwrap();
        return;
    }
    let finish_res = host
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await;
    std::fs::set_permissions(&turns_path, original).unwrap();
    assert!(finish_res.is_err(), "finish must fail: {finish_res:?}");

    // The active baseline is gone, so the persisted Running record normalizes
    // to Interrupted immediately instead of waiting for another finish call.
    let listed = host
        .file_history()
        .list_turns(&project_id, None)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, turn_id);
    assert_eq!(listed[0].outcome, TurnOutcome::Interrupted);
    assert!(!listed[0].restorable_now());

    let finished = host
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(finished.outcome, TurnOutcome::Interrupted);
    assert!(!finished.end_complete);
}

#[tokio::test]
async fn duplicate_turn_id_is_rejected_without_replacing_baseline() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-dup-turn");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    std::fs::write(&doc, b"baseline").unwrap();

    let host = build_host("fh-turns-dup", &data_root).await;
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let first = host
        .file_history()
        .begin_turn(
            &project_id,
            None,
            Some("turn-dup".to_owned()),
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(first.baseline_complete);

    // An active turn with the same id is a conflict and must not replace the
    // in-memory baseline or append a second Running record.
    let err = host
        .file_history()
        .begin_turn(
            &project_id,
            None,
            Some("turn-dup".to_owned()),
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("TURN_ID_CONFLICT"),
        "expected TURN_ID_CONFLICT, got {}",
        error_text(&err)
    );

    std::fs::write(&doc, b"turn content").unwrap();
    let finished = host
        .file_history()
        .finish_turn(&project_id, &first.id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert!(finished.restorable_now(), "finished: {finished:?}");
    assert_eq!(finished.changes.len(), 1);
    assert_eq!(finished.changes[0].rel_path, "doc.md");

    // A terminal record also blocks reusing a caller-supplied id.
    let err = host
        .file_history()
        .begin_turn(
            &project_id,
            None,
            Some("turn-dup".to_owned()),
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("TURN_ID_CONFLICT"),
        "expected TURN_ID_CONFLICT, got {}",
        error_text(&err)
    );
    let turns = host
        .file_history()
        .list_turns(&project_id, None)
        .await
        .unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].id, "turn-dup");
    assert_eq!(turns[0].outcome, TurnOutcome::Completed);

    // Unspecified ids are generated and never collide with the existing turn.
    let generated = host
        .file_history()
        .begin_turn(&project_id, None, None, Some(human_actor()))
        .await
        .unwrap();
    assert_ne!(generated.id, "turn-dup");
    assert!(generated.baseline_complete);
}

#[tokio::test]
async fn cancelled_begin_turn_scan_records_incomplete_baseline() {
    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-cancel-turn");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    std::fs::write(workspace_dir.join("doc.md"), b"baseline").unwrap();

    let host = build_host("fh-turns-cancel", &data_root).await;
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();

    let token = CancelToken::new();
    token.cancel();
    let record = host
        .file_history()
        .begin_turn_with_cancel(
            &project_id,
            None,
            Some("turn-cancelled".to_owned()),
            Some(human_actor()),
            token,
        )
        .await
        .unwrap();
    assert_eq!(record.start_scan, TurnScanState::Cancelled);
    assert_eq!(record.outcome, TurnOutcome::Failed);
    assert!(!record.baseline_complete);
    assert!(!record.restorable_now());
    assert!(
        record
            .incomplete_reason()
            .unwrap_or_default()
            .contains("BASELINE_SCAN_CANCELLED"),
        "reason: {:?}",
        record.incomplete_reason()
    );
    assert!(
        !host
            .file_history()
            .cancel_turn_scan(&project_id, "turn-cancelled")
    );
    assert!(
        !host
            .file_history()
            .cancel_turn_scan(&project_id, "turn-missing")
    );

    // The service still scans normally for a fresh turn.
    let ok = host
        .file_history()
        .begin_turn(&project_id, None, None, Some(human_actor()))
        .await
        .unwrap();
    assert!(ok.baseline_complete, "begin: {ok:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn bash_shell_turn_rollback_restores_bytes_and_tree() {
    use std::process::Command;

    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-shell");
    std::fs::create_dir_all(workspace_dir.join("sub")).unwrap();
    let doc = workspace_dir.join("doc.md");
    let doc_baseline = b"# Title\n\nline two\n".to_vec();
    std::fs::write(&doc, &doc_baseline).unwrap();
    let docx = workspace_dir.join("report.docx");
    let docx_baseline = b"PK\x03\x04\x00\x00docx-baseline\x00\x01\x02".to_vec();
    std::fs::write(&docx, &docx_baseline).unwrap();
    let one_baseline = b"nested one".to_vec();
    let two_baseline = vec![0u8, 1, 2, 3, 4, 5, 0, 9];
    std::fs::write(workspace_dir.join("sub/one.txt"), &one_baseline).unwrap();
    std::fs::write(workspace_dir.join("sub/two.bin"), &two_baseline).unwrap();
    let baseline_tree = collect_relative_tree(&workspace_dir);

    let host = build_host("fh-turns-shell", &data_root).await;
    let trash = Arc::new(RecordingTrashMover::default());
    host.file_history().set_trash_mover(trash.clone());
    let project_id = ProjectId::new("default");
    host.project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();
    let canonical_root = std::fs::canonicalize(&workspace_dir).unwrap();

    let begin = host
        .file_history()
        .begin_turn(
            &project_id,
            Some("topic".to_owned()),
            None,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(begin.baseline_complete);
    let turn_id = begin.id.clone();

    let status = Command::new("/bin/sh")
        .arg("-c")
        .arg(
            "printf '# changed by shell\\n' > doc.md && \
             printf 'PK\\003\\004shell-docx\\000\\377\\001\\002' > report.docx && \
             rm -rf sub && \
             printf 'created by shell' > created.txt",
        )
        .current_dir(&canonical_root)
        .status()
        .unwrap();
    assert!(status.success(), "shell mutation failed: {status:?}");

    let finished = host
        .file_history()
        .finish_turn(&project_id, &turn_id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert!(finished.restorable_now(), "finished: {finished:?}");
    let kinds: BTreeMap<&str, TurnChangeKind> = finished
        .changes
        .iter()
        .map(|change| (change.rel_path.as_str(), change.change))
        .collect();
    assert_eq!(kinds.get("doc.md"), Some(&TurnChangeKind::Modified));
    assert_eq!(kinds.get("report.docx"), Some(&TurnChangeKind::Modified));
    assert_eq!(kinds.get("sub/one.txt"), Some(&TurnChangeKind::Deleted));
    assert_eq!(kinds.get("sub/two.bin"), Some(&TurnChangeKind::Deleted));
    assert_eq!(kinds.get("created.txt"), Some(&TurnChangeKind::Added));

    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &turn_id)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);
    assert!(preview.conflicts.is_empty());
    let outcome = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &turn_id,
            &preview.plan_id,
            false,
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(!outcome.rolled_back_at.is_empty());

    assert_eq!(std::fs::read(&doc).unwrap(), doc_baseline);
    assert_eq!(std::fs::read(&docx).unwrap(), docx_baseline);
    assert_eq!(
        std::fs::read(workspace_dir.join("sub/one.txt")).unwrap(),
        one_baseline
    );
    assert_eq!(
        std::fs::read(workspace_dir.join("sub/two.bin")).unwrap(),
        two_baseline
    );
    assert!(!workspace_dir.join("created.txt").exists());
    assert_eq!(collect_relative_tree(&workspace_dir), baseline_tree);
    assert_eq!(trash.take(), vec![canonical_root.join("created.txt")]);
}

#[cfg(unix)]
#[tokio::test]
async fn root_symlink_replacement_is_refused_by_all_entry_points() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    let data_root = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace-root-link");
    let backup_dir = temp.path().join("workspace-root-backup");
    let outside_dir = temp.path().join("outside-root");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    let doc = workspace_dir.join("doc.md");
    std::fs::write(&doc, b"baseline").unwrap();
    std::fs::write(outside_dir.join("doc.md"), b"outside sentinel").unwrap();
    let outside_tree = collect_relative_tree(&outside_dir);

    let host = build_host("fh-turns-root-link", &data_root).await;
    host.file_history()
        .set_trash_mover(Arc::new(RecordingTrashMover::default()));
    let project_id = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project_id, &workspace_dir)
        .await
        .unwrap();
    let canonical_root = std::fs::canonicalize(&workspace_dir).unwrap();

    let snap = host
        .file_history()
        .snapshot_file(
            &project_id,
            folder.id(),
            "doc.md",
            SnapshotSource::Manual,
            None,
            Some(human_actor()),
            None,
            false,
        )
        .await
        .unwrap()
        .unwrap();
    let completed = begin_and_finish(&host, &project_id, || {
        std::fs::write(&doc, b"turn content").unwrap();
    })
    .await;
    let preview = host
        .file_history()
        .prepare_turn_rollback(&project_id, &completed)
        .await
        .unwrap();
    assert!(preview.restorable, "blockers: {:?}", preview.blockers);
    let active = host
        .file_history()
        .begin_turn(
            &project_id,
            None,
            Some("turn-active-root".to_owned()),
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(active.baseline_complete);

    // Replace the recorded workspace root with a symlink to another directory.
    std::fs::rename(&workspace_dir, &backup_dir).unwrap();
    symlink(&outside_dir, &workspace_dir).unwrap();

    // A new turn's baseline scan refuses the replaced root.
    let after_swap = host
        .file_history()
        .begin_turn(
            &project_id,
            None,
            Some("turn-after-swap".to_owned()),
            Some(human_actor()),
        )
        .await
        .unwrap();
    assert!(!after_swap.baseline_complete);
    assert_eq!(after_swap.start_scan, TurnScanState::Failed);
    assert_eq!(after_swap.outcome, TurnOutcome::Failed);
    assert!(!after_swap.restorable_now());

    // The end scan of a turn begun before the swap fails as well.
    let finished = host
        .file_history()
        .finish_turn(&project_id, &active.id, TurnOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(finished.end_scan, TurnScanState::Failed);
    assert!(!finished.end_complete);
    assert!(!finished.restorable_now());

    // Preview reports the replaced root and apply refuses without touching it.
    let blocked = host
        .file_history()
        .prepare_turn_rollback(&project_id, &completed)
        .await
        .unwrap();
    assert!(!blocked.restorable);
    assert!(
        blocked
            .blockers
            .iter()
            .any(|blocker| blocker.contains("FOLDER_ROOT_REPLACED")),
        "blockers: {:?}",
        blocked.blockers
    );
    let err = host
        .file_history()
        .apply_turn_rollback(
            &project_id,
            &completed,
            &preview.plan_id,
            true,
            Some(human_actor()),
        )
        .await
        .unwrap_err();
    assert!(error_text(&err).contains("TURN_ROLLBACK_BLOCKED"));
    assert!(
        error_text(&err).contains("FOLDER_ROOT_REPLACED"),
        "expected FOLDER_ROOT_REPLACED, got {}",
        error_text(&err)
    );

    // Single-file restore, snapshot capture, ACP write and view refuse the root.
    let err = host
        .file_history()
        .restore_file(&project_id, &snap.id, Some(human_actor()))
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("FOLDER_ROOT_REPLACED"),
        "expected FOLDER_ROOT_REPLACED, got {}",
        error_text(&err)
    );
    let err = host
        .file_history()
        .snapshot_file(
            &project_id,
            folder.id(),
            "doc.md",
            SnapshotSource::Manual,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("FOLDER_ROOT_REPLACED"),
        "expected FOLDER_ROOT_REPLACED, got {}",
        error_text(&err)
    );
    let err = host
        .file_history()
        .acp_write_text_file(&project_id, folder.id(), "doc.md", "pwned", None, None)
        .await
        .unwrap_err();
    assert!(
        error_text(&err).contains("FOLDER_ROOT_REPLACED"),
        "expected FOLDER_ROOT_REPLACED, got {}",
        error_text(&err)
    );
    let view = host
        .file_history()
        .snapshot_view(&project_id, &snap.id, 1024)
        .await
        .unwrap();
    assert!(!view.current_available);
    assert!(view.current_text.is_none());

    // The outside directory is untouched and the recorded root still links to it.
    assert_eq!(
        std::fs::read(outside_dir.join("doc.md")).unwrap(),
        b"outside sentinel"
    );
    assert_eq!(collect_relative_tree(&outside_dir), outside_tree);
    assert!(
        std::fs::symlink_metadata(&canonical_root)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let _ = backup_dir;
}
