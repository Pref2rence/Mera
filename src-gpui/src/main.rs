mod bridge;
mod canvas;
mod palette;
mod panels;
mod prefs;
mod state;
mod theme;
mod thumbnails;

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, KeyBinding, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _,
    Subscription, TaskExt as _, TitlebarOptions, Window, WindowBounds, WindowControlArea,
    WindowOptions, actions, div, point, px, size,
};

use crate::bridge::HostBridge;
use crate::canvas::{BoardCanvasPanel, CanvasShellEvent};
use crate::palette::{CommandPaletteOverlay, PaletteAction, PaletteEvent};
use crate::panels::{
    AssetsPanel, CollectionsPanel, HistoryPanel, InspectorEvent, InspectorPanel, LibraryPanel,
    ModsPanel, ProjectsPanel, ScriptsPanel, SettingsPanel, SettingsSection, SidebarEvent,
    WhenBg as _, WorkbenchSidebar,
};
use crate::prefs::{
    DEFAULT_AGENT_CARD_HEIGHT, DEFAULT_AGENT_CARD_WIDTH, DEFAULT_AGENT_DOCK_WIDTH,
    MAX_AGENT_CARD_HEIGHT, MAX_AGENT_CARD_WIDTH, MIN_AGENT_CARD_HEIGHT, MIN_AGENT_CARD_WIDTH,
    PersistedAgentSurface, clamp_agent_dock_width, load_preferences,
    save_agent_dock_width_preference, save_agent_surface_preference,
};
use crate::state::BoardStore;
use crate::theme::{
    FONT_SIZE_CAPTION, FONT_SIZE_UI, INSPECTOR_WIDTH, MeraPalette, RADIUS_LG, RADIUS_SHELL,
    RADIUS_SHELL_INNER, RADIUS_SM, RADIUS_XS, ShellRoute, TOPBAR_HEIGHT, toggle_theme,
};
use mera_agent_adapter::acp::Phase;

actions!(
    mera_workbench,
    [ToggleCommandPalette, ToggleSettingsModal, QuitWorkbench]
);

struct MeraWorkbench {
    focus_handle: FocusHandle,
    settings_focus: FocusHandle,
    store: Entity<BoardStore>,
    canvas: Entity<BoardCanvasPanel>,
    sidebar: Entity<WorkbenchSidebar>,
    assets: Entity<AssetsPanel>,
    library: Entity<LibraryPanel>,
    collections: Entity<CollectionsPanel>,
    projects: Entity<ProjectsPanel>,
    agent: Entity<panels::AgentPanel>,
    agent_surface: PersistedAgentSurface,
    agent_dock_width: f32,
    agent_dock_resize: Option<(f32, f32)>,
    agent_card_world: Option<(f32, f32)>,
    agent_card_size: (f32, f32),
    agent_card_drag: Option<(f32, f32, f32, f32)>,
    agent_card_resize: Option<(f32, f32, f32, f32)>,
    inspector: Entity<InspectorPanel>,
    mods: Entity<ModsPanel>,
    scripts: Entity<ScriptsPanel>,
    settings: Entity<SettingsPanel>,
    history_panel: Entity<HistoryPanel>,
    palette_overlay: Entity<CommandPaletteOverlay>,
    active_route: ShellRoute,
    history: Vec<ShellRoute>,
    history_ix: usize,
    sidebar_collapsed: bool,
    inspector_open: bool,
    agent_settings: Option<Entity<panels::AgentSettings>>,
    workspace_dialog: Option<Entity<panels::AgentSettings>>,
    settings_open: bool,
    settings_section: SettingsSection,
    _subs: Vec<Subscription>,
}

impl MeraWorkbench {
    fn new(
        bridge: std::sync::Arc<HostBridge>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_prefs = load_preferences(bridge.app_data_dir());
        let agent_surface = initial_prefs.agent_surface;
        let agent_dock_width = clamp_agent_dock_width(initial_prefs.agent_dock_width as f32);
        let store = cx.new(|cx| BoardStore::new(bridge, cx));
        let canvas = cx.new(|cx| BoardCanvasPanel::new(store.clone(), cx));
        let sidebar = cx.new(|cx| WorkbenchSidebar::new(store.clone(), window, cx));
        let assets = cx.new(|cx| AssetsPanel::new(store.clone(), canvas.downgrade(), window, cx));
        let library = cx.new(|cx| LibraryPanel::new(store.clone(), canvas.downgrade(), window, cx));
        let collections =
            cx.new(|cx| CollectionsPanel::new(store.clone(), canvas.downgrade(), window, cx));
        let projects = cx.new(|cx| ProjectsPanel::new(store.clone(), window, cx));
        let agent = cx.new(|cx| panels::AgentPanel::new(store.clone(), agent_surface, window, cx));
        let inspector = cx.new(|cx| InspectorPanel::new(store.clone(), window, cx));
        let mods = cx.new(|cx| ModsPanel::new(store.clone(), window, cx));
        let scripts = cx.new(|cx| ScriptsPanel::new(store.clone(), cx));
        let settings = cx.new(|cx| SettingsPanel::new(store.clone(), cx));
        let history_panel = cx.new(|cx| HistoryPanel::new(store.clone(), window, cx));
        let palette_overlay = cx.new(|cx| CommandPaletteOverlay::new(store.clone(), window, cx));

        let store_sub = cx.observe(&store, |_, _, cx| cx.notify());
        let placement = cx.subscribe_in(
            &store,
            window,
            |this, store, event: &crate::state::AssetPlaced, window, cx| {
                if event.1 != store.read(cx).project_epoch() {
                    return;
                }
                if this.active_route != ShellRoute::Canvas {
                    this.navigate_to(ShellRoute::Canvas, window, cx);
                }
                let canvas = this.canvas.downgrade();
                let (id, epoch) = (event.0.clone(), event.1);
                let store = store.clone();
                window.on_next_frame(move |_, cx| {
                    if store.read(cx).project_epoch() == epoch {
                        _ = canvas.update(cx, |canvas, cx| canvas.focus_items(&[id], cx));
                    }
                });
            },
        );
        let canvas_obs = cx.observe(&canvas, |_, _, cx| cx.notify());
        let agent_obs = cx.observe(&agent, |_, _, cx| cx.notify());
        let history_obs = cx.observe(&history_panel, |_, _, cx| cx.notify());

        let agent_sub = cx.subscribe_in(
            &agent,
            window,
            |this, _, _: &panels::OpenAgentSettings, window, cx| {
                this.open_settings(window, cx);
                this.show_agent_settings(window, cx);
            },
        );
        let agent_folder_sub = cx.subscribe_in(
            &agent,
            window,
            |this, _, event: &panels::OpenProjectFolderSettings, window, cx| {
                this.open_workspace_dialog(event.0.clone(), window, cx);
            },
        );
        let agent_surface_sub = cx.subscribe(
            &agent,
            |this, _, event: &panels::AgentSurfaceRequest, cx| {
                this.set_agent_surface(event.0, cx);
            },
        );
        let agent_locate_sub = cx.subscribe_in(
            &agent,
            window,
            |this, _, event: &panels::LocateBoardItems, window, cx| {
                if this.active_route != ShellRoute::Canvas {
                    this.navigate_to(ShellRoute::Canvas, window, cx);
                }
                let ids = event.0.clone();
                this.canvas.update(cx, |canvas, cx| {
                    canvas.focus_items(&ids, cx);
                });
            },
        );
        let agent_pin_sub =
            cx.subscribe(&agent, |this, _, event: &panels::PinReplyToCanvas, cx| {
                let (cx_w, cy_w) = this.canvas.read(cx).viewport_center_world();
                let content = event.0.clone();
                let (width, height) = estimate_note_size(&content);
                this.store.update(cx, |store, cx| {
                    store.add_note_sized(
                        cx_w - width / 2,
                        cy_w - height / 2,
                        width,
                        height,
                        content,
                        cx,
                    );
                });
            });

        let sidebar_sub = cx.subscribe_in(
            &sidebar,
            window,
            |this, _, event: &SidebarEvent, window, cx| match event {
                SidebarEvent::Collapse => this.set_sidebar_collapsed(true, cx),
                SidebarEvent::GoBack => this.go_back(window, cx),
                SidebarEvent::GoForward => this.go_forward(window, cx),
                SidebarEvent::Navigate(route) => this.navigate_to(*route, window, cx),
                SidebarEvent::OpenCommandPalette => this.toggle_palette(window, cx),
                SidebarEvent::ToggleTheme => {
                    let next = toggle_theme(Some(window), cx);
                    this.store
                        .update(cx, |store, cx| store.persist_theme_mode(next, cx));
                }
                SidebarEvent::OpenSettings => this.open_settings(window, cx),
            },
        );

        let canvas_sub = cx.subscribe_in(
            &canvas,
            window,
            |this, _, event: &CanvasShellEvent, window, cx| match event {
                CanvasShellEvent::Navigate(route) => this.navigate_to(*route, window, cx),
            },
        );

        #[cfg(target_os = "macos")]
        {
            let guard = inspector.downgrade();
            let handle = window.window_handle();
            App::on_action(cx, move |_: &QuitWorkbench, cx| {
                let guard = guard.clone();
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        if guard
                            .update(cx, |panel, cx| panel.allow_close(true, window, cx))
                            .unwrap_or(true)
                        {
                            cx.quit();
                        }
                    });
                });
            });
        }
        let guard = inspector.downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            guard
                .update(cx, |panel, cx| panel.allow_close(false, window, cx))
                .unwrap_or(true)
        });
        let inspector_sub =
            cx.subscribe(
                &inspector,
                |this, _, event: &InspectorEvent, cx| match event {
                    InspectorEvent::Close => this.set_inspector_open(false, cx),
                },
            );

        let palette_sub = cx.subscribe_in(
            &palette_overlay,
            window,
            |this, _, event: &PaletteEvent, window, cx| match event {
                PaletteEvent::Execute(action) => this.execute_palette_action(action, window, cx),
                PaletteEvent::Closed => this.focus_active_route(window, cx),
            },
        );

        let initial_focus = canvas.read(cx).focus_handle(cx);
        window.focus(&initial_focus, cx);

        Self {
            focus_handle: cx.focus_handle(),
            settings_focus: cx.focus_handle(),
            store,
            canvas,
            sidebar,
            assets,
            library,
            collections,
            projects,
            agent,
            agent_surface,
            agent_dock_width,
            agent_dock_resize: None,
            agent_card_world: None,
            agent_card_size: (DEFAULT_AGENT_CARD_WIDTH, DEFAULT_AGENT_CARD_HEIGHT),
            agent_card_drag: None,
            agent_card_resize: None,
            inspector,
            mods,
            scripts,
            settings,
            history_panel,
            palette_overlay,
            active_route: ShellRoute::Canvas,
            history: vec![ShellRoute::Canvas],
            history_ix: 0,
            sidebar_collapsed: false,
            inspector_open: true,
            agent_settings: None,
            workspace_dialog: None,
            settings_open: false,
            settings_section: SettingsSection::Appearance,
            _subs: vec![
                store_sub,
                placement,
                canvas_obs,
                agent_obs,
                history_obs,
                agent_sub,
                agent_folder_sub,
                agent_surface_sub,
                agent_locate_sub,
                agent_pin_sub,
                sidebar_sub,
                canvas_sub,
                inspector_sub,
                palette_sub,
            ],
        }
    }

    fn can_go_back(&self) -> bool {
        self.history_ix > 0
    }

    fn can_go_forward(&self) -> bool {
        self.history_ix + 1 < self.history.len()
    }

    fn sync_sidebar(&mut self, cx: &mut Context<Self>) {
        let route = self.active_route;
        let back = self.can_go_back();
        let forward = self.can_go_forward();
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.sync_navigation(route, back, forward, cx);
        });
    }

    fn focus_active_route(&self, window: &mut Window, cx: &mut App) {
        let handle = match self.active_route {
            ShellRoute::Canvas => self.canvas.read(cx).focus_handle(cx),
            // Project-scoped asset browser backs `/library`; global reusable library backs `/assets`.
            ShellRoute::Library => self.assets.read(cx).focus_handle(cx),
            ShellRoute::Assets => self.library.read(cx).focus_handle(cx),
            ShellRoute::Collections => self.collections.read(cx).focus_handle(cx),
            ShellRoute::Mods => self.mods.read(cx).focus_handle(cx),
            ShellRoute::Scripts => self.scripts.read(cx).focus_handle(cx),
            ShellRoute::Projects => self.projects.read(cx).focus_handle(cx),
            ShellRoute::History => self.history_panel.read(cx).focus_handle(cx),
        };
        window.focus(&handle, cx);
    }

    fn navigate_to(&mut self, route: ShellRoute, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_route != route {
            self.history.truncate(self.history_ix + 1);
            self.history.push(route);
            self.history_ix = self.history.len() - 1;
            self.active_route = route;
            self.sync_sidebar(cx);
        }
        self.refresh_route_panel(cx);
        self.focus_active_route(window, cx);
        cx.notify();
    }

    /// Route-visible panels reload on entry so they never show stale disk state.
    fn refresh_route_panel(&mut self, cx: &mut Context<Self>) {
        if self.active_route == ShellRoute::History {
            self.history_panel
                .update(cx, |panel, cx| panel.activate(cx));
        }
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.history_ix > 0 {
            self.history_ix -= 1;
            self.active_route = self.history[self.history_ix];
            self.sync_sidebar(cx);
            self.refresh_route_panel(cx);
            self.focus_active_route(window, cx);
            cx.notify();
        }
    }

    fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.history_ix + 1 < self.history.len() {
            self.history_ix += 1;
            self.active_route = self.history[self.history_ix];
            self.sync_sidebar(cx);
            self.refresh_route_panel(cx);
            self.focus_active_route(window, cx);
            cx.notify();
        }
    }

    fn set_sidebar_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        if self.sidebar_collapsed != collapsed {
            self.sidebar_collapsed = collapsed;
            cx.notify();
        }
    }

    fn set_agent_surface(&mut self, surface: PersistedAgentSurface, cx: &mut Context<Self>) {
        if self.agent_surface == surface {
            return;
        }
        self.agent_surface = surface;
        self.agent_dock_resize = None;
        self.agent_card_drag = None;
        self.agent_card_resize = None;
        if surface == PersistedAgentSurface::Card && self.agent_card_world.is_none() {
            let (wx, wy) = self.canvas.read(cx).viewport_center_world();
            self.agent_card_world = Some((
                wx as f32 - self.agent_card_size.0 * 0.5,
                wy as f32 - self.agent_card_size.1 * 0.5,
            ));
        }
        self.agent.update(cx, |panel, cx| {
            panel.set_surface(surface, cx);
            if surface == PersistedAgentSurface::Collapsed {
                panel.deactivate(cx);
            } else {
                panel.activate(cx);
            }
        });
        let app_data = self.store.read(cx).bridge().app_data_dir().to_owned();
        let _ = save_agent_surface_preference(&app_data, surface);
        cx.notify();
    }

    fn set_inspector_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if open && !self.inspector_open {
            let width = self.canvas.read(cx).bounds_size().0;
            if width > 0. && width < INSPECTOR_WIDTH + 24. + 280. {
                if self.agent_surface == PersistedAgentSurface::Dock {
                    self.set_agent_surface(PersistedAgentSurface::Collapsed, cx);
                    if width + self.agent_dock_width < INSPECTOR_WIDTH + 24. + 288. {
                        self.set_sidebar_collapsed(true, cx);
                    }
                } else {
                    self.set_sidebar_collapsed(true, cx);
                }
            }
        }
        if self.inspector_open != open {
            self.inspector_open = open;
            self.canvas.update(cx, |canvas, cx| {
                canvas.set_inspector_open(open, cx);
            });
            cx.notify();
        }
    }

    fn select_settings_section(
        &mut self,
        section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_section = section;
        if section.is_agent() {
            let data = self.store.read(cx).bridge().app_data_dir().to_owned();
            let entity = match &self.agent_settings {
                Some(existing) => existing.clone(),
                None => {
                    let created = cx
                        .new(|cx| panels::AgentSettings::new(data, self.agent.clone(), window, cx));
                    self.agent_settings = Some(created.clone());
                    created
                }
            };
            entity.update(cx, |panel, cx| {
                let view = if section == SettingsSection::AgentLibrary {
                    panels::AgentView::Library
                } else {
                    panels::AgentView::Overview
                };
                panel.set_view(view, cx);
            });
        } else {
            self.settings.update(cx, |panel, cx| {
                panel.set_section(section, cx);
                if section == SettingsSection::Storage {
                    panel.refresh_storage(cx);
                }
            });
        }
        cx.notify();
    }

    fn show_agent_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_settings_section(SettingsSection::Agents, window, cx);
    }

    fn open_workspace_dialog(
        &mut self,
        folder: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let data = self.store.read(cx).bridge().app_data_dir().to_owned();
        let dialog = cx.new(|cx| {
            let mut panel = panels::AgentSettings::new(data, self.agent.clone(), window, cx);
            panel.show_workspace_folder(folder, window, cx);
            panel
        });
        self.workspace_dialog = Some(dialog);
        cx.notify();
    }

    fn close_workspace_dialog(&mut self, cx: &mut Context<Self>) {
        if self.workspace_dialog.take().is_some() {
            cx.notify();
        }
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_overlay
            .update(cx, |overlay, cx| overlay.close(cx));
        self.settings_open = true;
        self.select_settings_section(self.settings_section, window, cx);
        self.settings
            .update(cx, |panel, cx| panel.refresh_storage(cx));
        window.focus(&self.settings_focus, cx);
        cx.notify();
    }

    fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open {
            self.agent_settings = None;
            self.settings_open = false;
            self.focus_active_route(window, cx);
            cx.notify();
        }
    }

    fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open {
            self.close_settings(window, cx);
        } else {
            self.open_settings(window, cx);
        }
    }

    fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_settings = None;
        self.settings_open = false;
        let currently_open = self.palette_overlay.read(cx).is_open();
        self.palette_overlay.update(cx, |overlay, cx| {
            if currently_open {
                overlay.close(cx);
            } else {
                overlay.open(window, cx);
            }
        });
        cx.notify();
    }

    fn execute_palette_action(
        &mut self,
        action: &PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            PaletteAction::SwitchProject(project_id) => {
                let id = project_id.clone();
                self.store
                    .update(cx, |store, cx| store.switch_project(id, cx));
            }
            PaletteAction::CreateProjectPrompt => {
                self.navigate_to(ShellRoute::Projects, window, cx);
            }
            PaletteAction::Navigate(route) => {
                self.navigate_to(*route, window, cx);
            }
            PaletteAction::OpenSettings => {
                self.open_settings(window, cx);
            }
            PaletteAction::ToggleSidebar => {
                self.set_sidebar_collapsed(!self.sidebar_collapsed, cx);
            }
            PaletteAction::ToggleInspector => {
                if self.active_route != ShellRoute::Canvas {
                    self.navigate_to(ShellRoute::Canvas, window, cx);
                    self.set_inspector_open(true, cx);
                } else {
                    self.set_inspector_open(!self.inspector_open, cx);
                }
            }
            PaletteAction::AddQuickNote => {
                self.navigate_to(ShellRoute::Canvas, window, cx);
                self.canvas
                    .update(cx, |canvas, cx| canvas.add_note_at_center(cx));
            }
            PaletteAction::SpawnStressNotes => {
                self.navigate_to(ShellRoute::Canvas, window, cx);
                self.store
                    .update(cx, |store, cx| store.spawn_stress_notes(100, cx));
            }
            PaletteAction::FitView => {
                self.canvas.update(cx, |canvas, cx| canvas.fit_to_view(cx));
            }
            PaletteAction::ZoomIn => {
                self.canvas
                    .update(cx, |canvas, cx| canvas.zoom_by_step(1.25, cx));
            }
            PaletteAction::ZoomOut => {
                self.canvas
                    .update(cx, |canvas, cx| canvas.zoom_by_step(0.8, cx));
            }
            PaletteAction::ResetZoom => {
                self.canvas.update(cx, |canvas, cx| canvas.reset_view(cx));
            }
            PaletteAction::Undo => {
                self.store.update(cx, |store, cx| store.undo(cx));
            }
            PaletteAction::Redo => {
                self.store.update(cx, |store, cx| store.redo(cx));
            }
            PaletteAction::ToggleTheme => {
                let next = toggle_theme(Some(window), cx);
                self.store
                    .update(cx, |store, cx| store.persist_theme_mode(next, cx));
            }
            PaletteAction::ToggleFpsMonitor => {
                self.canvas.update(cx, |canvas, cx| canvas.toggle_fps(cx));
            }
            PaletteAction::InvokeOperation { name, .. } => {
                let op_name = name.clone();
                self.store.update(cx, |store, cx| {
                    store.invoke_operation(op_name, serde_json::json!({}), cx);
                });
            }
        }
    }

    fn render_topbar_icon_btn(
        id: &'static str,
        icon: IconName,
        enabled: bool,
        active: bool,
        palette: &MeraPalette,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(id)
            .w(px(28.))
            .h(px(28.))
            .rounded(px(RADIUS_SM))
            .when_bg(active, palette.hover)
            .flex()
            .items_center()
            .justify_center()
            .text_color(if !enabled {
                palette.fg4.opacity(0.6)
            } else if active {
                palette.fg
            } else {
                palette.fg2
            })
            .when(enabled, |el| {
                el.cursor_pointer()
                    .hover(|s| s.bg(palette.hover).text_color(palette.fg))
                    .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
            })
            .child(Icon::new(icon).size(px(15.)))
    }

    fn render_topbar(&self, palette: &MeraPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let (active_name, mcp_addr) = {
            let store_ref = self.store.read(cx);
            let name = store_ref
                .active_project()
                .map(|p| p.name.clone())
                .unwrap_or_else(|| store_ref.active_project_id().as_str().to_owned());
            let mcp = store_ref.bridge().mcp_local_addr();
            (name, mcp)
        };

        let is_canvas = self.active_route == ShellRoute::Canvas;
        let is_global = self.active_route.is_global();
        let agent_active = self.agent_surface != PersistedAgentSurface::Collapsed;
        let agent_dot = match self.agent.read(cx).phase() {
            Phase::Running => palette.agent,
            Phase::Idle => palette.ok,
            Phase::Connecting | Phase::Closing => palette.fg2,
            Phase::Disconnected => palette.fg3,
        };

        div()
            .id("workbench-topbar")
            .h(px(TOPBAR_HEIGHT))
            .w_full()
            .flex_shrink_0()
            .rounded_t(px(RADIUS_SHELL_INNER))
            .bg(palette.surface)
            .border_b_1()
            .border_color(palette.hair_soft)
            .px_3()
            .when(self.sidebar_collapsed && cfg!(target_os = "macos"), |el| {
                el.pl(px(72.))
            })
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .when(self.sidebar_collapsed, |el| {
                        el.child(
                            div()
                                .mr_2()
                                .flex()
                                .items_center()
                                .gap_0p5()
                                .child(Self::render_topbar_icon_btn(
                                    "topbar-expand-sidebar",
                                    IconName::PanelLeft,
                                    true,
                                    false,
                                    palette,
                                    |this, _, cx| this.set_sidebar_collapsed(false, cx),
                                    cx,
                                ))
                                .child(Self::render_topbar_icon_btn(
                                    "topbar-back",
                                    IconName::ArrowLeft,
                                    self.can_go_back(),
                                    false,
                                    palette,
                                    |this, window, cx| this.go_back(window, cx),
                                    cx,
                                ))
                                .child(Self::render_topbar_icon_btn(
                                    "topbar-forward",
                                    IconName::ArrowRight,
                                    self.can_go_forward(),
                                    false,
                                    palette,
                                    |this, window, cx| this.go_forward(window, cx),
                                    cx,
                                )),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .window_control_area(WindowControlArea::Drag)
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(palette.fg2)
                            .when(!is_global, |el| {
                                el.child(
                                    Icon::new(IconName::Folder)
                                        .size(px(14.))
                                        .text_color(palette.fg3),
                                )
                                .child(div().truncate().child(active_name))
                                .child(div().text_color(palette.fg4).child("/"))
                            })
                            .child(
                                div()
                                    .truncate()
                                    .font_medium()
                                    .text_color(palette.fg)
                                    .child(self.active_route.label()),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .flex_shrink_0()
                    .child(match mcp_addr {
                        Some(addr) => div()
                            .px_2()
                            .py(px(3.))
                            .rounded(px(RADIUS_XS))
                            .bg(palette.accent_tint)
                            .border_1()
                            .border_color(palette.accent_line)
                            .text_xs()
                            .font_medium()
                            .text_color(palette.accent)
                            .child(format!("Dev MCP :{}", addr.port())),
                        None => div()
                            .px_1p5()
                            .py(px(3.))
                            .text_xs()
                            .text_color(palette.fg4)
                            .child("Dev MCP off"),
                    })
                    .child(
                        div()
                            .id("tars-toggle")
                            .px_2()
                            .py_1()
                            .rounded(px(RADIUS_SM))
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .bg(if agent_active {
                                palette.agent_soft
                            } else {
                                palette.ground
                            })
                            .text_color(if agent_active {
                                palette.agent
                            } else {
                                palette.fg2
                            })
                            .text_sm()
                            .font_semibold()
                            .cursor_pointer()
                            .hover(|s| s.bg(palette.agent_soft).text_color(palette.agent))
                            .child(div().text_xs().text_color(agent_dot).child("●"))
                            .child("TARS")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let next = match this.agent_surface {
                                    PersistedAgentSurface::Collapsed => PersistedAgentSurface::Dock,
                                    PersistedAgentSurface::Dock
                                    | PersistedAgentSurface::Focus
                                    | PersistedAgentSurface::Card => {
                                        PersistedAgentSurface::Collapsed
                                    }
                                };
                                this.set_agent_surface(next, cx);
                            })),
                    )
                    .when(
                        is_canvas && !matches!(self.agent_surface, PersistedAgentSurface::Focus),
                        |el| {
                            el.child(Self::render_topbar_icon_btn(
                                "topbar-inspector-toggle",
                                IconName::PanelRight,
                                true,
                                self.inspector_open,
                                palette,
                                |this, _, cx| this.set_inspector_open(!this.inspector_open, cx),
                                cx,
                            ))
                        },
                    ),
            )
    }

    fn render_active_route(&self) -> impl IntoElement {
        match self.active_route {
            ShellRoute::Canvas => self.canvas.clone().into_any_element(),
            // Project-scoped asset browser backs `/library`; global reusable library backs `/assets`.
            ShellRoute::Library => self.assets.clone().into_any_element(),
            ShellRoute::Assets => self.library.clone().into_any_element(),
            ShellRoute::Collections => self.collections.clone().into_any_element(),
            ShellRoute::Mods => self.mods.clone().into_any_element(),
            ShellRoute::Scripts => self.scripts.clone().into_any_element(),
            ShellRoute::Projects => self.projects.clone().into_any_element(),
            ShellRoute::History => self.history_panel.clone().into_any_element(),
        }
    }

    fn render_settings_nav_group(
        &self,
        label: &'static str,
        items: &[SettingsSection],
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .mb_5()
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .px_2p5()
                    .pb_1p5()
                    .text_size(px(FONT_SIZE_CAPTION))
                    .font_medium()
                    .text_color(palette.fg4)
                    .child(label),
            )
            .children(items.iter().copied().map(|item| {
                let active = self.settings_section == item;
                div()
                    .id(gpui_kit::SharedString::from(format!(
                        "settings-nav-{item:?}"
                    )))
                    .h(px(32.))
                    .w_full()
                    .px_2p5()
                    .rounded(px(RADIUS_SM))
                    .cursor_pointer()
                    .when_bg(active, palette.active)
                    .when(!active, |el| {
                        el.hover(|s| s.bg(palette.hover).text_color(palette.fg))
                    })
                    .flex()
                    .items_center()
                    .text_size(px(FONT_SIZE_UI))
                    .text_color(if active { palette.fg } else { palette.fg2 })
                    .when(active, |el| el.font_medium())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_settings_section(item, window, cx);
                    }))
                    .child(item.nav_label())
            }))
    }

    fn render_workspace_modal(
        &mut self,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(dialog) = self.workspace_dialog.clone() else {
            return div().into_any_element();
        };
        div()
            .id("workspace-modal-backdrop")
            .absolute()
            .inset_0()
            .bg(palette.scrim)
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.close_workspace_dialog(cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close_workspace_dialog(cx)),
            )
            .child(
                div()
                    .id("workspace-modal-card")
                    .w(px(720.))
                    .max_w_full()
                    .h(px(620.))
                    .max_h_full()
                    .rounded(px(RADIUS_LG))
                    .border_1()
                    .border_color(palette.hair)
                    .bg(palette.ground)
                    .shadow_lg()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .h(px(52.))
                            .flex_shrink_0()
                            .px_5()
                            .border_b_1()
                            .border_color(palette.hair_soft)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(FONT_SIZE_UI))
                                    .font_semibold()
                                    .text_color(palette.fg)
                                    .child("Project folder"),
                            )
                            .child(
                                Button::new("close-workspace-modal")
                                    .small()
                                    .ghost()
                                    .rounded(px(RADIUS_XS))
                                    .icon(Icon::new(IconName::X).size(px(14.)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_workspace_dialog(cx);
                                    })),
                            ),
                    )
                    .child(div().flex_1().min_h_0().child(dialog))
                    .child(
                        div()
                            .h(px(48.))
                            .flex_shrink_0()
                            .px_5()
                            .border_t_1()
                            .border_color(palette.hair_soft)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(FONT_SIZE_CAPTION))
                                    .text_color(palette.fg3)
                                    .child("Press Escape or Close to dismiss."),
                            )
                            .child(
                                Button::new("dismiss-workspace-modal")
                                    .small()
                                    .ghost()
                                    .rounded(px(RADIUS_XS))
                                    .label("Close")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_workspace_dialog(cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_settings_modal(
        &self,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if !self.settings_open {
            return div().into_any_element();
        }

        let body = if self.settings_section.is_agent() {
            match &self.agent_settings {
                Some(panel) => panel.clone().into_any_element(),
                None => self.settings.clone().into_any_element(),
            }
        } else {
            self.settings.clone().into_any_element()
        };

        let nested_dialog = self
            .settings_section
            .is_agent()
            .then(|| {
                self.agent_settings.as_ref().and_then(|panel| {
                    panels::AgentSettings::render_provider_dialog(panel, palette, cx)
                })
            })
            .flatten();

        div()
            .id("settings-modal-backdrop")
            .absolute()
            .inset_0()
            .bg(palette.scrim)
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    let dismissed = this
                        .agent_settings
                        .as_ref()
                        .is_some_and(|panel| panel.update(cx, |p, cx| p.dismiss_dialog(cx)));
                    if dismissed {
                        window.focus(&this.settings_focus, cx);
                    } else {
                        this.close_settings(window, cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_settings(window, cx);
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .id("settings-modal-dialog")
                    .relative()
                    .track_focus(&self.settings_focus)
                    .w(px(960.))
                    .max_w_full()
                    .h(px(680.))
                    .max_h_full()
                    .rounded(px(RADIUS_LG))
                    .bg(palette.ground)
                    .border_1()
                    .border_color(palette.hair)
                    .shadow_lg()
                    .overflow_hidden()
                    .flex()
                    .text_color(palette.fg)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .w(px(212.))
                            .h_full()
                            .flex_shrink_0()
                            .rounded_l(px(RADIUS_LG - 1.0))
                            .border_r_1()
                            .border_color(palette.hair_soft)
                            .bg(palette.ground)
                            .px_3()
                            .py_6()
                            .flex()
                            .flex_col()
                            .child(self.render_settings_nav_group(
                                "App",
                                &SettingsSection::APP_ITEMS,
                                palette,
                                cx,
                            ))
                            .child(self.render_settings_nav_group(
                                "AI",
                                &SettingsSection::AGENT_ITEMS,
                                palette,
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .rounded_r(px(RADIUS_LG - 1.0))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .w_full()
                                    .h(px(40.))
                                    .flex_shrink_0()
                                    .rounded_tr(px(RADIUS_LG - 1.0))
                                    .bg(palette.ground)
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .child(
                                        div()
                                            .id("settings-modal-close")
                                            .w(px(28.))
                                            .h(px(28.))
                                            .rounded(px(RADIUS_SM))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_color(palette.fg2)
                                            .hover(|s| s.bg(palette.hover).text_color(palette.fg))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.close_settings(window, cx);
                                            }))
                                            .child(Icon::new(IconName::X).size(px(15.))),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .rounded_br(px(RADIUS_LG - 1.0))
                                    .overflow_hidden()
                                    .child(body),
                            ),
                    ),
            )
            .when_some(nested_dialog, |backdrop, overlay| backdrop.child(overlay))
            .into_any_element()
    }
}

fn inspector_fits(width: f32, sidebar_collapsed: bool, dock: f32) -> bool {
    let sidebar = if sidebar_collapsed {
        8.
    } else {
        theme::SIDEBAR_WIDTH
    };
    width - sidebar - dock - 20. >= INSPECTOR_WIDTH + 24. + 280.
}

impl Render for MeraWorkbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = MeraPalette::for_theme(cx.theme());
        let is_canvas = self.active_route == ShellRoute::Canvas;
        let agent_focus = self.agent_surface == PersistedAgentSurface::Focus;
        let agent_card_on_canvas = self.agent_surface == PersistedAgentSurface::Card && is_canvas;
        let agent_minibar = self.agent_surface == PersistedAgentSurface::Collapsed && is_canvas;
        let agent_dock = self.agent_surface == PersistedAgentSurface::Dock
            || (self.agent_surface == PersistedAgentSurface::Card && !is_canvas);
        if is_canvas
            && !agent_focus
            && self.inspector_open
            && !inspector_fits(
                window.viewport_size().width.into(),
                self.sidebar_collapsed,
                if agent_dock {
                    self.agent_dock_width
                } else {
                    0.
                },
            )
        {
            self.set_inspector_open(false, cx);
        }
        let show_inspector = !agent_focus && is_canvas && self.inspector_open;
        let card_pos = if agent_card_on_canvas {
            let canvas = self.canvas.read(cx);
            let (view_w, view_h) = canvas.bounds_size();
            let (wx, wy) = self.agent_card_world.unwrap_or_else(|| {
                let (cx_w, cy_w) = canvas.viewport_center_world();
                (
                    cx_w as f32 - self.agent_card_size.0 * 0.5,
                    cy_w as f32 - self.agent_card_size.1 * 0.5,
                )
            });
            let (sx, sy) = canvas.viewport_world_to_screen(wx, wy);
            let (cw, ch) = self.agent_card_size;
            let clamped_x = if view_w > 100. {
                sx.clamp(16. - (cw - 96.), view_w - 96.)
            } else {
                24.
            };
            let clamped_y = if view_h > 100. {
                sy.clamp(12., (view_h - 48.).max(12.))
            } else {
                24.
            };
            let _ = ch;
            Some((clamped_x, clamped_y))
        } else {
            None
        };

        div()
            .id("mera-workbench-root")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &ToggleCommandPalette, window, cx| {
                this.toggle_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSettingsModal, window, cx| {
                this.toggle_settings(window, cx);
            }))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if let Some((start_x, start_width)) = this.agent_dock_resize {
                    let current_x: f32 = event.position.x.into();
                    let next = clamp_agent_dock_width(start_width + (start_x - current_x));
                    if (next - this.agent_dock_width).abs() >= 1.0 {
                        this.agent_dock_width = next;
                        cx.notify();
                    }
                } else if let Some((smx, smy, sx, sy)) = this.agent_card_drag {
                    let mx: f32 = event.position.x.into();
                    let my: f32 = event.position.y.into();
                    let (wx, wy) = this
                        .canvas
                        .read(cx)
                        .viewport_screen_to_world(sx + (mx - smx), sy + (my - smy));
                    this.agent_card_world = Some((wx, wy));
                    cx.notify();
                } else if let Some((smx, smy, sw, sh)) = this.agent_card_resize {
                    let mx: f32 = event.position.x.into();
                    let my: f32 = event.position.y.into();
                    let next_w = (sw + (mx - smx)).clamp(MIN_AGENT_CARD_WIDTH, MAX_AGENT_CARD_WIDTH);
                    let next_h =
                        (sh + (my - smy)).clamp(MIN_AGENT_CARD_HEIGHT, MAX_AGENT_CARD_HEIGHT);
                    this.agent_card_size = (next_w, next_h);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    let mut changed = false;
                    if this.agent_dock_resize.take().is_some() {
                        let app_data = this.store.read(cx).bridge().app_data_dir().to_owned();
                        let _ = save_agent_dock_width_preference(&app_data, this.agent_dock_width);
                        changed = true;
                    }
                    if this.agent_card_drag.take().is_some()
                        || this.agent_card_resize.take().is_some()
                    {
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                }),
            )
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(palette.app)
            .text_color(palette.fg)
            .flex()
            .when(!self.sidebar_collapsed, |el| el.child(self.sidebar.clone()))
            .child(
        div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .pt(px(8.))
                    .pr(if agent_dock { px(0.) } else { px(8.) })
                    .pb(px(8.))
                    .pl(if self.sidebar_collapsed {
                        px(8.)
                    } else {
                        px(0.)
                    })
                    .child(
        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .rounded(px(RADIUS_SHELL))
                            .bg(palette.ground)
                            .border_1()
                            .border_color(palette.hair)
                            .shadow_md()
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(self.render_topbar(&palette, cx))
                            .child(
        div()
                                    .relative()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .overflow_hidden()
                                    .rounded_b(px(RADIUS_SHELL_INNER))
                                    .when(agent_focus, |el| {
                                        el.bg(palette.surface).child(
        div()
                                                .flex_1()
                                                .min_h_0()
                                                .w_full()
                                                .flex()
                                                .justify_center()
                                                .child(
        div()
                                                        .w_full()
                                                        .max_w(px(720.))
                                                        .h_full()
                                                        .child(self.agent.clone()),
                                                ),
                                        )
                                    })
                                    .when(!agent_focus, |el| {
                                        el.child(self.render_active_route())
                                            .when_some(card_pos, |el, (cx_pos, cy_pos)| {
                                                let (cw, ch) = self.agent_card_size;
                                                el.child(
        div()
                                                        .id("agent-canvas-card")
                                                        .absolute()
                                                        .left(px(cx_pos))
                                                        .top(px(cy_pos))
                                                        .w(px(cw))
                                                        .h(px(ch))
                                                        .rounded(px(RADIUS_SHELL))
                                                        .bg(palette.surface)
                                                        .border_1()
                                                        .border_color(palette.hair)
                                                        .shadow_lg()
                                                        .overflow_hidden()
                                                        .flex()
                                                        .flex_col()
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            |_, _, cx| cx.stop_propagation(),
                                                        )
                                                        .on_mouse_up(
                                                            MouseButton::Left,
                                                            |_, _, cx| cx.stop_propagation(),
                                                        )
                                                        .child(
        div()
                                                                .id("agent-card-drag-handle")
                                                                .h(px(14.))
                                                                .w_full()
                                                                .flex_shrink_0()
                                                                .rounded_t(px(RADIUS_SHELL_INNER))
                                                                .cursor_grab()
                                                                .bg(palette.ground)
                                                                .border_b_1()
                                                                .border_color(palette.hair)
                                                                .flex()
                                                                .items_center()
                                                                .justify_center()
                                                                .on_mouse_down(
                                                                    MouseButton::Left,
                                                                    cx.listener(
                                                                        move |this,
                                                                              event: &MouseDownEvent,
                                                                              _,
                                                                              cx| {
                                                                            let mx: f32 = event
                                                                                .position
                                                                                .x
                                                                                .into();
                                                                            let my: f32 = event
                                                                                .position
                                                                                .y
                                                                                .into();
                                                                            this.agent_card_drag =
                                                                                Some((
                                                                                    mx, my, cx_pos,
                                                                                    cy_pos,
                                                                                ));
                                                                            cx.stop_propagation();
                                                                        },
                                                                    ),
                                                                )
                                                                .child(
        div()
                                                                        .w(px(36.))
                                                                        .h(px(3.))
                                                                        .rounded(px(2.))
                                                                        .bg(palette.fg3),
                                                                ),
                                                        )
                                                        .child(
        div()
                                                                .flex_1()
                                                                .min_h_0()
                                                                .rounded_b(px(RADIUS_SHELL_INNER))
                                                                .overflow_hidden()
                                                                .child(self.agent.clone()),
                                                        )
                                                        .child(
        div()
                                                                .id("agent-card-resize-handle")
                                                                .absolute()
                                                                .right(px(0.))
                                                                .bottom(px(0.))
                                                                .w(px(14.))
                                                                .h(px(14.))
                                                                .cursor_nwse_resize()
                                                                .on_mouse_down(
                                                                    MouseButton::Left,
                                                                    cx.listener(
                                                                        move |this,
                                                                              event: &MouseDownEvent,
                                                                              _,
                                                                              cx| {
                                                                            let mx: f32 = event
                                                                                .position
                                                                                .x
                                                                                .into();
                                                                            let my: f32 = event
                                                                                .position
                                                                                .y
                                                                                .into();
                                                                            this.agent_card_resize =
                                                                                Some((
                                                                                    mx, my, cw, ch,
                                                                                ));
                                                                            cx.stop_propagation();
                                                                        },
                                                                    ),
                                                                ),
                                                        ),
                                                )
                                            })
                                            .when(agent_minibar, |el| {
                                                el.child(
        div()
                                                        .id("agent-minibar-overlay")
                                                        .absolute()
                                                        .left_0()
                                                        .right_0()
                                                        .bottom(px(72.))
                                                        .when(show_inspector, |el| {
                                                            el.pr(px(INSPECTOR_WIDTH + 16.0))
                                                        })
                                                        .flex()
                                                        .justify_center()
                                                        .child(
        div()
                                                                .on_mouse_down(
                                                                    MouseButton::Left,
                                                                    |_, _, cx| cx.stop_propagation(),
                                                                )
                                                                .on_mouse_up(
                                                                    MouseButton::Left,
                                                                    |_, _, cx| cx.stop_propagation(),
                                                                )
                                                                .child(self.agent.clone()),
                                                        ),
                                                )
                                            })
                                            .when(show_inspector, |el| {
                                                el.child(
        div()
                                                        .id("floating-inspector-drawer")
                                                        .absolute()
                                                        .top(px(16.))
                                                        .right(px(16.))
                                                        .bottom(px(16.))
                                                        .w(px(INSPECTOR_WIDTH))
                                                        .rounded(px(RADIUS_SHELL))
                                                        .bg(palette.surface)
                                                        .border_1()
                                                        .border_color(palette.hair)
                                                        .shadow_lg()
                                                        .overflow_hidden()
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            |_, _, cx| cx.stop_propagation(),
                                                        )
                                                        .on_mouse_up(
                                                            MouseButton::Left,
                                                            |_, _, cx| cx.stop_propagation(),
                                                        )
                                                        .child(
        div()
                                                                .size_full()
                                                                .rounded(px(RADIUS_SHELL_INNER))
                                                                .overflow_hidden()
                                                                .child(self.inspector.clone()),
                                                        ),
                                                )
                                            },
                                        )
                                    }),
                            ),
                    ),
            )
            .when(agent_dock, |el| {
                el.child(
        div()
                        .id("agent-dock-resizer")
                        .w(px(8.))
                        .h_full()
                        .flex_shrink_0()
                        .cursor_col_resize()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                if event.click_count >= 2 {
                                    this.agent_dock_width = DEFAULT_AGENT_DOCK_WIDTH as f32;
                                    this.agent_dock_resize = None;
                                    let app_data =
                                        this.store.read(cx).bridge().app_data_dir().to_owned();
                                    let _ = save_agent_dock_width_preference(
                                        &app_data,
                                        this.agent_dock_width,
                                    );
                                } else {
                                    let x: f32 = event.position.x.into();
                                    this.agent_dock_resize = Some((x, this.agent_dock_width));
                                }
                                cx.notify();
                                cx.stop_propagation();
                            }),
                        ),
                )
                .child(
        div()
                        .id("agent-dock-shell")
                        .w(px(self.agent_dock_width))
                        .h_full()
                        .flex_shrink_0()
                        .pt(px(8.))
                        .pr(px(8.))
                        .pb(px(8.))
                        .child(
        div()
                                .size_full()
                                .rounded(px(RADIUS_SHELL))
                                .bg(palette.surface)
                                .border_1()
                                .border_color(palette.hair)
                                .shadow_md()
                                .overflow_hidden()
                                .child(
        div()
                                        .size_full()
                                        .rounded(px(RADIUS_SHELL_INNER))
                                        .overflow_hidden()
                                        .child(self.agent.clone()),
                                ),
                        ),
                )
            })
            .child(self.render_settings_modal(&palette, cx))
            .child(self.render_workspace_modal(&palette, cx))
            .child(self.palette_overlay.clone())
    }
}

fn resolve_gpui_dir_override() -> Option<PathBuf> {
    let explicit = std::env::var("MERA_GPUI_DIR").ok()?;
    let trimmed = explicit.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// Estimate a board note box that wraps prose and unbroken JSON tokens without clipping.
fn estimate_note_size(content: &str) -> (i64, i64) {
    let total_cols: usize = content
        .chars()
        .map(|c| if c.is_ascii() { 1 } else { 2 })
        .sum();
    let (width, cols_per_line) = if total_cols > 140 {
        (360_i64, 42_usize)
    } else {
        (280_i64, 32_usize)
    };
    let mut lines = 0_usize;
    for raw_line in content.split('\n') {
        let line_cols: usize = raw_line
            .chars()
            .map(|c| if c.is_ascii() { 1 } else { 2 })
            .sum();
        lines += line_cols.max(1).div_ceil(cols_per_line);
    }
    let height = (lines as i64 * 20 + 44).clamp(140, 520);
    (width, height)
}

#[cfg(target_os = "macos")]
const COMMAND_PALETTE_KEYSTROKE: &str = "cmd-k";
#[cfg(not(target_os = "macos"))]
const COMMAND_PALETTE_KEYSTROKE: &str = "ctrl-k";

#[cfg(target_os = "macos")]
const SETTINGS_KEYSTROKE: &str = "cmd-,";
#[cfg(not(target_os = "macos"))]
const SETTINGS_KEYSTROKE: &str = "ctrl-,";

fn main() {
    let bridge = HostBridge::bootstrap_desktop(resolve_gpui_dir_override())
        .expect("failed to bootstrap HostBridge");
    let saved_theme_mode = prefs::load_theme_preference(bridge.app_data_dir());
    let bridge_for_exit = std::sync::Arc::clone(&bridge);

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            #[cfg(target_os = "macos")]
            cx.bind_keys([KeyBinding::new("cmd-q", QuitWorkbench, None)]);
            cx.bind_keys([
                KeyBinding::new(COMMAND_PALETTE_KEYSTROKE, ToggleCommandPalette, None),
                KeyBinding::new(SETTINGS_KEYSTROKE, ToggleSettingsModal, None),
            ]);
            theme::install_mera_themes(cx, saved_theme_mode);

            let bounds = Bounds::centered(None, size(px(1400.), px(900.)), cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: None,
                        appears_transparent: true,
                        traffic_light_position: Some(point(px(14.), px(16.))),
                    }),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| MeraWorkbench::new(bridge.clone(), window, cx)),
            )
            .detach_and_log_err(cx);
        });

    bridge_for_exit.shutdown();
}

#[cfg(test)]
mod tests {
    use super::estimate_note_size;
    #[test]
    fn narrow_layout_preserves_canvas() {
        assert!(super::inspector_fits(1400., false, 400.));
        assert!(!super::inspector_fits(1150., false, 400.));
        assert!(super::inspector_fits(1150., false, 0.));
        assert!(super::inspector_fits(800., true, 0.));
        assert!(super::inspector_fits(1800., false, 480.));
    }

    #[test]
    fn estimate_note_size_grows_for_long_json_replies() {
        assert_eq!(estimate_note_size("Short note"), (280, 140));
        let long_json = r#"Done! Tool output received: {"version":2,"history_entry_id":"board-history:batch-board-18f2d33b63f987b0-2","board_item_ids":["item-note-8faa332d08ab8fee24cd6b0bbcab9f59"],"item_ids":["item-note-8faa332d08ab8fee24cd6b0bbcab9f59"]}"#;
        let (w, h) = estimate_note_size(long_json);
        assert_eq!(w, 360);
        assert!(h >= 160, "expected taller note for long reply, got {h}");
    }
}
