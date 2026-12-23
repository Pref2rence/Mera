mod agent;
pub use agent::{
    AgentPanel, AgentSurfaceRequest, LocateBoardItems, OpenAgentSettings,
    OpenProjectFolderSettings, PinReplyToCanvas,
};
mod agent_settings;
pub use agent_settings::{AgentSettings, AgentView};
mod assets;
mod collections;
mod history;
mod inspector;
mod library;
mod mods;
mod projects;
mod scripts;
mod settings;
mod sidebar;

pub use assets::AssetsPanel;
pub use collections::CollectionsPanel;
pub use history::HistoryPanel;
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
use crate::theme::{
    FONT_SIZE_CAPTION, FONT_SIZE_HEADLINE_LG, FONT_SIZE_UI, MeraPalette, RADIUS_FULL, RADIUS_LG,
    RADIUS_SM, RADIUS_XS,
};
use gpui_kit::AnyElement;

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
        .rounded(px(RADIUS_FULL))
        .bg(bg)
        .text_xs()
        .font_medium()
        .text_color(fg)
        .child(label.into())
}

/// Editorial page header matching Settings: 24px semibold title, optional badge,
/// muted 13px subtitle, and right-aligned action controls.
pub(crate) fn render_page_header(
    title: &'static str,
    badge: Option<AnyElement>,
    subtitle: &'static str,
    trailing: AnyElement,
    palette: &MeraPalette,
) -> impl IntoElement {
    div()
        .flex()
        .items_start()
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
                        .items_center()
                        .gap_2p5()
                        .child(
                            div()
                                .text_size(px(FONT_SIZE_HEADLINE_LG))
                                .font_semibold()
                                .text_color(palette.fg)
                                .child(title),
                        )
                        .when_some(badge, |row, el| row.child(el)),
                )
                .child(
                    div()
                        .text_size(px(FONT_SIZE_UI))
                        .text_color(palette.fg2)
                        .child(subtitle),
                ),
        )
        .child(div().flex_shrink_0().pt_1().child(trailing))
}

/// Consistent bordered pill button for page-level refresh actions.
pub(crate) fn render_refresh_pill(
    id: &'static str,
    tooltip: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    Button::new(id)
        .small()
        .secondary()
        .rounded(px(RADIUS_FULL))
        .icon(Icon::new(IconName::RefreshCw))
        .label("Refresh")
        .tooltip(tooltip)
        .on_click(on_click)
}

/// Bordered white surface card for centered empty states on editorial pages.
pub(crate) fn render_empty_card(
    icon: IconName,
    title: &'static str,
    description: &'static str,
    palette: &MeraPalette,
) -> impl IntoElement {
    div()
        .w_full()
        .px_6()
        .py_8()
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(palette.hair)
        .bg(palette.surface)
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .child(
            div()
                .w(px(40.))
                .h(px(40.))
                .rounded(px(RADIUS_LG))
                .bg(palette.tile)
                .flex()
                .items_center()
                .justify_center()
                .text_color(palette.fg3)
                .child(Icon::new(icon).size(px(18.))),
        )
        .child(
            div()
                .text_size(px(FONT_SIZE_UI))
                .font_medium()
                .text_color(palette.fg)
                .child(title),
        )
        .child(
            div()
                .text_size(px(FONT_SIZE_CAPTION))
                .text_color(palette.fg3)
                .child(description),
        )
}

/// Quiet hairline-bordered input wrapper matching Settings text fields.
pub(crate) fn styled_input_box(palette: &MeraPalette, input: impl IntoElement) -> impl IntoElement {
    div()
        .w_full()
        .h(px(34.))
        .px_2p5()
        .rounded(px(RADIUS_SM))
        .border_1()
        .border_color(palette.hair_strong)
        .bg(palette.ground)
        .flex()
        .items_center()
        .child(div().flex_1().min_w_0().child(input))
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

/// Wrap a long storage-budget warning above a separate button row so narrow
/// panels keep both actions visible and clickable.
pub(crate) fn render_storage_confirm_banner(
    cancel_id: &'static str,
    continue_id: &'static str,
    continue_label: &'static str,
    warning: String,
    palette: &MeraPalette,
    on_cancel: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_continue: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .p_3()
        .rounded(px(RADIUS_SM))
        .border_1()
        .border_color(palette.warn.opacity(0.5))
        .bg(palette.warn.opacity(0.08))
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_xs()
                .text_color(palette.fg)
                .child(warning),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_end()
                .gap_2()
                .child(
                    Button::new(cancel_id)
                        .small()
                        .ghost()
                        .label("Cancel")
                        .on_click(on_cancel),
                )
                .child(
                    Button::new(continue_id)
                        .small()
                        .danger()
                        .label(continue_label)
                        .on_click(on_continue),
                ),
        )
}

pub(crate) fn render_status_banner(
    dismiss_id: &'static str,
    msg: String,
    palette: &MeraPalette,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .px_3()
        .py_2()
        .rounded(px(RADIUS_XS))
        .border_1()
        .border_color(palette.hair)
        .bg(palette.tile)
        .flex()
        .items_start()
        .justify_between()
        .gap_2()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(palette.fg2)
                .child(msg),
        )
        .child(
            div().flex_shrink_0().child(
                Button::new(dismiss_id)
                    .xsmall()
                    .ghost()
                    .icon(Icon::new(IconName::X))
                    .on_click(on_dismiss),
            ),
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

pub(crate) fn canvas_place_coords(
    canvas: &WeakEntity<BoardCanvasPanel>,
    size: (i64, i64),
    cx: &App,
) -> (i64, i64) {
    canvas
        .upgrade()
        .map(|entity| entity.read(cx).media_center(size, cx))
        .unwrap_or((260, 180))
}
