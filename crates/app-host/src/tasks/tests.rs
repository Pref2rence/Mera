use super::*;
use crate::{WorkspaceHost, WorkspaceScope};
use mera_core::{command::CommandActorKind, event::Timestamp, project::ProjectMetadata};
use std::{fs, path::Path, time::Duration};

fn actor() -> CommandActor {
    CommandActor::new(CommandActorKind::Agent).with_id("tars")
}

async fn open(root: &Path) -> WorkspaceHost {
    WorkspaceHost::try_with_defaults(WorkspaceScope::new("task-test"), root)
        .await
        .unwrap()
}

async fn wait(host: &WorkspaceHost, task: &TaskRecord, state: TaskState) -> TaskRecord {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let record = host
                .task_service()
                .get(&task.project, &task.id)
                .await
                .unwrap();
            if record.state == state {
                return record;
            }
            assert!(!record.state.is_terminal(), "{record:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("task transition")
}

async fn create(host: &WorkspaceHost, name: &str) -> ProjectId {
    let id = ProjectId::new(name);
    let time = Timestamp::new("2026-12-18T00:00:00Z");
    host.project_service()
        .create_project(
            id.clone(),
            ProjectMetadata::new(name, "", time.clone(), time),
        )
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn fifo_cancellation_and_workspace_capacity() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let service = host.task_service();
    let a = ProjectId::new("default");
    let b = create(&host, "b").await;
    let c = create(&host, "c").await;
    let first = service.submit(&a, actor(), TaskKind::Wait).await.unwrap();
    let second = service.submit(&b, actor(), TaskKind::Wait).await.unwrap();
    wait(&host, &first, TaskState::Running).await;
    wait(&host, &second, TaskState::Running).await;
    let next = service
        .submit(&a, actor(), TaskKind::BoardSummary)
        .await
        .unwrap();
    let last = service
        .submit(&c, actor(), TaskKind::BoardSummary)
        .await
        .unwrap();
    assert_eq!(
        service.get(&c, &last.id).await.unwrap().state,
        TaskState::Queued
    );
    assert!(service.get(&b, &first.id).await.is_err());
    assert!(service.cancel(&c, &next.id).await.is_err());
    assert_eq!(
        service.cancel(&b, &second.id).await.unwrap().state,
        TaskState::Cancelled
    );
    let done = wait(&host, &last, TaskState::Completed).await;
    assert_eq!(
        done.result,
        Some(TaskResult::BoardSummary {
            version: DocumentVersion::new(0),
            items: 0
        })
    );
    assert_eq!(service.cancel(&c, &last.id).await.unwrap(), done);
    assert_eq!(
        service.get(&a, &next.id).await.unwrap().state,
        TaskState::Queued
    );
    assert_eq!(
        service.cancel(&a, &next.id).await.unwrap().state,
        TaskState::Cancelled
    );
    assert_eq!(
        service.cancel(&a, &first.id).await.unwrap().state,
        TaskState::Cancelled
    );
    host.shutdown().await;
    assert!(
        service
            .submit(&a, actor(), TaskKind::BoardSummary)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn recovery_marks_interrupted_and_only_runs_queued() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let project = ProjectId::new("default");
    let first = host
        .task_service()
        .submit(&project, actor(), TaskKind::Wait)
        .await
        .unwrap();
    wait(&host, &first, TaskState::Running).await;
    let next = host
        .task_service()
        .submit(&project, actor(), TaskKind::BoardSummary)
        .await
        .unwrap();
    let path = host
        .project_service()
        .project_dir(&project)
        .join("tasks.json");
    let crash = fs::read(&path).unwrap();
    host.shutdown().await;
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["records"][0]["failure"], "Interrupted");
    assert_eq!(saved["records"][1]["state"], "Queued");
    fs::write(&path, crash).unwrap();
    let restored = open(root.path()).await;
    // Observe the disk before making any API call that could lazily start work.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            if saved["records"][1]["state"] == "Completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let rows = restored.task_service().list(&project).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].failure, Some(TaskFailure::Interrupted));
    assert_eq!(rows[0].id, first.id);
    assert_eq!(rows[1].id, next.id);
    assert_eq!(rows[1].actor, actor());
    restored.shutdown().await;
    let reopened = open(root.path()).await;
    assert_eq!(reopened.task_service().list(&project).await.unwrap(), rows);
    reopened.shutdown().await;
}

#[tokio::test]
async fn exclusive_ownership_and_project_deletion() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let p = create(&host, "discard").await;
    let task = host
        .task_service()
        .submit(&p, actor(), TaskKind::Wait)
        .await
        .unwrap();
    wait(&host, &task, TaskState::Running).await;
    let other = open(root.path()).await;
    assert!(other.task_service().list(&p).await.is_err());
    assert!(other.delete_project(&p).await.is_err());
    host.delete_project(&p).await.unwrap();
    assert!(host.task_service().list(&p).await.is_err());
    assert!(!host.project_service().project_dir(&p).exists());
    let recreated = create(&host, "discard").await;
    assert!(
        host.task_service()
            .list(&recreated)
            .await
            .unwrap()
            .is_empty()
    );
    other.shutdown().await;
    host.shutdown().await;
}

#[tokio::test]
async fn damaged_queue_is_preserved_and_other_projects_can_run() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let p = ProjectId::new("default");
    let path = host.project_service().project_dir(&p).join("tasks.json");
    fs::write(&path, b"invalid").unwrap();
    assert!(
        host.task_service()
            .submit(&p, actor(), TaskKind::BoardSummary)
            .await
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), b"invalid");
    assert!(
        host.task_service()
            .list(&ProjectId::new(".."))
            .await
            .is_err()
    );
    let other = create(&host, "ok").await;
    let task = host
        .task_service()
        .submit(&other, actor(), TaskKind::BoardSummary)
        .await
        .unwrap();
    wait(&host, &task, TaskState::Completed).await;
    host.shutdown().await;
}

#[tokio::test]
async fn failed_write_does_not_publish_an_uncommitted_record() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let p = ProjectId::new("default");
    let service = host.task_service();
    assert!(service.list(&p).await.unwrap().is_empty());
    let path = host.project_service().project_dir(&p).join("tasks.json");
    fs::create_dir(&path).unwrap();
    assert!(
        service
            .submit(&p, actor(), TaskKind::BoardSummary)
            .await
            .is_err()
    );
    fs::remove_dir(path).unwrap();
    assert!(service.list(&p).await.unwrap().is_empty());
    let task = service
        .submit(&p, actor(), TaskKind::BoardSummary)
        .await
        .unwrap();
    wait(&host, &task, TaskState::Completed).await;
    host.shutdown().await;
}

#[tokio::test]
async fn missing_board_fails_only_that_task() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let p = ProjectId::new("default");
    let path = host.board_service().board_path(&p);
    let board = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    let failed = host
        .task_service()
        .submit(&p, actor(), TaskKind::BoardSummary)
        .await
        .unwrap();
    assert_eq!(
        wait(&host, &failed, TaskState::Failed).await.failure,
        Some(TaskFailure::BoardUnavailable)
    );
    fs::write(path, board).unwrap();
    let next = host
        .task_service()
        .submit(&p, actor(), TaskKind::BoardSummary)
        .await
        .unwrap();
    wait(&host, &next, TaskState::Completed).await;
    host.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn moved_project_is_not_recreated_or_written_through_a_link() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let project = ProjectId::new("default");
    let path = host.project_service().project_dir(&project);
    let moved = root.path().join("moved");
    let service = host.task_service();
    assert!(service.list(&project).await.unwrap().is_empty());
    fs::rename(&path, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &path).unwrap();
    assert!(
        service
            .submit(&project, actor(), TaskKind::BoardSummary)
            .await
            .is_err()
    );
    assert!(!moved.join("tasks.json").exists());
    fs::remove_file(&path).unwrap();
    assert!(service.list(&project).await.is_err());
    assert!(!path.exists());
    host.shutdown().await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn approved_shell_is_one_use_and_never_replayed() {
    use crate::offline::{ApprovedCommand, OfflineRoot};
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let project = ProjectId::new("default");
    let folder = host
        .project_service()
        .add_folder(&project, cwd.path())
        .await
        .unwrap();
    let service = host.task_service();
    let grant = |script: &str| {
        ApprovedCommand::new(
            project.clone(),
            OfflineRoot::new(cwd.path().canonicalize().unwrap(), vec![]).unwrap(),
            vec![folder.clone()],
            script.to_owned(),
            service.command_scope(),
        )
        .unwrap()
    };
    assert!(
        service
            .submit(&project, actor(), TaskKind::OfflineShell)
            .await
            .is_err()
    );
    let task = service
        .submit_approved(actor(), grant("echo private-marker"))
        .await
        .unwrap();
    wait(&host, &task, TaskState::Completed).await;
    let keyed = |script: &str| {
        service.submit_hosted(
            &project,
            actor(),
            "shell-request",
            Some(grant(script)),
            Default::default(),
        )
    };
    let first = keyed("true").await.unwrap();
    assert_eq!(first.id, keyed("true").await.unwrap().id);
    assert!(keyed("false").await.is_err());
    assert!(
        service
            .submit_hosted(&project, actor(), "shell-request", None, Default::default())
            .await
            .is_err()
    );
    let sleeping = service
        .submit_approved(actor(), grant("sleep 12"))
        .await
        .unwrap();
    wait(&host, &sleeping, TaskState::Running).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let queued = service
        .submit_approved(actor(), grant("echo private-marker"))
        .await
        .unwrap();
    let path = host
        .project_service()
        .project_dir(&project)
        .join("tasks.json");
    let crash = fs::read_to_string(&path).unwrap();
    assert!(!crash.contains("private-marker"));
    assert!(!crash.contains("sleep 12"));
    assert_eq!(
        service.cancel(&project, &queued.id).await.unwrap().state,
        TaskState::Cancelled
    );
    let stopped = tokio::time::timeout(
        Duration::from_secs(4),
        service.cancel(&project, &sleeping.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(stopped.state, TaskState::Cancelled);
    let blocker = service
        .submit(&project, actor(), TaskKind::Wait)
        .await
        .unwrap();
    let stale = service
        .submit_approved(actor(), grant("true"))
        .await
        .unwrap();
    service.revoke_command_scope();
    service.cancel(&project, &blocker.id).await.unwrap();
    assert_eq!(
        wait(&host, &stale, TaskState::Failed).await.failure,
        Some(TaskFailure::ApprovalExpired)
    );
    host.shutdown().await;
    fs::write(path, crash).unwrap();
    let restored = open(root.path()).await;
    let rows = restored.task_service().list(&project).await.unwrap();
    assert_eq!(rows[2].failure, Some(TaskFailure::Interrupted));
    assert_eq!(rows[3].failure, Some(TaskFailure::ApprovalExpired));
    restored.shutdown().await;
}

#[tokio::test]
async fn hosted_request_is_atomic_scoped_and_survives_restart() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let a = ProjectId::new("default");
    let b = create(&host, "other").await;
    let service = host.task_service();
    let stop = tokio_util::sync::CancellationToken::new();
    stop.cancel();
    assert!(
        service
            .submit_hosted(
                &a,
                actor(),
                "cancelled",
                None,
                TaskTurn { stop, origin: None }
            )
            .await
            .is_err()
    );
    let submit = || service.submit_hosted(&a, actor(), "key", None, Default::default());
    let (first, retry) = tokio::join!(submit(), submit());
    let id = first.unwrap().id;
    assert_eq!(retry.unwrap().id, id);
    assert_eq!(service.list(&a).await.unwrap().len(), 1);
    assert!(service.get(&b, &id).await.is_err());
    assert_ne!(
        service
            .submit_hosted(&b, actor(), "key", None, Default::default())
            .await
            .unwrap()
            .id,
        id
    );
    host.shutdown().await;
    let restored = open(root.path()).await;
    let retry = restored
        .task_service()
        .submit_hosted(&a, actor(), "key", None, Default::default())
        .await
        .unwrap();
    assert_eq!(retry.id, id);
    restored.shutdown().await;
}

fn artifact_entries(dir: &Path) -> usize {
    fs::read_dir(dir)
        .map(|entries| entries.count())
        .unwrap_or(0)
}

#[tokio::test]
async fn legacy_records_without_origin_remain_accessible_and_preserved() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let project = ProjectId::new("default");
    let path = host
        .project_service()
        .project_dir(&project)
        .join("tasks.json");
    host.shutdown().await;
    // Journal written before `origin`, `request` and `daily` existed.
    let legacy = r#"{
      "version": 1,
      "next": 4,
      "records": [
        {
          "id": "legacy-completed",
          "project": "default",
          "actor": {"kind": "Human", "id": "legacy-human", "label": "Legacy"},
          "kind": "BoardSummary",
          "state": "Completed",
          "created_ms": 1700000000000,
          "updated_ms": 1700000000100,
          "result": {"BoardSummary": {"version": 3, "items": 2}},
          "failure": null
        },
        {
          "id": "legacy-failed",
          "project": "default",
          "actor": {"kind": "Agent", "id": "tars", "label": null},
          "kind": "BoardSummary",
          "state": "Failed",
          "created_ms": 1700000000200,
          "updated_ms": 1700000000300,
          "result": null,
          "failure": "BoardUnavailable"
        },
        {
          "id": "legacy-cancelled",
          "project": "default",
          "actor": {"kind": "System", "id": null, "label": null},
          "kind": "BoardSummary",
          "state": "Cancelled",
          "created_ms": 1700000000400,
          "updated_ms": 1700000000500,
          "result": null,
          "failure": null
        }
      ]
    }"#;
    fs::write(&path, legacy).unwrap();
    let restored = open(root.path()).await;
    let service = restored.task_service();
    let rows = service.list(&project).await.unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row.origin.is_none()));
    assert_eq!(rows[0].id, "legacy-completed");
    assert_eq!(
        rows[0].actor,
        CommandActor::new(CommandActorKind::Human)
            .with_id("legacy-human")
            .with_label("Legacy")
    );
    assert_eq!(
        rows[0].result,
        Some(TaskResult::BoardSummary {
            version: DocumentVersion::new(3),
            items: 2
        })
    );
    assert_eq!(rows[0].created_ms, 1700000000000);
    assert_eq!(rows[1].failure, Some(TaskFailure::BoardUnavailable));
    assert_eq!(rows[2].state, TaskState::Cancelled);
    assert_eq!(
        service.get(&project, "legacy-completed").await.unwrap(),
        rows[0]
    );
    assert!(service.get(&project, "missing").await.is_err());
    assert!(service.daily_summary(&project).await.unwrap().is_none());
    service
        .set_daily_summary(&project, Some("UTC".into()))
        .await
        .unwrap();
    service.set_daily_summary(&project, None).await.unwrap();
    assert_eq!(service.list(&project).await.unwrap(), rows);
    // New work writes the current journal without dropping legacy records.
    let next = service
        .submit(&project, actor(), TaskKind::BoardSummary)
        .await
        .unwrap();
    assert!(next.id.ends_with("-4"));
    wait(&restored, &next, TaskState::Completed).await;
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["version"], 1);
    assert_eq!(saved["records"][0]["id"], "legacy-completed");
    assert!(saved["records"][0].get("origin").is_none());
    assert!(saved["records"][0].get("request").is_none());
    assert_eq!(saved["records"][0]["created_ms"], 1_700_000_000_000_i64);
    assert_eq!(service.list(&project).await.unwrap().len(), 4);
    restored.shutdown().await;
    let reopened = open(root.path()).await;
    let rows = reopened.task_service().list(&project).await.unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].id, "legacy-completed");
    assert_eq!(rows[3].id, next.id);
    reopened.shutdown().await;
}

#[tokio::test]
async fn queued_legacy_offline_shell_fails_closed_without_a_grant() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let project = ProjectId::new("default");
    let dir = host.project_service().project_dir(&project);
    let path = dir.join("tasks.json");
    host.shutdown().await;
    // A queued command row has no journaled approval; it must never execute.
    let journal = r#"{
      "version": 1,
      "next": 2,
      "records": [
        {
          "id": "legacy-shell",
          "project": "default",
          "actor": {"kind": "Agent", "id": "tars", "label": null},
          "kind": "OfflineShell",
          "state": "Queued",
          "created_ms": 1700000000000,
          "updated_ms": 1700000000000,
          "result": null,
          "failure": null
        }
      ]
    }"#;
    fs::write(&path, journal).unwrap();
    let restored = open(root.path()).await;
    let rows = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let rows = restored.task_service().list(&project).await.unwrap();
            if rows.first().is_some_and(|row| row.state.is_terminal()) {
                break rows;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "legacy-shell");
    assert_eq!(rows[0].state, TaskState::Failed);
    assert_eq!(rows[0].failure, Some(TaskFailure::ApprovalExpired));
    let saved = fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("command"));
    assert!(!saved.contains("grants"));
    assert_eq!(artifact_entries(&dir.join("artifacts")), 0);
    restored.shutdown().await;
}

#[tokio::test]
async fn fixture_artifact_persists_progress_and_reference_across_restart() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let project = ProjectId::new("default");
    let dir = host.project_service().project_dir(&project);
    let artifacts = dir.join("artifacts");
    let task = host
        .task_service()
        .submit(&project, actor(), TaskKind::Artifact)
        .await
        .unwrap();
    let completed = wait(&host, &task, TaskState::Completed).await;
    let reference = format!("artifacts/fixture-{}.artifact", task.id);
    assert!(reference.len() <= 256);
    assert_eq!(
        completed.result,
        Some(TaskResult::Artifact {
            progress: super::fixture::STEPS,
            reference: reference.clone(),
        })
    );
    let artifact = artifacts.join(format!("fixture-{}.artifact", task.id));
    let bytes = fs::read(&artifact).unwrap();
    assert!(bytes.len() <= super::fixture::MAX_BYTES);
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains(&format!(
        "progress={}/{}",
        super::fixture::STEPS,
        super::fixture::STEPS
    )));
    assert_eq!(artifact_entries(&artifacts), 1);
    assert!(
        !super::fixture::partial_path(&dir, &task.id)
            .unwrap()
            .exists()
    );
    let updated = completed.updated_ms;
    host.shutdown().await;
    let restored = open(root.path()).await;
    let rows = restored.task_service().list(&project).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, task.id);
    assert_eq!(rows[0].state, TaskState::Completed);
    assert_eq!(rows[0].updated_ms, updated);
    assert_eq!(fs::read(&artifact).unwrap(), text.as_bytes());
    assert_eq!(artifact_entries(&artifacts), 1);
    restored.shutdown().await;
    let reopened = open(root.path()).await;
    assert_eq!(reopened.task_service().list(&project).await.unwrap(), rows);
    assert_eq!(artifact_entries(&artifacts), 1);
    reopened.shutdown().await;
}

#[tokio::test]
async fn fixture_artifact_cancellation_leaves_no_phantom_artifact() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let project = ProjectId::new("default");
    let dir = host.project_service().project_dir(&project);
    let artifacts = dir.join("artifacts");
    let task = host
        .task_service()
        .submit(&project, actor(), TaskKind::Artifact)
        .await
        .unwrap();
    let partial = super::fixture::partial_path(&dir, &task.id).unwrap();
    let final_path = artifacts.join(format!("fixture-{}.artifact", task.id));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if partial.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let cancelled = host
        .task_service()
        .cancel(&project, &task.id)
        .await
        .unwrap();
    assert_eq!(cancelled.state, TaskState::Cancelled);
    tokio::time::timeout(Duration::from_secs(5), async {
        while partial.exists() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert!(!final_path.exists());
    assert_eq!(artifact_entries(&artifacts), 0);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!final_path.exists());
    assert_eq!(artifact_entries(&artifacts), 0);
    // A queued artifact job cancelled before start also writes nothing.
    let blocker = host
        .task_service()
        .submit(&project, actor(), TaskKind::Wait)
        .await
        .unwrap();
    wait(&host, &blocker, TaskState::Running).await;
    let queued = host
        .task_service()
        .submit(&project, actor(), TaskKind::Artifact)
        .await
        .unwrap();
    assert_eq!(
        host.task_service()
            .get(&project, &queued.id)
            .await
            .unwrap()
            .state,
        TaskState::Queued
    );
    assert_eq!(
        host.task_service()
            .cancel(&project, &queued.id)
            .await
            .unwrap()
            .state,
        TaskState::Cancelled
    );
    host.task_service()
        .cancel(&project, &blocker.id)
        .await
        .unwrap();
    assert_eq!(artifact_entries(&artifacts), 0);
    host.shutdown().await;
    let restored = open(root.path()).await;
    let rows = restored.task_service().list(&project).await.unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row.state == TaskState::Cancelled));
    assert_eq!(artifact_entries(&artifacts), 0);
    restored.shutdown().await;
}

#[tokio::test]
async fn crashed_fixture_artifact_recovers_interrupted_without_phantom_artifact() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let project = ProjectId::new("default");
    let dir = host.project_service().project_dir(&project);
    let artifacts = dir.join("artifacts");
    let task = host
        .task_service()
        .submit(&project, actor(), TaskKind::Artifact)
        .await
        .unwrap();
    let partial = super::fixture::partial_path(&dir, &task.id).unwrap();
    let final_path = artifacts.join(format!("fixture-{}.artifact", task.id));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if partial.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let stale = fs::read(&partial).unwrap();
    let journal_path = dir.join("tasks.json");
    let crash = fs::read(&journal_path).unwrap();
    host.shutdown().await;
    // Simulate an abrupt exit: running journal plus orphaned partial file.
    fs::write(&journal_path, crash).unwrap();
    fs::write(&partial, stale).unwrap();
    let restored = open(root.path()).await;
    let rows = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let rows = restored.task_service().list(&project).await.unwrap();
            if rows.first().is_some_and(|row| row.state.is_terminal()) {
                break rows;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, task.id);
    assert_eq!(rows[0].state, TaskState::Failed);
    assert_eq!(rows[0].failure, Some(TaskFailure::Interrupted));
    assert!(!partial.exists());
    assert!(!final_path.exists());
    assert_eq!(artifact_entries(&artifacts), 0);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!final_path.exists());
    assert_eq!(artifact_entries(&artifacts), 0);
    restored.shutdown().await;
}

#[tokio::test]
async fn queued_fixture_artifact_runs_once_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let host = open(root.path()).await;
    let project = ProjectId::new("default");
    let blocker = host
        .task_service()
        .submit(&project, actor(), TaskKind::Wait)
        .await
        .unwrap();
    wait(&host, &blocker, TaskState::Running).await;
    let artifact = host
        .task_service()
        .submit(&project, actor(), TaskKind::Artifact)
        .await
        .unwrap();
    assert_eq!(
        host.task_service()
            .get(&project, &artifact.id)
            .await
            .unwrap()
            .state,
        TaskState::Queued
    );
    let journal = host
        .project_service()
        .project_dir(&project)
        .join("tasks.json");
    let crash = fs::read(&journal).unwrap();
    host.shutdown().await;
    fs::write(&journal, crash).unwrap();
    let restored = open(root.path()).await;
    let completed = wait(&restored, &artifact, TaskState::Completed).await;
    let reference = format!("artifacts/fixture-{}.artifact", artifact.id);
    assert_eq!(
        completed.result,
        Some(TaskResult::Artifact {
            progress: super::fixture::STEPS,
            reference,
        })
    );
    let blocked = restored
        .task_service()
        .get(&project, &blocker.id)
        .await
        .unwrap();
    assert_eq!(blocked.failure, Some(TaskFailure::Interrupted));
    let dir = restored.project_service().project_dir(&project);
    let artifacts = dir.join("artifacts");
    assert_eq!(artifact_entries(&artifacts), 1);
    assert!(
        artifacts
            .join(format!("fixture-{}.artifact", artifact.id))
            .is_file()
    );
    let saved = restored.task_service().list(&project).await.unwrap();
    let updated = completed.updated_ms;
    restored.shutdown().await;
    let reopened = open(root.path()).await;
    let rows = reopened.task_service().list(&project).await.unwrap();
    assert_eq!(rows, saved);
    assert_eq!(
        rows.iter()
            .find(|row| row.id == artifact.id)
            .unwrap()
            .updated_ms,
        updated
    );
    assert_eq!(artifact_entries(&artifacts), 1);
    reopened.shutdown().await;
}
