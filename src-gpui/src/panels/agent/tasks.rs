use super::*;
use mera_app_host::tasks::{TaskKind, TaskRecord, TaskResult};
use mera_core::command::{CommandActor, CommandActorKind};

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
                    .child("Project tasks")
                    .child(
                        Button::new("summary")
                            .small()
                            .label("Summarize board")
                            .disabled(jobs.busy || jobs.failed)
                            .on_click(
                                cx.listener(|panel, _, _, cx| {
                                    panel.update_jobs(Action::Submit, cx)
                                }),
                            ),
                    )
                    .child(
                        Button::new("refresh-jobs")
                            .small()
                            .label("Refresh")
                            .disabled(jobs.busy)
                            .on_click(
                                cx.listener(|panel, _, _, cx| panel.update_jobs(Action::List, cx)),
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
                                    .child(format!(
                                        "{} · {:?} · {:?}",
                                        match row.kind {
                                            TaskKind::BoardSummary => "Board summary",
                                            TaskKind::OfflineShell => "Offline shell",
                                        },
                                        row.actor.kind(),
                                        row.state
                                    ))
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

pub(super) fn detail(row: &TaskRecord) -> String {
    let elapsed = row.updated_ms.saturating_sub(row.created_ms).max(0);
    match (&row.result, &row.failure) {
        (Some(TaskResult::BoardSummary { version, items }), _) => {
            format!("{items} items · v{version} · {elapsed} ms")
        }
        (Some(TaskResult::OfflineShell), _) => format!("Exit 0 · {elapsed} ms"),
        (_, Some(error)) => format!("{error:?} · {elapsed} ms"),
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
    bridge.runtime().block_on(async {
        let call = |action| request_jobs(host.task_service(), project.clone(), action);
        assert!(call(Action::List).await.unwrap().is_empty());
        let rows = call(Action::Submit).await.unwrap();
        assert_eq!(rows[0].actor.kind(), CommandActorKind::Human);
        let id = rows[0].id.clone();
        let row = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let mut rows = call(Action::List).await.unwrap();
                if rows[0].state.is_terminal() {
                    break rows.remove(0);
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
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
