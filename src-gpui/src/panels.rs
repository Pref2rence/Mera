mod agent;
pub use agent::{
    AgentPanel, AgentSurfaceRequest, LocateBoardItems, OpenAgentSettings, PinReplyToCanvas,
};
mod agent_settings;
pub use agent_settings::AgentSettings;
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
pub use settings::{SettingsPanel, SettingsSection};
pub use sidebar::{SidebarEvent, WorkbenchSidebar};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, ClickEvent, Div, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div,
    px,
};

use crate::canvas::BoardCanvasPanel;
use crate::theme::{MeraPalette, RADIUS_XS};

pub(crate) trait WhenBg: Sized {
    fn when_bg(self, cond: bool, color: Hsla) -> Self;
}

impl WhenBg for Stateful<Div> {
    fn when_bg(self, cond: bool, color: Hsla) -> Self {
        if cond { self.bg(color) } else { self }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaFilter {
    All,
    Images,
    Text,
    Other,
}

impl MediaFilter {
    pub(crate) const ALL: [Self; 4] = [Self::All, Self::Images, Self::Text, Self::Other];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Images => "Images",
            Self::Text => "Text",
            Self::Other => "Other",
        }
    }

    pub(crate) fn matches(self, media_type: &str) -> bool {
        match self {
            Self::All => true,
            Self::Images => media_type.starts_with("image/"),
            Self::Text => media_type.starts_with("text/") || media_type == "application/json",
            Self::Other => {
                !media_type.starts_with("image/")
                    && !media_type.starts_with("text/")
                    && media_type != "application/json"
            }
        }
    }
}

pub(crate) fn friendly_media_label(media_type: &str) -> String {
    if let Some(sub) = media_type.strip_prefix("image/") {
        return format!("Image ({})", sub.to_ascii_uppercase());
    }
    if media_type == "text/markdown" {
        return "Markdown".to_owned();
    }
    if media_type == "text/plain" {
        return "Plain Text".to_owned();
    }
    if media_type == "application/json" {
        return "JSON".to_owned();
    }
    if media_type.starts_with("text/") {
        return "Text".to_owned();
    }
    if let Some(sub) = media_type.strip_prefix("video/") {
        return format!("Video ({})", sub.to_ascii_uppercase());
    }
    if let Some(sub) = media_type.strip_prefix("audio/") {
        return format!("Audio ({})", sub.to_ascii_uppercase());
    }
    media_type
        .split('/')
        .next_back()
        .unwrap_or(media_type)
        .to_owned()
}

pub(crate) fn render_pill(label: impl Into<SharedString>, fg: Hsla, bg: Hsla) -> impl IntoElement {
    div()
        .px_2()
        .py(px(2.))
        .rounded(px(9999.))
        .bg(bg)
        .text_xs()
        .font_medium()
        .text_color(fg)
        .child(label.into())
}

pub(crate) fn render_filter_pill(
    id: impl Into<SharedString>,
    label: &'static str,
    count: usize,
    selected: bool,
    palette: &MeraPalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id.into())
        .h(px(28.))
        .px_2p5()
        .rounded(px(9999.))
        .cursor_pointer()
        .border_1()
        .border_color(if selected {
            palette.accent_line
        } else {
            palette.hair
        })
        .when_bg(selected, palette.accent_tint)
        .when(!selected, |el| {
            el.hover(|s| s.bg(palette.hover).text_color(palette.fg))
        })
        .flex()
        .items_center()
        .gap_1p5()
        .text_xs()
        .text_color(if selected {
            palette.accent
        } else {
            palette.fg2
        })
        .when(selected, |el| el.font_medium())
        .on_click(on_click)
        .child(label)
        .child(
            div()
                .text_xs()
                .text_color(if selected {
                    palette.accent
                } else {
                    palette.fg3
                })
                .child(count.to_string()),
        )
}

pub(crate) fn render_status_banner(
    dismiss_id: &'static str,
    msg: String,
    palette: &MeraPalette,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .px_3()
        .py_2()
        .rounded(px(RADIUS_XS))
        .border_1()
        .border_color(palette.hair)
        .bg(palette.tile)
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(div().flex_1().text_xs().text_color(palette.fg2).child(msg))
        .child(
            Button::new(dismiss_id)
                .xsmall()
                .ghost()
                .icon(Icon::new(IconName::X))
                .on_click(on_dismiss),
        )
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
