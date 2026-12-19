use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, ThemeMode};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use mera_app_host::dto::{StoragePreflightResultDto, StorageStatusDto, StorageWriteKind};

use crate::panels::format_bytes;
use crate::state::BoardStore;
use crate::theme::{
    FONT_SIZE_BODY_SM, FONT_SIZE_CAPTION, FONT_SIZE_DISPLAY_SM, FONT_SIZE_HEADLINE_LG,
    FONT_SIZE_UI, MeraPalette, RADIUS_FULL, RADIUS_LG, RADIUS_MD, RADIUS_SM, RADIUS_XS,
    set_theme_mode,
};

const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsSection {
    #[default]
    Appearance,
    Shortcuts,
    Storage,
    Runtime,
    About,
    AgentModel,
    AgentLibrary,
}

impl SettingsSection {
    pub const APP_ITEMS: [Self; 5] = [
        Self::Appearance,
        Self::Shortcuts,
        Self::Storage,
        Self::Runtime,
        Self::About,
    ];

    pub const AGENT_ITEMS: [Self; 2] = [Self::AgentModel, Self::AgentLibrary];

    pub fn nav_label(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Shortcuts => "Shortcuts",
            Self::Storage => "Storage",
            Self::Runtime => "Runtime",
            Self::About => "About",
            Self::AgentModel => "TARS Model",
            Self::AgentLibrary => "Skills & MCP",
        }
    }

    pub fn heading(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Shortcuts => "Shortcuts",
            Self::Storage => "Storage",
            Self::Runtime => "Workspace & Runtime",
            Self::About => "About",
            Self::AgentModel => "TARS Model",
            Self::AgentLibrary => "Skills & MCP",
        }
    }

    pub fn is_agent(self) -> bool {
        matches!(self, Self::AgentModel | Self::AgentLibrary)
    }
}

/// Bordered white surface card whose child rows are separated by soft hairlines.
pub(crate) fn settings_card(
    palette: &MeraPalette,
    rows: impl IntoIterator<Item = AnyElement>,
) -> AnyElement {
    let mut card = div()
        .w_full()
        .overflow_hidden()
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(palette.hair)
        .bg(palette.surface)
        .flex()
        .flex_col();
    for (idx, row) in rows.into_iter().enumerate() {
        let mut wrapper = div().w_full();
        if idx > 0 {
            wrapper = wrapper.border_t_1().border_color(palette.hair_soft);
        }
        card = card.child(wrapper.child(row));
    }
    card.into_any_element()
}

/// Single setting row: label + optional description on the left, control on the right.
pub(crate) fn setting_row(
    palette: &MeraPalette,
    label: impl Into<SharedString>,
    description: Option<SharedString>,
    control: impl IntoElement,
) -> AnyElement {
    div()
        .w_full()
        .px_5()
        .py_3p5()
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
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(FONT_SIZE_BODY_SM))
                        .font_medium()
                        .text_color(palette.fg)
                        .child(label.into()),
                )
                .when_some(description, |col, desc| {
                    col.child(
                        div()
                            .text_size(px(FONT_SIZE_CAPTION))
                            .text_color(palette.fg2)
                            .child(desc),
                    )
                }),
        )
        .child(div().flex_shrink_0().child(control))
        .into_any_element()
}

/// Read-only value chip aligned with select controls and keycaps.
pub(crate) fn value_chip(palette: &MeraPalette, text: impl Into<SharedString>) -> AnyElement {
    div()
        .h(px(32.))
        .px_2p5()
        .rounded(px(RADIUS_XS))
        .border_1()
        .border_color(palette.hair)
        .bg(palette.app)
        .flex()
        .items_center()
        .text_size(px(FONT_SIZE_UI))
        .font_medium()
        .text_color(palette.fg2)
        .child(text.into())
        .into_any_element()
}

/// Recessed segmented-control track matching Tauri's Appearance and Budget toggles.
pub(crate) fn segmented_track(
    palette: &MeraPalette,
    items: impl IntoIterator<Item = AnyElement>,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .p(px(2.))
        .rounded(px(RADIUS_SM))
        .border_1()
        .border_color(palette.hair_soft)
        .bg(palette.app)
        .children(items)
        .into_any_element()
}

/// Individual option inside [`segmented_track`].
pub(crate) fn segmented_item(
    id: impl Into<gpui_kit::ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    disabled: bool,
    palette: &MeraPalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id.into())
        .h(px(28.))
        .px_3()
        .rounded(px(RADIUS_XS))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(FONT_SIZE_UI))
        .font_medium()
        .when(active, |el| {
            el.bg(palette.surface)
                .text_color(palette.fg)
                .border_1()
                .border_color(palette.hair)
                .shadow_xs()
        })
        .when(!active, |el| {
            el.border_1()
                .border_color(gpui_kit::transparent_black())
                .text_color(palette.fg2)
                .when(!disabled, |el| {
                    el.hover(|s| s.bg(palette.hover).text_color(palette.fg))
                })
        })
        .when(disabled, |el| el.opacity(0.45))
        .when(!disabled, |el| el.cursor_pointer().on_click(on_click))
        .child(label.into())
        .into_any_element()
}

/// Section title matching Tauri's `text-headline-lg` (24px semibold).
pub(crate) fn settings_section_heading(
    palette: &MeraPalette,
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
) -> AnyElement {
    div()
        .mb_4()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(px(FONT_SIZE_HEADLINE_LG))
                .font_semibold()
                .text_color(palette.fg)
                .child(title.into()),
        )
        .when_some(subtitle, |col, text| {
            col.child(
                div()
                    .text_size(px(FONT_SIZE_UI))
                    .text_color(palette.fg2)
                    .child(text),
            )
        })
        .into_any_element()
}

fn color_dot(color: Hsla) -> AnyElement {
    div()
        .w(px(8.))
        .h(px(8.))
        .flex_shrink_0()
        .rounded(px(RADIUS_FULL))
        .bg(color)
        .into_any_element()
}

/// Settings dialog content panel rendering Appearance, Shortcuts, Storage, Runtime, and About.
pub struct SettingsPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    section: SettingsSection,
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
            section: SettingsSection::Appearance,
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

    pub fn set_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if self.section != section {
            self.section = section;
            if section == SettingsSection::Storage && self.storage.is_none() {
                self.refresh_storage(cx);
            }
            cx.notify();
        }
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

    fn render_appearance(&self, palette: &MeraPalette, is_dark: bool) -> AnyElement {
        let store_light = self.store.clone();
        let store_dark = self.store.clone();
        let toggle = segmented_track(
            palette,
            [
                segmented_item(
                    "settings-mode-light",
                    "Light",
                    !is_dark,
                    false,
                    palette,
                    move |_, window, cx| {
                        set_theme_mode(ThemeMode::Light, Some(window), cx);
                        store_light.update(cx, |s, cx| s.persist_theme_mode(ThemeMode::Light, cx));
                    },
                ),
                segmented_item(
                    "settings-mode-dark",
                    "Dark",
                    is_dark,
                    false,
                    palette,
                    move |_, window, cx| {
                        set_theme_mode(ThemeMode::Dark, Some(window), cx);
                        store_dark.update(cx, |s, cx| s.persist_theme_mode(ThemeMode::Dark, cx));
                    },
                ),
            ],
        );

        div()
            .flex()
            .flex_col()
            .child(settings_section_heading(
                palette,
                SettingsSection::Appearance.heading(),
                None,
            ))
            .child(settings_card(
                palette,
                [setting_row(
                    palette,
                    "Color mode",
                    Some("Choose between light and dark workbench surfaces.".into()),
                    toggle,
                )],
            ))
            .into_any_element()
    }

    fn render_shortcuts(&self, palette: &MeraPalette) -> AnyElement {
        let mac = cfg!(target_os = "macos");
        let cmd = |key: &str, shift: bool| -> String {
            if mac {
                format!("{}⌘{key}", if shift { "⇧" } else { "" })
            } else {
                format!("Ctrl+{}{key}", if shift { "Shift+" } else { "" })
            }
        };
        let entries: Vec<(&'static str, Option<&'static str>, String)> = vec![
            ("Command palette", None, cmd("K", false)),
            ("Settings", None, cmd(",", false)),
            (
                "Undo",
                Some("Revert the latest board change"),
                cmd("Z", false),
            ),
            (
                "Redo",
                Some("Reapply the last undone board change"),
                cmd("Z", true),
            ),
            (
                "Delete selection",
                Some("Remove selected cards from the canvas"),
                if mac { "⌫".into() } else { "Delete".into() },
            ),
            (
                "Send TARS message",
                Some("Submit prompt from the multi-line composer"),
                if mac {
                    "⌘↵".into()
                } else {
                    "Ctrl+Enter".into()
                },
            ),
            ("Fit view to board", None, cmd("0", false)),
            (
                "Zoom in / out",
                None,
                format!("{} / {}", cmd("+", false), cmd("−", false)),
            ),
            ("Close dialog or cancel", None, "Esc".into()),
        ];

        let rows = entries.into_iter().map(|(label, desc, keys)| {
            let keycap = div()
                .h(px(28.))
                .min_w(px(32.))
                .px_2()
                .rounded(px(RADIUS_XS))
                .border_1()
                .border_color(palette.hair)
                .bg(palette.app)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(FONT_SIZE_UI))
                .font_medium()
                .text_color(palette.fg2)
                .child(keys);
            setting_row(palette, label, desc.map(Into::into), keycap)
        });

        div()
            .flex()
            .flex_col()
            .child(settings_section_heading(
                palette,
                SettingsSection::Shortcuts.heading(),
                None,
            ))
            .child(settings_card(palette, rows))
            .into_any_element()
    }

    fn render_runtime(&self, palette: &MeraPalette, cx: &Context<Self>) -> AnyElement {
        let (active_project_label, app_data_dir, workspace_dir, mods_dir, mcp_addr) = {
            let store_ref = self.store.read(cx);
            let bridge = store_ref.bridge();
            let active_label = store_ref
                .active_project()
                .map(|p| p.name.clone())
                .unwrap_or_else(|| store_ref.active_project_id().as_str().to_owned());
            (
                active_label,
                bridge.app_data_dir().to_path_buf(),
                bridge.workspace_base_path(),
                bridge.mods_root(),
                bridge.mcp_local_addr(),
            )
        };

        let mcp_chip = match &mcp_addr {
            Some(addr) => div()
                .h(px(28.))
                .px_2p5()
                .rounded(px(RADIUS_FULL))
                .bg(palette.accent_tint)
                .border_1()
                .border_color(palette.accent_line)
                .flex()
                .items_center()
                .gap_1p5()
                .text_size(px(FONT_SIZE_CAPTION))
                .font_medium()
                .text_color(palette.accent)
                .child(color_dot(palette.ok))
                .child(format!("http://{addr}"))
                .into_any_element(),
            None => value_chip(palette, "Off"),
        };

        let reveal_row =
            |id: &'static str, label: &'static str, path: std::path::PathBuf| -> AnyElement {
                let path_text = path.display().to_string();
                let btn = Button::new(id)
                    .small()
                    .ghost()
                    .icon(Icon::new(IconName::ExternalLink))
                    .label("Reveal")
                    .on_click(move |_, _, cx| cx.reveal_path(&path));
                setting_row(palette, label, Some(path_text.into()), btn)
            };

        div()
            .flex()
            .flex_col()
            .child(settings_section_heading(
                palette,
                SettingsSection::Runtime.heading(),
                None,
            ))
            .child(settings_card(
                palette,
                [
                    setting_row(
                        palette,
                        "Active workspace",
                        None,
                        value_chip(palette, active_project_label),
                    ),
                    setting_row(
                        palette,
                        "MCP dev server",
                        Some("Set MERA_MCP_PORT and MERA_MCP_TOKEN to expose locally.".into()),
                        mcp_chip,
                    ),
                    reveal_row("reveal-app-data", "App data root", app_data_dir),
                    reveal_row("reveal-workspace", "Workspace data", workspace_dir),
                    reveal_row("reveal-mods", "Mods directory", mods_dir),
                ],
            ))
            .into_any_element()
    }

    fn render_about(&self, palette: &MeraPalette) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .child(settings_section_heading(
                palette,
                SettingsSection::About.heading(),
                None,
            ))
            .child(settings_card(
                palette,
                [
                    setting_row(
                        palette,
                        "Version",
                        None,
                        value_chip(palette, env!("CARGO_PKG_VERSION")),
                    ),
                    setting_row(
                        palette,
                        "Desktop shell",
                        Some("Native hardware-accelerated shell sharing Mera's app-host.".into()),
                        value_chip(palette, "Mera GPUI"),
                    ),
                    setting_row(
                        palette,
                        "Agent protocol",
                        Some("Sandboxed TARS turns hosted in-process over ACP.".into()),
                        value_chip(palette, "ACP v1"),
                    ),
                    setting_row(
                        palette,
                        "License",
                        None,
                        value_chip(palette, "GPL-3.0-or-later"),
                    ),
                ],
            ))
            .into_any_element()
    }

    fn render_storage(&self, palette: &MeraPalette, cx: &mut Context<Self>) -> AnyElement {
        let root = div()
            .flex()
            .flex_col()
            .gap_4()
            .child(div().flex().flex_col().child(settings_section_heading(
                palette,
                SettingsSection::Storage.heading(),
                None,
            )));

        let Some(st) = &self.storage else {
            return root
                .child(
                    div()
                        .rounded(px(RADIUS_LG))
                        .border_1()
                        .border_color(palette.hair)
                        .bg(palette.surface)
                        .p_5()
                        .text_size(px(FONT_SIZE_UI))
                        .text_color(palette.fg2)
                        .child(if self.loading {
                            "Scanning storage…"
                        } else {
                            "No storage telemetry yet."
                        }),
                )
                .into_any_element();
        };

        let cat = &st.categories;
        let is_unlimited = st.limit_bytes.is_none();
        let usage_ratio = st
            .limit_bytes
            .filter(|limit| *limit > 0)
            .map(|limit| (st.total_bytes as f64 / limit as f64).min(1.0));
        let usage_pct = usage_ratio.map(|r| (r * 100.0).round() as u32);
        let modules_bytes = cat.workers_bytes + cat.mods_bytes;

        let segments = [
            ("Models", cat.models_bytes, palette.accent),
            ("Library", cat.library_bytes, palette.info),
            ("Projects", cat.projects_total_bytes, palette.warn),
            ("Modules", modules_bytes, palette.fg2.opacity(0.75)),
            ("Cache", cat.cache_bytes, palette.fg4),
        ];
        let total_seg: u64 = segments.iter().map(|(_, b, _)| *b).sum();
        let denom = st
            .limit_bytes
            .filter(|limit| *limit > 0)
            .map(|limit| limit.max(total_seg))
            .unwrap_or(total_seg);

        let usage_badge = if is_unlimited {
            div()
                .px_2()
                .py(px(2.))
                .rounded(px(RADIUS_XS))
                .bg(palette.tile)
                .text_size(px(FONT_SIZE_CAPTION))
                .font_medium()
                .text_color(palette.fg2)
                .child("Unlimited")
                .into_any_element()
        } else {
            let pct = usage_pct.unwrap_or(0);
            let (bg, fg) = if st.over_budget {
                (palette.err.opacity(0.12), palette.err)
            } else if usage_ratio.is_some_and(|r| r >= 0.9) {
                (palette.warn.opacity(0.14), palette.warn)
            } else {
                (palette.tile, palette.fg2)
            };
            div()
                .px_2()
                .py(px(2.))
                .rounded(px(RADIUS_XS))
                .bg(bg)
                .text_size(px(FONT_SIZE_CAPTION))
                .font_medium()
                .text_color(fg)
                .child(format!("{pct}%"))
                .into_any_element()
        };

        let bar_children: Vec<AnyElement> = if denom > 0 {
            segments
                .iter()
                .filter(|(_, b, _)| *b > 0)
                .map(|(_, bytes, color)| {
                    let frac = ((*bytes as f64 / denom as f64) as f32).clamp(0.015, 1.0);
                    div()
                        .h_full()
                        .flex_basis(gpui_kit::relative(frac))
                        .min_w(px(4.))
                        .bg(*color)
                        .into_any_element()
                })
                .collect()
        } else {
            Vec::new()
        };

        let legend_children: Vec<AnyElement> = segments
            .iter()
            .filter(|(_, b, _)| *b > 0)
            .map(|(label, bytes, color)| {
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(FONT_SIZE_CAPTION))
                    .text_color(palette.fg2)
                    .child(color_dot(*color))
                    .child(*label)
                    .child(div().text_color(palette.fg3).child(format_bytes(*bytes)))
                    .into_any_element()
            })
            .collect();

        let mut overview_top = div()
            .px_5()
            .py_4()
            .flex()
            .flex_col()
            .gap_3p5()
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(FONT_SIZE_DISPLAY_SM))
                                    .font_semibold()
                                    .text_color(palette.fg)
                                    .child(format_bytes(st.total_bytes)),
                            )
                            .child(
                                div()
                                    .text_size(px(FONT_SIZE_BODY_SM))
                                    .text_color(palette.fg2)
                                    .child(match st.limit_bytes {
                                        Some(limit) => format!("of {} limit", format_bytes(limit)),
                                        None => "used".to_owned(),
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(usage_badge)
                            .child(
                                Button::new("storage-refresh-btn")
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::new(IconName::RefreshCw))
                                    .tooltip("Refresh storage usage")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_storage(cx);
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .h(px(8.))
                            .w_full()
                            .overflow_hidden()
                            .rounded(px(RADIUS_FULL))
                            .bg(palette.tile)
                            .flex()
                            .gap(px(2.))
                            .children(bar_children),
                    )
                    .when(!legend_children.is_empty(), |col| {
                        col.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_x_4()
                                .gap_y_1()
                                .children(legend_children),
                        )
                    }),
            );

        if st.over_budget || st.below_disk_floor {
            overview_top = overview_top.child(
                div()
                    .rounded(px(RADIUS_SM))
                    .border_1()
                    .border_color(palette.err.opacity(0.35))
                    .bg(palette.err.opacity(0.08))
                    .px_3()
                    .py_2()
                    .text_size(px(FONT_SIZE_CAPTION))
                    .text_color(palette.err)
                    .child(if st.over_budget {
                        "Storage exceeds configured budget."
                    } else {
                        "Disk free space is below the 10% safety floor."
                    }),
            );
        }

        if let Some(msg) = self.status_msg.clone() {
            overview_top = overview_top.child(
                div()
                    .rounded(px(RADIUS_SM))
                    .border_1()
                    .border_color(palette.hair)
                    .bg(palette.ground)
                    .px_3()
                    .py_2()
                    .text_size(px(FONT_SIZE_CAPTION))
                    .text_color(palette.fg2)
                    .child(msg),
            );
        }

        let this_none = cx.entity().clone();
        let this_10g = cx.entity().clone();
        let this_50g = cx.entity().clone();
        let budget_control = segmented_track(
            palette,
            [
                segmented_item(
                    "budget-none",
                    "Unlimited",
                    st.limit_bytes.is_none(),
                    false,
                    palette,
                    move |_, _, cx| {
                        this_none.update(cx, |panel, cx| panel.set_budget(None, cx));
                    },
                ),
                segmented_item(
                    "budget-10g",
                    "10 GiB",
                    st.limit_bytes == Some(10 * GIB),
                    false,
                    palette,
                    move |_, _, cx| {
                        this_10g.update(cx, |panel, cx| panel.set_budget(Some(10 * GIB), cx));
                    },
                ),
                segmented_item(
                    "budget-50g",
                    "50 GiB",
                    st.limit_bytes == Some(50 * GIB),
                    false,
                    palette,
                    move |_, _, cx| {
                        this_50g.update(cx, |panel, cx| panel.set_budget(Some(50 * GIB), cx));
                    },
                ),
            ],
        );

        let disk_text = match (st.disk_available_bytes, st.disk_total_bytes) {
            (Some(avail), Some(total)) => {
                format!("{} free of {}", format_bytes(avail), format_bytes(total))
            }
            _ => "Disk space unavailable".to_owned(),
        };
        let footer = div()
            .bg(palette.app.opacity(0.6))
            .px_5()
            .py_2p5()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .text_size(px(FONT_SIZE_CAPTION))
            .text_color(if st.below_disk_floor {
                palette.err
            } else {
                palette.fg2
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(Icon::new(IconName::HardDrive).size(px(14.)).text_color(
                        if st.below_disk_floor {
                            palette.err
                        } else {
                            palette.fg3
                        },
                    ))
                    .child(disk_text),
            )
            .child(div().text_color(palette.fg3).child("10% safety floor"));

        let overview_card = settings_card(
            palette,
            [
                overview_top.into_any_element(),
                setting_row(
                    palette,
                    "Storage budget",
                    Some("Warn before managed assets and cache exceed this limit.".into()),
                    budget_control,
                ),
                footer.into_any_element(),
            ],
        );

        let breakdown_row = |dot: Hsla,
                             title: &'static str,
                             desc: String,
                             bytes: u64,
                             action: AnyElement|
         -> AnyElement {
            div()
                .w_full()
                .px_5()
                .py_2p5()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_start()
                        .gap_2p5()
                        .child(div().mt(px(6.)).child(color_dot(dot)))
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(FONT_SIZE_BODY_SM))
                                        .font_medium()
                                        .text_color(palette.fg)
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_size(px(FONT_SIZE_CAPTION))
                                        .text_color(palette.fg2)
                                        .child(desc),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(FONT_SIZE_UI))
                                .font_medium()
                                .text_color(if bytes == 0 { palette.fg3 } else { palette.fg })
                                .child(format_bytes(bytes)),
                        )
                        .child(div().min_w(px(124.)).flex().justify_end().child(action)),
                )
                .into_any_element()
        };

        let breakdown_card = settings_card(
            palette,
            [
                breakdown_row(
                    palette.fg4,
                    "Reclaimable cache",
                    "Thumbnails and temporary build artifacts.".into(),
                    cat.cache_bytes,
                    Button::new("storage-clean-cache")
                        .small()
                        .ghost()
                        .icon(Icon::new(IconName::Trash))
                        .label("Clean cache")
                        .on_click(cx.listener(|this, _, _, cx| this.clean_cache(cx)))
                        .into_any_element(),
                ),
                breakdown_row(
                    palette.warn,
                    "Workspace projects",
                    format!(
                        "Includes {} of board history.",
                        format_bytes(cat.history_total_bytes)
                    ),
                    cat.projects_total_bytes,
                    Button::new("storage-clean-history")
                        .small()
                        .ghost()
                        .label("Clean history")
                        .on_click(cx.listener(|this, _, _, cx| this.clean_project_history(cx)))
                        .into_any_element(),
                ),
                breakdown_row(
                    palette.info,
                    "Global library",
                    "Reusable assets shared across workspaces.".into(),
                    cat.library_bytes,
                    Button::new("storage-preflight")
                        .small()
                        .ghost()
                        .label("Preflight 64 MiB")
                        .on_click(cx.listener(|this, _, _, cx| this.run_preflight_probe(cx)))
                        .into_any_element(),
                ),
                breakdown_row(
                    palette.accent,
                    "Models",
                    "Local weights cached by managed runtimes.".into(),
                    cat.models_bytes,
                    div().into_any_element(),
                ),
                breakdown_row(
                    palette.fg2.opacity(0.75),
                    "Modules",
                    format!(
                        "Workers {} · Mods {}",
                        format_bytes(cat.workers_bytes),
                        format_bytes(cat.mods_bytes)
                    ),
                    modules_bytes,
                    div().into_any_element(),
                ),
            ],
        );

        let mut col = root.child(overview_card).child(
            div()
                .flex()
                .flex_col()
                .gap_2p5()
                .child(
                    div()
                        .text_size(px(FONT_SIZE_BODY_SM))
                        .font_medium()
                        .text_color(palette.fg)
                        .child("Breakdown"),
                )
                .child(breakdown_card),
        );

        if let Some(pf) = &self.preflight {
            col = col.child(
                div()
                    .rounded(px(RADIUS_MD))
                    .border_1()
                    .border_color(if pf.requires_confirm {
                        palette.warn.opacity(0.5)
                    } else {
                        palette.ok.opacity(0.5)
                    })
                    .bg(palette.surface)
                    .px_4()
                    .py_3()
                    .text_size(px(FONT_SIZE_CAPTION))
                    .text_color(palette.fg2)
                    .child(format!(
                        "Preflight (64 MiB): {} · projected total {}",
                        if pf.requires_confirm {
                            format!("confirmation required ({:?})", pf.reason)
                        } else {
                            "ok".to_owned()
                        },
                        format_bytes(pf.projected_total_bytes)
                    )),
            );
        }

        col.into_any_element()
    }
}

impl Focusable for SettingsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SettingsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode.is_dark();
        let palette = MeraPalette::for_theme(cx.theme());

        let body = match self.section {
            SettingsSection::Appearance => self.render_appearance(&palette, is_dark),
            SettingsSection::Shortcuts => self.render_shortcuts(&palette),
            SettingsSection::Storage => self.render_storage(&palette, cx),
            SettingsSection::Runtime => self.render_runtime(&palette, cx),
            SettingsSection::About => self.render_about(&palette),
            SettingsSection::AgentModel | SettingsSection::AgentLibrary => {
                self.render_appearance(&palette, is_dark)
            }
        };

        div()
            .id("settings-panel-scroll")
            .size_full()
            .bg(palette.ground)
            .overflow_y_scrollbar()
            .child(div().w_full().px_8().py_6().child(body))
    }
}
