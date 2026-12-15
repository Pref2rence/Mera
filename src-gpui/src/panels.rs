mod assets;
mod collections;
mod inspector;
mod library;
mod mods;
mod projects;
mod scripts;
mod settings;
mod sidebar;

pub use assets::AssetsPanel;
pub use collections::CollectionsPanel;
pub use inspector::{InspectorEvent, InspectorPanel};
pub use library::LibraryPanel;
pub use mods::ModsPanel;
pub use projects::ProjectsPanel;
pub use scripts::ScriptsPanel;
pub use settings::SettingsPanel;
pub use sidebar::{SidebarEvent, WorkbenchSidebar};

use gpui_kit::assets::IconName;
use gpui_kit::{App, Div, Hsla, Stateful, Styled as _, WeakEntity};

use crate::canvas::BoardCanvasPanel;

pub(crate) trait WhenBg: Sized {
    fn when_bg(self, cond: bool, color: Hsla) -> Self;
}

impl WhenBg for Stateful<Div> {
    fn when_bg(self, cond: bool, color: Hsla) -> Self {
        if cond { self.bg(color) } else { self }
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn media_icon_for_type(media_type: &str) -> IconName {
    if media_type.starts_with("image/") {
        IconName::FileImage
    } else if media_type.starts_with("text/") || media_type == "application/json" {
        IconName::FileText
    } else {
        IconName::FileBox
    }
}

pub(crate) fn canvas_place_coords(canvas: &WeakEntity<BoardCanvasPanel>, cx: &App) -> (i64, i64) {
    canvas
        .upgrade()
        .map(|entity| entity.read(cx).viewport_center_world())
        .unwrap_or((260, 180))
}
