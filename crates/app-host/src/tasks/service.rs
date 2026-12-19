use super::{
    TaskKind, TaskRecord,
    queue::{self, Message},
};
use crate::{AppHostError, AppHostResult, BoardService};
use mera_config::AppPaths;
use mera_core::{command::CommandActor, model::ProjectId, task::CancelToken};
use std::{collections::BTreeMap, fs::File, sync::Arc};
use tokio::{
    sync::{Mutex, Semaphore, mpsc, oneshot},
    task::JoinHandle,
};

struct Worker {
    requests: mpsc::Sender<Message>,
    stop: CancelToken,
    done: JoinHandle<()>,
}

impl Worker {
    async fn close(self) {
        self.stop.cancel();
        let _ = self.done.await;
    }
}

/// The workspace limits execution across projects. A caller dropping its
/// response channel does not cancel a submitted task or its journal write.
pub struct TaskService {
    paths: AppPaths,
    boards: Arc<BoardService>,
    workers: Mutex<BTreeMap<ProjectId, Worker>>,
    slots: Arc<Semaphore>,
    closed: CancelToken,
    changes: tokio::sync::watch::Sender<()>,
    approvals: std::sync::Mutex<tokio_util::sync::CancellationToken>,
}

impl TaskService {
    pub(crate) fn new(paths: AppPaths, boards: Arc<BoardService>) -> Self {
        Self {
            paths,
            boards,
            workers: Default::default(),
            slots: Arc::new(Semaphore::new(2)),
            closed: CancelToken::new(),
            changes: tokio::sync::watch::channel(()).0,
            approvals: Default::default(),
        }
    }

    /// Coalesced wakeups only. The durable queue is the source of terminal events.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.changes.subscribe()
    }

    pub fn command_scope(&self) -> tokio_util::sync::CancellationToken {
        self.approvals
            .lock()
            .expect("command approvals")
            .child_token()
    }
    pub fn revoke_command_scope(&self) {
        std::mem::take(&mut *self.approvals.lock().expect("command approvals")).cancel();
    }

    pub async fn submit(
        &self,
        project: &ProjectId,
        actor: CommandActor,
        kind: TaskKind,
    ) -> AppHostResult<TaskRecord> {
        self.call(project, |reply| {
            Message::Submit(actor, kind, None, None, reply)
        })
        .await
    }

    /// Consumes an in-memory approval. No script or sandbox authority is journaled.
    pub async fn submit_approved(
        &self,
        actor: CommandActor,
        grant: crate::offline::ApprovedCommand,
    ) -> AppHostResult<TaskRecord> {
        let project = grant.project.clone();
        self.call(&project, |reply| {
            Message::Submit(
                actor,
                TaskKind::OfflineShell,
                Some(Box::new(grant)),
                None,
                reply,
            )
        })
        .await
    }

    /// Project and actor scope the request. Only the queue writer can accept it.
    pub async fn submit_hosted(
        &self,
        project: &ProjectId,
        actor: CommandActor,
        request_id: &str,
        command: Option<crate::offline::ApprovedCommand>,
        turn: super::TaskTurn,
    ) -> AppHostResult<TaskRecord> {
        if turn.origin.as_ref().is_some_and(|o| {
            o.topic.is_empty()
                || o.topic.len() > 128
                || o.session.is_empty()
                || o.session.len() > 512
        }) || command.as_ref().is_some_and(|c| &c.project != project)
            || request_id.is_empty()
            || request_id.len() > 64
            || !request_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err(AppHostError::Io {
                path: self.paths.project_dir(project.as_str()),
                message: "invalid task request".into(),
            });
        }
        let kind = if command.is_some() {
            TaskKind::OfflineShell
        } else {
            TaskKind::BoardSummary
        };
        self.call(project, |reply| {
            Message::Submit(
                actor,
                kind,
                command.map(Box::new),
                Some((request_id.to_owned(), turn)),
                reply,
            )
        })
        .await
    }

    pub async fn daily_summary(
        &self,
        project: &ProjectId,
    ) -> AppHostResult<Option<super::DailySummary>> {
        self.call(project, Message::Daily).await
    }
    /// Passing None disables future occurrences without cancelling accepted work.
    pub async fn set_daily_summary(
        &self,
        project: &ProjectId,
        zone: Option<String>,
    ) -> AppHostResult<()> {
        let schedule = zone
            .map(|zone| super::DailySummary::new(zone, jiff::Timestamp::now()))
            .transpose()
            .map_err(|_| AppHostError::Io {
                path: self.paths.project_dir(project.as_str()),
                message: "invalid daily summary time zone".into(),
            })?;
        self.call(project, |reply| Message::SetDaily(schedule, reply))
            .await
    }

    pub async fn list(&self, project: &ProjectId) -> AppHostResult<Vec<TaskRecord>> {
        self.call(project, Message::List).await
    }

    pub async fn get(&self, project: &ProjectId, id: &str) -> AppHostResult<TaskRecord> {
        self.call(project, |reply| Message::Get(id.to_owned(), reply))
            .await
    }

    pub async fn cancel(&self, project: &ProjectId, id: &str) -> AppHostResult<TaskRecord> {
        self.call(project, |reply| Message::Cancel(id.to_owned(), None, reply))
            .await
    }

    pub async fn cancel_owned(
        &self,
        project: &ProjectId,
        id: &str,
        owner: CommandActor,
    ) -> AppHostResult<TaskRecord> {
        self.call(project, |reply| {
            Message::Cancel(id.to_owned(), Some(owner), reply)
        })
        .await
    }

    async fn call<T>(
        &self,
        project: &ProjectId,
        make: impl FnOnce(oneshot::Sender<AppHostResult<T>>) -> Message,
    ) -> AppHostResult<T> {
        let stopped = || AppHostError::Io {
            path: self.paths.project_dir(project.as_str()),
            message: "task queue unavailable".into(),
        };
        let requests = {
            let mut workers = self.workers.lock().await;
            if self.closed.is_cancelled() {
                return Err(stopped());
            }
            if workers.get(project).is_some_and(|w| w.requests.is_closed())
                && let Some(old) = workers.remove(project)
            {
                old.close().await;
            }
            if !workers.contains_key(project) {
                let queue = queue::Queue::open(&self.paths, project, self.changes.clone()).await?;
                let (requests, rx) = mpsc::channel(32);
                let stop = self.closed.child();
                let done = tokio::spawn(queue.run(
                    rx,
                    self.boards.clone(),
                    self.slots.clone(),
                    stop.clone(),
                ));
                workers.insert(
                    project.clone(),
                    Worker {
                        requests,
                        stop,
                        done,
                    },
                );
            }
            workers[project].requests.clone()
        };
        let (tx, rx) = oneshot::channel();
        requests.send(make(tx)).await.map_err(|_| stopped())?;
        rx.await.map_err(|_| stopped())?
    }

    pub(crate) async fn recover(&self) {
        let Ok(mut dirs) = tokio::fs::read_dir(self.paths.projects_dir()).await else {
            return;
        };
        while let Ok(Some(entry)) = dirs.next_entry().await {
            if !entry.file_type().await.is_ok_and(|t| t.is_dir())
                || !entry.path().join(queue::FILE).exists()
            {
                continue;
            }
            let Ok(project) = ProjectId::try_new(entry.file_name().to_string_lossy()) else {
                continue;
            };
            if let Err(error) = self.list(&project).await {
                tracing::warn!(%error,"project task recovery deferred");
            }
        }
    }

    /// Hold the same cross-process lease until the project directory is gone.
    pub(crate) async fn before_delete(&self, project: &ProjectId) -> AppHostResult<File> {
        let mut workers = self.workers.lock().await;
        if let Some(worker) = workers.remove(project) {
            worker.close().await;
        }
        queue::lock(&self.paths, project)
    }

    pub(crate) async fn shutdown(&self) {
        self.closed.cancel();
        let mut workers = self.workers.lock().await;
        for (_, worker) in std::mem::take(&mut *workers) {
            worker.close().await;
        }
    }
}

impl Drop for TaskService {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

#[tokio::test]
async fn daily_tick_wakes_idle_worker_and_disable_survives_reopen() {
    use crate::{WorkspaceHost, WorkspaceScope};
    let dir = tempfile::tempdir().unwrap();
    let project = ProjectId::new("default");
    let open = || WorkspaceHost::try_with_defaults(WorkspaceScope::new("daily-test"), dir.path());
    let host = open().await.unwrap();
    let service = host.task_service();
    assert!(service.daily_summary(&project).await.unwrap().is_none());
    assert!(
        service
            .set_daily_summary(&project, Some("Invalid/Zone".into()))
            .await
            .is_err()
    );
    let mut changes = service.subscribe();
    let due =
        jiff::Timestamp::from_millisecond(jiff::Timestamp::now().as_millisecond() + 100).unwrap();
    let schedule = super::DailySummary {
        zone: "UTC".into(),
        next: due,
        last_skipped: None,
    };
    service
        .call(&project, |reply| Message::SetDaily(Some(schedule), reply))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            changes.changed().await.unwrap();
            let rows = service.list(&project).await.unwrap();
            if rows.iter().any(|row| row.state.is_terminal()) {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].state, mera_core::task::TaskState::Completed);
                assert!(rows[0].origin.is_none());
                break;
            }
        }
    })
    .await
    .unwrap();
    let next = service.daily_summary(&project).await.unwrap().unwrap();
    assert!(next.next > due);
    host.shutdown().await;
    let host = open().await.unwrap();
    assert_eq!(
        host.task_service().daily_summary(&project).await.unwrap(),
        Some(next)
    );
    host.task_service()
        .set_daily_summary(&project, None)
        .await
        .unwrap();
    host.shutdown().await;
    let host = open().await.unwrap();
    assert!(
        host.task_service()
            .daily_summary(&project)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(host.task_service().list(&project).await.unwrap().len(), 1);
    host.shutdown().await;
}
