#[cfg(test)]
use super::fixture;
use super::{DailySummary, TaskFailure, TaskKind, TaskRecord, TaskResult};
use crate::{
    AppHostError, AppHostResult, BoardService,
    document_store::{read_document, write_document},
};
use mera_config::AppPaths;
use mera_core::{
    command::CommandActor,
    model::ProjectId,
    project::Project,
    task::{CancelToken, TaskState},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Semaphore, mpsc, oneshot};

pub(super) const FILE: &str = "tasks.json";
const LIMIT: usize = 256;

type Reply<T> = oneshot::Sender<AppHostResult<T>>;
pub(super) enum Message {
    Submit(
        CommandActor,
        TaskKind,
        Option<Box<crate::offline::ApprovedCommand>>,
        Option<(String, super::TaskTurn)>,
        Reply<TaskRecord>,
    ),
    Get(String, Reply<TaskRecord>),
    Cancel(String, Option<CommandActor>, Reply<TaskRecord>),
    Daily(Reply<Option<DailySummary>>),
    SetDaily(Option<DailySummary>, Reply<()>),
    Tick,
    List(Reply<Vec<TaskRecord>>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daily: Option<DailySummary>,
    version: u32,
    next: u64,
    records: Vec<TaskRecord>,
}

pub(super) struct Queue {
    changes: tokio::sync::watch::Sender<()>,
    _lease: File,
    directory: Directory,
    project: ProjectId,
    path: PathBuf,
    journal: Journal,
    grants: std::collections::HashMap<String, Box<crate::offline::ApprovedCommand>>,
}

fn error(path: &Path, message: &str) -> AppHostError {
    AppHostError::Io {
        path: path.to_owned(),
        message: message.to_owned(),
    }
}

fn validate_id(project: &ProjectId) -> AppHostResult<()> {
    let id = project.as_str();
    if matches!(id, "." | "..") || (cfg!(windows) && id.contains(':')) {
        return Err(AppHostError::ProjectIdPathUnsafe {
            project_id: id.to_owned(),
        });
    }
    Ok(())
}

pub(super) fn lock(paths: &AppPaths, project: &ProjectId) -> AppHostResult<File> {
    validate_id(project)?;
    let key = hex::encode(Sha256::digest(
        project.as_str().to_ascii_lowercase().as_bytes(),
    ));
    let path = paths.base_path().join(format!(".tasks-{key}.lock"));
    if path.is_symlink() {
        return Err(error(&path, "invalid task lock"));
    }
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|_| error(&path, "cannot open task lock"))?;
    fs2::FileExt::try_lock_exclusive(&file)
        .map_err(|_| error(&path, "another host owns this project queue"))?;
    Ok(file)
}

fn now() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn valid_actor(actor: &CommandActor) -> bool {
    [actor.id(), actor.label()]
        .into_iter()
        .flatten()
        .all(|s| s.len() <= 256 && !s.contains(char::is_control))
}

// Recheck the project before a journal commit. The document writer can
// create missing parents, which is wrong for a removed or moved project.
#[derive(PartialEq, Eq)]
struct Directory {
    path: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl Directory {
    fn inspect(root: &Path) -> AppHostResult<Self> {
        let invalid = || error(root, "unsafe project task path");
        if root.parent().is_some_and(Path::is_symlink)
            || root.is_symlink()
            || root.join("project.json").is_symlink()
            || !root.join("project.json").is_file()
        {
            return Err(invalid());
        }
        let path = root.canonicalize().map_err(|_| invalid())?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            let meta = root.metadata().map_err(|_| invalid())?;
            (meta.dev(), meta.ino())
        };
        Ok(Self {
            path,
            #[cfg(unix)]
            identity,
        })
    }
}

impl Queue {
    pub(super) async fn open(
        paths: &AppPaths,
        project: &ProjectId,
        changes: tokio::sync::watch::Sender<()>,
    ) -> AppHostResult<Self> {
        let root = paths.project_dir(project.as_str());
        validate_id(project)?;
        if !root.join("project.json").exists() {
            return Err(AppHostError::UnknownProject {
                project_id: project.clone(),
            });
        }
        let lease = lock(paths, project)?;
        let directory = Directory::inspect(&root)?;
        let path = root.join(FILE);
        if path.is_symlink()
            || path
                .metadata()
                .is_ok_and(|m| !m.is_file() || m.len() > 4 * 1024 * 1024)
        {
            return Err(error(&path, "unsafe project task path"));
        }
        let owner: Project = read_document(&root.join("project.json"), "project")
            .await?
            .ok_or_else(|| AppHostError::UnknownProject {
                project_id: project.clone(),
            })?;
        if owner.id() != project {
            return Err(error(&path, "project identity mismatch"));
        }
        let journal: Journal = read_document(&path, "task queue")
            .await?
            .unwrap_or(Journal {
                version: 1,
                daily: None,
                next: 1,
                records: vec![],
            });
        let mut seen = HashSet::new();
        if journal.version != 1
            || journal.next == 0
            || journal.records.len() > LIMIT
            || journal.records.iter().any(|r| {
                &r.project != project
                    || r.id.is_empty()
                    || r.id.len() > 128
                    || !seen.insert(&r.id)
                    || !valid_actor(&r.actor)
                    || (r.state == TaskState::Completed) != r.result.is_some()
                    || (r.state == TaskState::Failed) != r.failure.is_some()
            })
        {
            return Err(error(&path, "invalid project task queue"));
        }
        Ok(Self {
            changes,
            _lease: lease,
            directory,
            project: project.clone(),
            path,
            journal,
            grants: Default::default(),
        })
    }

    async fn save(&self) -> AppHostResult<()> {
        let root = self.path.parent().expect("project task directory");
        if Directory::inspect(root)? != self.directory || self.path.is_symlink() {
            return Err(error(
                &self.path,
                "project changed while task queue was open",
            ));
        }
        write_document(&self.path, &self.journal, "task queue").await?;
        self.changes.send_replace(());
        Ok(())
    }

    async fn tick(&mut self, stamp: jiff::Timestamp, recovering: bool) -> AppHostResult<()> {
        let Some(daily) = &mut self.journal.daily else {
            return Ok(());
        };
        if daily.next > stamp {
            return Ok(());
        }
        let due = daily.next.as_millisecond();
        let rows = &mut self.journal.records;
        let id = format!("daily-{due}");
        let full = rows.len() >= LIMIT && !rows.iter().any(|r| r.state.is_terminal());
        let skip = recovering || full || stamp.as_millisecond().saturating_sub(due) >= 60_000;
        daily
            .advance(stamp, skip)
            .map_err(|_| error(&self.path, "cannot advance daily summary"))?;
        if !skip && !rows.iter().any(|r| r.id == id) {
            if rows.len() >= LIMIT
                && let Some(i) = rows.iter().position(|r| r.state.is_terminal())
            {
                rows.remove(i);
            }
            rows.push(TaskRecord {
                id,
                project: self.project.clone(),
                actor: CommandActor::new(mera_core::command::CommandActorKind::System)
                    .with_id("daily-summary"),
                request: None,
                origin: None,
                kind: TaskKind::BoardSummary,
                state: TaskState::Queued,
                created_ms: stamp.as_millisecond(),
                updated_ms: stamp.as_millisecond(),
                result: None,
                failure: None,
            });
        }
        self.save().await
    }

    fn timer(&self) -> impl std::future::Future<Output = ()> + use<> {
        let due = self.journal.daily.as_ref().map(|s| s.next.as_millisecond());
        async move {
            let Some(due) = due else {
                return std::future::pending().await;
            };
            let ms = due.saturating_sub(now()).clamp(0, 30_000);
            if ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(ms as u64)).await;
            }
        }
    }

    // A failed commit terminates this owner. The next request must reopen
    // the durable version rather than observe speculative in-memory state.
    async fn handle(&mut self, message: Message) -> AppHostResult<()> {
        let rows = &mut self.journal.records;
        match message {
            Message::Daily(reply) => {
                let _ = reply.send(Ok(self.journal.daily.clone()));
            }
            Message::SetDaily(schedule, reply) => {
                self.journal.daily = schedule;
                self.save().await?;
                let _ = reply.send(Ok(()));
            }
            Message::Tick => self.tick(jiff::Timestamp::now(), false).await?,
            Message::List(reply) => {
                let _ = reply.send(Ok(rows.clone()));
            }
            Message::Get(id, reply) => {
                let _ = reply.send(
                    rows.iter()
                        .find(|r| r.id == id)
                        .cloned()
                        .ok_or_else(|| error(&self.path, "unknown task")),
                );
            }
            Message::Cancel(id, owner, reply) => {
                let Some(row) = rows
                    .iter_mut()
                    .find(|r| r.id == id && owner.as_ref().is_none_or(|a| a == &r.actor))
                else {
                    let _ = reply.send(Err(error(&self.path, "unknown task")));
                    return Ok(());
                };
                let changed = !row.state.is_terminal();
                if changed {
                    self.grants.remove(&id);
                    row.state = TaskState::Cancelled;
                    row.updated_ms = now();
                }
                let result = row.clone();
                if changed {
                    self.save().await?;
                }
                let _ = reply.send(Ok(result));
            }
            Message::Submit(actor, kind, grant, submission, reply) => {
                if (kind == TaskKind::OfflineShell) != grant.is_some() {
                    let _ = reply.send(Err(error(&self.path, "missing command approval")));
                    return Ok(());
                }
                if !valid_actor(&actor) {
                    let _ = reply.send(Err(error(&self.path, "invalid task actor")));
                    return Ok(());
                }
                let mut origin = None;
                let request = if let Some((key, turn)) = submission {
                    origin = turn.origin;
                    if turn.stop.is_cancelled() || reply.is_closed() {
                        let _ = reply.send(Err(error(&self.path, "submission cancelled")));
                        return Ok(());
                    }
                    let key: [u8; 32] = Sha256::digest(key.as_bytes()).into();
                    let payload = grant.as_ref().map_or([0; 32], |g| g.fingerprint());
                    if let Some(old) = rows
                        .iter()
                        .find(|r| r.actor == actor && r.request.is_some_and(|(k, _)| k == key))
                    {
                        let result = if old.kind == kind && old.request == Some((key, payload)) {
                            Ok(old.clone())
                        } else {
                            Err(error(&self.path, "request ID already used"))
                        };
                        let _ = reply.send(result);
                        return Ok(());
                    }
                    Some((key, payload))
                } else {
                    None
                };
                if rows.len() >= LIMIT {
                    let Some(index) = rows.iter().position(|r| r.state.is_terminal()) else {
                        let _ = reply.send(Err(error(&self.path, "project queue full")));
                        return Ok(());
                    };
                    rows.remove(index);
                }
                let seq = self.journal.next;
                self.journal.next = seq
                    .checked_add(1)
                    .ok_or_else(|| error(&self.path, "task IDs exhausted"))?;
                let stamp = jiff::Timestamp::now();
                let id = format!("{:x}-{seq}", stamp.as_nanosecond());
                let row = TaskRecord {
                    id,
                    request,
                    origin,
                    project: self.project.clone(),
                    actor,
                    kind,
                    state: TaskState::Queued,
                    created_ms: stamp.as_millisecond(),
                    updated_ms: stamp.as_millisecond(),
                    result: None,
                    failure: None,
                };
                if let Some(grant) = grant {
                    self.grants.insert(row.id.clone(), grant);
                }
                rows.push(row.clone());
                self.save().await?;
                let _ = reply.send(Ok(row));
            }
        }
        Ok(())
    }

    pub(super) async fn run(
        mut self,
        mut rx: mpsc::Receiver<Message>,
        boards: Arc<BoardService>,
        slots: Arc<Semaphore>,
        stop: CancelToken,
    ) {
        if let Err(error) = self.schedule(&mut rx, &boards, &slots, &stop).await {
            tracing::error!(%error,"task worker stopped after journal error");
        }
    }

    async fn schedule(
        &mut self,
        rx: &mut mpsc::Receiver<Message>,
        boards: &BoardService,
        slots: &Semaphore,
        stop: &CancelToken,
    ) -> AppHostResult<()> {
        // Recovery writes, like submissions, belong to the worker even
        // when the client that opened the queue has already disconnected.
        let mut recovered = false;
        #[cfg(test)]
        let project_root = self
            .path
            .parent()
            .expect("project task directory")
            .to_path_buf();
        for record in &mut self.journal.records {
            if record.state == TaskState::Queued && record.kind == TaskKind::OfflineShell {
                record.state = TaskState::Failed;
                record.failure = Some(TaskFailure::ApprovalExpired);
                record.updated_ms = now();
                recovered = true;
            } else if record.state == TaskState::Running {
                #[cfg(test)]
                if record.kind == TaskKind::Artifact {
                    fixture::discard_partial(&project_root, &record.id);
                }
                record.state = TaskState::Failed;
                record.failure = Some(TaskFailure::Interrupted);
                record.updated_ms = now();
                recovered = true;
            }
        }
        if recovered {
            self.save().await?;
        }
        self.tick(jiff::Timestamp::now(), true).await?;
        'work: loop {
            // Keep our place in the workspace semaphore while queries arrive.
            // Drop the waiter if the last queued task is cancelled.
            let permit = slots.acquire();
            tokio::pin!(permit);
            let _permit = loop {
                let pending = self
                    .journal
                    .records
                    .iter()
                    .any(|r| r.state == TaskState::Queued);
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return Ok(()),
                    _=self.timer()=>self.tick(jiff::Timestamp::now(),false).await?,
                    slot = &mut permit, if pending => break slot.expect("workspace semaphore stays open"),
                    message = rx.recv() => {
                        let Some(message) = message else {return Ok(())};
                        self.handle(message).await?;
                        if pending && !self.journal.records.iter().any(|r| r.state==TaskState::Queued) {
                            continue 'work;
                        }
                    }
                }
            };
            if stop.is_cancelled() {
                return Ok(());
            }
            let row = self
                .journal
                .records
                .iter_mut()
                .find(|r| r.state == TaskState::Queued)
                .expect("queued task");
            row.state = TaskState::Running;
            row.updated_ms = now();
            let task = row.clone();
            self.save().await?;
            let cancel = tokio_util::sync::CancellationToken::new();
            let grant = self.grants.remove(&task.id);
            let project_path = self.path.with_file_name("project.json");
            let execution = async {
                if let Some(grant) = grant {
                    grant.run(&project_path, cancel.clone()).await
                } else {
                    execute(boards, &task).await
                }
            };
            tokio::pin!(execution);
            loop {
                // Await supervisor cleanup before acknowledging cancellation or
                // releasing the project lock. Board reads can simply be dropped.
                let event = tokio::select! {
                    biased;
                    _ = stop.cancelled() => None,
                    result = &mut execution => Some(Ok(result)),
                    _=self.timer()=>Some(Err(Message::Tick)),
                    message = rx.recv() => message.map(Err),
                };
                let outcome = match event {
                    Some(Ok(result)) => result,
                    Some(Err(message)) => {
                        let cancelling = matches!(&message, Message::Cancel(id,owner, _) if *id == task.id && owner.as_ref().is_none_or(|a|a==&task.actor));
                        if cancelling && task.kind == TaskKind::OfflineShell {
                            cancel.cancel();
                            let _ = execution.as_mut().await;
                        }
                        if let Err(error) = self.handle(message).await {
                            if !cancelling && task.kind == TaskKind::OfflineShell {
                                cancel.cancel();
                                let _ = execution.as_mut().await;
                            }
                            return Err(error);
                        }
                        if cancelling {
                            break;
                        }
                        continue;
                    }
                    None => {
                        if task.kind == TaskKind::OfflineShell {
                            cancel.cancel();
                            let _ = execution.as_mut().await;
                        }
                        Err(TaskFailure::Interrupted)
                    }
                };
                let row = self
                    .journal
                    .records
                    .iter_mut()
                    .find(|r| r.id == task.id)
                    .expect("running task");
                row.updated_ms = now();
                match outcome {
                    Ok(result) => {
                        row.state = TaskState::Completed;
                        row.result = Some(result);
                    }
                    Err(failure) => {
                        row.state = TaskState::Failed;
                        row.failure = Some(failure);
                    }
                }
                self.save().await?;
                if stop.is_cancelled() || rx.is_closed() {
                    return Ok(());
                }
                break;
            }
        }
    }
}

// Only cancellation-safe, read-only operations may run here. Dropping the
// execution future cancels them without leaving a detached process behind.
async fn execute(boards: &BoardService, task: &TaskRecord) -> Result<TaskResult, TaskFailure> {
    match task.kind {
        TaskKind::OfflineShell => Err(TaskFailure::ApprovalExpired),
        #[cfg(test)]
        TaskKind::Wait => std::future::pending().await,
        #[cfg(test)]
        TaskKind::Artifact => {
            let path = boards.board_path(&task.project);
            let root = path.parent().ok_or(TaskFailure::ArtifactUnavailable)?;
            fixture::execute(root, &task.id).await
        }
        TaskKind::BoardSummary => {
            let path = boards.board_path(&task.project);
            if path.is_symlink() || !path.is_file() {
                return Err(TaskFailure::BoardUnavailable);
            }
            let board = boards
                .snapshot(&task.project)
                .await
                .map_err(|_| TaskFailure::BoardUnavailable)?;
            if board.project_id() != &task.project {
                return Err(TaskFailure::BoardUnavailable);
            }
            Ok(TaskResult::BoardSummary {
                version: board.version(),
                items: board.items().len(),
            })
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WorkspaceHost, WorkspaceScope};
    use mera_core::command::CommandActorKind;
    use std::fs;

    fn actor() -> CommandActor {
        CommandActor::new(CommandActorKind::Agent).with_id("tars")
    }

    async fn paths_for_test() -> (tempfile::TempDir, AppPaths, ProjectId) {
        let dir = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::try_with_defaults(WorkspaceScope::new("task-queue"), dir.path())
            .await
            .unwrap();
        let paths = host.project_service().paths().clone();
        host.shutdown().await;
        (dir, paths, ProjectId::new("default"))
    }

    async fn open_queue(paths: &AppPaths, project: &ProjectId) -> Queue {
        Queue::open(paths, project, tokio::sync::watch::channel(()).0)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn daily_occurrence_and_cursor_commit_together() {
        let (_dir, paths, project) = paths_for_test().await;
        let mut q = open_queue(&paths, &project).await;
        let before = "2026-11-01T13:59:59Z".parse().unwrap();
        let due = "2026-11-01T14:00:00Z".parse().unwrap();
        q.journal.daily = Some(DailySummary::new("America/New_York".into(), before).unwrap());
        q.tick(before, false).await.unwrap();
        assert!(q.journal.records.is_empty());
        q.tick(due, false).await.unwrap();
        drop(q);
        let mut q = open_queue(&paths, &project).await;
        q.tick(due, false).await.unwrap();
        assert_eq!(q.journal.records.len(), 1);
        assert_eq!(
            q.journal.records[0].id,
            format!("daily-{}", due.as_millisecond())
        );
        assert_eq!(q.journal.records[0].kind, TaskKind::BoardSummary);
        q.tick("2026-11-05T15:00:00Z".parse().unwrap(), true)
            .await
            .unwrap();
        drop(q);
        let q = open_queue(&paths, &project).await;
        assert_eq!(q.journal.records.len(), 1);
        let daily = q.journal.daily.unwrap();
        assert_eq!(
            daily.next,
            "2026-11-06T14:00:00Z".parse::<jiff::Timestamp>().unwrap()
        );
        assert_eq!(
            daily.last_skipped,
            Some("2026-11-05T14:00:00Z".parse().unwrap())
        );
    }

    #[tokio::test]
    async fn daily_dst_transitions_and_duplicate_ticks_execute_once() {
        let (_dir, paths, project) = paths_for_test().await;
        let mut q = open_queue(&paths, &project).await;
        let before_spring: jiff::Timestamp = "2026-03-06T15:00:00Z".parse().unwrap();
        q.journal.daily =
            Some(DailySummary::new("America/New_York".into(), before_spring).unwrap());
        // 2026-03-08 is the spring-forward day: local 09:00 moves to 13:00Z.
        let spring_due: jiff::Timestamp = "2026-03-07T14:00:00Z".parse().unwrap();
        assert_eq!(q.journal.daily.as_ref().unwrap().next, spring_due);
        q.tick(spring_due, false).await.unwrap();
        q.tick(spring_due, false).await.unwrap();
        assert_eq!(q.journal.records.len(), 1);
        assert_eq!(
            q.journal.records[0].id,
            format!("daily-{}", spring_due.as_millisecond())
        );
        let after_spring = q.journal.daily.clone().unwrap();
        assert_eq!(
            after_spring.next,
            "2026-03-08T13:00:00Z".parse::<jiff::Timestamp>().unwrap()
        );
        assert_eq!(after_spring.last_skipped, None);
        // Repeating an old due instant or ticking before the next one is ignored.
        q.tick(spring_due, false).await.unwrap();
        q.tick("2026-03-08T12:59:59Z".parse().unwrap(), false)
            .await
            .unwrap();
        assert_eq!(q.journal.records.len(), 1);
        // 2026-11-01 is the fall-back day: local 09:00 moves from 13:00Z to 14:00Z.
        q.journal.daily = Some(DailySummary {
            zone: "America/New_York".into(),
            next: "2026-10-31T13:00:00Z".parse().unwrap(),
            last_skipped: None,
        });
        let fall_due: jiff::Timestamp = "2026-10-31T13:00:00Z".parse().unwrap();
        q.tick(fall_due, false).await.unwrap();
        q.tick(fall_due, false).await.unwrap();
        assert_eq!(q.journal.records.len(), 2);
        assert_eq!(
            q.journal.daily.as_ref().unwrap().next,
            "2026-11-01T14:00:00Z".parse::<jiff::Timestamp>().unwrap()
        );
        let fall_back: jiff::Timestamp = "2026-11-01T14:00:00Z".parse().unwrap();
        q.tick(fall_back, false).await.unwrap();
        q.tick(fall_back, false).await.unwrap();
        assert_eq!(q.journal.records.len(), 3);
        assert_eq!(
            q.journal.daily.as_ref().unwrap().next,
            "2026-11-02T14:00:00Z".parse::<jiff::Timestamp>().unwrap()
        );
        // Reopening and replaying the same due instants never duplicates records.
        drop(q);
        let mut q = open_queue(&paths, &project).await;
        q.tick(fall_due, false).await.unwrap();
        q.tick(fall_back, false).await.unwrap();
        assert_eq!(q.journal.records.len(), 3);
    }

    #[tokio::test]
    async fn restart_skips_overdue_occurrences_and_records_latest_missed_date() {
        let (_dir, paths, project) = paths_for_test().await;
        let mut q = open_queue(&paths, &project).await;
        let start: jiff::Timestamp = "2026-03-06T15:00:00Z".parse().unwrap();
        q.journal.daily = Some(DailySummary::new("America/New_York".into(), start).unwrap());
        assert_eq!(
            q.journal.daily.as_ref().unwrap().next,
            "2026-03-07T14:00:00Z".parse::<jiff::Timestamp>().unwrap()
        );
        q.save().await.unwrap();
        drop(q);
        // Reopen at 2026-03-09 10:00 EDT after local 09:00 was missed while closed.
        let mut q = open_queue(&paths, &project).await;
        let reopened: jiff::Timestamp = "2026-03-09T14:00:00Z".parse().unwrap();
        q.tick(reopened, true).await.unwrap();
        assert!(q.journal.records.is_empty());
        let daily = q.journal.daily.clone().unwrap();
        assert_eq!(
            daily.next,
            "2026-03-10T13:00:00Z".parse::<jiff::Timestamp>().unwrap()
        );
        assert_eq!(
            daily.last_skipped,
            Some("2026-03-09T13:00:00Z".parse().unwrap())
        );
        // Repeated recovery ticks are idempotent.
        q.tick(reopened, true).await.unwrap();
        assert_eq!(q.journal.daily, Some(daily));
        assert!(q.journal.records.is_empty());
        // Before today's 09:00, the latest missed date is yesterday.
        q.journal.daily = Some(DailySummary {
            zone: "America/New_York".into(),
            next: "2026-03-07T14:00:00Z".parse().unwrap(),
            last_skipped: None,
        });
        q.tick("2026-03-09T12:00:00Z".parse().unwrap(), true)
            .await
            .unwrap();
        let before_nine = q.journal.daily.clone().unwrap();
        assert_eq!(
            before_nine.next,
            "2026-03-09T13:00:00Z".parse::<jiff::Timestamp>().unwrap()
        );
        assert_eq!(
            before_nine.last_skipped,
            Some("2026-03-08T13:00:00Z".parse().unwrap())
        );
        assert!(q.journal.records.is_empty());
        drop(q);
        let q = open_queue(&paths, &project).await;
        assert_eq!(q.journal.daily, Some(before_nine));
        assert!(q.journal.records.is_empty());
    }

    #[tokio::test]
    async fn scheduled_and_fixture_tasks_never_inherit_or_serialize_shell_grants() {
        let (_dir, paths, project) = paths_for_test().await;
        let mut q = open_queue(&paths, &project).await;
        // A command job cannot be queued without a live one-shot approval.
        let (tx, rx) = oneshot::channel();
        q.handle(Message::Submit(
            actor(),
            TaskKind::OfflineShell,
            None,
            None,
            tx,
        ))
        .await
        .unwrap();
        assert!(rx.await.unwrap().is_err());
        assert!(q.journal.records.is_empty());
        // A scheduled occurrence is always a read-only board summary.
        let due: jiff::Timestamp = "2026-12-20T14:00:00Z".parse().unwrap();
        let (tx, rx) = oneshot::channel();
        q.handle(Message::SetDaily(
            Some(DailySummary {
                zone: "America/New_York".into(),
                next: due,
                last_skipped: None,
            }),
            tx,
        ))
        .await
        .unwrap();
        rx.await.unwrap().unwrap();
        q.tick(due, false).await.unwrap();
        let daily = q
            .journal
            .records
            .iter()
            .find(|r| r.id == format!("daily-{}", due.as_millisecond()))
            .unwrap()
            .clone();
        assert_eq!(daily.kind, TaskKind::BoardSummary);
        assert_eq!(
            daily.actor,
            CommandActor::new(CommandActorKind::System).with_id("daily-summary")
        );
        assert!(daily.request.is_none() && daily.origin.is_none());
        // Fixture artifact jobs also carry no shell authority.
        let (tx, rx) = oneshot::channel();
        q.handle(Message::Submit(actor(), TaskKind::Artifact, None, None, tx))
            .await
            .unwrap();
        let artifact = rx.await.unwrap().unwrap();
        assert!(q.grants.is_empty());
        assert!(!q.grants.contains_key(&daily.id));
        assert!(!q.grants.contains_key(&artifact.id));
        // The journal has no grant field and no command text.
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&q.path).unwrap()).unwrap();
        assert!(saved.get("grants").is_none());
        assert_eq!(saved["records"][0]["kind"], "BoardSummary");
        assert_eq!(saved["records"][1]["kind"], "Artifact");
        let daily_json = saved["daily"].as_object().unwrap();
        assert!(
            daily_json
                .keys()
                .all(|key| matches!(key.as_str(), "zone" | "next" | "last_skipped"))
        );
        // Reopening never restores an in-memory grant.
        drop(q);
        let q = open_queue(&paths, &project).await;
        assert!(q.grants.is_empty());
        assert_eq!(q.journal.records.len(), 2);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn daily_occurrence_never_reuses_a_live_shell_grant() {
        use crate::offline::{ApprovedCommand, OfflineRoot};
        let dir = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::try_with_defaults(WorkspaceScope::new("daily-grant"), dir.path())
            .await
            .unwrap();
        let project = ProjectId::new("default");
        let folder = host
            .project_service()
            .add_folder(&project, cwd.path())
            .await
            .unwrap();
        let service = host.task_service();
        let make_grant = |command: &str| {
            ApprovedCommand::new(
                project.clone(),
                OfflineRoot::new(cwd.path().canonicalize().unwrap(), vec![]).unwrap(),
                vec![folder.clone()],
                command.into(),
                service.command_scope(),
            )
            .unwrap()
        };
        let grant = make_grant("echo grant-command-marker");
        let stray = make_grant("echo stray-command");
        let paths = host.project_service().paths().clone();
        host.shutdown().await;
        let mut q = open_queue(&paths, &project).await;
        // A one-shot shell approval cannot be attached to a fixture artifact job.
        let (tx, rx) = oneshot::channel();
        q.handle(Message::Submit(
            actor(),
            TaskKind::Artifact,
            Some(Box::new(stray)),
            None,
            tx,
        ))
        .await
        .unwrap();
        assert!(rx.await.unwrap().is_err());
        assert!(q.grants.is_empty());
        let (tx, rx) = oneshot::channel();
        q.handle(Message::Submit(
            actor(),
            TaskKind::OfflineShell,
            Some(Box::new(grant)),
            None,
            tx,
        ))
        .await
        .unwrap();
        let shell = rx.await.unwrap().unwrap();
        assert!(q.grants.contains_key(&shell.id));
        assert_eq!(q.grants.len(), 1);
        let due: jiff::Timestamp = "2026-12-20T14:00:00Z".parse().unwrap();
        let (tx, rx) = oneshot::channel();
        q.handle(Message::SetDaily(
            Some(DailySummary {
                zone: "America/New_York".into(),
                next: due,
                last_skipped: None,
            }),
            tx,
        ))
        .await
        .unwrap();
        rx.await.unwrap().unwrap();
        q.tick(due, false).await.unwrap();
        let daily = q
            .journal
            .records
            .iter()
            .find(|r| r.id == format!("daily-{}", due.as_millisecond()))
            .unwrap()
            .clone();
        assert_eq!(daily.kind, TaskKind::BoardSummary);
        assert_eq!(
            daily.actor,
            CommandActor::new(CommandActorKind::System).with_id("daily-summary")
        );
        // The scheduled occurrence neither consumes nor creates a grant.
        assert_eq!(q.grants.len(), 1);
        assert!(q.grants.contains_key(&shell.id));
        assert!(!q.grants.contains_key(&daily.id));
        // Cancelling the scheduled record leaves the shell grant untouched.
        let (tx, rx) = oneshot::channel();
        q.handle(Message::Cancel(daily.id.clone(), None, tx))
            .await
            .unwrap();
        assert_eq!(rx.await.unwrap().unwrap().state, TaskState::Cancelled);
        assert!(q.grants.contains_key(&shell.id));
        // Command text is never journaled.
        let saved = fs::read_to_string(&q.path).unwrap();
        assert!(!saved.contains("grant-command-marker"));
        assert!(!saved.contains("command"));
        let (tx, rx) = oneshot::channel();
        q.handle(Message::Cancel(shell.id.clone(), None, tx))
            .await
            .unwrap();
        assert_eq!(rx.await.unwrap().unwrap().state, TaskState::Cancelled);
        assert!(q.grants.is_empty());
        drop(q);
        let q = open_queue(&paths, &project).await;
        assert!(q.grants.is_empty());
    }
}
