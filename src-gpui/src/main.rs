mod bridge;
mod canvas;
mod panels;
mod state;
mod theme;
mod thumbnails;

use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::component::ThemeMode;
use gpui_kit::component::dock::{DockArea, DockLayout, DockPlacement, DockSkin, panel_handle};
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _, Render,
    Styled as _, TaskExt as _, Window, WindowBounds, WindowOptions, div, px, size,
};

use crate::bridge::HostBridge;
use crate::canvas::BoardCanvasPanel;
use crate::panels::{InspectorPanel, SidebarPanel};
use crate::state::BoardStore;

struct MeraWorkbench {
    dock_area: Entity<DockArea>,
    _dock_skin: Rc<DockSkin>,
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
        let inspector = cx.new(|cx| InspectorPanel::new(store.clone(), window, cx));

        let (dock_area, dock_skin) = DockSkin::dock_area("main-dock", Some(1), window, cx);
        dock_area.update(cx, |area, cx| {
            area.set_center(
                DockLayout::tabs().panel_view(panel_handle(canvas), cx),
                window,
                cx,
            );
            area.set_dock(
                DockPlacement::Left,
                DockLayout::tabs().panel_view(panel_handle(sidebar), cx),
                window,
                cx,
            );
            area.set_dock_size(DockPlacement::Left, px(290.), window, cx);
            area.set_dock(
                DockPlacement::Right,
                DockLayout::tabs().panel_view(panel_handle(inspector), cx),
                window,
                cx,
            );
            area.set_dock_size(DockPlacement::Right, px(310.), window, cx);
        });

        Self {
            dock_area,
            _dock_skin: dock_skin,
        }
    }
}

impl Render for MeraWorkbench {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.dock_area.clone())
    }
}

fn resolve_gpui_dir_override() -> Option<PathBuf> {
    let explicit = std::env::var("MERA_GPUI_DIR").ok()?;
    let trimmed = explicit.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

fn main() {
    let bridge = HostBridge::bootstrap_desktop(resolve_gpui_dir_override())
        .expect("failed to bootstrap HostBridge");
    let bridge_for_exit = std::sync::Arc::clone(&bridge);

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            theme::install_mera_themes(cx, ThemeMode::Light);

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
