use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel, PanelEvent};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, ThemeMode};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Styled as _, Subscription, Window, div, px,
};
use mera_app_host::dto::{StoragePreflightResultDto, StorageStatusDto, StorageWriteKind};

use crate::panels::format_bytes;
use crate::state::BoardStore;
use crate::theme::{MeraPalette, RADIUS_SM, RADIUS_XS, set_theme_mode};

/// Right dock panel displaying workspace paths, MCP status, theme persistence, and storage diagnostics.
pub struct SettingsPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    storage: Option<StorageStatusDto>,
    preflight: Option<StoragePreflightResultDto>,
    last_storage_epoch: u64,
    last_project_epoch: u64,
    loading: bool,
    status_msg: Option<String>,
    _subs: Vec<Subscription>,
}

impl SettingsPanel {
    pub fn new(store: Entity<BoardStore>, cx: &mut Context<Self>) -> Self {
        let store_sub = cx.observe(&store, |this, store, cx| {
            let (storage_epoch, project_epoch) = {
                let s = store.read(cx);
                (s.storage_epoch(), s.project_epoch())
            };
            if storage_epoch != this.last_storage_epoch || project_epoch != this.last_project_epoch
            {
                this.last_storage_epoch = storage_epoch;
                this.last_project_epoch = project_epoch;
                this.refresh_storage(cx);
            } else {
                cx.notify();
            }
        });

        let mut panel = Self {
            focus_handle: cx.focus_handle(),
            store,
            storage: None,
            preflight: None,
            last_storage_epoch: 0,
            last_project_epoch: 0,
            loading: false,
            status_msg: None,
            _subs: vec![store_sub],
        };
        panel.refresh_storage(cx);
        panel
    }

    pub fn refresh_storage(&mut self, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        self.loading = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.storage_status() })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.loading = false;
                match result {
                    Ok(status) => panel.storage = Some(status),
                    Err(err) => panel.status_msg = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn clean_cache(&mut self, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.storage_clean_cache() })
                .await;
            _ = this.update(cx, |panel, cx| {
                match result {
                    Ok(res) => {
                        panel.status_msg = Some(format!(
                            "Cleaned {} file(s), freed {}",
                            res.deleted_files,
                            format_bytes(res.freed_bytes)
                        ));
                        panel.storage = Some(res.status);
                    }
                    Err(err) => panel.status_msg = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn clean_project_history(&mut self, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.storage_clean_project_history() })
                .await;
            _ = this.update(cx, |panel, cx| {
                match result {
                    Ok(res) => {
                        panel.status_msg = Some(format!(
                            "Cleaned {} history blob(s), freed {}",
                            res.deleted_files,
                            format_bytes(res.freed_bytes)
                        ));
                        panel.storage = Some(res.status);
                    }
                    Err(err) => panel.status_msg = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_budget(&mut self, limit_bytes: Option<u64>, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.storage_set_budget(limit_bytes) })
                .await;
            _ = this.update(cx, |panel, cx| {
                match result {
                    Ok(status) => {
                        panel.storage = Some(status);
                        panel.status_msg = Some(match limit_bytes {
                            Some(b) => format!("Budget set to {}", format_bytes(b)),
                            None => "Storage budget cleared (unlimited)".to_owned(),
                        });
                    }
                    Err(err) => panel.status_msg = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_preflight_probe(&mut self, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        let probe_bytes = 64 * 1024 * 1024_u64;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    bridge.storage_preflight_write(
                        StorageWriteKind::Library,
                        probe_bytes,
                        Vec::new(),
                    )
                })
                .await;
            _ = this.update(cx, |panel, cx| {
                match result {
                    Ok(res) => {
                        panel.preflight = Some(res);
                        panel.status_msg = None;
                    }
                    Err(err) => panel.status_msg = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl EventEmitter<PanelEvent> for SettingsPanel {}

impl Focusable for SettingsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for SettingsPanel {
    fn panel_name(&self) -> &'static str {
        "SettingsPanel"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }
}

impl Panel for SettingsPanel {
    fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        "Settings"
    }
}

impl Render for SettingsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode.is_dark();
        let palette = MeraPalette::for_theme(cx.theme());

        let (active_project_label, app_data_dir, workspace_dir, mods_dir, mcp_addr) = {
            let store_ref = self.store.read(cx);
            let bridge = store_ref.bridge();
            let active_label = store_ref
                .active_project()
                .map(|p| format!("{} ({})", p.name, p.id))
                .unwrap_or_else(|| store_ref.active_project_id().as_str().to_owned());
            (
                active_label,
                bridge.app_data_dir().to_path_buf(),
                bridge.workspace_base_path(),
                bridge.mods_root(),
                bridge.mcp_local_addr(),
            )
        };

        let store_for_switch = self.store.clone();
        let app_data_reveal = app_data_dir.clone();
        let workspace_reveal = workspace_dir.clone();
        let mods_reveal = mods_dir.clone();

        let path_row =
            |id: &'static str, label: &'static str, path_str: String, path: std::path::PathBuf| {
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(palette.fg2)
                                    .child(label),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(palette.fg3)
                                    .child(path_str),
                            ),
                    )
                    .child(
                        Button::new(id)
                            .xsmall()
                            .ghost()
                            .icon(Icon::new(IconName::ExternalLink))
                            .tooltip("Reveal in file manager")
                            .on_click(move |_, _, cx| {
                                cx.reveal_path(&path);
                            }),
                    )
            };

        div()
            .id("settings-panel-scroll")
            .size_full()
            .bg(palette.app)
            .overflow_y_scrollbar()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .text_color(palette.fg)
            .child(
                div()
                    .p_2p5()
                    .rounded(px(RADIUS_SM))
                    .border_1()
                    .border_color(palette.hair_strong)
                    .bg(palette.surface)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .font_semibold()
                            .child(Icon::new(if is_dark { IconName::Moon } else { IconName::Sun }).size(px(14.)))
                            .child("Appearance"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(div().text_xs().font_medium().child("Dark Theme"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(palette.fg3)
                                            .child("Saved to gpui-preferences.json"),
                                    ),
                            )
                            .child(
                                Switch::new("settings-dark-mode")
                                    .checked(is_dark)
                                    .on_change(move |checked, window, cx| {
                                        let next = if *checked {
                                            ThemeMode::Dark
                                        } else {
                                            ThemeMode::Light
                                        };
                                        set_theme_mode(next, Some(window), cx);
                                        store_for_switch.update(cx, |store, cx| {
                                            store.persist_theme_mode(next, cx);
                                        });
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .p_2p5()
                    .rounded(px(RADIUS_SM))
                    .border_1()
                    .border_color(palette.hair_strong)
                    .bg(palette.surface)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .font_semibold()
                            .child(Icon::new(IconName::Folder).size(px(14.)))
                            .child("Workspace & Runtime"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(palette.fg2)
                                    .child(format!("Active Project: {active_project_label}")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if mcp_addr.is_some() {
                                        palette.ok
                                    } else {
                                        palette.fg3
                                    })
                                    .child(match mcp_addr {
                                        Some(addr) => format!("MCP Dev Server: http://{addr}"),
                                        None => "MCP Dev Server: off (set MERA_MCP_PORT & MERA_MCP_TOKEN)".to_owned(),
                                    }),
                            )
                            .child(path_row(
                                "reveal-app-data",
                                "App Data Root",
                                app_data_dir.display().to_string(),
                                app_data_reveal,
                            ))
                            .child(path_row(
                                "reveal-workspace",
                                "Workspace Data",
                                workspace_dir.display().to_string(),
                                workspace_reveal,
                            ))
                            .child(path_row(
                                "reveal-mods",
                                "Mods Directory",
                                mods_dir.display().to_string(),
                                mods_reveal,
                            )),
                    ),
            )
            .child(
                div()
                    .p_2p5()
                    .rounded(px(RADIUS_SM))
                    .border_1()
                    .border_color(palette.hair_strong)
                    .bg(palette.surface)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .text_xs()
                                    .font_semibold()
                                    .child(Icon::new(IconName::HardDrive).size(px(14.)))
                                    .child("Storage & Cleanup"),
                            )
                            .child(
                                Button::new("storage-refresh-btn")
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::new(IconName::RefreshCw))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_storage(cx);
                                    })),
                            ),
                    )
                    .when_some(self.status_msg.clone(), |el, msg| {
                        el.child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded(px(RADIUS_XS))
                                .bg(palette.tile)
                                .text_xs()
                                .text_color(palette.fg2)
                                .child(msg),
                        )
                    })
                    .child(match &self.storage {
                        Some(st) => {
                            let disk_text = match (st.disk_available_bytes, st.disk_total_bytes) {
                                (Some(avail), Some(total)) => format!(
                                    "{} free of {}",
                                    format_bytes(avail),
                                    format_bytes(total)
                                ),
                                _ => "Disk space unavailable".to_owned(),
                            };
                            let budget_text = st
                                .limit_bytes
                                .map(format_bytes)
                                .unwrap_or_else(|| "Unlimited".to_owned());
                            let cat = &st.categories;
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(palette.fg)
                                        .child(format!(
                                            "Managed Total: {} · Budget: {}",
                                            format_bytes(st.total_bytes),
                                            budget_text
                                        )),
                                )
                                .child(div().text_xs().text_color(palette.fg3).child(disk_text))
                                .when(st.over_budget || st.below_disk_floor, |el| {
                                    el.child(
                                        div()
                                            .px_2()
                                            .py_1()
                                            .rounded(px(RADIUS_XS))
                                            .bg(palette.err.opacity(0.14))
                                            .text_xs()
                                            .text_color(palette.err)
                                            .child(if st.over_budget {
                                                "Storage exceeds configured budget."
                                            } else {
                                                "Disk free space is below the 10% safety floor."
                                            }),
                                    )
                                })
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .p_2()
                                        .rounded(px(RADIUS_XS))
                                        .bg(palette.tile)
                                        .text_xs()
                                        .text_color(palette.fg2)
                                        .child(format!("Library: {}", format_bytes(cat.library_bytes)))
                                        .child(format!(
                                            "Projects: {} (history: {})",
                                            format_bytes(cat.projects_total_bytes),
                                            format_bytes(cat.history_total_bytes)
                                        ))
                                        .child(format!("Cache: {}", format_bytes(cat.cache_bytes)))
                                        .child(format!(
                                            "Models / Workers / Mods: {} / {} / {}",
                                            format_bytes(cat.models_bytes),
                                            format_bytes(cat.workers_bytes),
                                            format_bytes(cat.mods_bytes)
                                        )),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap_1()
                                        .child(
                                            Button::new("budget-none")
                                                .xsmall()
                                                .when_else(
                                                    st.limit_bytes.is_none(),
                                                    |b| b.primary(),
                                                    |b| b.ghost(),
                                                )
                                                .label("No Limit")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.set_budget(None, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("budget-10g")
                                                .xsmall()
                                                .when_else(
                                                    st.limit_bytes == Some(10 * 1024 * 1024 * 1024),
                                                    |b| b.primary(),
                                                    |b| b.ghost(),
                                                )
                                                .label("10 GiB")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.set_budget(Some(10 * 1024 * 1024 * 1024), cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("budget-50g")
                                                .xsmall()
                                                .when_else(
                                                    st.limit_bytes == Some(50 * 1024 * 1024 * 1024),
                                                    |b| b.primary(),
                                                    |b| b.ghost(),
                                                )
                                                .label("50 GiB")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.set_budget(Some(50 * 1024 * 1024 * 1024), cx);
                                                })),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap_1p5()
                                        .child(
                                            Button::new("storage-clean-cache")
                                                .small()
                                                .secondary()
                                                .icon(Icon::new(IconName::Trash))
                                                .label("Clean Cache")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.clean_cache(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("storage-clean-history")
                                                .small()
                                                .secondary()
                                                .label("Clean History")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.clean_project_history(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("storage-preflight")
                                                .small()
                                                .ghost()
                                                .label("Preflight 64 MiB")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.run_preflight_probe(cx);
                                                })),
                                        ),
                                )
                                .when_some(self.preflight.clone(), |el, pf| {
                                    el.child(
                                        div()
                                            .p_2()
                                            .rounded(px(RADIUS_XS))
                                            .border_1()
                                            .border_color(if pf.requires_confirm {
                                                palette.warn
                                            } else {
                                                palette.ok
                                            })
                                            .text_xs()
                                            .text_color(palette.fg2)
                                            .child(format!(
                                                "Preflight (64 MiB): {} · projected {}",
                                                if pf.requires_confirm {
                                                    format!("confirm ({:?})", pf.reason)
                                                } else {
                                                    "ok".to_owned()
                                                },
                                                format_bytes(pf.projected_total_bytes)
                                            )),
                                    )
                                })
                                .into_any_element()
                        }
                        None => div()
                            .text_xs()
                            .text_color(palette.fg3)
                            .child(if self.loading {
                                "Scanning storage…"
                            } else {
                                "No storage telemetry yet."
                            })
                            .into_any_element(),
                    }),
            )
    }
}
