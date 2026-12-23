use super::*;
use mera_app_host::tasks::{TaskFailure, TaskKind, TaskRecord, TaskResult};
use mera_core::command::{CommandActor, CommandActorKind};
use mera_core::task::TaskState;

#[derive(Default)]
pub(super) struct Drawer {
    pub(super) open: bool,
    local_zone: Option<String>,
    daily: Option<mera_app_host::tasks::DailySummary>,
    rows: Vec<TaskRecord>,
    busy: bool,
    failed: bool,
    pending: bool,
}

enum Action {
    List,
    Submit,
    Daily(Option<String>),
    Cancel(String),
}

impl AgentPanel {
    pub(super) fn watch_jobs(&mut self, cx: &mut Context<Self>) {
        let mut changes = self
            .store
            .read(cx)
            .bridge()
            .desktop_host()
            .workspace_arc()
            .task_service()
            .subscribe();
        self.refresh_jobs(cx);
        cx.spawn(async move |this, cx| {
            while changes.changed().await.is_ok() {
                if this.update(cx, |panel, cx| panel.refresh_jobs(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }
    pub(super) fn refresh_jobs(&mut self, cx: &mut Context<Self>) {
        if self.jobs.busy {
            self.jobs.pending = true;
        } else {
            self.update_jobs(Action::List, cx);
        }
    }

    fn receive_jobs(&mut self, cx: &mut Context<Self>) {
        let mut next = self.project_timeline.clone();
        next.active_items = self.timeline.items.clone();
        if !next.receive(&self.jobs.rows) {
            return;
        }
        let store = self.store.read(cx);
        if !store::save_timeline(
            store.bridge().app_data_dir(),
            store.active_project_id(),
            &next,
        ) {
            self.status = "Task result pending. Refresh Tasks to retry saving.".into();
            return;
        }
        if next.active_items.len() != self.timeline.items.len() {
            self.timeline.load(next.active_items.clone());
            self.scroll.scroll_to_bottom();
        }
        self.project_timeline = next;
    }

    pub(super) fn refresh_open_jobs(&mut self, cx: &mut Context<Self>) {
        if self.jobs.open {
            self.update_jobs(Action::List, cx);
        }
    }

    pub(super) fn toggle_jobs(&mut self, cx: &mut Context<Self>) {
        self.jobs.open = !self.jobs.open;
        if self.jobs.open {
            self.menu_open = false;
            self.update_jobs(Action::List, cx);
        }
        cx.notify();
    }

    fn update_jobs(&mut self, action: Action, cx: &mut Context<Self>) {
        if self.jobs.busy {
            return;
        }
        let store = self.store.read(cx);
        let epoch = self.epoch;
        if store.project_epoch() != epoch {
            return;
        }
        let project = store.active_project_id().clone();
        let bridge = store.bridge().clone();
        let workspace = bridge.desktop_host().workspace_arc();
        self.jobs.busy = true;
        cx.notify();
        let request = bridge.runtime().spawn(async move {
            let local = jiff::tz::TimeZone::try_system()
                .ok()
                .and_then(|tz| tz.iana_name().map(str::to_owned));
            let tasks = workspace.task_service();
            let rows = request_jobs(tasks, project.clone(), action).await?;
            tasks
                .daily_summary(&project)
                .await
                .map(|daily| (rows, daily, local))
        });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            _ = this.update(cx, |panel, cx| {
                if panel.epoch != epoch || panel.store.read(cx).project_epoch() != epoch {
                    return;
                }
                panel.jobs.busy = false;
                panel.jobs.failed = match result {
                    Ok(Ok((rows, daily, local))) => {
                        panel.jobs.local_zone = local;
                        panel.jobs.daily = daily;
                        panel.jobs.rows = rows;
                        panel.receive_jobs(cx);
                        false
                    }
                    _ => true,
                };
                if std::mem::take(&mut panel.jobs.pending) {
                    panel.refresh_jobs(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn daily_controls(&self, p: &MeraPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let daily = self.jobs.daily.as_ref();
        let enabled = daily.is_some();
        let local = self.jobs.local_zone.clone();
        let zone = daily
            .map(|d| d.zone.clone())
            .or_else(|| local.clone())
            .unwrap_or_else(|| "Zone unavailable".into());
        let date = |stamp: jiff::Timestamp| {
            stamp
                .in_tz(&zone)
                .map(|z| z.date().to_string())
                .unwrap_or_else(|_| "unavailable".into())
        };
        let next = daily
            .map(|d| format!("Next {} · 09:00", date(d.next)))
            .unwrap_or_else(|| "Daily summary · 09:00".into());
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(next)
                            .child(div().text_color(p.fg2).child(zone.clone())),
                    )
                    .child(
                        Button::new("daily-board")
                            .small()
                            .label(if enabled {
                                "Disable daily"
                            } else {
                                "Enable daily"
                            })
                            .tooltip(
                                "Daily board summary while Mera is open. Missed runs are skipped.",
                            )
                            .disabled(
                                self.jobs.busy || self.jobs.failed || (!enabled && local.is_none()),
                            )
                            .on_click(cx.listener(move |panel, _, _, cx| {
                                panel.update_jobs(
                                    Action::Daily(if enabled { None } else { local.clone() }),
                                    cx,
                                )
                            })),
                    ),
            )
            .when_some(daily.and_then(|d| d.last_skipped), |col, t| {
                col.child(
                    div()
                        .text_color(p.warn)
                        .child(format!("Last skipped · {}", date(t))),
                )
            })
    }

    pub(super) fn render_jobs(&self, p: &MeraPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let jobs = &self.jobs;
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .rounded(px(RADIUS_SM))
            .bg(p.ground)
            .text_xs()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().font_medium().text_color(p.fg).child("Project tasks"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .child(
                                Button::new("summary")
                                    .small()
                                    .label("Summarize board")
                                    .disabled(jobs.busy || jobs.failed)
                                    .on_click(cx.listener(|panel, _, _, cx| {
                                        panel.update_jobs(Action::Submit, cx)
                                    })),
                            )
                            .child(
                                Button::new("refresh-jobs")
                                    .small()
                                    .label("Refresh")
                                    .disabled(jobs.busy)
                                    .on_click(cx.listener(|panel, _, _, cx| {
                                        panel.update_jobs(Action::List, cx)
                                    })),
                            ),
                    ),
            )
            .child(self.daily_controls(p, cx))
            .when_some(self.activity.background, |col, n| {
                col.child(format!("TARS · {n} background (last report)"))
            })
            .when(jobs.failed, |col| {
                col.child("Task update failed. Refresh to check status.")
            })
            .when(jobs.rows.is_empty() && !jobs.failed, |col| {
                col.child(if jobs.busy {
                    "Loading…"
                } else {
                    "No project tasks"
                })
            })
            .child(
                div()
                    .id("project-job-list")
                    .max_h(px(180.))
                    .overflow_y_scroll()
                    .children(jobs.rows.iter().rev().map(|row| {
                        let id = row.id.clone();
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .py_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .child(task_head_line(row))
                                    .child(div().text_color(p.fg2).child(detail(row))),
                            )
                            .when(!row.state.is_terminal(), |line| {
                                line.child(
                                    Button::new(gpui_kit::SharedString::from(format!(
                                        "cancel-{id}"
                                    )))
                                    .small()
                                    .label("Cancel")
                                    .disabled(jobs.busy)
                                    .on_click(cx.listener(move |panel, _, _, cx| {
                                        panel.update_jobs(Action::Cancel(id.clone()), cx)
                                    })),
                                )
                            })
                    })),
            )
    }
}

pub(super) fn task_kind_label(kind: TaskKind) -> &'static str {
    match kind {
        TaskKind::BoardSummary => "Board summary",
        TaskKind::OfflineShell => "Offline shell",
    }
}

pub(super) fn task_actor_label(kind: CommandActorKind) -> &'static str {
    match kind {
        CommandActorKind::Human => "Human",
        CommandActorKind::Agent => "Agent",
        CommandActorKind::Importer => "Importer",
        CommandActorKind::System => "System",
    }
}

pub(super) fn task_state_label(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "Queued",
        TaskState::Running => "Running",
        TaskState::Completed => "Completed",
        TaskState::Failed => "Failed",
        TaskState::Cancelled => "Cancelled",
    }
}

pub(super) fn task_failure_label(failure: TaskFailure) -> &'static str {
    match failure {
        TaskFailure::Interrupted => "Interrupted",
        TaskFailure::BoardUnavailable => "Board unavailable",
        TaskFailure::ApprovalExpired => "Approval expired",
        TaskFailure::CommandFailed => "Command failed",
        TaskFailure::TimedOut => "Timed out",
    }
}

pub(super) fn task_head_line(row: &TaskRecord) -> String {
    format!(
        "{} · {} · {}",
        task_kind_label(row.kind),
        task_actor_label(row.actor.kind()),
        task_state_label(row.state)
    )
}

pub(super) fn detail(row: &TaskRecord) -> String {
    let elapsed = row.updated_ms.saturating_sub(row.created_ms).max(0);
    match (&row.result, &row.failure) {
        (Some(TaskResult::BoardSummary { version, items }), _) => {
            format!("{items} items · v{version} · {elapsed} ms")
        }
        (Some(TaskResult::OfflineShell), _) => format!("Exit 0 · {elapsed} ms"),
        (_, Some(error)) => format!("{} · {elapsed} ms", task_failure_label(*error)),
        _ => format!("{elapsed} ms to last update"),
    }
}

async fn request_jobs(
    tasks: &mera_app_host::tasks::TaskService,
    project: mera_core::model::ProjectId,
    action: Action,
) -> mera_app_host::AppHostResult<Vec<TaskRecord>> {
    match action {
        Action::List => {}
        Action::Submit => {
            tasks
                .submit(
                    &project,
                    CommandActor::new(CommandActorKind::Human),
                    TaskKind::BoardSummary,
                )
                .await?;
        }
        Action::Daily(zone) => tasks.set_daily_summary(&project, zone).await?,
        Action::Cancel(id) => {
            tasks.cancel(&project, &id).await?;
        }
    }
    tasks.list(&project).await
}

#[test]
fn project_summary_roundtrip_without_agent() {
    let temp = tempfile::tempdir().unwrap();
    let bridge = crate::bridge::HostBridge::bootstrap(temp.path().to_owned()).unwrap();
    let host = bridge.desktop_host().workspace_arc();
    let project = bridge.active_project_id();
    let service = host.task_service();
    bridge.runtime().block_on(async {
        let call = |action| request_jobs(service, project.clone(), action);
        assert!(call(Action::List).await.unwrap().is_empty());
        let submitted = call(Action::Submit).await.unwrap();
        assert_eq!(submitted[0].actor.kind(), CommandActorKind::Human);
        let id = submitted[0].id.clone();
        let row = wait_terminal(service, &project, 1).await.remove(0);
        assert!(detail(&row).contains("items"), "{row:?}");
        assert_eq!(call(Action::Cancel(id)).await.unwrap(), vec![row]);
        assert!(call(Action::Cancel("missing".into())).await.is_err());
    });
    bridge.shutdown();
}

#[test]
fn closed_drawer_receives_persisted_completion_without_a_model_turn() {
    use mera_app_host::tasks::{TaskOrigin, TaskTurn};
    let temp = tempfile::tempdir().unwrap();
    let bridge = crate::bridge::HostBridge::bootstrap(temp.path().to_owned()).unwrap();
    let host = bridge.desktop_host().workspace_arc();
    let project = bridge.active_project_id();
    let mut timeline = store::ProjectTimeline::default();
    let topic = timeline.topic_id();
    let service = host.task_service();
    let mut changes = service.subscribe();
    bridge.runtime().block_on(async{
        let origin=TaskOrigin{topic,session:"source-session".into()};
        let actor=CommandActor::new(CommandActorKind::Agent).with_id("tars");
        let first=service.submit_hosted(&project,actor.clone(),"summary",None,TaskTurn{origin:Some(origin.clone()),..Default::default()}).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5),async{
            loop{
                changes.changed().await.unwrap();
                let rows=service.list(&project).await.unwrap();
                if timeline.receive(&rows){break;}
            }
        }).await.unwrap();
        assert!(matches!(&timeline.active_items[..],[TimelineItem::TaskCompletion{id,summary}] if id==&first.id && summary.contains("items")));
        let retry=service.submit_hosted(&project,actor,"summary",None,TaskTurn{origin:Some(TaskOrigin{topic:"other".into(),session:"other".into()}),..Default::default()}).await.unwrap();
        assert_eq!(retry.origin,Some(origin));
        assert!(!timeline.receive(&service.list(&project).await.unwrap()));
        assert!(store::save_timeline(bridge.app_data_dir(),&project,&timeline));
        let mut reloaded=store::load_timeline(bridge.app_data_dir(),&project);
        assert!(!reloaded.receive(&service.list(&project).await.unwrap()));
    });
    bridge.shutdown();
}

// Mirrors AgentPanel::receive_jobs: the rendered timeline is copied into
// active_items, the polled rows are received, and only a changing snapshot is
// persisted.
#[cfg(test)]
fn receive_jobs_round(
    dir: &std::path::Path,
    project: &mera_core::model::ProjectId,
    timeline: &mut store::ProjectTimeline,
    rendered: &mut Vec<TimelineItem>,
    rows: &[TaskRecord],
) -> bool {
    let mut next = timeline.clone();
    next.active_items = rendered.clone();
    if !next.receive(rows) {
        return false;
    }
    assert!(store::save_timeline(dir, project, &next));
    if next.active_items.len() != rendered.len() {
        *rendered = next.active_items.clone();
    }
    *timeline = next;
    true
}

#[cfg(test)]
fn card_count(items: &[TimelineItem]) -> usize {
    items
        .iter()
        .filter(|item| matches!(item, TimelineItem::TaskCompletion { .. }))
        .count()
}

/// Polls the real task service until exactly `expected` rows are all terminal.
#[cfg(test)]
async fn wait_terminal(
    service: &mera_app_host::tasks::TaskService,
    project: &mera_core::model::ProjectId,
    expected: usize,
) -> Vec<TaskRecord> {
    let mut rows = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            rows = service.list(project).await.unwrap();
            if rows.len() == expected && rows.iter().all(|row| row.state.is_terminal()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    rows
}

// Production path: real TaskService rows through the receive_jobs sequence. A
// poll that lists only the newly finished row must not re-emit the card of an
// earlier finished row, before or after a reload of the snapshot.
#[test]
fn poll_that_omits_a_finished_row_does_not_duplicate_its_card() {
    use mera_app_host::tasks::{TaskOrigin, TaskTurn};
    let temp = tempfile::tempdir().unwrap();
    let bridge = crate::bridge::HostBridge::bootstrap(temp.path().to_owned()).unwrap();
    let host = bridge.desktop_host().workspace_arc();
    let project = bridge.active_project_id();
    let service = host.task_service();
    let dir = bridge.app_data_dir();
    let mut timeline = store::ProjectTimeline::default();
    let mut rendered: Vec<TimelineItem> = Vec::new();
    let origin = TaskOrigin {
        topic: timeline.topic_id(),
        session: "source-session".into(),
    };
    let actor = CommandActor::new(CommandActorKind::Agent).with_id("tars");
    bridge.runtime().block_on(async {
        let turn = || TaskTurn {
            origin: Some(origin.clone()),
            ..Default::default()
        };
        let first = service
            .submit_hosted(&project, actor.clone(), "omitted-first", None, turn())
            .await
            .unwrap();
        let rows = wait_terminal(service, &project, 1).await;
        assert!(receive_jobs_round(
            dir,
            &project,
            &mut timeline,
            &mut rendered,
            &rows
        ));
        assert_eq!(card_count(&rendered), 1);
        let second = service
            .submit_hosted(&project, actor.clone(), "omitted-second", None, turn())
            .await
            .unwrap();
        let all = wait_terminal(service, &project, 2).await;
        // This poll reports only the newly finished row; the earlier finished row
        // is missing from the list read.
        let second_only: Vec<TaskRecord> = all
            .iter()
            .filter(|row| row.id == second.id)
            .cloned()
            .collect();
        assert_eq!(second_only.len(), 1, "{all:?}");
        assert!(second_only.iter().all(|row| row.id != first.id));
        assert!(receive_jobs_round(
            dir,
            &project,
            &mut timeline,
            &mut rendered,
            &second_only
        ));
        assert_eq!(card_count(&rendered), 2);
        // After a reload the missing row is back in the list: its card must not
        // be rendered a second time.
        let mut reloaded = store::load_timeline(dir, &project);
        let mut reloaded_rendered = reloaded.active_items.clone();
        assert!(!receive_jobs_round(
            dir,
            &project,
            &mut reloaded,
            &mut reloaded_rendered,
            &all
        ));
        assert_eq!(card_count(&reloaded.active_items), 2);
    });
    bridge.shutdown();
}

#[test]
fn task_labels_format_cleanly_without_debug_syntax() {
    assert_eq!(task_kind_label(TaskKind::BoardSummary), "Board summary");
    assert_eq!(task_kind_label(TaskKind::OfflineShell), "Offline shell");
    assert_eq!(task_actor_label(CommandActorKind::Human), "Human");
    assert_eq!(task_actor_label(CommandActorKind::Agent), "Agent");
    assert_eq!(task_state_label(TaskState::Queued), "Queued");
    assert_eq!(task_state_label(TaskState::Completed), "Completed");
    assert_eq!(
        task_failure_label(TaskFailure::ApprovalExpired),
        "Approval expired"
    );
    assert_eq!(
        task_failure_label(TaskFailure::CommandFailed),
        "Command failed"
    );
    assert_eq!(task_failure_label(TaskFailure::TimedOut), "Timed out");
}
