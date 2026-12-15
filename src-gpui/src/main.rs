mod bridge;
mod canvas;
mod palette;
mod panels;
mod prefs;
mod state;
mod theme;
mod thumbnails;

use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{
    DockArea, DockLayout, DockPlacement, DockSkin, PanelId, panel_handle,
};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, KeyBinding, MouseButton, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TaskExt as _, Window, WindowBounds,
    WindowOptions, actions, div, px, size,
};

use crate::bridge::HostBridge;
use crate::canvas::BoardCanvasPanel;
use crate::palette::{CommandPaletteOverlay, DockPanelTarget, PaletteAction, PaletteEvent};
use crate::panels::{
    AssetsPanel, CollectionsPanel, InspectorPanel, LibraryPanel, ModsPanel, ProjectsPanel,
    ScriptsPanel, SettingsPanel, SidebarPanel, WhenBg as _,
};
use crate::state::BoardStore;
use crate::theme::{MeraPalette, RADIUS_LG, RADIUS_SM, RADIUS_XS, toggle_theme};

actions!(mera_workbench, [ToggleCommandPalette]);

struct MeraWorkbench {
    focus_handle: FocusHandle,
    dock_area: Entity<DockArea>,
    _dock_skin: Rc<DockSkin>,
    store: Entity<BoardStore>,
    canvas: Entity<BoardCanvasPanel>,
    sidebar: Entity<SidebarPanel>,
    assets: Entity<AssetsPanel>,
    library: Entity<LibraryPanel>,
    collections: Entity<CollectionsPanel>,
    projects: Entity<ProjectsPanel>,
    inspector: Entity<InspectorPanel>,
    mods: Entity<ModsPanel>,
    scripts: Entity<ScriptsPanel>,
    settings: Entity<SettingsPanel>,
    palette_overlay: Entity<CommandPaletteOverlay>,
    project_menu_open: bool,
    _subs: Vec<Subscription>,
}

impl MeraWorkbench {
    fn new(
        bridge: std::sync::Arc<HostBridge>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = cx.new(|cx| BoardStore::new(bridge, cx));
        let canvas = cx.new(|cx| BoardCanvasPanel::new(store.clone(), cx));
        let sidebar = cx.new(|cx| SidebarPanel::new(store.clone(), canvas.downgrade(), window, cx));
        let assets = cx.new(|cx| AssetsPanel::new(store.clone(), canvas.downgrade(), window, cx));
        let library = cx.new(|cx| LibraryPanel::new(store.clone(), canvas.downgrade(), window, cx));
        let collections =
            cx.new(|cx| CollectionsPanel::new(store.clone(), canvas.downgrade(), window, cx));
        let projects = cx.new(|cx| ProjectsPanel::new(store.clone(), window, cx));
        let inspector = cx.new(|cx| InspectorPanel::new(store.clone(), window, cx));
        let mods = cx.new(|cx| ModsPanel::new(store.clone(), window, cx));
        let scripts = cx.new(|cx| ScriptsPanel::new(store.clone(), cx));
        let settings = cx.new(|cx| SettingsPanel::new(store.clone(), cx));
        let palette_overlay = cx.new(|cx| CommandPaletteOverlay::new(store.clone(), window, cx));

        let (dock_area, dock_skin) = DockSkin::dock_area("main-dock", Some(1), window, cx);
        dock_area.update(cx, |area, cx| {
            area.set_center(
                DockLayout::tabs().panel_view(panel_handle(canvas.clone()), cx),
                window,
                cx,
            );
            area.set_dock(
                DockPlacement::Left,
                DockLayout::tabs()
                    .panel_view(panel_handle(sidebar.clone()), cx)
                    .panel_view(panel_handle(assets.clone()), cx)
                    .panel_view(panel_handle(library.clone()), cx)
                    .panel_view(panel_handle(collections.clone()), cx)
                    .panel_view(panel_handle(projects.clone()), cx),
                window,
                cx,
            );
            area.set_dock_size(DockPlacement::Left, px(376.), window, cx);
            area.set_dock(
                DockPlacement::Right,
                DockLayout::tabs()
                    .panel_view(panel_handle(inspector.clone()), cx)
                    .panel_view(panel_handle(mods.clone()), cx)
                    .panel_view(panel_handle(scripts.clone()), cx)
                    .panel_view(panel_handle(settings.clone()), cx),
                window,
                cx,
            );
            area.set_dock_size(DockPlacement::Right, px(320.), window, cx);
        });

        let store_sub = cx.observe(&store, |_, _, cx| cx.notify());
        let palette_sub = cx.subscribe_in(
            &palette_overlay,
            window,
            |this, _, event: &PaletteEvent, window, cx| match event {
                PaletteEvent::Execute(action) => this.execute_palette_action(action, window, cx),
                PaletteEvent::Closed => {
                    let focus = this.canvas.read(cx).focus_handle(cx);
                    window.focus(&focus, cx);
                }
            },
        );

        Self {
            focus_handle: cx.focus_handle(),
            dock_area,
            _dock_skin: dock_skin,
            store,
            canvas,
            sidebar,
            assets,
            library,
            collections,
            projects,
            inspector,
            mods,
            scripts,
            settings,
            palette_overlay,
            project_menu_open: false,
            _subs: vec![store_sub, palette_sub],
        }
    }

    fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.project_menu_open = false;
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

    fn focus_dock_panel(
        &mut self,
        target: DockPanelTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (placement, panel_id, focus) = match target {
            DockPanelTarget::Canvas => (
                DockPlacement::Center,
                PanelId::from(self.canvas.entity_id()),
                self.canvas.read(cx).focus_handle(cx),
            ),
            DockPanelTarget::Items => (
                DockPlacement::Left,
                PanelId::from(self.sidebar.entity_id()),
                self.sidebar.read(cx).focus_handle(cx),
            ),
            DockPanelTarget::Assets => (
                DockPlacement::Left,
                PanelId::from(self.assets.entity_id()),
                self.assets.read(cx).focus_handle(cx),
            ),
            DockPanelTarget::Library => (
                DockPlacement::Left,
                PanelId::from(self.library.entity_id()),
                self.library.read(cx).focus_handle(cx),
            ),
            DockPanelTarget::Collections => (
                DockPlacement::Left,
                PanelId::from(self.collections.entity_id()),
                self.collections.read(cx).focus_handle(cx),
            ),
            DockPanelTarget::Projects => (
                DockPlacement::Left,
                PanelId::from(self.projects.entity_id()),
                self.projects.read(cx).focus_handle(cx),
            ),
            DockPanelTarget::Inspector => (
                DockPlacement::Right,
                PanelId::from(self.inspector.entity_id()),
                self.inspector.read(cx).focus_handle(cx),
            ),
            DockPanelTarget::Mods => (
                DockPlacement::Right,
                PanelId::from(self.mods.entity_id()),
                self.mods.read(cx).focus_handle(cx),
            ),
            DockPanelTarget::Scripts => (
                DockPlacement::Right,
                PanelId::from(self.scripts.entity_id()),
                self.scripts.read(cx).focus_handle(cx),
            ),
            DockPanelTarget::Settings => (
                DockPlacement::Right,
                PanelId::from(self.settings.entity_id()),
                self.settings.read(cx).focus_handle(cx),
            ),
        };

        self.dock_area.update(cx, |area, cx| {
            if placement != DockPlacement::Center && !area.is_dock_open(placement) {
                area.toggle_dock(placement, window, cx);
            }
            area.select_panel(panel_id, window, cx);
        });
        window.focus(&focus, cx);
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
                self.focus_dock_panel(DockPanelTarget::Projects, window, cx);
            }
            PaletteAction::FocusPanel(target) => {
                self.focus_dock_panel(*target, window, cx);
            }
            PaletteAction::AddQuickNote => {
                let (cx_w, cy_w) = self.canvas.read(cx).viewport_center_world();
                let count = self.store.read(cx).items().len() + 1;
                self.store.update(cx, |store, cx| {
                    store.add_note(cx_w - 140, cy_w - 70, format!("Note #{count}"), cx);
                });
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

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode.is_dark();
        let palette = MeraPalette::for_theme(cx.theme());

        let (active_id, active_name, project_count, mcp_addr) = {
            let store_ref = self.store.read(cx);
            let active_id = store_ref.active_project_id().as_str().to_owned();
            let active_name = store_ref
                .active_project()
                .map(|p| p.name.clone())
                .unwrap_or_else(|| active_id.clone());
            let count = store_ref.projects().len();
            let mcp_addr = store_ref.bridge().mcp_local_addr();
            (active_id, active_name, count, mcp_addr)
        };

        div()
            .h(px(40.))
            .w_full()
            .px_3()
            .bg(palette.app)
            .border_b_1()
            .border_color(palette.hair_strong)
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(palette.fg2)
                            .child("Mera"),
                    )
                    .child(
                        Button::new("header-project-switcher")
                            .small()
                            .secondary()
                            .icon(Icon::new(IconName::FolderOpen))
                            .label(format!("{active_name} ({project_count})"))
                            .tooltip(format!("Active project: {active_id} — click to switch"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.project_menu_open = !this.project_menu_open;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                Button::new("header-command-palette")
                    .small()
                    .ghost()
                    .icon(Icon::new(IconName::Command))
                    .label("Command Palette…  Cmd/Ctrl+K")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_palette(window, cx);
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .px_2()
                            .py(px(3.))
                            .rounded(px(RADIUS_XS))
                            .bg(palette.tile)
                            .text_xs()
                            .text_color(if mcp_addr.is_some() {
                                palette.ok
                            } else {
                                palette.fg3
                            })
                            .child(match mcp_addr {
                                Some(addr) => format!("MCP :{}", addr.port()),
                                None => "MCP off".to_owned(),
                            }),
                    )
                    .child(
                        Button::new("header-theme-btn")
                            .small()
                            .ghost()
                            .icon(Icon::new(if is_dark {
                                IconName::Sun
                            } else {
                                IconName::Moon
                            }))
                            .tooltip("Toggle Light / Dark theme")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let next = toggle_theme(Some(window), cx);
                                this.store
                                    .update(cx, |store, cx| store.persist_theme_mode(next, cx));
                            })),
                    )
                    .child(
                        Button::new("header-settings-btn")
                            .small()
                            .ghost()
                            .icon(Icon::new(IconName::Settings))
                            .tooltip("Open Settings & Storage")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.focus_dock_panel(DockPanelTarget::Settings, window, cx);
                            })),
                    ),
            )
    }

    fn render_project_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.project_menu_open {
            return div().into_any_element();
        }
        let palette = MeraPalette::for_theme(cx.theme());
        let store_ref = self.store.read(cx);
        let active_id = store_ref.active_project_id().as_str().to_owned();
        let projects = store_ref.projects().to_vec();

        div()
            .id("project-switcher-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.project_menu_open = false;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("project-switcher-popover")
                    .absolute()
                    .top(px(42.))
                    .left(px(56.))
                    .w(px(280.))
                    .p_2()
                    .rounded(px(RADIUS_LG))
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.hair_strong)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .text_color(palette.fg)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .font_semibold()
                            .text_color(palette.fg2)
                            .child("Switch Project"),
                    )
                    .children(projects.into_iter().map(|proj| {
                        let is_active = proj.id == active_id;
                        let pid = proj.id.clone();
                        div()
                            .id(SharedString::from(format!("hdr-proj-{}", proj.id)))
                            .px_2()
                            .py_1p5()
                            .rounded(px(RADIUS_SM))
                            .when_bg(is_active, palette.accent_tint)
                            .hover(|s| s.bg(palette.hover))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.project_menu_open = false;
                                if !is_active {
                                    let id = pid.clone();
                                    this.store
                                        .update(cx, |store, cx| store.switch_project(id, cx));
                                }
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div().truncate().text_xs().font_medium().child(proj.name),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .text_color(palette.fg3)
                                            .child(proj.id),
                                    ),
                            )
                            .when(is_active, |el| {
                                el.child(
                                    div()
                                        .text_color(palette.accent)
                                        .child(Icon::new(IconName::Check).size(px(13.))),
                                )
                            })
                    }))
                    .child(div().h(px(1.)).my_1().bg(palette.hair_strong))
                    .child(
                        Button::new("hdr-manage-projects")
                            .small()
                            .ghost()
                            .icon(Icon::new(IconName::FolderPlus))
                            .label("Manage / New Project…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.project_menu_open = false;
                                this.focus_dock_panel(DockPanelTarget::Projects, window, cx);
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }
}

impl Render for MeraWorkbench {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("mera-workbench-root")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &ToggleCommandPalette, window, cx| {
                this.toggle_palette(window, cx);
            }))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(self.render_header(cx))
            .child(div().flex_1().min_h_0().child(self.dock_area.clone()))
            .child(self.render_project_menu(cx))
            .child(self.palette_overlay.clone())
    }
}

fn resolve_gpui_dir_override() -> Option<PathBuf> {
    let explicit = std::env::var("MERA_GPUI_DIR").ok()?;
    let trimmed = explicit.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

#[cfg(target_os = "macos")]
const COMMAND_PALETTE_KEYSTROKE: &str = "cmd-k";
#[cfg(not(target_os = "macos"))]
const COMMAND_PALETTE_KEYSTROKE: &str = "ctrl-k";

fn main() {
    let bridge = HostBridge::bootstrap_desktop(resolve_gpui_dir_override())
        .expect("failed to bootstrap HostBridge");
    let saved_theme_mode = prefs::load_theme_preference(bridge.app_data_dir());
    let bridge_for_exit = std::sync::Arc::clone(&bridge);

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            cx.bind_keys([KeyBinding::new(
                COMMAND_PALETTE_KEYSTROKE,
                ToggleCommandPalette,
                None,
            )]);
            theme::install_mera_themes(cx, saved_theme_mode);

            let bounds = Bounds::centered(None, size(px(1400.), px(900.)), cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| MeraWorkbench::new(bridge.clone(), window, cx)),
            )
            .detach_and_log_err(cx);
        });

    bridge_for_exit.shutdown();
}
