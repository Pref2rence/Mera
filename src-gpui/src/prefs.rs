use std::path::{Path, PathBuf};

use gpui_kit::component::ThemeMode;
use serde::{Deserialize, Serialize};

const PREFS_FILENAME: &str = "gpui-preferences.json";
pub const DEFAULT_AGENT_DOCK_WIDTH: u16 = 400;
pub const MIN_AGENT_DOCK_WIDTH: u16 = 380;
pub const MAX_AGENT_DOCK_WIDTH: u16 = 480;
pub const DEFAULT_AGENT_CARD_WIDTH: f32 = 380.0;
pub const DEFAULT_AGENT_CARD_HEIGHT: f32 = 460.0;
pub const MIN_AGENT_CARD_WIDTH: f32 = 320.0;
pub const MAX_AGENT_CARD_WIDTH: f32 = 640.0;
pub const MIN_AGENT_CARD_HEIGHT: f32 = 300.0;
pub const MAX_AGENT_CARD_HEIGHT: f32 = 760.0;

/// Persisted user preferences for the GPUI desktop shell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GpuiUserPreferences {
    pub theme_mode: PersistedThemeMode,
    pub agent_surface: PersistedAgentSurface,
    pub agent_dock_width: u16,
    pub legacy_notice_dismissed: bool,
}

impl Default for GpuiUserPreferences {
    fn default() -> Self {
        Self {
            theme_mode: PersistedThemeMode::Light,
            agent_surface: PersistedAgentSurface::Dock,
            agent_dock_width: DEFAULT_AGENT_DOCK_WIDTH,
            legacy_notice_dismissed: false,
        }
    }
}

/// Serializable Agent Panel surface mode preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PersistedAgentSurface {
    #[default]
    Dock,
    Focus,
    Card,
    Collapsed,
}

pub fn clamp_agent_dock_width(width: f32) -> f32 {
    if !width.is_finite() {
        return DEFAULT_AGENT_DOCK_WIDTH as f32;
    }
    width.clamp(MIN_AGENT_DOCK_WIDTH as f32, MAX_AGENT_DOCK_WIDTH as f32)
}

/// Serializable light/dark theme preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PersistedThemeMode {
    Light,
    Dark,
}

impl From<ThemeMode> for PersistedThemeMode {
    fn from(mode: ThemeMode) -> Self {
        if mode.is_dark() {
            Self::Dark
        } else {
            Self::Light
        }
    }
}

impl From<PersistedThemeMode> for ThemeMode {
    fn from(mode: PersistedThemeMode) -> Self {
        match mode {
            PersistedThemeMode::Light => Self::Light,
            PersistedThemeMode::Dark => Self::Dark,
        }
    }
}

pub fn preferences_path(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join(PREFS_FILENAME)
}

pub fn load_preferences(app_data_dir: &Path) -> GpuiUserPreferences {
    let path = preferences_path(app_data_dir);
    let Ok(bytes) = std::fs::read(&path) else {
        return GpuiUserPreferences::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn save_preferences(app_data_dir: &Path, prefs: &GpuiUserPreferences) -> std::io::Result<()> {
    std::fs::create_dir_all(app_data_dir)?;
    let path = preferences_path(app_data_dir);
    let tmp_path = app_data_dir.join(format!("{PREFS_FILENAME}.tmp"));
    let json = serde_json::to_vec_pretty(prefs).map_err(std::io::Error::other)?;
    std::fs::write(&tmp_path, json)?;
    std::fs::rename(&tmp_path, &path)?;
    Ok(())
}

pub fn load_theme_preference(app_data_dir: &Path) -> ThemeMode {
    load_preferences(app_data_dir).theme_mode.into()
}

pub fn save_theme_preference(app_data_dir: &Path, mode: ThemeMode) -> std::io::Result<()> {
    let mut prefs = load_preferences(app_data_dir);
    prefs.theme_mode = mode.into();
    save_preferences(app_data_dir, &prefs)
}

pub fn save_agent_surface_preference(
    app_data_dir: &Path,
    surface: PersistedAgentSurface,
) -> std::io::Result<()> {
    let mut prefs = load_preferences(app_data_dir);
    prefs.agent_surface = surface;
    save_preferences(app_data_dir, &prefs)
}

pub fn save_agent_dock_width_preference(app_data_dir: &Path, width: f32) -> std::io::Result<()> {
    let mut prefs = load_preferences(app_data_dir);
    prefs.agent_dock_width = clamp_agent_dock_width(width).round() as u16;
    save_preferences(app_data_dir, &prefs)
}

pub fn save_legacy_notice_dismissed(app_data_dir: &Path, dismissed: bool) -> std::io::Result<()> {
    let mut prefs = load_preferences(app_data_dir);
    prefs.legacy_notice_dismissed = dismissed;
    save_preferences(app_data_dir, &prefs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_preference_roundtrip_and_fallback() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("app-data");

        // Missing file defaults to Light.
        assert_eq!(load_theme_preference(&dir), ThemeMode::Light);

        // Save Dark and reload.
        save_theme_preference(&dir, ThemeMode::Dark).expect("save dark");
        assert!(preferences_path(&dir).is_file());
        assert_eq!(load_theme_preference(&dir), ThemeMode::Dark);

        // Save Light and reload.
        save_theme_preference(&dir, ThemeMode::Light).expect("save light");
        assert_eq!(load_theme_preference(&dir), ThemeMode::Light);

        // Corrupt JSON gracefully falls back to Light.
        std::fs::write(preferences_path(&dir), b"{not valid json").expect("write corrupt");
        assert_eq!(load_theme_preference(&dir), ThemeMode::Light);
    }

    #[test]
    fn agent_surface_and_dock_width_roundtrip_and_legacy_defaults() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("app-data");

        // Legacy prefs without agent fields default to Dock and 400px.
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(preferences_path(&dir), br#"{"theme_mode":"dark"}"#).expect("write legacy");
        let loaded = load_preferences(&dir);
        assert_eq!(loaded.theme_mode, PersistedThemeMode::Dark);
        assert_eq!(loaded.agent_surface, PersistedAgentSurface::Dock);
        assert_eq!(loaded.agent_dock_width, DEFAULT_AGENT_DOCK_WIDTH);

        save_agent_surface_preference(&dir, PersistedAgentSurface::Focus).expect("save focus");
        save_agent_dock_width_preference(&dir, 999.0).expect("save clamped high");
        let loaded = load_preferences(&dir);
        assert_eq!(loaded.agent_surface, PersistedAgentSurface::Focus);
        assert_eq!(loaded.agent_dock_width, MAX_AGENT_DOCK_WIDTH);

        save_agent_surface_preference(&dir, PersistedAgentSurface::Card).expect("save card");
        assert_eq!(
            load_preferences(&dir).agent_surface,
            PersistedAgentSurface::Card
        );

        save_agent_dock_width_preference(&dir, 120.0).expect("save clamped low");
        assert_eq!(
            load_preferences(&dir).agent_dock_width,
            MIN_AGENT_DOCK_WIDTH
        );

        assert!(!load_preferences(&dir).legacy_notice_dismissed);
        save_legacy_notice_dismissed(&dir, true).expect("save dismissed");
        assert!(load_preferences(&dir).legacy_notice_dismissed);
    }
}
