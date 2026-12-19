use std::collections::BTreeSet;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, PathPromptOptions, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use mera_app_host::dto::{
    ModEntryDto, ModInstallPreviewDto, ModListResponseDto, ModOperationSummaryDto,
    ModRuntimeEnvironmentDto, ModSourceDto, ModSourcesListDto,
};
use mera_app_host::mod_manager::UvSource;

use crate::panels::{render_pill, render_status_banner};
use crate::state::BoardStore;
use crate::theme::{MeraPalette, RADIUS_LG, RADIUS_SM, RADIUS_XS};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModsTab {
    Installed,
    InstallLocal,
    SourcesRuntime,
}

impl ModsTab {
    const ALL: [Self; 3] = [Self::Installed, Self::InstallLocal, Self::SourcesRuntime];

    fn id(self) -> &'static str {
        match self {
            Self::Installed => "mods-tab-installed",
            Self::InstallLocal => "mods-tab-install-local",
            Self::SourcesRuntime => "mods-tab-sources-runtime",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Installed => "Installed",
            Self::InstallLocal => "Install Local",
            Self::SourcesRuntime => "Sources & Runtime",
        }
    }
}

#[derive(Debug, Clone)]
struct PendingInstallState {
    source_path: String,
    preview: ModInstallPreviewDto,
    selected_ops: BTreeSet<String>,
}

/// Full-page panel for managing installed mods, local package installs, sources, and runtime status.
pub struct ModsPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    active_tab: ModsTab,
    install_path_input: Entity<InputState>,
    source_name_input: Entity<InputState>,
    source_url_input: Entity<InputState>,
    source_key_input: Entity<InputState>,
    mods_list: Option<ModListResponseDto>,
    sources: Option<ModSourcesListDto>,
    runtime_env: Option<ModRuntimeEnvironmentDto>,
    pending_install: Option<PendingInstallState>,
    expanded_mod_ids: BTreeSet<String>,
    confirm_uninstall_id: Option<String>,
    uninstall_remove_files: bool,
    busy_mod_ids: BTreeSet<String>,
    install_busy: bool,
    source_add_busy: bool,
    uv_bootstrap_busy: bool,
    loading: bool,
    status_msg: Option<String>,
    last_mods_epoch: u64,
    _subs: Vec<Subscription>,
}

impl ModsPanel {
    pub fn new(store: Entity<BoardStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let install_path_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Paste .tar.gz or mod folder path + Enter...")
        });
        let source_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Source name (e.g. Community)"));
        let source_url_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("https://example.com/mods.json"));
        let source_key_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Optional Ed25519 public key (hex/base64)")
        });

        let path_sub = cx.subscribe_in(
            &install_path_input,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.inspect_from_input(cx);
                }
            },
        );
        let store_sub = cx.observe(&store, |this, store, cx| {
            let epoch = store.read(cx).mods_epoch();
            if epoch != this.last_mods_epoch {
                this.last_mods_epoch = epoch;
                this.reload_all(cx);
            } else {
                cx.notify();
            }
        });

        let mut panel = Self {
            focus_handle: cx.focus_handle(),
            store,
            active_tab: ModsTab::Installed,
            install_path_input,
            source_name_input,
            source_url_input,
            source_key_input,
            mods_list: None,
            sources: None,
            runtime_env: None,
            pending_install: None,
            expanded_mod_ids: BTreeSet::new(),
            confirm_uninstall_id: None,
            uninstall_remove_files: true,
            busy_mod_ids: BTreeSet::new(),
            install_busy: false,
            source_add_busy: false,
            uv_bootstrap_busy: false,
            loading: false,
            status_msg: None,
            last_mods_epoch: 0,
            _subs: vec![path_sub, store_sub],
        };
        panel.reload_all(cx);
        panel
    }

    pub fn reload_all(&mut self, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        self.loading = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let list = bridge.mods_list();
                    let sources = bridge.mods_sources_list();
                    let runtime = bridge.mods_runtime_env();
                    (list, sources, runtime)
                })
                .await;

            _ = this.update(cx, |panel, cx| {
                panel.loading = false;
                let (list, sources_res, runtime) = result;
                panel.mods_list = Some(list);
                panel.runtime_env = Some(runtime);
                match sources_res {
                    Ok(sources) => panel.sources = Some(sources),
                    Err(err) => panel.status_msg = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_mods_dir(&mut self, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.ensure_mods_dir() })
                .await;
            _ = this.update(cx, |panel, cx| match result {
                Ok(path) => {
                    cx.reveal_path(&path);
                }
                Err(err) => {
                    panel.status_msg = Some(err.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn pick_local_archive(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select Mera Mod Package (.tar.gz)".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            _ = this.update(cx, |panel, cx| {
                panel.inspect_path(path.display().to_string(), cx);
            });
        })
        .detach();
    }

    fn pick_local_directory(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select Local Mod Directory".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            _ = this.update(cx, |panel, cx| {
                panel.inspect_path(path.display().to_string(), cx);
            });
        })
        .detach();
    }

    fn inspect_from_input(&mut self, cx: &mut Context<Self>) {
        let raw = self.install_path_input.read(cx).value().to_string();
        let trimmed = raw.trim().trim_matches('"').trim_matches('\'').to_owned();
        if trimmed.is_empty() {
            return;
        }
        self.inspect_path(trimmed, cx);
    }

    fn inspect_path(&mut self, path: String, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        self.install_busy = true;
        self.status_msg = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let path_bg = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { bridge.mods_inspect(&path_bg) })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.install_busy = false;
                match result {
                    Ok(preview) => {
                        let selected_ops = if preview.is_upgrade {
                            preview
                                .existing_agent_visible_operations
                                .iter()
                                .cloned()
                                .collect()
                        } else {
                            BTreeSet::new()
                        };
                        panel.pending_install = Some(PendingInstallState {
                            source_path: path,
                            preview,
                            selected_ops,
                        });
                        panel.active_tab = ModsTab::InstallLocal;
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

    fn confirm_install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_install.clone() else {
            return;
        };
        if pending.preview.source_conflict.is_some() || self.install_busy {
            return;
        }
        let ordered_ops: Vec<String> = pending
            .preview
            .operations
            .iter()
            .filter(|op| pending.selected_ops.contains(&op.name))
            .map(|op| op.name.clone())
            .collect();
        let source_path = pending.source_path;
        let mod_name = pending.preview.name.clone();
        let mod_version = pending.preview.version.clone();
        let bridge = Arc::clone(self.store.read(cx).bridge());
        self.install_busy = true;
        self.install_path_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(
                    async move { bridge.mods_install(&source_path, true, true, true, ordered_ops) },
                )
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.install_busy = false;
                match result {
                    Ok(_) => {
                        panel.pending_install = None;
                        panel.active_tab = ModsTab::Installed;
                        panel.status_msg = Some(format!("Installed {mod_name} v{mod_version}"));
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_mods_changed(cx));
                        panel.reload_all(cx);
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

    fn toggle_mod_enabled(&mut self, mod_id: String, enabled: bool, cx: &mut Context<Self>) {
        if self.busy_mod_ids.contains(&mod_id) {
            return;
        }
        self.busy_mod_ids.insert(mod_id.clone());
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let id_bg = mod_id.clone();
            let result = cx
                .background_executor()
                .spawn(async move { bridge.mods_set_enabled(&id_bg, enabled) })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.busy_mod_ids.remove(&mod_id);
                match result {
                    Ok(entry) => {
                        panel.status_msg = Some(format!(
                            "{} {}",
                            entry.name,
                            if entry.enabled { "enabled" } else { "disabled" }
                        ));
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_mods_changed(cx));
                        panel.reload_all(cx);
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

    fn toggle_op_visibility(
        &mut self,
        mod_entry: ModEntryDto,
        op_name: String,
        cx: &mut Context<Self>,
    ) {
        if mod_entry.read_only_bundled || self.busy_mod_ids.contains(&mod_entry.id) {
            return;
        }
        let mod_id = mod_entry.id.clone();
        let mut next_set: BTreeSet<String> =
            mod_entry.agent_visible_operations.into_iter().collect();
        if !next_set.remove(&op_name) {
            next_set.insert(op_name);
        }
        let ordered_ops: Vec<String> = mod_entry
            .operations
            .into_iter()
            .map(|op| op.name)
            .filter(|name| next_set.contains(name))
            .collect();

        self.busy_mod_ids.insert(mod_id.clone());
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let id_bg = mod_id.clone();
            let result = cx
                .background_executor()
                .spawn(async move { bridge.mods_set_agent_visibility(&id_bg, ordered_ops) })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.busy_mod_ids.remove(&mod_id);
                match result {
                    Ok(_) => {
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_mods_changed(cx));
                        panel.reload_all(cx);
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

    fn reload_local_mod(
        &mut self,
        mod_id: String,
        source_path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.busy_mod_ids.contains(&mod_id) {
            return;
        }
        self.busy_mod_ids.insert(mod_id.clone());
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let id_bg = mod_id.clone();
            let result = cx
                .background_executor()
                .spawn(async move { bridge.mods_reload_local(&id_bg, false) })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.busy_mod_ids.remove(&mod_id);
                match result {
                    Ok(entry) => {
                        panel.status_msg = Some(format!("Reloaded {}", entry.name));
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_mods_changed(cx));
                        panel.reload_all(cx);
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if msg.contains("permission")
                            && let Some(path) = source_path
                        {
                            panel.inspect_path(path, cx);
                        } else {
                            panel.status_msg = Some(msg);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn uninstall_mod(&mut self, mod_id: String, remove_files: bool, cx: &mut Context<Self>) {
        if self.busy_mod_ids.contains(&mod_id) {
            return;
        }
        self.busy_mod_ids.insert(mod_id.clone());
        self.confirm_uninstall_id = None;
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let id_bg = mod_id.clone();
            let result = cx
                .background_executor()
                .spawn(async move { bridge.mods_uninstall(&id_bg, remove_files) })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.busy_mod_ids.remove(&mod_id);
                match result {
                    Ok(()) => {
                        panel.status_msg = Some(format!("Uninstalled `{mod_id}`"));
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_mods_changed(cx));
                        panel.reload_all(cx);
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

    fn add_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.source_add_busy {
            return;
        }
        let name = self.source_name_input.read(cx).value().trim().to_owned();
        let url = self.source_url_input.read(cx).value().trim().to_owned();
        let key_raw = self.source_key_input.read(cx).value().trim().to_owned();
        if name.is_empty() || url.is_empty() {
            self.status_msg = Some("Source name and URL are required.".to_owned());
            cx.notify();
            return;
        }
        let public_key = (!key_raw.is_empty()).then_some(key_raw);
        let bridge = Arc::clone(self.store.read(cx).bridge());
        self.source_add_busy = true;
        cx.notify();

        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.mods_sources_add(&name, &url, public_key.as_deref()) })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.source_add_busy = false;
                match result {
                    Ok(added) => {
                        panel.status_msg = Some(format!("Added source `{}`", added.name));
                        _ = window_handle.update(cx, |_, window, cx| {
                            panel
                                .source_name_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            panel
                                .source_url_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            panel
                                .source_key_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                        });
                        panel.reload_all(cx);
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

    fn toggle_source(&mut self, source_id: String, enabled: bool, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.mods_sources_set_enabled(&source_id, enabled) })
                .await;
            _ = this.update(cx, |panel, cx| match result {
                Ok(_) => panel.reload_all(cx),
                Err(err) => {
                    panel.status_msg = Some(err.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn remove_source(&mut self, source_id: String, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.spawn(async move |this, cx| {
            let id_bg = source_id.clone();
            let result = cx
                .background_executor()
                .spawn(async move { bridge.mods_sources_remove(&id_bg) })
                .await;
            _ = this.update(cx, |panel, cx| match result {
                Ok(()) => {
                    panel.status_msg = Some("Removed third-party source".to_owned());
                    panel.reload_all(cx);
                }
                Err(err) => {
                    panel.status_msg = Some(err.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn bootstrap_uv(&mut self, cx: &mut Context<Self>) {
        if self.uv_bootstrap_busy {
            return;
        }
        self.uv_bootstrap_busy = true;
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.mods_uv_bootstrap(None, None) })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.uv_bootstrap_busy = false;
                match result {
                    Ok(env) => {
                        panel.runtime_env = Some(env);
                        panel.status_msg = Some("Portable uv runtime installed.".to_owned());
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_mods_changed(cx));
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
}

impl Focusable for ModsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ModsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = MeraPalette::for_theme(cx.theme());
        let mods = self
            .mods_list
            .as_ref()
            .map(|list| list.mods.clone())
            .unwrap_or_default();
        let mods_root = self
            .mods_list
            .as_ref()
            .map(|list| list.mods_root.clone())
            .unwrap_or_else(|| {
                self.store
                    .read(cx)
                    .bridge()
                    .mods_root()
                    .display()
                    .to_string()
            });
        let mod_count = mods.len();

        let tab_content = match self.active_tab {
            ModsTab::Installed => self
                .render_installed_tab(mods, &palette, cx)
                .into_any_element(),
            ModsTab::InstallLocal => self
                .render_install_local_tab(&palette, cx)
                .into_any_element(),
            ModsTab::SourcesRuntime => self
                .render_sources_runtime_tab(&mods_root, &palette, cx)
                .into_any_element(),
        };

        div()
            .id("mods-panel-scroll")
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
                                                .text_xl()
                                                .font_semibold()
                                                .text_color(palette.fg)
                                                .child("Mods"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(palette.fg2)
                                                .child("Manage installed extensions, inspect local packages, and configure trusted sources."),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Button::new("mods-open-dir-btn")
                                                .small()
                                                .secondary()
                                                .icon(Icon::new(IconName::FolderOpen))
                                                .label("Mods Dir")
                                                .tooltip("Ensure and open Mods directory")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.open_mods_dir(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("mods-refresh-btn")
                                                .small()
                                                .ghost()
                                                .icon(Icon::new(IconName::RefreshCw))
                                                .label("Refresh")
                                                .tooltip("Refresh mods, sources, and runtime")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.reload_all(cx);
                                                })),
                                        ),
                                ),
                        )
                        // Segmented tab bar + summary count
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    div()
                                        .p(px(3.))
                                        .rounded(px(RADIUS_SM))
                                        .border_1()
                                        .border_color(palette.hair)
                                        .bg(palette.surface)
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .children(ModsTab::ALL.into_iter().map(|tab| {
                                            let selected = self.active_tab == tab;
                                            div()
                                                .id(tab.id())
                                                .px_3()
                                                .py_1()
                                                .rounded(px(RADIUS_XS))
                                                .cursor_pointer()
                                                .text_xs()
                                                .font_medium()
                                                .when(selected, |el| {
                                                    el.bg(palette.tile)
                                                        .text_color(palette.fg)
                                                        .shadow_xs()
                                                })
                                                .when(!selected, |el| {
                                                    el.text_color(palette.fg2)
                                                        .hover(|s| s.text_color(palette.fg))
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.active_tab = tab;
                                                    cx.notify();
                                                }))
                                                .child(tab.label())
                                        })),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(palette.fg3)
                                        .child(format!("{mod_count} installed")),
                                ),
                        )
                        // Status banner
                        .when_some(self.status_msg.clone(), |el, msg| {
                            el.child(render_status_banner(
                                "mods-dismiss-status",
                                msg,
                                &palette,
                                cx.listener(|this, _, _, cx| {
                                    this.status_msg = None;
                                    cx.notify();
                                }),
                            ))
                        })
                        // Active tab body
                        .child(tab_content),
                ),
            )
    }
}

impl ModsPanel {
    fn render_installed_tab(
        &self,
        mods: Vec<ModEntryDto>,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mods_empty = self.mods_list.is_some() && mods.is_empty();
        let mod_cards: Vec<_> = mods
            .into_iter()
            .map(|entry| self.render_mod_card(entry, palette, cx).into_any_element())
            .collect();

        div()
            .flex()
            .flex_col()
            .gap_3()
            .when(self.loading && self.mods_list.is_none(), |el| {
                el.child(
                    div()
                        .p_5()
                        .rounded(px(RADIUS_LG))
                        .border_1()
                        .border_color(palette.hair)
                        .bg(palette.surface)
                        .shadow_xs()
                        .text_xs()
                        .text_color(palette.fg2)
                        .child("Loading mods…"),
                )
            })
            .when(mods_empty, |el| {
                el.child(
                    div()
                        .p_5()
                        .rounded(px(RADIUS_LG))
                        .border_1()
                        .border_color(palette.hair)
                        .bg(palette.surface)
                        .shadow_xs()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .text_xs()
                                .text_color(palette.fg2)
                                .child("No mods installed yet. Switch to Install Local to add a package or dev folder."),
                        )
                        .child(
                            Button::new("mods-empty-goto-install")
                                .small()
                                .secondary()
                                .label("Install Local…")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.active_tab = ModsTab::InstallLocal;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .children(mod_cards)
    }

    fn render_install_local_tab(
        &self,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .p_5()
                    .rounded(px(RADIUS_LG))
                    .border_1()
                    .border_color(palette.hair)
                    .bg(palette.surface)
                    .shadow_xs()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .text_sm()
                                            .font_semibold()
                                            .child(Icon::new(IconName::PackagePlus).size(px(15.)))
                                            .child("Install Local Mod"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(palette.fg2)
                                            .child("Inspect a signed .tar.gz archive or mount a local development folder before granting permissions."),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .p_4()
                            .rounded(px(RADIUS_SM))
                            .border_1()
                            .border_color(palette.hair_strong)
                            .bg(palette.ground)
                            .flex()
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
                                            .rounded(px(RADIUS_SM))
                                            .bg(palette.surface)
                                            .border_1()
                                            .border_color(palette.hair)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_color(palette.fg2)
                                            .child(Icon::new(IconName::Package).size(px(16.))),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_medium()
                                                    .text_color(palette.fg)
                                                    .child("Select a local mod archive or folder"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.fg3)
                                                    .child("Archives are unpacked into the Mods directory; folders mount in place for live reload."),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .flex_shrink_0()
                                    .child(
                                        Button::new("mods-pick-archive")
                                            .small()
                                            .secondary()
                                            .icon(Icon::new(IconName::Package))
                                            .label("Pick Archive")
                                            .disabled(self.install_busy)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.pick_local_archive(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("mods-pick-dir")
                                            .small()
                                            .secondary()
                                            .icon(Icon::new(IconName::FolderOpen))
                                            .label("Pick Folder")
                                            .disabled(self.install_busy)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.pick_local_directory(cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().min_w_0().child(Input::new(&self.install_path_input)))
                            .child(
                                Button::new("mods-inspect-path")
                                    .small()
                                    .secondary()
                                    .label("Inspect")
                                    .disabled(self.install_busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.inspect_from_input(cx);
                                    })),
                            ),
                    ),
            )
            .when_some(self.pending_install.clone(), |el, pending| {
                let preview = &pending.preview;
                let conflict = preview.source_conflict.clone();
                let blocked = conflict.is_some() || self.install_busy;
                let perm_lines = format_permission_lines(
                    preview.permissions.host_paths,
                    preview.permissions.network,
                    &preview.permissions.events_subscribe,
                    &preview.permissions.events_publish,
                    preview.permissions.filesystem_note.as_deref(),
                );
                let confirm_label = if self.install_busy {
                    "Installing…"
                } else if preview.is_upgrade {
                    "Confirm Upgrade"
                } else {
                    "Confirm Install"
                };
                el.child(
                    div()
                        .p_5()
                        .rounded(px(RADIUS_LG))
                        .border_1()
                        .border_color(palette.accent_line)
                        .bg(palette.surface)
                        .shadow_xs()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_semibold()
                                                .child(format!("{} v{}", preview.name, preview.version)),
                                        )
                                        .child(render_pill(
                                            format!("{} · API {}", preview.id, preview.api),
                                            palette.fg2,
                                            palette.tile,
                                        ))
                                        .when(preview.is_upgrade, |el| {
                                            el.child(render_pill(
                                                "Upgrade",
                                                palette.accent,
                                                palette.accent_tint,
                                            ))
                                        }),
                                ),
                        )
                        .when_some(preview.package_sha256.clone(), |el, sha| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(palette.fg2)
                                    .child(format!("SHA-256: {sha}")),
                            )
                        })
                        .when_some(conflict, |el, msg| {
                            el.child(
                                div()
                                    .p_2p5()
                                    .rounded(px(RADIUS_XS))
                                    .bg(palette.err.opacity(0.14))
                                    .text_xs()
                                    .text_color(palette.err)
                                    .child(format!("Source conflict: {msg}")),
                            )
                        })
                        .when(!preview.permission_expansions.is_empty(), |el| {
                            el.child(
                                div()
                                    .p_2p5()
                                    .rounded(px(RADIUS_XS))
                                    .bg(palette.warn.opacity(0.14))
                                    .text_xs()
                                    .text_color(palette.warn)
                                    .child(format!(
                                        "Permission expansion: {}",
                                        preview.permission_expansions.join("; ")
                                    )),
                            )
                        })
                        .child(
                            div()
                                .p_3()
                                .rounded(px(RADIUS_SM))
                                .bg(palette.ground)
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(palette.fg2)
                                        .child("Declared Permissions"),
                                )
                                .children(perm_lines.into_iter().map(|line| {
                                    div().text_xs().text_color(palette.fg2).child(format!("• {line}"))
                                })),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(palette.fg2)
                                        .child(format!(
                                            "Agent-visible Operations ({}/{})",
                                            pending.selected_ops.len(),
                                            preview.operations.len()
                                        )),
                                )
                                .children(preview.operations.iter().map(|op| {
                                    let op_name = op.name.clone();
                                    let checked = pending.selected_ops.contains(&op_name);
                                    let op_toggle = op_name.clone();
                                    div()
                                        .p_2p5()
                                        .rounded(px(RADIUS_XS))
                                        .border_1()
                                        .border_color(palette.hair_soft)
                                        .bg(palette.ground)
                                        .flex()
                                        .items_start()
                                        .gap_2p5()
                                        .child(
                                            Checkbox::new(SharedString::from(format!(
                                                "preview-op-{op_name}"
                                            )))
                                            .checked(checked)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(p) = &mut this.pending_install {
                                                    if !p.selected_ops.remove(&op_toggle) {
                                                        p.selected_ops.insert(op_toggle.clone());
                                                    }
                                                    cx.notify();
                                                }
                                            })),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .flex()
                                                        .flex_wrap()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_semibold()
                                                                .child(op.name.clone()),
                                                        )
                                                        .children(render_op_badges(op, false, palette)),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(palette.fg2)
                                                        .child(op.description.clone()),
                                                ),
                                        )
                                })),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    Button::new("mods-preview-cancel")
                                        .small()
                                        .ghost()
                                        .label("Cancel")
                                        .disabled(self.install_busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.pending_install = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("mods-preview-confirm")
                                        .small()
                                        .primary()
                                        .label(confirm_label)
                                        .disabled(blocked)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm_install(window, cx);
                                        })),
                                ),
                        ),
                )
            })
    }

    fn render_sources_runtime_tab(
        &self,
        mods_root: &str,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .items_start()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(self.render_sources_card(palette, cx)),
            )
            .child(
                div()
                    .w(px(336.))
                    .flex_shrink_0()
                    .child(self.render_runtime_card(mods_root, palette, cx)),
            )
    }
}

impl ModsPanel {
    fn render_mod_card(
        &self,
        entry: ModEntryDto,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mod_id = entry.id.clone();
        let busy = self.busy_mod_ids.contains(&mod_id);
        let expanded = self.expanded_mod_ids.contains(&mod_id);
        let confirming_uninstall = self.confirm_uninstall_id.as_deref() == Some(mod_id.as_str());
        let is_unavailable = entry.health.status == "unavailable";
        let (status_label, status_dot, status_color, status_bg) = if entry.read_only_bundled {
            (
                "Always Active",
                palette.ok,
                palette.ok,
                palette.ok.opacity(0.14),
            )
        } else if !entry.enabled {
            ("Disabled", palette.fg3, palette.fg3, palette.tile)
        } else if is_unavailable {
            (
                "Unavailable",
                palette.err,
                palette.err,
                palette.err.opacity(0.14),
            )
        } else {
            (
                "Available",
                palette.ok,
                palette.ok,
                palette.ok.opacity(0.14),
            )
        };

        let (trust_label, trust_color, trust_bg) = trust_badge(&entry, palette);
        let visible_ops = entry.agent_visible_operations.len();
        let total_ops = entry.operations.len();

        let id_for_toggle = mod_id.clone();
        let id_for_expand = mod_id.clone();
        let id_for_uninstall_ask = mod_id.clone();
        let id_for_uninstall_go = mod_id.clone();
        let is_local_dir = matches!(entry.source, ModSourceDto::LocalDirectory { .. });
        let local_dir_path = match &entry.source {
            ModSourceDto::LocalDirectory { path } => Some(path.clone()),
            _ => None,
        };
        let id_for_reload = mod_id.clone();
        let entry_for_ops = entry.clone();

        div()
            .id(SharedString::from(format!("mod-card-{mod_id}")))
            .rounded(px(RADIUS_LG))
            .border_1()
            .border_color(palette.hair)
            .bg(palette.surface)
            .shadow_xs()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .p_4()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(palette.fg)
                                    .child(entry.name.clone()),
                            )
                            .child(render_pill(
                                format!("{} · v{}", entry.id, entry.version),
                                palette.fg2,
                                palette.tile,
                            ))
                            .child(render_pill(trust_label, trust_color, trust_bg))
                            .when(entry.entrypoint_kind == "uv", |el| {
                                el.child(render_pill("uv", palette.fg2, palette.tile))
                            })
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.))
                                    .rounded(px(9999.))
                                    .bg(status_bg)
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .w(px(6.))
                                            .h(px(6.))
                                            .rounded(px(9999.))
                                            .bg(status_dot),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_medium()
                                            .text_color(status_color)
                                            .child(status_label),
                                    ),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.))
                                    .rounded(px(9999.))
                                    .border_1()
                                    .border_color(palette.agent_line)
                                    .bg(palette.agent_soft)
                                    .text_xs()
                                    .font_medium()
                                    .text_color(palette.agent)
                                    .child(format!("{visible_ops}/{total_ops} ops")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .flex_shrink_0()
                            .when(!entry.read_only_bundled && is_local_dir, |el| {
                                let reload_path = local_dir_path.clone();
                                el.child(
                                    Button::new(SharedString::from(format!(
                                        "mod-reload-{mod_id}"
                                    )))
                                    .xsmall()
                                    .secondary()
                                    .icon(Icon::new(IconName::RefreshCw))
                                    .label("Reload")
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.reload_local_mod(
                                            id_for_reload.clone(),
                                            reload_path.clone(),
                                            cx,
                                        );
                                    })),
                                )
                            })
                            .when(!entry.read_only_bundled, |el| {
                                el.child(
                                    Button::new(SharedString::from(format!(
                                        "mod-uninstall-ask-{mod_id}"
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::new(IconName::Trash))
                                    .label("Uninstall")
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.confirm_uninstall_id =
                                            Some(id_for_uninstall_ask.clone());
                                        this.uninstall_remove_files = !is_local_dir;
                                        cx.notify();
                                    })),
                                )
                            })
                            .child(
                                Switch::new(SharedString::from(format!("mod-enable-{mod_id}")))
                                    .checked(entry.enabled || entry.read_only_bundled)
                                    .disabled(entry.read_only_bundled || busy)
                                    .on_change(cx.listener(move |this, next, _, cx| {
                                        this.toggle_mod_enabled(
                                            id_for_toggle.clone(),
                                            *next,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .when_some(entry.health.message.clone(), |el, msg| {
                el.child(
                    div()
                        .mx_4()
                        .mb_3()
                        .p_2p5()
                        .rounded(px(RADIUS_XS))
                        .bg(palette.err.opacity(0.12))
                        .text_xs()
                        .text_color(palette.err)
                        .child(msg),
                )
            })
            .when(confirming_uninstall, |el| {
                el.child(
                    div()
                        .mx_4()
                        .mb_3()
                        .p_3()
                        .rounded(px(RADIUS_SM))
                        .border_1()
                        .border_color(palette.err.opacity(0.45))
                        .bg(palette.err.opacity(0.08))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_medium()
                                .text_color(palette.err)
                                .child(format!("Uninstall `{}`?", entry.name)),
                        )
                        .when(!is_local_dir, |el| {
                            el.child(
                                Checkbox::new(SharedString::from(format!(
                                    "mod-remove-files-{mod_id}"
                                )))
                                .label("Also delete installed files")
                                .checked(self.uninstall_remove_files)
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.uninstall_remove_files = !this.uninstall_remove_files;
                                        cx.notify();
                                    },
                                )),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "mod-uninstall-cancel-{mod_id}"
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_uninstall_id = None;
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "mod-uninstall-go-{mod_id}"
                                    )))
                                    .xsmall()
                                    .danger()
                                    .label("Confirm Uninstall")
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let remove_files =
                                            !is_local_dir && this.uninstall_remove_files;
                                        this.uninstall_mod(
                                            id_for_uninstall_go.clone(),
                                            remove_files,
                                            cx,
                                        );
                                    })),
                                ),
                        ),
                )
            })
            .child(
                div()
                    .border_t_1()
                    .border_color(palette.hair_soft)
                    .px_4()
                    .py_2()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Button::new(SharedString::from(format!("mod-details-{mod_id}")))
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::new(if expanded {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    }))
                                    .label(if expanded {
                                        "Hide Details"
                                    } else {
                                        "Details & Permissions"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !this.expanded_mod_ids.remove(&id_for_expand) {
                                            this.expanded_mod_ids.insert(id_for_expand.clone());
                                        }
                                        cx.notify();
                                    })),
                            )
                            .when(!entry.read_only_bundled, |el| {
                                el.child(div().text_xs().text_color(palette.fg3).child(format!(
                                    "Sandbox: {} ({})",
                                    entry.sandbox.backend,
                                    if entry.sandbox.enforced {
                                        "enforced"
                                    } else {
                                        "fallback"
                                    }
                                )))
                            }),
                    )
                    .when(expanded, |el| {
                        let perm_lines = format_permission_lines(
                            entry.permissions.host_paths,
                            entry.permissions.network,
                            &entry.permissions.events_subscribe,
                            &entry.permissions.events_publish,
                            entry.permissions.filesystem_note.as_deref(),
                        );
                        el.child(
                            div()
                                .pb_2()
                                .flex()
                                .flex_col()
                                .gap_3()
                                .child(
                                    div()
                                        .p_3()
                                        .rounded(px(RADIUS_SM))
                                        .bg(palette.ground)
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(palette.fg2)
                                                .child(format!(
                                                    "Source: {}",
                                                    format_source_label(&entry.source)
                                                )),
                                        )
                                        .when_some(entry.package_sha256.clone(), |el, sha| {
                                            el.child(
                                                div()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(palette.fg3)
                                                    .child(format!("SHA-256: {sha}")),
                                            )
                                        })
                                        .child(
                                            div()
                                                .mt_1()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(palette.fg2)
                                                .child("Declared Permissions"),
                                        )
                                        .children(perm_lines.into_iter().map(|line| {
                                            div()
                                                .text_xs()
                                                .text_color(palette.fg2)
                                                .child(format!("• {line}"))
                                        })),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(palette.fg2)
                                                .child(if entry.read_only_bundled {
                                                    "Operations (bundled mod operations are always active)"
                                                } else {
                                                    "Operations (toggle visibility to the AI agent)"
                                                }),
                                        )
                                        .children(entry.operations.iter().map(|op| {
                                            let op_name = op.name.clone();
                                            let op_visible =
                                                entry.agent_visible_operations.contains(&op_name);
                                            let entry_clone = entry_for_ops.clone();
                                            let op_for_click = op_name.clone();
                                            div()
                                                .p_2p5()
                                                .rounded(px(RADIUS_XS))
                                                .border_1()
                                                .border_color(palette.hair_soft)
                                                .bg(palette.ground)
                                                .flex()
                                                .items_start()
                                                .gap_2p5()
                                                .child(
                                                    Checkbox::new(SharedString::from(format!(
                                                        "mod-op-vis-{mod_id}-{op_name}"
                                                    )))
                                                    .checked(op_visible)
                                                    .disabled(entry.read_only_bundled || busy)
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.toggle_op_visibility(
                                                                entry_clone.clone(),
                                                                op_for_click.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .flex()
                                                        .flex_col()
                                                        .gap_0p5()
                                                        .child(
                                                            div()
                                                                .flex()
                                                                .flex_wrap()
                                                                .items_center()
                                                                .gap_1p5()
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .font_semibold()
                                                                        .text_color(palette.fg)
                                                                        .child(op.name.clone()),
                                                                )
                                                                .children(render_op_badges(
                                                                    op,
                                                                    entry.read_only_bundled,
                                                                    palette,
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(palette.fg2)
                                                                .child(op.description.clone()),
                                                        ),
                                                )
                                        })),
                                ),
                        )
                    }),
            )
    }

    fn render_sources_card(
        &self,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let official_url = self
            .sources
            .as_ref()
            .map(|s| s.official_url.clone())
            .unwrap_or_else(|| "…".to_owned());
        let third_party = self
            .sources
            .as_ref()
            .map(|s| s.third_party.clone())
            .unwrap_or_default();

        div()
            .p_5()
            .rounded(px(RADIUS_LG))
            .border_1()
            .border_color(palette.hair)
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
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .font_semibold()
                            .child(Icon::new(IconName::Globe).size(px(15.)))
                            .child("Mod Sources"),
                    )
                    .child(render_pill(
                        "TUF Ed25519",
                        palette.ok,
                        palette.ok.opacity(0.14),
                    )),
            )
            .child(
                div()
                    .p_2p5()
                    .rounded(px(RADIUS_XS))
                    .bg(palette.ground)
                    .border_1()
                    .border_color(palette.hair_soft)
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(palette.fg)
                            .child("Official Registry"),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(palette.fg2)
                            .child(official_url),
                    ),
            )
            .child(
                div()
                    .p_3()
                    .rounded(px(RADIUS_SM))
                    .bg(palette.ground)
                    .border_1()
                    .border_color(palette.hair_soft)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(palette.fg2)
                            .child("Add Third-Party Source"),
                    )
                    .child(Input::new(&self.source_name_input))
                    .child(Input::new(&self.source_url_input))
                    .child(Input::new(&self.source_key_input))
                    .child(
                        div().flex().justify_end().child(
                            Button::new("mods-add-source-btn")
                                .small()
                                .primary()
                                .icon(Icon::new(IconName::Plus))
                                .label("Add Source")
                                .disabled(self.source_add_busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_source(window, cx);
                                })),
                        ),
                    ),
            )
            .when(third_party.is_empty(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(palette.fg3)
                        .child("No third-party sources configured."),
                )
            })
            .children(third_party.into_iter().map(|src| {
                let src_id_toggle = src.id.clone();
                let src_id_remove = src.id.clone();
                div()
                    .id(SharedString::from(format!("mod-src-{}", src.id)))
                    .p_3()
                    .rounded(px(RADIUS_SM))
                    .border_1()
                    .border_color(palette.hair)
                    .bg(palette.ground)
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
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
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .font_semibold()
                                            .child(src.name.clone()),
                                    )
                                    .when(src.has_public_key, |el| {
                                        el.child(render_pill(
                                            "Ed25519",
                                            palette.ok,
                                            palette.ok.opacity(0.14),
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        Switch::new(SharedString::from(format!(
                                            "mod-src-toggle-{}",
                                            src.id
                                        )))
                                        .checked(src.enabled)
                                        .on_change(
                                            cx.listener(move |this, next, _, cx| {
                                                this.toggle_source(
                                                    src_id_toggle.clone(),
                                                    *next,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "mod-src-remove-{}",
                                            src.id
                                        )))
                                        .xsmall()
                                        .ghost()
                                        .icon(Icon::new(IconName::Trash))
                                        .tooltip("Remove source")
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.remove_source(src_id_remove.clone(), cx);
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(palette.fg3)
                            .child(src.url),
                    )
                    .when_some(src.last_error, |el, err| {
                        el.child(div().text_xs().text_color(palette.err).child(err))
                    })
            }))
    }

    fn render_runtime_card(
        &self,
        mods_root: &str,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let env = self.runtime_env.as_ref();
        div()
            .p_5()
            .rounded(px(RADIUS_LG))
            .border_1()
            .border_color(palette.hair)
            .bg(palette.surface)
            .shadow_xs()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .font_semibold()
                    .child(Icon::new(IconName::Shield).size(px(15.)))
                    .child("OS Sandbox & uv Runtime"),
            )
            .child(
                div()
                    .p_2p5()
                    .rounded(px(RADIUS_XS))
                    .bg(palette.ground)
                    .border_1()
                    .border_color(palette.hair_soft)
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(palette.fg2)
                            .child("Mods Directory"),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(palette.fg3)
                            .child(mods_root.to_owned()),
                    ),
            )
            .child(match env {
                Some(rt) => {
                    let uv_source = match rt.uv.source {
                        UvSource::EnvOverride => "env override",
                        UvSource::ManagedPortable => "managed portable",
                        UvSource::SystemPath => "system PATH",
                        UvSource::Missing => "missing",
                    };
                    div()
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_1p5()
                                .child(render_pill(
                                    format!("Sandbox: {}", rt.sandbox_backend),
                                    if rt.sandbox_enforced {
                                        palette.ok
                                    } else {
                                        palette.warn
                                    },
                                    if rt.sandbox_enforced {
                                        palette.ok.opacity(0.14)
                                    } else {
                                        palette.warn.opacity(0.14)
                                    },
                                ))
                                .child(render_pill(
                                    if rt.uv.available {
                                        format!("uv: {uv_source}")
                                    } else {
                                        "uv: missing".to_owned()
                                    },
                                    if rt.uv.available {
                                        palette.ok
                                    } else {
                                        palette.fg3
                                    },
                                    if rt.uv.available {
                                        palette.ok.opacity(0.14)
                                    } else {
                                        palette.tile
                                    },
                                )),
                        )
                        .when_some(rt.uv.path.clone(), |el, uv_path| {
                            el.child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(palette.fg3)
                                    .child(format!("uv path: {uv_path}")),
                            )
                        })
                        .when(!rt.uv.available && rt.uv_bootstrap_supported, |el| {
                            el.child(
                                Button::new("mods-bootstrap-uv-btn")
                                    .small()
                                    .secondary()
                                    .icon(Icon::new(IconName::Download))
                                    .label(if self.uv_bootstrap_busy {
                                        "Installing uv…"
                                    } else {
                                        "Install Portable uv"
                                    })
                                    .disabled(self.uv_bootstrap_busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.bootstrap_uv(cx);
                                    })),
                            )
                        })
                        .into_any_element()
                }
                None => div()
                    .text_xs()
                    .text_color(palette.fg3)
                    .child("Detecting runtime environment…")
                    .into_any_element(),
            })
    }
}

fn render_op_badges(
    op: &ModOperationSummaryDto,
    read_only_bundled: bool,
    palette: &MeraPalette,
) -> Vec<gpui_kit::AnyElement> {
    let mut badges = Vec::new();
    if !read_only_bundled && op.recommended_for_agent {
        badges.push(render_pill("recommended", palette.fg2, palette.tile).into_any_element());
    }
    if op.read_only {
        badges.push(render_pill("read-only", palette.fg2, palette.tile).into_any_element());
    }
    if op.destructive {
        badges.push(
            render_pill("destructive", palette.err, palette.err.opacity(0.14)).into_any_element(),
        );
    }
    if op.open_world {
        badges.push(
            render_pill("open-world", palette.warn, palette.warn.opacity(0.14)).into_any_element(),
        );
    }
    if op.uses_host_path {
        badges.push(
            render_pill("host-path", palette.warn, palette.warn.opacity(0.14)).into_any_element(),
        );
    }
    badges
}

fn trust_badge(
    entry: &ModEntryDto,
    palette: &MeraPalette,
) -> (&'static str, gpui_kit::Hsla, gpui_kit::Hsla) {
    if entry.read_only_bundled {
        return ("Bundled · Trusted", palette.ok, palette.ok.opacity(0.14));
    }
    match &entry.source {
        ModSourceDto::Bundled => ("Bundled · Trusted", palette.ok, palette.ok.opacity(0.14)),
        ModSourceDto::Official { .. } => (
            "Official · TUF Verified",
            palette.ok,
            palette.ok.opacity(0.14),
        ),
        ModSourceDto::ThirdPartyUrl { .. } => {
            ("Third-Party", palette.warn, palette.warn.opacity(0.14))
        }
        ModSourceDto::LocalArchive { .. } => {
            ("Local Archive", palette.warn, palette.warn.opacity(0.14))
        }
        ModSourceDto::LocalDirectory { .. } => {
            ("Local Dev Folder", palette.warn, palette.warn.opacity(0.14))
        }
    }
}

fn format_source_label(source: &ModSourceDto) -> String {
    match source {
        ModSourceDto::Bundled => "Bundled".to_owned(),
        ModSourceDto::Official { catalog_url } => format!("Official ({catalog_url})"),
        ModSourceDto::ThirdPartyUrl { source_url } => format!("Third-party ({source_url})"),
        ModSourceDto::LocalArchive { filename } => format!("Local archive ({filename})"),
        ModSourceDto::LocalDirectory { path } => format!("Local folder ({path})"),
    }
}

fn format_permission_lines(
    host_paths: bool,
    network: bool,
    events_subscribe: &[String],
    events_publish: &[String],
    filesystem_note: Option<&str>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if host_paths {
        lines.push("Host filesystem paths".to_owned());
    }
    if network {
        lines.push("Outbound network access".to_owned());
    }
    if !events_subscribe.is_empty() {
        lines.push(format!("Subscribe events: {}", events_subscribe.join(", ")));
    }
    if !events_publish.is_empty() {
        lines.push(format!("Publish events: {}", events_publish.join(", ")));
    }
    if let Some(note) = filesystem_note {
        lines.push(format!("Filesystem note: {note}"));
    }
    if lines.is_empty() {
        lines.push("No elevated permissions declared".to_owned());
    }
    lines
}
