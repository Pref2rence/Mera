use std::rc::Rc;

use gpui_kit::component::{Theme, ThemeConfig, ThemeConfigColors, ThemeMode};
use gpui_kit::{App, Hsla, Rgba, SharedString, Window};

pub const RADIUS_XS: f32 = 6.0;
pub const RADIUS_SM: f32 = 8.0;
pub const RADIUS_MD: f32 = 10.0;
pub const RADIUS_LG: f32 = 12.0;
pub const RADIUS_SHELL: f32 = 14.0;
pub const RADIUS_SHELL_INNER: f32 = RADIUS_SHELL - 1.0;
pub const RADIUS_XL: f32 = 16.0;
pub const RADIUS_FULL: f32 = 9999.0;

pub const SIDEBAR_WIDTH: f32 = 264.0;
pub const INSPECTOR_WIDTH: f32 = 364.0;
pub const TOPBAR_HEIGHT: f32 = 48.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellRoute {
    Canvas,
    Library,
    Assets,
    Collections,
    Mods,
    Scripts,
    Projects,
    History,
}

impl ShellRoute {
    pub fn label(self) -> &'static str {
        match self {
            Self::Canvas => "Canvas",
            Self::Library => "Project Assets",
            Self::Assets => "Global Library",
            Self::Collections => "Collections",
            Self::Mods => "Mods",
            Self::Scripts => "Scripts",
            Self::Projects => "Workspaces",
            Self::History => "File History",
        }
    }

    pub fn is_global(self) -> bool {
        matches!(self, Self::Assets | Self::Mods)
    }
}

pub const FONT_SIZE_UI: f32 = 13.0;
pub const FONT_SIZE_CAPTION: f32 = 12.0;
pub const FONT_SIZE_BODY_SM: f32 = 14.0;
pub const FONT_SIZE_DISPLAY_SM: f32 = 20.0;
pub const FONT_SIZE_HEADLINE_LG: f32 = 24.0;
pub const FONT_SIZE_MONO: f32 = 12.0;

pub const CANVAS_GRID_SPACING: f32 = 20.0;

/// Mera's semantic workbench color tokens for custom canvas and card surfaces.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct MeraPalette {
    pub app: Hsla,
    pub surface: Hsla,
    pub ground: Hsla,
    pub note: Hsla,
    pub tile: Hsla,
    pub grid: Hsla,
    pub hair: Hsla,
    pub hair_strong: Hsla,
    pub hair_soft: Hsla,
    pub hover: Hsla,
    pub press: Hsla,
    pub active: Hsla,
    pub fg: Hsla,
    pub fg2: Hsla,
    pub fg3: Hsla,
    pub fg4: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_tint: Hsla,
    pub accent_line: Hsla,
    pub on_accent: Hsla,
    pub info: Hsla,
    pub ok: Hsla,
    pub err: Hsla,
    pub warn: Hsla,
    pub scrim: Hsla,
    pub agent: Hsla,
    pub agent_soft: Hsla,
    pub agent_line: Hsla,
    pub agent_ink: Hsla,
}

impl MeraPalette {
    pub fn for_theme(theme: &Theme) -> Self {
        if theme.mode.is_dark() {
            Self::dark()
        } else {
            Self::light()
        }
    }

    pub fn light() -> Self {
        Self {
            app: hex(0xf2f1f1ff),
            surface: hex(0xffffffff),
            ground: hex(0xf8f8f7ff),
            note: hex(0xfffcf2ff),
            tile: hex(0xefeeedff),
            grid: hex(0x15151516),
            hair: hex(0x15151513),
            hair_strong: hex(0x1515151f),
            hair_soft: hex(0x1515150a),
            hover: hex(0x1515150c),
            press: hex(0x15151512),
            active: hex(0xe1e0e0ff),
            fg: hex(0x151515ff),
            fg2: hex(0x646362ff),
            fg3: hex(0x838280ff),
            fg4: hex(0xaaa9a8ff),
            accent: hex(0x4b6f5bff),
            accent_hover: hex(0x3f604dff),
            accent_tint: hex(0xe7ebe9ff),
            accent_line: hex(0x4b6f5b52),
            on_accent: hex(0xffffffff),
            info: hex(0x408ef8ff),
            ok: hex(0x3c8a5cff),
            err: hex(0xe5534bff),
            warn: hex(0xd9822bff),
            scrim: hex(0x00000066),
            agent: hex(0x8a5d06ff),
            agent_soft: hex(0xfbf5e7ff),
            agent_line: hex(0xb07a1061),
            agent_ink: hex(0xffffffff),
        }
    }

    pub fn dark() -> Self {
        Self {
            app: hex(0x191818ff),
            surface: hex(0x1e1d1dff),
            ground: hex(0x151414ff),
            note: hex(0x25221cff),
            tile: hex(0x2a2929ff),
            grid: hex(0xffffff0e),
            hair: hex(0xffffff13),
            hair_strong: hex(0xffffff1f),
            hair_soft: hex(0xffffff09),
            hover: hex(0xffffff0d),
            press: hex(0xffffff14),
            active: hex(0x2d2c2cff),
            fg: hex(0xedeceaff),
            fg2: hex(0xa9a8a5ff),
            fg3: hex(0x8b8a87ff),
            fg4: hex(0x6c6b69ff),
            accent: hex(0x93c2a6ff),
            accent_hover: hex(0xa7d0b8ff),
            accent_tint: hex(0x22302aff),
            accent_line: hex(0x93c2a652),
            on_accent: hex(0x0f1712ff),
            info: hex(0x5b9dffff),
            ok: hex(0x6cc08eff),
            err: hex(0xef6b73ff),
            warn: hex(0xf0904aff),
            scrim: hex(0x00000085),
            agent: hex(0xe9b949ff),
            agent_soft: hex(0xe9b94917),
            agent_line: hex(0xe9b9496b),
            agent_ink: hex(0x1a1406ff),
        }
    }
}

fn hex(rgba_hex: u32) -> Hsla {
    Rgba {
        r: ((rgba_hex >> 24) & 0xff) as f32 / 255.0,
        g: ((rgba_hex >> 16) & 0xff) as f32 / 255.0,
        b: ((rgba_hex >> 8) & 0xff) as f32 / 255.0,
        a: (rgba_hex & 0xff) as f32 / 255.0,
    }
    .into()
}

fn color_opt(value: &'static str) -> Option<SharedString> {
    Some(SharedString::from(value))
}

fn mera_theme_colors(mode: ThemeMode) -> ThemeConfigColors {
    let mut c = ThemeConfigColors::default();
    if mode.is_dark() {
        c.background = color_opt("#1e1d1d");
        c.foreground = color_opt("#edecea");
        c.border = color_opt("#ffffff13");
        c.input = color_opt("#ffffff13");
        c.caret = color_opt("#93c2a6");
        c.ring = color_opt("#93c2a6");
        c.selection = color_opt("#93c2a647");

        c.popover = color_opt("#1e1d1d");
        c.popover_foreground = color_opt("#edecea");
        c.muted = color_opt("#2a2929");
        c.muted_foreground = color_opt("#a9a8a5");

        c.primary = color_opt("#93c2a6");
        c.primary_hover = color_opt("#a7d0b8");
        c.primary_active = color_opt("#7fb495");
        c.primary_foreground = color_opt("#0f1712");

        c.secondary = color_opt("#2a2929");
        c.secondary_hover = color_opt("#333232");
        c.secondary_active = color_opt("#2d2c2c");
        c.secondary_foreground = color_opt("#edecea");

        c.accent = color_opt("#22302a");
        c.accent_foreground = color_opt("#edecea");

        c.danger = color_opt("#ef6b73");
        c.danger_foreground = color_opt("#1a090b");
        c.success = color_opt("#6cc08e");
        c.success_foreground = color_opt("#0f1712");
        c.warning = color_opt("#f0904a");
        c.warning_foreground = color_opt("#1a1006");
        c.info = color_opt("#5b9dff");
        c.info_foreground = color_opt("#091321");

        c.list = color_opt("#1e1d1d");
        c.list_active = color_opt("#93c2a62e");
        c.list_active_border = color_opt("#93c2a652");
        c.list_even = color_opt("#1e1d1d");
        c.list_head = color_opt("#191818");
        c.list_hover = color_opt("#ffffff0d");
        c.list_highlight_foreground = color_opt("#93c2a6");

        c.sidebar = color_opt("#191818");
        c.sidebar_border = color_opt("#ffffff13");
        c.sidebar_foreground = color_opt("#edecea");
        c.sidebar_accent = color_opt("#2a2929");
        c.sidebar_accent_foreground = color_opt("#edecea");
        c.sidebar_primary = color_opt("#93c2a6");
        c.sidebar_primary_foreground = color_opt("#0f1712");

        c.tab = color_opt("#00000000");
        c.tab_active = color_opt("#1e1d1d");
        c.tab_active_foreground = color_opt("#edecea");
        c.tab_bar = color_opt("#151414");
        c.tab_bar_segmented = color_opt("#2a2929");
        c.tab_foreground = color_opt("#a9a8a5");

        c.title_bar = color_opt("#191818");
        c.title_bar_border = color_opt("#ffffff13");
        c.status_bar = color_opt("#191818");
        c.status_bar_border = color_opt("#ffffff13");
        c.window_border = color_opt("#ffffff1f");
        c.overlay = color_opt("#00000085");

        c.group_box = color_opt("#1e1d1d");
        c.group_box_foreground = color_opt("#edecea");
        c.drag_border = color_opt("#93c2a6");
        c.drop_target = color_opt("#93c2a633");
        c.scrollbar = color_opt("#19181800");
        c.scrollbar_thumb = color_opt("#6c6b69d0");
        c.scrollbar_thumb_hover = color_opt("#8b8a87");
        c.switch = color_opt("#3a3939");
        c.switch_thumb = color_opt("#edecea");
    } else {
        c.background = color_opt("#ffffff");
        c.foreground = color_opt("#151515");
        c.border = color_opt("#15151513");
        c.input = color_opt("#15151513");
        c.caret = color_opt("#4b6f5b");
        c.ring = color_opt("#4b6f5b");
        c.selection = color_opt("#4b6f5b42");

        c.popover = color_opt("#ffffff");
        c.popover_foreground = color_opt("#151515");
        c.muted = color_opt("#efeeed");
        c.muted_foreground = color_opt("#646362");

        c.primary = color_opt("#4b6f5b");
        c.primary_hover = color_opt("#3f604d");
        c.primary_active = color_opt("#345140");
        c.primary_foreground = color_opt("#ffffff");

        c.secondary = color_opt("#efeeed");
        c.secondary_hover = color_opt("#e5e4e2");
        c.secondary_active = color_opt("#e1e0e0");
        c.secondary_foreground = color_opt("#151515");

        c.accent = color_opt("#e7ebe9");
        c.accent_foreground = color_opt("#151515");

        c.danger = color_opt("#e5534b");
        c.danger_foreground = color_opt("#ffffff");
        c.success = color_opt("#3c8a5c");
        c.success_foreground = color_opt("#ffffff");
        c.warning = color_opt("#d9822b");
        c.warning_foreground = color_opt("#ffffff");
        c.info = color_opt("#408ef8");
        c.info_foreground = color_opt("#ffffff");

        c.list = color_opt("#ffffff");
        c.list_active = color_opt("#4b6f5b26");
        c.list_active_border = color_opt("#4b6f5b52");
        c.list_even = color_opt("#f8f8f7");
        c.list_head = color_opt("#f2f1f1");
        c.list_hover = color_opt("#1515150c");
        c.list_highlight_foreground = color_opt("#4b6f5b");

        c.sidebar = color_opt("#f2f1f1");
        c.sidebar_border = color_opt("#15151513");
        c.sidebar_foreground = color_opt("#151515");
        c.sidebar_accent = color_opt("#e1e0e0");
        c.sidebar_accent_foreground = color_opt("#151515");
        c.sidebar_primary = color_opt("#4b6f5b");
        c.sidebar_primary_foreground = color_opt("#ffffff");

        c.tab = color_opt("#00000000");
        c.tab_active = color_opt("#ffffff");
        c.tab_active_foreground = color_opt("#151515");
        c.tab_bar = color_opt("#f2f1f1");
        c.tab_bar_segmented = color_opt("#efeeed");
        c.tab_foreground = color_opt("#646362");

        c.title_bar = color_opt("#f2f1f1");
        c.title_bar_border = color_opt("#15151513");
        c.status_bar = color_opt("#f2f1f1");
        c.status_bar_border = color_opt("#15151513");
        c.window_border = color_opt("#1515151f");
        c.overlay = color_opt("#00000066");

        c.group_box = color_opt("#ffffff");
        c.group_box_foreground = color_opt("#151515");
        c.drag_border = color_opt("#4b6f5b");
        c.drop_target = color_opt("#4b6f5b2e");
        c.scrollbar = color_opt("#f2f1f100");
        c.scrollbar_thumb = color_opt("#aaa9a8d0");
        c.scrollbar_thumb_hover = color_opt("#838280");
        c.switch = color_opt("#d2d1cf");
        c.switch_thumb = color_opt("#ffffff");
    }
    c
}

/// Build Mera's `ThemeConfig` for the given mode.
pub fn mera_theme_config(mode: ThemeMode) -> ThemeConfig {
    let mut cfg = ThemeConfig::default();
    cfg.is_default = true;
    cfg.name = if mode.is_dark() {
        "Mera Dark".into()
    } else {
        "Mera Light".into()
    };
    cfg.mode = mode;
    cfg.font_size = Some(FONT_SIZE_UI);
    cfg.mono_font_size = Some(FONT_SIZE_MONO);
    cfg.radius = Some(RADIUS_SM as usize);
    cfg.radius_lg = Some(RADIUS_LG as usize);
    cfg.shadow = Some(true);
    cfg.colors = mera_theme_colors(mode);
    cfg
}

/// Install Mera's custom light and dark themes onto `gpui-kit` and activate `mode`.
pub fn install_mera_themes(cx: &mut App, mode: ThemeMode) {
    let light = Rc::new(mera_theme_config(ThemeMode::Light));
    let dark = Rc::new(mera_theme_config(ThemeMode::Dark));
    Theme::update(cx, |theme| {
        theme.light_theme = light;
        theme.dark_theme = dark;
    });
    Theme::change(mode, None, cx);
}

/// Toggle between Mera's light and dark themes, returning the newly active mode.
pub fn toggle_theme(window: Option<&mut Window>, cx: &mut App) -> ThemeMode {
    let next = if cx.theme().mode.is_dark() {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    };
    set_theme_mode(next, window, cx);
    next
}

/// Apply the specified theme mode to `gpui-kit`.
pub fn set_theme_mode(mode: ThemeMode, window: Option<&mut Window>, cx: &mut App) {
    Theme::change(mode, window, cx);
}

trait AppThemeExt {
    fn theme(&self) -> &Theme;
}

impl AppThemeExt for App {
    fn theme(&self) -> &Theme {
        Theme::global(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::try_parse_color;

    #[test]
    fn mera_theme_configs_parse_all_colors_and_apply_to_theme() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let cfg = mera_theme_config(mode);
            let colors = &cfg.colors;
            let entries = [
                colors.background.as_ref(),
                colors.foreground.as_ref(),
                colors.border.as_ref(),
                colors.popover.as_ref(),
                colors.muted.as_ref(),
                colors.primary.as_ref(),
                colors.accent.as_ref(),
                colors.danger.as_ref(),
                colors.success.as_ref(),
                colors.warning.as_ref(),
                colors.info.as_ref(),
                colors.tab_bar.as_ref(),
                colors.sidebar.as_ref(),
            ];
            for raw in entries {
                let raw = raw.expect("color token must be populated");
                assert!(
                    try_parse_color(raw.as_ref()).is_ok(),
                    "invalid hex color `{raw}` in {mode:?}"
                );
            }

            let mut theme = Theme::default();
            theme.apply_config(&Rc::new(cfg));
            assert_eq!(theme.mode, mode);
            assert_eq!(theme.font_size, gpui_kit::px(FONT_SIZE_UI));
            assert_eq!(theme.radius, gpui_kit::px(RADIUS_SM));
            assert_eq!(theme.radius_lg, gpui_kit::px(RADIUS_LG));

            let expected_primary = if mode.is_dark() {
                hex(0x93c2a6ff)
            } else {
                hex(0x4b6f5bff)
            };
            assert_eq!(theme.primary, expected_primary);

            let palette = MeraPalette::for_theme(&theme);
            assert_eq!(palette.accent, expected_primary);
        }
    }
}
