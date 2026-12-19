use std::collections::BTreeSet;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, Entity, FocusHandle, Focusable, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Window, div, px,
};
use mera_app_host::dto::{ModRuntimeEnvironmentDto, ScriptApprovalsSnapshotDto};
use mera_app_host::mod_manager::UvSource;
use mera_app_host::{ApprovedScriptRecord, OnlinePrepareReview, ScriptApprovalReview};

use crate::panels::{render_pill, render_status_banner};
use crate::state::BoardStore;
use crate::theme::{MeraPalette, RADIUS_LG, RADIUS_XS};

/// Full-page panel displaying project script approvals, pending HITL reviews, and sandbox status.
pub struct ScriptsPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    snapshot: Option<ScriptApprovalsSnapshotDto>,
    runtime_env: Option<ModRuntimeEnvironmentDto>,
    expanded_code_digests: BTreeSet<String>,
    last_scripts_epoch: u64,
    last_project_epoch: u64,
    loading: bool,
    busy_key: Option<String>,
    status_msg: Option<String>,
    _subs: Vec<Subscription>,
}

impl ScriptsPanel {
    pub fn new(store: Entity<BoardStore>, cx: &mut Context<Self>) -> Self {
        let store_sub = cx.observe(&store, |this, store, cx| {
            let (scripts_epoch, project_epoch) = {
                let s = store.read(cx);
                (s.scripts_epoch(), s.project_epoch())
            };
            if scripts_epoch != this.last_scripts_epoch || project_epoch != this.last_project_epoch
            {
                let project_changed = project_epoch != this.last_project_epoch;
                this.last_scripts_epoch = scripts_epoch;
                this.last_project_epoch = project_epoch;
                if project_changed {
                    this.expanded_code_digests.clear();
                }
                this.reload(cx);
            } else {
                cx.notify();
            }
        });

        let mut panel = Self {
            focus_handle: cx.focus_handle(),
            store,
            snapshot: None,
            runtime_env: None,
            expanded_code_digests: BTreeSet::new(),
            last_scripts_epoch: 0,
            last_project_epoch: 0,
            loading: false,
            busy_key: None,
            status_msg: None,
            _subs: vec![store_sub],
        };
        panel.reload(cx);
        panel
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        self.loading = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let snapshot = bridge.script_approvals_snapshot();
                    let runtime = bridge.mods_runtime_env();
                    (snapshot, runtime)
                })
                .await;

            _ = this.update(cx, |panel, cx| {
                panel.loading = false;
                let (snap_res, runtime) = result;
                panel.runtime_env = Some(runtime);
                match snap_res {
                    Ok(snapshot) => {
                        panel.snapshot = Some(snapshot);
                    }
                    Err(err) => {
                        panel.status_msg = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_script_action<F>(
        &mut self,
        key: String,
        success_msg: &'static str,
        cx: &mut Context<Self>,
        action: F,
    ) where
        F: FnOnce(
                &crate::bridge::HostBridge,
            ) -> Result<ScriptApprovalsSnapshotDto, mera_app_host::AppHostError>
            + Send
            + 'static,
    {
        if self.busy_key.is_some() {
            return;
        }
        self.busy_key = Some(key);
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { action(&bridge) })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.busy_key = None;
                match result {
                    Ok(updated) => {
                        panel.snapshot = Some(updated);
                        panel.status_msg = Some(success_msg.to_owned());
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_scripts_changed(cx));
                    }
                    Err(err) => {
                        panel.status_msg = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn approve_execution(&mut self, exec_digest: String, cx: &mut Context<Self>) {
        let key = format!("exec:{exec_digest}");
        self.run_script_action(key, "Script execution approved.", cx, move |bridge| {
            bridge.script_approve_execution(&exec_digest)
        });
    }

    fn dismiss_execution(&mut self, exec_digest: String, cx: &mut Context<Self>) {
        let key = format!("exec:{exec_digest}");
        self.run_script_action(
            key,
            "Pending execution review dismissed.",
            cx,
            move |bridge| bridge.script_dismiss_execution(&exec_digest),
        );
    }

    fn revoke_execution(&mut self, exec_digest: String, cx: &mut Context<Self>) {
        let key = format!("revoke:{exec_digest}");
        self.run_script_action(key, "Script approval revoked.", cx, move |bridge| {
            bridge.script_revoke_execution(&exec_digest)
        });
    }

    fn approve_online_prepare(&mut self, env_hash: String, cx: &mut Context<Self>) {
        let key = format!("online:{env_hash}");
        self.run_script_action(
            key,
            "Online dependency preparation approved (once).",
            cx,
            move |bridge| bridge.script_approve_online_prepare(&env_hash),
        );
    }

    fn dismiss_online_prepare(&mut self, env_hash: String, cx: &mut Context<Self>) {
        let key = format!("online:{env_hash}");
        self.run_script_action(
            key,
            "Online preparation request dismissed.",
            cx,
            move |bridge| bridge.script_dismiss_online_prepare(&env_hash),
        );
    }
}

impl Focusable for ScriptsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ScriptsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = MeraPalette::for_theme(cx.theme());
        let project_id = self.store.read(cx).active_project_id().as_str().to_owned();
        let pending_online = self
            .snapshot
            .as_ref()
            .map(|s| s.pending_online_prepares.clone())
            .unwrap_or_default();
        let pending_execs = self
            .snapshot
            .as_ref()
            .map(|s| s.pending_executions.clone())
            .unwrap_or_default();
        let approved = self
            .snapshot
            .as_ref()
            .map(|s| s.approved_executions.clone())
            .unwrap_or_default();
        let pending_count = pending_online.len() + pending_execs.len();
        let approved_count = approved.len();
        let online_cards: Vec<_> = pending_online
            .into_iter()
            .map(|review| {
                self.render_online_review_card(review, &palette, cx)
                    .into_any_element()
            })
            .collect();
        let exec_cards: Vec<_> = pending_execs
            .into_iter()
            .map(|review| {
                self.render_exec_review_card(review, &palette, cx)
                    .into_any_element()
            })
            .collect();
        let approved_cards: Vec<_> = approved
            .into_iter()
            .map(|rec| {
                self.render_approved_card(rec, &palette, cx)
                    .into_any_element()
            })
            .collect();

        div()
            .id("scripts-panel-scroll")
            .size_full()
            .rounded_b(px(crate::theme::RADIUS_SHELL_INNER))
            .bg(palette.ground)
            .overflow_y_scrollbar()
            .text_color(palette.fg)
            .child(
                div().w_full().flex().justify_center().child(
                    div()
                        .w_full()
                        .max_w(px(896.))
                        .px(px(32.))
                        .py(px(28.))
                        .flex()
                        .flex_col()
                        .gap_5()
                        // Top page header
                        .child(
                            div()
                                .flex()
                                .items_start()
                                .justify_between()
                                .gap_4()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2p5()
                                                .child(
                                                    div()
                                                        .text_xl()
                                                        .font_semibold()
                                                        .text_color(palette.fg)
                                                        .child("Scripts"),
                                                )
                                                .child(render_pill(
                                                    project_id,
                                                    palette.fg2,
                                                    palette.tile,
                                                )),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(palette.fg2)
                                                .child("Review sandboxed Python script execution requests, dependency prepares, and saved approvals."),
                                        ),
                                )
                                .child(
                                    Button::new("scripts-refresh-btn")
                                        .small()
                                        .ghost()
                                        .icon(Icon::new(IconName::RefreshCw))
                                        .label("Refresh")
                                        .tooltip("Refresh script approvals and sandbox status")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.reload(cx);
                                        })),
                                ),
                        )
                        // Feedback status banner
                        .when_some(self.status_msg.clone(), |el, msg| {
                            el.child(render_status_banner(
                                "scripts-dismiss-status",
                                msg,
                                &palette,
                                cx.listener(|this, _, _, cx| {
                                    this.status_msg = None;
                                    cx.notify();
                                }),
                            ))
                        })
                        // Sandbox & Interpreter Status Banner
                        .child(self.render_status_card(&palette))
                        // Pending Reviews Section
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_3()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_semibold()
                                                .text_color(palette.fg)
                                                .child("Pending Reviews"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(palette.fg3)
                                                .child(format!("{pending_count} pending")),
                                        ),
                                )
                                .when(self.loading && self.snapshot.is_none(), |el| {
                                    el.child(empty_box("Loading script approvals…", &palette))
                                })
                                .when(self.snapshot.is_some() && pending_count == 0, |el| {
                                    el.child(empty_box(
                                        "No pending script execution or dependency prepare requests.",
                                        &palette,
                                    ))
                                })
                                .children(online_cards)
                                .children(exec_cards),
                        )
                        // Approved Scripts Section
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_3()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_semibold()
                                                .text_color(palette.fg)
                                                .child("Approved Scripts"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(palette.fg3)
                                                .child(format!("{approved_count} saved")),
                                        ),
                                )
                                .when(self.snapshot.is_some() && approved_count == 0, |el| {
                                    el.child(empty_box(
                                        "No approved script digests saved for this project.",
                                        &palette,
                                    ))
                                })
                                .children(approved_cards),
                        ),
                ),
            )
    }
}

impl ScriptsPanel {
    fn render_status_card(&self, palette: &MeraPalette) -> impl IntoElement {
        let snap = self.snapshot.as_ref();
        let rt = self.runtime_env.as_ref();

        div()
            .p_4()
            .rounded(px(RADIUS_LG))
            .border_1()
            .border_color(palette.hair)
            .bg(palette.surface)
            .shadow_xs()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .w(px(36.))
                            .h(px(36.))
                            .rounded(px(10.))
                            .bg(palette.tile)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(match snap {
                                Some(s) if s.sandbox_enforced => palette.ok,
                                Some(_) => palette.warn,
                                None => palette.fg3,
                            })
                            .child(
                                Icon::new(match snap {
                                    Some(s) if s.sandbox_enforced => IconName::ShieldCheck,
                                    Some(_) => IconName::ShieldAlert,
                                    None => IconName::Shield,
                                })
                                .size(px(16.)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(palette.fg)
                                    .child("ScriptStep OS Sandbox & uv Runtime"),
                            )
                            .child(match snap {
                                Some(s) => div()
                                    .text_xs()
                                    .text_color(palette.fg2)
                                    .child(format!(
                                        "Backend: {} ({})",
                                        s.sandbox_backend,
                                        if s.sandbox_enforced {
                                            "enforced"
                                        } else {
                                            "fallback"
                                        }
                                    ))
                                    .into_any_element(),
                                None => div()
                                    .text_xs()
                                    .text_color(palette.fg3)
                                    .child("Checking sandbox backend…")
                                    .into_any_element(),
                            }),
                    ),
            )
            .when_some(rt, |el, runtime| {
                let uv_label = match runtime.uv.source {
                    UvSource::EnvOverride => "uv: env override",
                    UvSource::ManagedPortable => "uv: managed portable",
                    UvSource::SystemPath => "uv: system PATH",
                    UvSource::Missing => "uv: missing",
                };
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .items_end()
                        .gap_1()
                        .child(render_pill(
                            uv_label,
                            if runtime.uv.available {
                                palette.ok
                            } else {
                                palette.warn
                            },
                            if runtime.uv.available {
                                palette.ok.opacity(0.14)
                            } else {
                                palette.warn.opacity(0.14)
                            },
                        ))
                        .when_some(runtime.uv.path.clone(), |el, path| {
                            el.child(
                                div()
                                    .max_w(px(320.))
                                    .truncate()
                                    .text_xs()
                                    .text_color(palette.fg3)
                                    .child(path),
                            )
                        }),
                )
            })
    }

    fn render_online_review_card(
        &self,
        review: OnlinePrepareReview,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let env_hash = review.env_hash.clone();
        let busy = self.busy_key.is_some();
        let hash_approve = env_hash.clone();
        let hash_dismiss = env_hash.clone();
        let python_label = if review.python.is_empty() {
            "default".to_owned()
        } else {
            review.python.clone()
        };

        div()
            .id(SharedString::from(format!("script-online-{env_hash}")))
            .p_4()
            .rounded(px(RADIUS_LG))
            .border_1()
            .border_color(palette.warn.opacity(0.45))
            .bg(palette.surface)
            .shadow_xs()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_color(palette.warn)
                                            .child(Icon::new(IconName::Globe).size(px(14.))),
                                    )
                                    .child(div().text_sm().font_semibold().child("Online Prepare"))
                                    .child(render_pill(
                                        short_digest(&env_hash),
                                        palette.fg2,
                                        palette.tile,
                                    ))
                                    .when(review.allow_source_build, |el| {
                                        el.child(render_pill(
                                            "source build",
                                            palette.warn,
                                            palette.warn.opacity(0.14),
                                        ))
                                    }),
                            )
                            .child(div().text_xs().text_color(palette.fg2).child(format!(
                                "Python {python_label}{}",
                                if review.no_build {
                                    " · wheel-only"
                                } else {
                                    ""
                                }
                            ))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .flex_shrink_0()
                            .child(
                                Button::new(SharedString::from(format!(
                                    "online-dismiss-{env_hash}"
                                )))
                                .small()
                                .ghost()
                                .label("Dismiss")
                                .disabled(busy)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.dismiss_online_prepare(hash_dismiss.clone(), cx);
                                    },
                                )),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "online-approve-{env_hash}"
                                )))
                                .small()
                                .primary()
                                .icon(Icon::new(IconName::Check))
                                .label("Approve Once")
                                .disabled(busy)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.approve_online_prepare(hash_approve.clone(), cx);
                                    },
                                )),
                            ),
                    ),
            )
            .child(render_deps_row(&review.dependencies, palette))
            .when(review.missing_uv || review.missing_managed_python, |el| {
                let mut notices = Vec::new();
                if review.missing_uv {
                    notices.push("uv not found");
                }
                if review.missing_managed_python {
                    notices.push("managed Python missing");
                }
                el.child(
                    div()
                        .text_xs()
                        .text_color(palette.warn)
                        .child(format!("Will bootstrap: {}", notices.join(", "))),
                )
            })
    }

    fn render_exec_review_card(
        &self,
        review: ScriptApprovalReview,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let digest = review.exec_digest.clone();
        let busy = self.busy_key.is_some();
        let show_code = self.expanded_code_digests.contains(&digest);
        let digest_toggle = digest.clone();
        let digest_approve = digest.clone();
        let digest_dismiss = digest.clone();
        let python_label = if review.python.is_empty() {
            "default".to_owned()
        } else {
            review.python.clone()
        };

        div()
            .id(SharedString::from(format!("script-exec-{digest}")))
            .p_4()
            .rounded(px(RADIUS_LG))
            .border_1()
            .border_color(palette.warn.opacity(0.45))
            .bg(palette.surface)
            .shadow_xs()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_color(palette.warn)
                                            .child(Icon::new(IconName::Terminal).size(px(14.))),
                                    )
                                    .child(div().text_sm().font_semibold().child("Execution"))
                                    .child(render_pill(
                                        short_digest(&digest),
                                        palette.fg2,
                                        palette.tile,
                                    ))
                                    .when(review.allow_source_build, |el| {
                                        el.child(render_pill(
                                            "source build",
                                            palette.warn,
                                            palette.warn.opacity(0.14),
                                        ))
                                    }),
                            )
                            .child(div().text_xs().text_color(palette.fg2).child(format!(
                                "Python {python_label} · {}",
                                if review.offline_sandbox {
                                    "offline sandbox"
                                } else {
                                    "unsandboxed"
                                }
                            ))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .flex_shrink_0()
                            .child(
                                Button::new(SharedString::from(format!(
                                    "exec-code-toggle-{digest}"
                                )))
                                .small()
                                .ghost()
                                .icon(Icon::new(IconName::Code))
                                .label(if show_code {
                                    "Hide Code"
                                } else {
                                    "Inspect Code"
                                })
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        if !this.expanded_code_digests.remove(&digest_toggle) {
                                            this.expanded_code_digests
                                                .insert(digest_toggle.clone());
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Button::new(SharedString::from(format!("exec-dismiss-{digest}")))
                                    .small()
                                    .ghost()
                                    .label("Dismiss")
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.dismiss_execution(digest_dismiss.clone(), cx);
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("exec-approve-{digest}")))
                                    .small()
                                    .primary()
                                    .icon(Icon::new(IconName::Check))
                                    .label("Approve")
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.approve_execution(digest_approve.clone(), cx);
                                    })),
                            ),
                    ),
            )
            .child(render_deps_row(&review.dependencies, palette))
            .when_some(review.lock_sha256.clone(), |el, lock| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(palette.fg3)
                        .child(format!("Lock: {}", short_digest(&lock))),
                )
            })
            .when(show_code, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!("exec-code-body-{digest}")))
                        .max_h(px(220.))
                        .overflow_y_scrollbar()
                        .p_3()
                        .rounded(px(RADIUS_XS))
                        .bg(palette.ground)
                        .border_1()
                        .border_color(palette.hair)
                        .text_xs()
                        .text_color(palette.fg)
                        .child(review.code),
                )
            })
    }

    fn render_approved_card(
        &self,
        record: ApprovedScriptRecord,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let digest = record.exec_digest.clone();
        let digest_revoke = digest.clone();
        let busy = self.busy_key.is_some();

        div()
            .id(SharedString::from(format!("script-approved-{digest}")))
            .p_4()
            .rounded(px(RADIUS_LG))
            .border_1()
            .border_color(palette.hair)
            .bg(palette.surface)
            .shadow_xs()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .child(render_pill(
                                short_digest(&digest),
                                palette.ok,
                                palette.ok.opacity(0.14),
                            ))
                            .when(!record.python.is_empty(), |el| {
                                el.child(render_pill(
                                    format!("Python {}", record.python),
                                    palette.fg2,
                                    palette.tile,
                                ))
                            })
                            .when(record.allow_source_build, |el| {
                                el.child(render_pill(
                                    "source build",
                                    palette.warn,
                                    palette.warn.opacity(0.14),
                                ))
                            }),
                    )
                    .child(render_deps_row(&record.dependencies, palette))
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.fg3)
                            .child(format!("Approved: {}", record.approved_at)),
                    ),
            )
            .child(
                Button::new(SharedString::from(format!("script-revoke-{digest}")))
                    .small()
                    .ghost()
                    .icon(Icon::new(IconName::Trash))
                    .label("Revoke")
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.revoke_execution(digest_revoke.clone(), cx);
                    })),
            )
    }
}

fn empty_box(text: &'static str, palette: &MeraPalette) -> impl IntoElement {
    div()
        .p_4()
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(palette.hair)
        .bg(palette.surface)
        .shadow_xs()
        .text_xs()
        .text_color(palette.fg2)
        .child(text)
}

fn render_deps_row(deps: &[String], palette: &MeraPalette) -> impl IntoElement {
    if deps.is_empty() {
        return div()
            .text_xs()
            .text_color(palette.fg3)
            .child("Dependencies: none")
            .into_any_element();
    }
    div()
        .flex()
        .flex_wrap()
        .gap_1p5()
        .children(
            deps.iter()
                .map(|dep| render_pill(dep.clone(), palette.fg2, palette.tile)),
        )
        .into_any_element()
}

fn short_digest(hex: &str) -> String {
    if hex.len() > 16 {
        format!("{}…{}", &hex[..12], &hex[hex.len() - 4..])
    } else {
        hex.to_owned()
    }
}
