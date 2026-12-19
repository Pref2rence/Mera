use super::*;
use mera_app_host::tasks::{TaskKind, TaskRecord, TaskResult};
use mera_core::command::{CommandActor, CommandActorKind};

#[derive(Default)]
pub(super) struct Drawer {
    pub(super) open: bool,
    rows: Vec<TaskRecord>,
    busy: bool,
    failed: bool,
    revision: u64,
}

enum Action {
    List,
    Submit,
    Cancel(String),
}

impl AgentPanel {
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
        self.jobs.revision += 1;
        let revision = self.jobs.revision;
        cx.notify();
        let request = bridge
            .runtime()
            .spawn(async move { request_jobs(workspace.task_service(), project, action).await });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let refresh = this
                .update(cx, |panel, cx| {
                    if panel.epoch != epoch {
                        return false;
                    }
                    let jobs = &mut panel.jobs;
                    jobs.busy = false;
                    jobs.failed = match result {
                        Ok(Ok(rows)) => {
                            jobs.rows = rows;
                            false
                        }
                        _ => true,
                    };
                    cx.notify();
                    jobs.open && !jobs.failed && jobs.rows.iter().any(|r| !r.state.is_terminal())
                })
                .unwrap_or(false);
            if refresh {
                let _ = bridge
                    .runtime()
                    .spawn(async {
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await
                    })
                    .await;
                _ = this.update(cx, |panel, cx| {
                    if panel.epoch == epoch && panel.jobs.open && panel.jobs.revision == revision {
                        panel.update_jobs(Action::List, cx);
                    }
                });
            }
        })
        .detach();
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

fn detail(row: &TaskRecord) -> String {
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
