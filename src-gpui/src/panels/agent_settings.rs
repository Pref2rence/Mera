mod library;
mod workspace;
use super::AgentPanel;
use super::settings::{
    SettingsSection, segmented_item, segmented_track, setting_row, settings_card,
    settings_section_heading,
};
use crate::theme::{
    FONT_SIZE_BODY_SM, FONT_SIZE_CAPTION, FONT_SIZE_UI, MeraPalette, RADIUS_FULL, RADIUS_LG,
    RADIUS_SM, RADIUS_XS,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, Hsla, Image, ImageFormat, ImageSource,
    InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Subscription, Window, div, img,
    px,
};
use mera_agent_adapter::acp::{
    INPUT_MODALITIES, LegacyDesktopInfo, ModelLimitEntry, ModelProfileEntry, PROVIDER_PRESETS,
    Phase, ProviderPreset, SUPPORTED_PROVIDERS, Settings, fetch_models_in_thread, resolve_endpoint,
    strip_endpoint_protocol_suffix,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Top-level view shown inside the agent settings pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentView {
    #[default]
    Overview,
    Tars(TarsTab),
    Library,
}

const TARS_GITHUB_URL: &str = "https://github.com/Pref2rence/tars";
const TARS_RELEASES_URL: &str = "https://github.com/Pref2rence/tars/releases";
const TARS_LICENSE_URL: &str = "https://github.com/Pref2rence/tars/blob/main/LICENSE";
const TARS_LICENSE: &str = "MIT";
const TARS_ICON_SVG: &str = include_str!("../../../assets/brand/tars-icon.svg");

fn tars_icon_image(is_dark: bool) -> Arc<Image> {
    static LIGHT: OnceLock<Arc<Image>> = OnceLock::new();
    static DARK: OnceLock<Arc<Image>> = OnceLock::new();
    let slot = if is_dark { &DARK } else { &LIGHT };
    slot.get_or_init(|| {
        // Explicit theme fill avoids relying on SVG @media query support.
        let dome_fill = if is_dark { "#EFEAE0" } else { "#1C1C1A" };
        let svg = TARS_ICON_SVG.replace("class=\"dome\"", &format!("fill=\"{dome_fill}\""));
        Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes()))
    })
    .clone()
}

fn tars_logo(size: f32, is_dark: bool) -> impl IntoElement {
    img(ImageSource::Image(tars_icon_image(is_dark)))
        .w(px(size))
        .h(px(size))
        .flex_shrink_0()
        .object_fit(ObjectFit::Contain)
}

/// Focused tabs inside the TARS agent detail view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TarsTab {
    #[default]
    Connection,
    Providers,
}

impl TarsTab {
    fn index(self) -> usize {
        match self {
            Self::Connection => 0,
            Self::Providers => 1,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Connection => "General",
            Self::Providers => "Providers",
        }
    }
}

/// Text input with a persistent label and optional right-aligned hint.
pub(super) fn labeled_input(
    p: &MeraPalette,
    title: &'static str,
    hint: Option<&'static str>,
    input: &Entity<InputState>,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1p5()
        .flex_1()
        .min_w_0()
        .child(
            div()
                .flex()
                .items_baseline()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_size(px(FONT_SIZE_UI))
                        .font_medium()
                        .text_color(p.fg)
                        .child(title),
                )
                .when_some(hint, |row, h| {
                    row.child(
                        div()
                            .text_size(px(FONT_SIZE_CAPTION))
                            .text_color(p.fg3)
                            .child(h),
                    )
                }),
        )
        .child(Input::new(input))
}

/// Compact field label used inside the Provider modal so labels sit quietly
/// below the modal/section headings and input values.
fn dialog_labeled_input(
    p: &MeraPalette,
    title: &'static str,
    hint: Option<&'static str>,
    input: &Entity<InputState>,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .flex_1()
        .min_w_0()
        .child(
            div()
                .flex()
                .items_baseline()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_size(px(FONT_SIZE_CAPTION))
                        .font_medium()
                        .text_color(p.fg2)
                        .child(title),
                )
                .when_some(hint, |row, h| {
                    row.child(div().text_size(px(11.)).text_color(p.fg3).child(h))
                }),
        )
        .child(Input::new(input))
}

fn pill_badge(label: impl Into<gpui_kit::SharedString>, bg: Hsla, fg: Hsla) -> impl IntoElement {
    div()
        .px_2()
        .py(px(2.))
        .rounded(px(RADIUS_XS))
        .bg(bg)
        .text_size(px(FONT_SIZE_CAPTION))
        .font_medium()
        .text_color(fg)
        .child(label.into())
}

pub struct AgentSettings {
    editor: library::Editor,
    ws: workspace::WorkspaceEditor,
    agent: Entity<AgentPanel>,
    settings: Result<Settings, &'static str>,
    view: AgentView,
    standalone_workspace: bool,
    model_form_open: bool,
    binary: Entity<InputState>,
    _binary_sub: Subscription,
    saved_binary: String,
    profile_name: Entity<InputState>,
    model: Entity<InputState>,
    endpoint: Entity<InputState>,
    _endpoint_sub: Subscription,
    key: Entity<InputState>,
    provider: &'static str,
    active_preset: &'static str,
    timeout_secs: Entity<InputState>,
    max_retries: Entity<InputState>,
    add_model_input: Entity<InputState>,
    models: Vec<String>,
    selected_model: Option<String>,
    model_limits: BTreeMap<String, ModelLimitEntry>,
    fetched_models: Vec<String>,
    fetching_models: bool,
    fetch_status: String,
    context_window: Entity<InputState>,
    max_output_tokens: Entity<InputState>,
    auto_compact: bool,
    /// Name of the profile currently loaded into the form, if any.
    form_loaded: Option<String>,
    /// Credential alias read from the loaded profile, so editing never rewrites
    /// `credential` to the profile name.
    form_credential: Option<String>,
    global_default: Option<String>,
    profiles: Vec<ModelProfileEntry>,
    data_dir: PathBuf,
    legacy: Option<LegacyDesktopInfo>,
    legacy_dismissed: bool,
    checking: bool,
    checking_update: bool,
    updating_tars: bool,
    fetching_version: bool,
    version_checked: bool,
    update_available: bool,
    update_message: String,
    removing: Option<usize>,
    capabilities_version: Option<String>,
    form_error: String,
    overview_message: String,
    connection_message: String,
    providers_message: String,
}

/// Parse an optional positive token limit typed into a form field. Blank clears
/// the limit; zero, negatives and non-numbers are rejected with `what` named.
fn parse_token_limit(raw: &str, what: &str) -> Result<Option<u32>, String> {
    match raw.trim() {
        "" => Ok(None),
        raw => raw
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| format!("Enter a positive {what} token count or leave it blank.")),
    }
}

/// Credential alias handed to `save_model_profile`.
///
/// Editing the profile that already owns an alias keeps it, so a save never
/// re-points an existing profile at a different `tars auth` entry. A new or
/// renamed profile passes `None`: the backend then only writes a `credential`
/// key when an alias exists or a key is stored, and otherwise leaves the
/// profile on TARS' own default credential name.
fn credential_for_save(loaded: Option<(&str, Option<&str>)>, name: &str) -> Option<String> {
    loaded
        .filter(|(loaded_name, _)| *loaded_name == name)
        .and_then(|(_, alias)| alias.map(str::to_owned))
}

/// Anthropic refuses to run without an explicit output cap, so the editor
/// rejects the save before the backend writes a config or a credential.
fn validate_output_cap(provider: &str, max_output_tokens: Option<u32>) -> Result<(), &'static str> {
    if provider == "anthropic" && max_output_tokens.is_none() {
        return Err("Set Max output tokens (a positive token count) for Anthropic providers.");
    }
    Ok(())
}

/// Copy for the legacy `desktop.toml` banner: names the detected install and
/// states that migrating keeps the legacy files untouched.
fn legacy_banner_text(info: &LegacyDesktopInfo) -> String {
    format!(
        "Legacy desktop.toml found ({} / {}, {} key file(s)). Mera no longer uses a local model proxy or auto-deletes legacy files.",
        info.provider, info.model, info.key_file_count
    )
}

/// Hide the legacy migration banner once dismissed, after migration created
/// `mera-migrated`, or when a native profile with stored credentials already
/// covers the same provider and model.
fn should_show_legacy_notice(
    legacy: Option<&LegacyDesktopInfo>,
    profiles: &[ModelProfileEntry],
    dismissed: bool,
) -> bool {
    let Some(info) = legacy else {
        return false;
    };
    if dismissed {
        return false;
    }
    !profiles.iter().any(|p| {
        p.name == "mera-migrated"
            || (p.has_credential && p.provider == info.provider && p.model == info.model)
    })
}

impl AgentSettings {
    pub fn new(
        data: PathBuf,
        agent: Entity<AgentPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let legacy_dismissed = crate::prefs::load_preferences(&data).legacy_notice_dismissed;
        let settings = Settings::desktop(data.clone());
        let binary_path = settings
            .as_ref()
            .ok()
            .and_then(|s| s.effective_binary().ok())
            .unwrap_or_default();
        let profiles = settings
            .as_ref()
            .ok()
            .and_then(|s| s.list_model_profiles().ok())
            .unwrap_or_default();
        let global_default = settings
            .as_ref()
            .ok()
            .and_then(Settings::global_default_profile);
        let legacy = settings
            .as_ref()
            .ok()
            .and_then(Settings::legacy_desktop_install);
        let folder = agent.read(cx).selected_folder_path();
        let editor = library::Editor::new(&settings, window, cx);
        let ws = workspace::WorkspaceEditor::new(folder, window, cx);
        let mut field = |value: String, hint: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value)
                    .placeholder(hint)
            })
        };
        let saved_binary = binary_path.to_string_lossy().to_string();
        let binary = field(saved_binary.clone(), "/absolute/path/to/tars");
        let profile_name = field(String::new(), "e.g. work");
        let model = field(String::new(), "Model ID");
        let context_window = field(String::new(), "Optional");
        let max_output_tokens = field(String::new(), "Optional");
        let endpoint = field(String::new(), "https://api.openai.com/v1");
        let timeout_secs = field(String::new(), "e.g. 60");
        let max_retries = field(String::new(), "e.g. 3");
        let add_model_input = field(String::new(), "Add model ID");
        let _binary_sub = cx.subscribe_in(&binary, window, |_, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let _endpoint_sub =
            cx.subscribe_in(&endpoint, window, |_, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
        Self {
            editor,
            ws,
            profiles,
            global_default,
            data_dir: data,
            legacy,
            legacy_dismissed,
            removing: None,
            capabilities_version: None,
            agent,
            settings,
            view: AgentView::Overview,
            standalone_workspace: false,
            model_form_open: false,
            binary,
            _binary_sub,
            saved_binary,
            profile_name,
            model,
            context_window,
            max_output_tokens,
            auto_compact: true,
            form_loaded: None,
            form_credential: None,
            endpoint,
            _endpoint_sub,
            provider: "openai-responses",
            active_preset: "custom",
            timeout_secs,
            max_retries,
            add_model_input,
            models: Vec::new(),
            selected_model: None,
            model_limits: BTreeMap::new(),
            fetched_models: Vec::new(),
            fetching_models: false,
            fetch_status: String::new(),
            checking: false,
            checking_update: false,
            updating_tars: false,
            fetching_version: false,
            version_checked: false,
            update_available: false,
            update_message: String::new(),
            key: Self::empty_key(window, cx),
            form_error: String::new(),
            overview_message: String::new(),
            connection_message: String::new(),
            providers_message: String::new(),
        }
    }

    /// Open this instance as a folder-scoped `.tars/` profiles and trust editor.
    pub fn show_workspace_folder(
        &mut self,
        folder: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.standalone_workspace = true;
        self.ws = workspace::WorkspaceEditor::new(Some(folder), window, cx);
        self.refresh_workspace_trust(cx);
        cx.notify();
    }

    pub fn set_view(&mut self, view: AgentView, cx: &mut Context<Self>) {
        if self.view != view {
            self.view = view;
            self.removing = None;
            self.model_form_open = false;
            self.form_error.clear();
            if matches!(view, AgentView::Tars(TarsTab::Connection)) {
                self.ensure_version_loaded(cx);
            }
            cx.notify();
        }
    }

    /// Close the nested provider modal when Escape is pressed inside Settings.
    pub fn dismiss_dialog(&mut self, cx: &mut Context<Self>) -> bool {
        if self.model_form_open {
            self.close_model_form(cx);
            return true;
        }
        false
    }

    fn open_new_model_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.profile_name
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        self.model
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        self.endpoint
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        self.timeout_secs
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        self.max_retries
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        self.add_model_input
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        self.context_window
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        self.max_output_tokens
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        self.key = Self::empty_key(window, cx);
        self.provider = "openai-responses";
        self.active_preset = "custom";
        self.models.clear();
        self.selected_model = None;
        self.model_limits.clear();
        self.fetched_models.clear();
        self.fetching_models = false;
        self.fetch_status.clear();
        self.auto_compact = true;
        self.form_loaded = None;
        self.form_credential = None;
        self.removing = None;
        self.model_form_open = true;
        self.form_error.clear();
        cx.notify();
    }

    fn apply_preset(
        &mut self,
        preset: ProviderPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_new = self.form_loaded.is_none();
        self.active_preset = preset.id;
        self.provider = preset.provider;
        self.endpoint
            .update(cx, |i, cx| i.set_value(preset.endpoint, window, cx));
        if is_new {
            let next_name = if preset.id == "custom" { "" } else { preset.id };
            self.profile_name
                .update(cx, |i, cx| i.set_value(next_name, window, cx));
            // Switching presets while creating a new profile replaces the model
            // list instead of accumulating defaults from earlier presets.
            self.models.clear();
            self.model_limits.clear();
            self.selected_model = None;
            self.model
                .update(cx, |i, cx| i.set_value(String::new(), window, cx));
            self.context_window
                .update(cx, |i, cx| i.set_value(String::new(), window, cx));
            self.max_output_tokens
                .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        }
        if !preset.default_model.is_empty() {
            let model_id = preset.default_model.to_owned();
            if !self.models.iter().any(|m| m == &model_id) {
                self.models.insert(0, model_id.clone());
            }
            self.model
                .update(cx, |i, cx| i.set_value(model_id.clone(), window, cx));
            let entry = self
                .model_limits
                .entry(model_id.clone())
                .or_insert_with(|| ModelLimitEntry {
                    context_window: preset.default_context_window,
                    max_output_tokens: preset.default_max_output_tokens,
                    input_modalities: vec!["text".into()],
                });
            if entry.context_window.is_none() {
                entry.context_window = preset.default_context_window;
            }
            if entry.max_output_tokens.is_none() {
                entry.max_output_tokens = preset.default_max_output_tokens;
            }
            if entry.input_modalities.is_empty() {
                entry.input_modalities.push("text".into());
            }
            self.select_model(model_id, window, cx);
        }
        self.fetched_models.clear();
        self.fetch_status.clear();
        self.form_error.clear();
        cx.notify();
    }

    fn sync_selected_model_inputs(&mut self, cx: &mut Context<Self>) {
        let Some(model_id) = self.selected_model.clone() else {
            return;
        };
        let ctx_val = parse_token_limit(&self.context_window.read(cx).value(), "context window")
            .ok()
            .flatten();
        let out_val = parse_token_limit(&self.max_output_tokens.read(cx).value(), "max output")
            .ok()
            .flatten();
        let entry = self.model_limits.entry(model_id).or_default();
        entry.context_window = ctx_val;
        entry.max_output_tokens = out_val;
    }

    fn toggle_model(&mut self, model_id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_model.as_deref() == Some(model_id.as_str()) {
            self.sync_selected_model_inputs(cx);
            self.selected_model = None;
            cx.notify();
            return;
        }
        self.select_model(model_id, window, cx);
    }

    fn select_model(&mut self, model_id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_selected_model_inputs(cx);
        let limits = self
            .model_limits
            .get(&model_id)
            .cloned()
            .unwrap_or_default();
        self.context_window.update(cx, |i, cx| {
            i.set_value(
                limits
                    .context_window
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        self.max_output_tokens.update(cx, |i, cx| {
            i.set_value(
                limits
                    .max_output_tokens
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        self.selected_model = Some(model_id);
        cx.notify();
    }

    fn add_model_id(&mut self, raw: String, window: &mut Window, cx: &mut Context<Self>) {
        let id = raw.trim().to_owned();
        if id.is_empty() {
            return;
        }
        if !self.models.iter().any(|m| m == &id) {
            self.models.push(id.clone());
        }
        if self.model.read(cx).value().trim().is_empty() {
            self.model
                .update(cx, |i, cx| i.set_value(id.clone(), window, cx));
        }
        self.model_limits
            .entry(id.clone())
            .or_insert_with(|| ModelLimitEntry {
                context_window: None,
                max_output_tokens: None,
                input_modalities: vec!["text".into()],
            });
        self.select_model(id, window, cx);
    }

    fn remove_model_id(&mut self, model_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.models.retain(|m| m != model_id);
        self.model_limits.remove(model_id);
        let current_default = self.model.read(cx).value().trim().to_owned();
        if current_default == model_id {
            let next = self.models.first().cloned().unwrap_or_default();
            self.model.update(cx, |i, cx| i.set_value(next, window, cx));
        }
        if self.selected_model.as_deref() == Some(model_id) {
            if let Some(next) = self.models.first().cloned() {
                self.selected_model = None;
                self.select_model(next, window, cx);
            } else {
                self.selected_model = None;
                self.context_window
                    .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                self.max_output_tokens
                    .update(cx, |i, cx| i.set_value(String::new(), window, cx));
            }
        }
        cx.notify();
    }

    fn toggle_modality(&mut self, modality: &str, cx: &mut Context<Self>) {
        let Some(model_id) = self.selected_model.clone() else {
            return;
        };
        let entry = self.model_limits.entry(model_id).or_default();
        if let Some(pos) = entry.input_modalities.iter().position(|m| m == modality) {
            entry.input_modalities.remove(pos);
        } else {
            entry.input_modalities.push(modality.to_owned());
        }
        cx.notify();
    }

    fn query_models(&mut self, cx: &mut Context<Self>) {
        let endpoint_raw = self.endpoint.read(cx).value().trim().to_owned();
        let endpoint = resolve_endpoint(&endpoint_raw, self.provider).unwrap_or(endpoint_raw);
        if endpoint.is_empty() {
            self.fetch_status = "Enter an endpoint URL first.".into();
            cx.notify();
            return;
        }
        let key_val = self.key.read(cx).value().trim().to_owned();
        let api_key = (!key_val.is_empty()).then_some(key_val);
        let provider = self.provider;
        self.fetching_models = true;
        self.fetch_status = "Querying /models…".into();
        cx.notify();
        let rx = fetch_models_in_thread(endpoint, api_key, provider);
        cx.spawn(async move |this, cx| {
            let result = rx
                .await
                .unwrap_or_else(|_| Err("Model query worker terminated unexpectedly.".into()));
            _ = this.update(cx, |panel, cx| {
                panel.fetching_models = false;
                match result {
                    Ok(ids) => {
                        let count = ids.len();
                        panel.fetched_models = ids;
                        panel.fetch_status =
                            format!("Found {count} models. Click any model to add it.");
                    }
                    Err(err) => {
                        panel.fetch_status = err;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close_model_form(&mut self, cx: &mut Context<Self>) {
        self.model_form_open = false;
        self.form_loaded = None;
        self.form_credential = None;
        self.removing = None;
        self.form_error.clear();
        cx.notify();
    }

    fn save_binary_path(&mut self, cx: &mut Context<Self>) {
        if self.agent.read(cx).busy() {
            self.connection_message =
                "Wait for TARS to finish before changing the executable path.".into();
            cx.notify();
            return;
        }
        let Ok(s) = &self.settings else {
            self.connection_message = "TARS settings unavailable.".into();
            cx.notify();
            return;
        };
        let bin_raw = self.binary.read(cx).value().trim().to_owned();
        if bin_raw.is_empty() {
            self.connection_message = "Enter an absolute path to the TARS executable.".into();
            cx.notify();
            return;
        }
        self.connection_message = match s.save_binary(Path::new(&bin_raw)) {
            Ok(()) => {
                self.saved_binary = bin_raw;
                self.capabilities_version = None;
                self.version_checked = false;
                self.update_available = false;
                self.update_message.clear();
                self.ensure_version_loaded(cx);
                self.agent.update(cx, |a, cx| a.settings_saved(cx));
                "Saved executable path.".into()
            }
            Err(e) => e.into(),
        };
        cx.notify();
    }

    fn empty_key(window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Enter API key")
        })
    }

    fn refresh_profiles(&mut self) {
        if let Ok(s) = &self.settings {
            self.profiles = s.list_model_profiles().unwrap_or_default();
            self.global_default = s.global_default_profile();
            self.legacy = s.legacy_desktop_install();
        }
    }

    fn tars_config_label(&self) -> &'static str {
        let custom = self
            .settings
            .as_ref()
            .ok()
            .and_then(|s| s.tars_config_dir().ok())
            .is_some_and(|dir| dir.file_name().and_then(|n| n.to_str()) != Some(".tars"));
        if custom {
            "$TARS_HOME/config.toml"
        } else {
            "~/.tars/config.toml"
        }
    }

    fn dismiss_legacy_notice(&mut self, cx: &mut Context<Self>) {
        self.legacy_dismissed = true;
        let _ = crate::prefs::save_legacy_notice_dismissed(&self.data_dir, true);
        cx.notify();
    }

    fn show_legacy_notice(&self) -> bool {
        should_show_legacy_notice(self.legacy.as_ref(), &self.profiles, self.legacy_dismissed)
    }

    fn migrate_legacy(&mut self, cx: &mut Context<Self>) {
        let Ok(s) = &self.settings else { return };
        let config_label = self.tars_config_label();
        let outcome = match s.migrate_legacy_desktop_profile("mera-migrated") {
            Ok(()) => {
                self.refresh_profiles();
                self.agent.update(cx, |a, cx| a.settings_saved(cx));
                format!(
                    "Migrated active legacy model to {config_label} (profile 'mera-migrated') via tars auth. Legacy desktop.toml was kept unchanged."
                )
            }
            Err(e) => e.into(),
        };
        match self.view {
            AgentView::Tars(TarsTab::Connection) => self.connection_message = outcome,
            _ => self.overview_message = outcome,
        }
        cx.notify();
    }

    fn status_summary(&self, cx: &gpui_kit::App) -> (Hsla, &'static str) {
        let p = MeraPalette::for_theme(cx.theme());
        if self.checking {
            (p.fg2, "Checking…")
        } else {
            match self.agent.read(cx).phase() {
                Phase::Running => (p.agent, "Running"),
                Phase::Idle => (p.ok, "Connected"),
                Phase::Connecting => (p.fg2, "Connecting…"),
                Phase::Closing => (p.fg2, "Closing…"),
                Phase::Disconnected => (p.fg3, "Ready"),
            }
        }
    }

    fn check(&mut self, cx: &mut Context<Self>) {
        let mut turn = match self.agent.read(cx).check_connection(cx) {
            Ok(t) => t,
            Err(e) => {
                let err: String = e.into();
                self.connection_message = err.clone();
                if self.view == AgentView::Overview {
                    self.overview_message = err;
                }
                cx.notify();
                return;
            }
        };
        self.capabilities_version = None;
        self.checking = true;
        let checking_msg = "Checking ACP v1 connection…".to_owned();
        self.connection_message = checking_msg.clone();
        if self.view == AgentView::Overview {
            self.overview_message = checking_msg;
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut result = "TARS disconnected.".to_owned();
            let mut capabilities_version = None;
            while let Some(event) = turn.events.recv().await {
                match event {
                    mera_agent_adapter::acp::Event::Capabilities(caps) => {
                        capabilities_version = Some(caps.version);
                    }
                    mera_agent_adapter::acp::Event::Runtime(snap) => {
                        _ = this.update(cx, |panel, _| {
                            panel.ws.trust_info = snap.workspace.map(|w| *w);
                        });
                    }
                    mera_agent_adapter::acp::Event::Finished(done) => {
                        result = match done {
                            Ok("Ready") => "Connected via ACP v1. Model API not tested.".into(),
                            Ok(status) | Err(status) => status.into(),
                        };
                        break;
                    }
                    _ => {}
                }
            }
            _ = this.update(cx, |panel, cx| {
                panel.capabilities_version = capabilities_version;
                panel.connection_message = result.clone();
                if panel.view == AgentView::Overview {
                    panel.overview_message = result;
                }
                panel.checking = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn remove_profile(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.profiles.get(index).cloned() else {
            return;
        };
        // Several profiles may share one `tars auth` credential; removing one of
        // them must not promise (or perform) a credential deletion the others need.
        let cred = entry.effective_credential_name();
        let shared_credential = self
            .profiles
            .iter()
            .any(|other| other.name != entry.name && other.effective_credential_name() == cred);
        if self.agent.read(cx).busy() {
            self.providers_message = "Wait for TARS to finish.".into();
        } else if self.removing != Some(index) {
            self.removing = Some(index);
            self.providers_message = if shared_credential {
                format!(
                    "Remove '{}'? Its shared credential will be kept.",
                    entry.name
                )
            } else {
                format!("Remove '{}' and its stored credential?", entry.name)
            };
        } else if let Ok(s) = &self.settings {
            self.providers_message = match s.remove_model_profile(&entry.name, true) {
                Ok(()) => {
                    self.refresh_profiles();
                    self.agent.update(cx, |a, cx| a.settings_saved(cx));
                    if shared_credential {
                        "Removed provider. Shared credential kept.".into()
                    } else {
                        "Removed provider and credential.".into()
                    }
                }
                Err(e) => e.into(),
            };
            self.removing = None;
        }
        cx.notify();
    }

    fn load_into_form(
        &mut self,
        entry: &ModelProfileEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.profile_name
            .update(cx, |i, cx| i.set_value(entry.name.clone(), window, cx));
        self.model
            .update(cx, |i, cx| i.set_value(entry.model.clone(), window, cx));
        self.endpoint.update(cx, |i, cx| {
            let base = entry
                .endpoint
                .as_deref()
                .map(strip_endpoint_protocol_suffix)
                .unwrap_or_default();
            i.set_value(base.to_owned(), window, cx)
        });
        self.timeout_secs.update(cx, |i, cx| {
            i.set_value(
                entry
                    .timeout_secs
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        self.max_retries.update(cx, |i, cx| {
            i.set_value(
                entry
                    .max_model_attempts
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        self.add_model_input
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        let mut models = entry.models.clone();
        if !entry.model.is_empty() && !models.iter().any(|m| m == &entry.model) {
            models.insert(0, entry.model.clone());
        }
        self.models = models;
        self.model_limits = entry.model_limits.clone();
        self.fetched_models.clear();
        self.fetching_models = false;
        self.fetch_status.clear();
        self.active_preset = PROVIDER_PRESETS
            .iter()
            .find(|p| {
                !p.endpoint.is_empty()
                    && entry
                        .endpoint
                        .as_deref()
                        .map(strip_endpoint_protocol_suffix)
                        == Some(strip_endpoint_protocol_suffix(p.endpoint))
            })
            .map_or("custom", |p| p.id);
        let initial_model = if !entry.model.is_empty() {
            Some(entry.model.clone())
        } else {
            self.models.first().cloned()
        };
        let (init_ctx, init_out) = initial_model
            .as_deref()
            .and_then(|id| self.model_limits.get(id))
            .map(|l| (l.context_window, l.max_output_tokens))
            .unwrap_or((entry.context_window, entry.max_output_tokens));
        self.selected_model = initial_model;
        self.context_window.update(cx, |i, cx| {
            i.set_value(
                init_ctx.map(|v| v.to_string()).unwrap_or_default(),
                window,
                cx,
            )
        });
        self.max_output_tokens.update(cx, |i, cx| {
            i.set_value(
                init_out.map(|v| v.to_string()).unwrap_or_default(),
                window,
                cx,
            )
        });
        self.form_loaded = Some(entry.name.clone());
        self.form_credential = entry.credential.clone();
        self.auto_compact = entry.auto_compact;
        self.model_form_open = true;
        self.removing = None;
        if let Some(p) = SUPPORTED_PROVIDERS
            .iter()
            .copied()
            .find(|&p| p == entry.provider)
        {
            self.provider = p;
        }
        self.key = Self::empty_key(window, cx);
        self.form_error.clear();
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent.read(cx).busy() {
            self.form_error = "Wait for TARS to finish before saving.".into();
            cx.notify();
            return;
        }
        let Ok(s) = &self.settings else {
            self.form_error = "TARS settings unavailable.".into();
            cx.notify();
            return;
        };
        let limit = self.context_window.read(cx).value();
        let context_window = match parse_token_limit(&limit, "context window") {
            Ok(limit) => limit,
            Err(e) => {
                self.form_error = e;
                cx.notify();
                return;
            }
        };
        let cap = self.max_output_tokens.read(cx).value();
        let max_output_tokens = match parse_token_limit(&cap, "max output") {
            Ok(cap) => cap,
            Err(e) => {
                self.form_error = e;
                cx.notify();
                return;
            }
        };
        let timeout_raw = self.timeout_secs.read(cx).value();
        let timeout_secs = match parse_token_limit(&timeout_raw, "timeout") {
            Ok(v) => v,
            Err(e) => {
                self.form_error = e;
                cx.notify();
                return;
            }
        };
        let retries_raw = self.max_retries.read(cx).value();
        let max_model_attempts = match parse_token_limit(&retries_raw, "max retries") {
            Ok(v) => v,
            Err(e) => {
                self.form_error = e;
                cx.notify();
                return;
            }
        };
        if let Some(sel) = self.selected_model.clone() {
            let entry = self.model_limits.entry(sel).or_default();
            entry.context_window = context_window;
            entry.max_output_tokens = max_output_tokens;
        }
        let endpoint_raw = self.endpoint.read(cx).value().trim().to_owned();
        let endpoint = resolve_endpoint(&endpoint_raw, self.provider);
        let name = self.profile_name.read(cx).value().trim().to_owned();
        let mut active_model = self.model.read(cx).value().trim().to_owned();
        if active_model.is_empty()
            && let Some(first) = self.models.first()
        {
            active_model = first.clone();
        }
        let mut models = self.models.clone();
        if !active_model.is_empty() && !models.iter().any(|m| m == &active_model) {
            models.insert(0, active_model.clone());
        }
        let default_limits = self.model_limits.get(&active_model);
        let eff_ctx = default_limits
            .and_then(|l| l.context_window)
            .or(context_window);
        let eff_out = default_limits
            .and_then(|l| l.max_output_tokens)
            .or(max_output_tokens);
        let entry = ModelProfileEntry {
            name: name.clone(),
            provider: self.provider.into(),
            model: active_model,
            models,
            model_limits: self.model_limits.clone(),
            endpoint,
            credential: credential_for_save(
                self.form_loaded
                    .as_deref()
                    .map(|loaded| (loaded, self.form_credential.as_deref())),
                &name,
            ),
            context_window: eff_ctx,
            max_output_tokens: eff_out,
            timeout_secs,
            max_model_attempts,
            auto_compact: self.auto_compact,
            has_credential: false,
        };
        if let Err(e) = validate_output_cap(&entry.provider, entry.max_output_tokens) {
            self.form_error = e.into();
            cx.notify();
            return;
        }
        let secret = self.key.read(cx).value().trim().to_owned();
        let secret_opt = (!secret.is_empty()).then_some(secret.as_str());
        match s.save_model_profile(&entry, secret_opt) {
            Ok(()) => {
                self.refresh_profiles();
                self.capabilities_version = None;
                self.removing = None;
                self.form_loaded = None;
                self.form_credential = None;
                self.model_form_open = false;
                self.form_error.clear();
                self.key = Self::empty_key(window, cx);
                self.agent.update(cx, |a, cx| a.settings_saved(cx));
                self.providers_message = "Saved provider.".into();
            }
            Err(e) => {
                self.form_error = e.into();
            }
        }
        cx.notify();
    }
}

impl AgentSettings {
    fn render_legacy_banner(
        &self,
        p: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        if !self.show_legacy_notice() {
            return None;
        }
        let info = self.legacy.as_ref()?;
        Some(
            div()
                .rounded(px(RADIUS_LG))
                .border_1()
                .border_color(p.hair)
                .bg(p.agent_soft)
                .px_5()
                .py_3p5()
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(FONT_SIZE_CAPTION))
                        .text_color(p.fg2)
                        .child(legacy_banner_text(info)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            Button::new("dismiss-legacy")
                                .small()
                                .ghost()
                                .rounded(px(RADIUS_XS))
                                .label("Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dismiss_legacy_notice(cx);
                                })),
                        )
                        .child(
                            Button::new("migrate-legacy")
                                .small()
                                .ghost()
                                .rounded(px(RADIUS_XS))
                                .label("Migrate")
                                .on_click(cx.listener(|this, _, _, cx| this.migrate_legacy(cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    fn ensure_version_loaded(&mut self, cx: &mut Context<Self>) {
        if self.version_checked || self.fetching_version || self.capabilities_version.is_some() {
            return;
        }
        let binary_raw = self.binary.read(cx).value().trim().to_owned();
        if binary_raw.is_empty() {
            return;
        }
        self.version_checked = true;
        self.fetching_version = true;
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let ver = bg
                .spawn(async move { run_tars_version_cmd(PathBuf::from(binary_raw)) })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.fetching_version = false;
                if ver.is_some() {
                    panel.capabilities_version = ver;
                }
                cx.notify();
                cx.refresh_windows();
            });
        })
        .detach();
    }

    fn set_default_profile(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.profiles.get(ix) else {
            return;
        };
        let name = entry.name.clone();
        let Ok(s) = &self.settings else {
            self.providers_message = "TARS settings unavailable.".into();
            cx.notify();
            return;
        };
        match s.set_global_default_profile(&name) {
            Ok(()) => {
                self.refresh_profiles();
                self.removing = None;
                self.providers_message = format!("{name} set as default provider.");
                self.agent.update(cx, |a, cx| a.settings_saved(cx));
            }
            Err(e) => {
                self.providers_message = e.into();
            }
        }
        cx.notify();
    }

    fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if self.checking_update || self.updating_tars {
            return;
        }
        let binary_raw = self.binary.read(cx).value().trim().to_owned();
        if binary_raw.is_empty() {
            self.update_message = "Set executable path first.".into();
            cx.notify();
            return;
        }
        self.checking_update = true;
        self.update_available = false;
        self.update_message.clear();
        cx.notify();
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let result = bg
                .spawn(async move { run_tars_update_cmd(PathBuf::from(binary_raw), false) })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.checking_update = false;
                match result {
                    Ok((stdout, stderr, ok)) => {
                        let (avail, msg, ver) = parse_update_check(&stdout, &stderr, ok);
                        panel.update_available = avail;
                        panel.update_message = msg;
                        if ver.is_some() {
                            panel.capabilities_version = ver;
                        }
                    }
                    Err(e) => {
                        panel.update_available = false;
                        panel.update_message = e;
                    }
                }
                cx.notify();
                cx.refresh_windows();
            });
        })
        .detach();
    }

    fn apply_tars_update(&mut self, cx: &mut Context<Self>) {
        if self.updating_tars || self.checking_update {
            return;
        }
        if self.agent.read(cx).busy() {
            self.update_message = "Wait for TARS to finish before updating.".into();
            cx.notify();
            return;
        }
        let binary_raw = self.binary.read(cx).value().trim().to_owned();
        if binary_raw.is_empty() {
            self.update_message = "Set executable path first.".into();
            cx.notify();
            return;
        }
        self.updating_tars = true;
        self.update_message.clear();
        cx.notify();
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let (result, new_ver) = bg
                .spawn(async move {
                    let binary = PathBuf::from(binary_raw);
                    let res = run_tars_update_cmd(binary.clone(), true);
                    let new_ver = if res.as_ref().is_ok_and(|(_, _, ok)| *ok) {
                        run_tars_version_cmd(binary)
                    } else {
                        None
                    };
                    (res, new_ver)
                })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.updating_tars = false;
                match result {
                    Ok((stdout, stderr, true)) => {
                        panel.update_available = false;
                        if let Some(ver) = new_ver.or_else(|| parse_tars_version(&stdout)) {
                            panel.capabilities_version = Some(ver);
                        }
                        panel.update_message = "Updated".to_owned();
                        panel.agent.update(cx, |a, cx| a.settings_saved(cx));
                        let _ = stderr;
                    }
                    Ok((stdout, stderr, false)) => {
                        let (_, msg, _) = parse_update_check(&stdout, &stderr, false);
                        panel.update_message = msg;
                    }
                    Err(e) => {
                        panel.update_message = e;
                    }
                }
                cx.notify();
                cx.refresh_windows();
            });
        })
        .detach();
    }

    fn render_about_card(&self, p: &MeraPalette, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let version = self
            .capabilities_version
            .clone()
            .unwrap_or_else(|| "—".to_owned());
        let update_busy = self.checking_update || self.updating_tars;
        let update_btn = if self.update_available {
            Button::new("apply-tars-update")
                .small()
                .primary()
                .rounded(px(RADIUS_XS))
                .disabled(update_busy)
                .label(if self.updating_tars {
                    "Updating…"
                } else {
                    "Update"
                })
                .on_click(cx.listener(|this, _, _, cx| this.apply_tars_update(cx)))
        } else {
            Button::new("check-tars-update")
                .small()
                .ghost()
                .rounded(px(RADIUS_XS))
                .border_1()
                .border_color(p.hair)
                .icon(Icon::new(IconName::RefreshCw).size(px(12.)))
                .disabled(update_busy)
                .label(if self.checking_update {
                    "Checking…"
                } else {
                    "Check updates"
                })
                .on_click(cx.listener(|this, _, _, cx| this.check_for_updates(cx)))
        };

        let is_dark = cx.theme().mode.is_dark();
        let header_row = div()
            .w_full()
            .px_5()
            .py_4()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(tars_logo(30., is_dark))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(px(FONT_SIZE_UI))
                                    .font_semibold()
                                    .text_color(p.fg)
                                    .child("TARS"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .text_size(px(FONT_SIZE_CAPTION))
                                    .child(
                                        div().text_color(p.fg2).child(format!("Version {version}")),
                                    )
                                    .when(!self.update_message.is_empty(), |row| {
                                        row.child(
                                            div()
                                                .truncate()
                                                .text_color(if self.update_available {
                                                    p.accent
                                                } else {
                                                    p.fg3
                                                })
                                                .child(format!("· {}", self.update_message)),
                                        )
                                    }),
                            ),
                    ),
            )
            .child(div().flex_shrink_0().child(update_btn))
            .into_any_element();

        let link_chip =
            |id: &'static str, icon: IconName, label: &'static str, url: &'static str| {
                div()
                    .id(id)
                    .px_2p5()
                    .py_1()
                    .rounded(px(RADIUS_XS))
                    .border_1()
                    .border_color(p.hair)
                    .bg(p.ground)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(FONT_SIZE_CAPTION))
                    .text_color(p.fg2)
                    .hover(|s| s.bg(p.hover).text_color(p.fg))
                    .on_click(move |_, _, cx| cx.open_url(url))
                    .child(Icon::new(icon).size(px(12.)).text_color(p.fg3))
                    .child(label)
            };

        let links_row = div()
            .w_full()
            .px_5()
            .py_3()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(link_chip(
                        "tars-github-link",
                        IconName::Github,
                        "GitHub",
                        TARS_GITHUB_URL,
                    ))
                    .child(link_chip(
                        "tars-releases-link",
                        IconName::Tag,
                        "Releases",
                        TARS_RELEASES_URL,
                    ))
                    .child(link_chip(
                        "tars-license-link",
                        IconName::Scale,
                        TARS_LICENSE,
                        TARS_LICENSE_URL,
                    )),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(FONT_SIZE_CAPTION))
                    .text_color(p.fg3)
                    .child("ACP v1"),
            )
            .into_any_element();

        settings_card(p, [header_row, links_row]).into_any_element()
    }
}

/// Static catalog of external ACP agents planned for BYOA discovery.
const AVAILABLE_ACP_AGENTS: [(&str, &str, &str); 4] = [
    (
        "Claude Code",
        "Anthropic's coding agent.",
        "claude-agent-acp",
    ),
    ("Codex CLI", "OpenAI's terminal coding agent.", "codex-acp"),
    (
        "Gemini CLI",
        "Google's terminal agent.",
        "gemini --experimental-acp",
    ),
    ("OpenCode", "Open-source coding agent.", "opencode acp"),
];

fn parse_tars_version(output: &str) -> Option<String> {
    let trimmed = output.trim();
    let rest = trimmed.strip_prefix("tars ")?;
    let ver = rest.split_whitespace().next()?;
    (!ver.is_empty()).then(|| ver.trim_start_matches('v').to_owned())
}

fn parse_update_check(stdout: &str, stderr: &str, success: bool) -> (bool, String, Option<String>) {
    let combined = format!("{stdout}\n{stderr}").trim().to_owned();
    let lower = combined.to_ascii_lowercase();
    let parsed_ver = parse_tars_version(stdout).or_else(|| parse_tars_version(stderr));
    if lower.contains("already up to date") {
        return (false, "Up to date".to_owned(), parsed_ver);
    }
    if lower.contains("--yes") || lower.contains("update available") || lower.contains("newer") {
        return (true, "Update available".to_owned(), parsed_ver);
    }
    if success {
        return (
            false,
            if combined.is_empty() {
                "Up to date".to_owned()
            } else {
                combined.lines().next().unwrap_or("Up to date").to_owned()
            },
            parsed_ver,
        );
    }
    let msg = combined
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("Update check failed.")
        .to_owned();
    (false, msg, parsed_ver)
}

fn run_tars_update_cmd(binary: PathBuf, apply: bool) -> Result<(String, String, bool), String> {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(binary);
    cmd.arg("update");
    if apply {
        cmd.arg("--yes");
    }
    cmd.stdin(Stdio::null());
    let output = cmd.output().map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok((stdout, stderr, output.status.success()))
}

fn run_tars_version_cmd(binary: PathBuf) -> Option<String> {
    use std::process::{Command, Stdio};
    let output = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_tars_version(&String::from_utf8_lossy(&output.stdout))
}

fn provider_display_label(provider: &str) -> &str {
    match provider {
        "openai-responses" => "Responses",
        "openai-chat" => "Chat",
        "anthropic" => "Anthropic",
        other => other,
    }
}

fn overview_section_label(p: &MeraPalette, title: &'static str) -> impl IntoElement {
    div()
        .text_size(px(FONT_SIZE_CAPTION))
        .font_medium()
        .text_color(p.fg3)
        .child(title)
}

impl AgentSettings {
    fn render_overview(&mut self, p: &MeraPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let phase = self.agent.read(cx).phase();
        let (status_color, status_text) = if self.checking {
            (p.fg2, "Checking…")
        } else {
            match phase {
                Phase::Running => (p.agent, "Running"),
                Phase::Idle => (p.ok, "Connected"),
                Phase::Connecting => (p.fg2, "Connecting…"),
                Phase::Closing => (p.fg2, "Closing…"),
                Phase::Disconnected => (p.fg3, "Ready"),
            }
        };

        let profile_count = self.profiles.len();
        let profile_summary = match profile_count {
            0 => "no providers".to_owned(),
            1 => "1 provider".to_owned(),
            n => format!("{n} providers"),
        };
        let has_legacy = self.show_legacy_notice();

        let is_dark = cx.theme().mode.is_dark();
        let mut tars_rows = vec![
            div()
                .w_full()
                .px_5()
                .py_4()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .id("agent-overview-tars-open")
                        .flex_1()
                        .min_w_0()
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap_3()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_view(AgentView::Tars(TarsTab::Connection), cx);
                        }))
                        .child(tars_logo(30., is_dark))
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
                                        .flex_wrap()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_size(px(FONT_SIZE_UI))
                                                .font_semibold()
                                                .text_color(p.fg)
                                                .child("TARS"),
                                        )
                                        .child(pill_badge("Default", p.accent_tint, p.accent))
                                        .child(pill_badge("Recommended", p.app, p.fg2)),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .text_size(px(FONT_SIZE_CAPTION))
                                        .text_color(p.fg2)
                                        .child(
                                            div()
                                                .w(px(6.))
                                                .h(px(6.))
                                                .flex_shrink_0()
                                                .rounded(px(RADIUS_FULL))
                                                .bg(status_color),
                                        )
                                        .child(format!("{status_text} · {profile_summary}")),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .when(!self.checking, |row| {
                            row.child(
                                Button::new("overview-check-tars")
                                    .small()
                                    .ghost()
                                    .rounded(px(RADIUS_XS))
                                    .label("Check")
                                    .on_click(cx.listener(|this, _, _, cx| this.check(cx))),
                            )
                        })
                        .child(
                            Button::new("overview-configure-tars")
                                .small()
                                .primary()
                                .rounded(px(RADIUS_XS))
                                .label("Configure")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_view(AgentView::Tars(TarsTab::Connection), cx);
                                })),
                        ),
                )
                .into_any_element(),
        ];

        if has_legacy {
            tars_rows.push(
                div()
                    .w_full()
                    .px_5()
                    .py_3()
                    .bg(p.agent_soft)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(FONT_SIZE_CAPTION))
                            .text_color(p.fg2)
                            .child("Legacy desktop.toml detected. Migrate credentials to ~/.tars/config.toml without deleting old files."),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("overview-dismiss-legacy")
                                    .small()
                                    .ghost()
                                    .rounded(px(RADIUS_XS))
                                    .label("Dismiss")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dismiss_legacy_notice(cx);
                                    })),
                            )
                            .child(
                                Button::new("overview-migrate-legacy")
                                    .small()
                                    .ghost()
                                    .rounded(px(RADIUS_XS))
                                    .label("Migrate")
                                    .on_click(cx.listener(|this, _, _, cx| this.migrate_legacy(cx))),
                            ),
                    )
                    .into_any_element(),
            );
        }

        let agent_card = |name: &'static str, desc: &'static str, command: &'static str| {
            div()
                .flex_1()
                .min_w_0()
                .rounded(px(RADIUS_LG))
                .border_1()
                .border_color(p.hair)
                .bg(p.surface)
                .px_4()
                .py_3p5()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .truncate()
                                .text_size(px(FONT_SIZE_UI))
                                .font_medium()
                                .text_color(p.fg)
                                .child(name),
                        )
                        .child(div().flex_shrink_0().child(pill_badge(
                            "Coming soon",
                            p.app,
                            p.fg3,
                        ))),
                )
                .child(
                    div()
                        .text_size(px(FONT_SIZE_CAPTION))
                        .text_color(p.fg2)
                        .child(desc),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(FONT_SIZE_CAPTION))
                        .text_color(p.fg3)
                        .child(command),
                )
        };

        let mut catalog_grid = div().flex().flex_col().gap_3();
        for pair in AVAILABLE_ACP_AGENTS.chunks(2) {
            let mut row = div().w_full().flex().gap_3();
            for (name, desc, command) in pair {
                row = row.child(agent_card(name, desc, command));
            }
            catalog_grid = catalog_grid.child(row);
        }

        let custom_agent_card = div()
            .w_full()
            .rounded(px(RADIUS_LG))
            .border_1()
            .border_color(p.hair)
            .bg(p.surface)
            .px_4()
            .py_3()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::Plus).size(px(13.)).text_color(p.fg2))
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_UI))
                            .font_medium()
                            .text_color(p.fg)
                            .child("Custom agent"),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(FONT_SIZE_CAPTION))
                            .text_color(p.fg2)
                            .child("· Connect a local executable or command"),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .child(pill_badge("Coming soon", p.app, p.fg3)),
            );

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(settings_section_heading(
                p,
                SettingsSection::Agents.heading(),
                Some("Use Mera's default agent or bring your own over ACP.".into()),
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(overview_section_label(p, "Active Agents"))
                    .child(settings_card(p, tars_rows)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(overview_section_label(p, "More agents"))
                    .child(catalog_grid)
                    .child(custom_agent_card),
            )
            .when(!self.overview_message.is_empty(), |col| {
                col.child(
                    div()
                        .text_size(px(FONT_SIZE_CAPTION))
                        .text_color(p.fg2)
                        .child(self.overview_message.clone()),
                )
            })
    }

    fn render_tars_connection(
        &mut self,
        p: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let locked = std::env::var_os("MERA_TARS_BIN").is_some();
        let dirty = !locked && self.binary.read(cx).value().trim() != self.saved_binary.trim();
        let status_detail = if self.connection_message.is_empty() {
            "Test the local connection.".to_owned()
        } else {
            self.connection_message.clone()
        };
        let legacy_banner = self.render_legacy_banner(p, cx);

        let status_row = div()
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
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_UI))
                            .font_medium()
                            .text_color(p.fg)
                            .child("Local connection"),
                    )
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_CAPTION))
                            .text_color(p.fg2)
                            .child(status_detail),
                    ),
            )
            .child(div().flex_shrink_0().child(if self.checking {
                Button::new("check-agent-busy")
                    .small()
                    .ghost()
                    .rounded(px(RADIUS_XS))
                    .disabled(true)
                    .label("Checking…")
            } else {
                Button::new("check-agent")
                    .small()
                    .ghost()
                    .rounded(px(RADIUS_XS))
                    .label("Check")
                    .on_click(cx.listener(|this, _, _, cx| this.check(cx)))
            }))
            .into_any_element();

        let path_row = div()
            .w_full()
            .px_5()
            .py_4()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_UI))
                            .font_medium()
                            .text_color(p.fg)
                            .child("Executable path"),
                    )
                    .when(locked, |row| {
                        row.child(pill_badge("MERA_TARS_BIN", p.app, p.fg2))
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.binary).disabled(locked)),
                    )
                    .when(!locked, |row| {
                        let btn = Button::new("save-tars-binary")
                            .small()
                            .rounded(px(RADIUS_XS))
                            .label("Save path")
                            .disabled(!dirty || self.checking)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_binary_path(cx);
                            }));
                        row.child(div().flex_shrink_0().child(if dirty {
                            btn.primary()
                        } else {
                            btn.ghost()
                        }))
                    }),
            )
            .into_any_element();

        let connection_card = settings_card(p, [status_row, path_row]);

        div()
            .flex()
            .flex_col()
            .gap_4()
            .when_some(legacy_banner, |col, banner| col.child(banner))
            .child(self.render_about_card(p, cx))
            .child(connection_card)
    }

    fn render_tars_providers(
        &mut self,
        p: &MeraPalette,
        _config_label: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let new_provider_row = div()
            .id("new-model-profile")
            .w_full()
            .px_5()
            .py_3p5()
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .hover(|s| s.bg(p.hover))
            .on_click(cx.listener(|this, _, w, cx| {
                this.open_new_model_profile(w, cx);
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::Plus).size(px(14.)).text_color(p.fg2))
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_UI))
                            .font_medium()
                            .text_color(p.fg)
                            .child("New provider"),
                    ),
            )
            .into_any_element();

        let mut rows: Vec<gpui_kit::AnyElement> = vec![new_provider_row];
        for (ix, entry) in self.profiles.iter().enumerate() {
            let confirm = self.removing == Some(ix);
            let is_default = self.global_default.as_deref() == Some(entry.name.as_str());
            let edit_entry = entry.clone();
            let row_edit_entry = entry.clone();
            let model_count = entry.models.len().max(usize::from(!entry.model.is_empty()));
            let protocol = provider_display_label(&entry.provider);
            let desc = if model_count > 1 {
                format!("{protocol} · {} ({model_count} models)", entry.model)
            } else {
                format!("{protocol} · {}", entry.model)
            };
            rows.push(
                div()
                    .w_full()
                    .px_5()
                    .py_3p5()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .hover(|s| s.bg(p.hover))
                    .child(
                        div()
                            .id(("open-profile-row", ix))
                            .flex_1()
                            .min_w_0()
                            .cursor_pointer()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .on_click(cx.listener(move |this, _, w, cx| {
                                if !confirm && !this.checking {
                                    this.load_into_form(&row_edit_entry, w, cx);
                                }
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(FONT_SIZE_UI))
                                            .font_medium()
                                            .text_color(p.fg)
                                            .child(entry.name.clone()),
                                    )
                                    .when(is_default, |row| {
                                        row.child(pill_badge("Default", p.accent_tint, p.accent))
                                    })
                                    .when(!entry.has_credential, |row| {
                                        row.child(pill_badge("Key missing", p.agent_soft, p.agent))
                                    }),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(FONT_SIZE_CAPTION))
                                    .text_color(p.fg2)
                                    .child(desc),
                            ),
                    )
                    .child(div().flex_shrink_0().flex().items_center().gap_1p5().when(
                        !self.checking,
                        |row| {
                            row.when(!is_default && !confirm, |row| {
                                row.child(
                                    Button::new(("set-default-profile", ix))
                                        .small()
                                        .ghost()
                                        .rounded(px(RADIUS_XS))
                                        .label("Set default")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.set_default_profile(ix, cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new(("edit-profile", ix))
                                    .small()
                                    .ghost()
                                    .rounded(px(RADIUS_XS))
                                    .label(if confirm { "Cancel" } else { "Edit" })
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        if confirm {
                                            this.removing = None;
                                            this.providers_message.clear();
                                            cx.notify();
                                        } else {
                                            this.load_into_form(&edit_entry, w, cx);
                                        }
                                    })),
                            )
                            .when(!is_default, |row| {
                                row.child(
                                    Button::new(("remove-profile", ix))
                                        .small()
                                        .ghost()
                                        .rounded(px(RADIUS_XS))
                                        .label(if confirm { "Confirm" } else { "Remove" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remove_profile(ix, cx);
                                        })),
                                )
                            })
                        },
                    ))
                    .into_any_element(),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(settings_card(p, rows))
            .when(!self.providers_message.is_empty(), |col| {
                col.child(
                    div()
                        .text_size(px(FONT_SIZE_CAPTION))
                        .text_color(p.fg2)
                        .child(self.providers_message.clone()),
                )
            })
    }

    /// Overlay dialog rendered above the Settings modal when adding or editing
    /// a provider profile. Uses `entity` so the caller never mutates during render.
    pub fn render_provider_dialog(
        entity: &Entity<Self>,
        p: &MeraPalette,
        cx: &gpui_kit::App,
    ) -> Option<gpui_kit::AnyElement> {
        let state = entity.read(cx);
        if !state.model_form_open {
            return None;
        }
        let title = match state.form_loaded.as_deref() {
            Some(name) => name.to_owned(),
            None => "New provider".to_owned(),
        };
        let provider = state.provider;
        let active_preset = state.active_preset;
        let checking = state.checking;
        let fetching_models = state.fetching_models;
        let fetch_status = state.fetch_status.clone();
        let error_text = (!state.form_error.is_empty()).then(|| state.form_error.clone());
        let profile_name = state.profile_name.clone();
        let active_model_id = state.model.read(cx).value().trim().to_owned();
        let endpoint = state.endpoint.clone();
        let resolved_endpoint = resolve_endpoint(&endpoint.read(cx).value(), provider);
        let key = state.key.clone();
        let timeout_secs = state.timeout_secs.clone();
        let max_retries = state.max_retries.clone();
        let add_model_input = state.add_model_input.clone();
        let models = state.models.clone();
        let selected_model = state.selected_model.clone();
        let selected_modalities = selected_model
            .as_deref()
            .and_then(|id| state.model_limits.get(id))
            .map(|l| l.input_modalities.clone())
            .unwrap_or_default();
        let fetched_models = state.fetched_models.clone();
        let context_window = state.context_window.clone();
        let max_output_tokens = state.max_output_tokens.clone();

        let preset_sidebar = div()
            .w(px(144.))
            .flex_shrink_0()
            .border_r_1()
            .border_color(p.hair_soft)
            .px_3()
            .py_4()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(
                div()
                    .px_2p5()
                    .pb_1p5()
                    .text_size(px(FONT_SIZE_CAPTION))
                    .font_medium()
                    .text_color(p.fg3)
                    .child("Preset"),
            )
            .children(PROVIDER_PRESETS.iter().enumerate().map(|(ix, preset)| {
                let target = entity.clone();
                let preset_copy = *preset;
                let selected = active_preset == preset.id;
                div()
                    .id(("provider-preset", ix))
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .rounded(px(RADIUS_SM))
                    .bg(if selected {
                        p.active
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .text_size(px(FONT_SIZE_UI))
                    .when(selected, |el| el.font_medium())
                    .text_color(if selected { p.fg } else { p.fg2 })
                    .cursor_pointer()
                    .hover(|s| {
                        if selected {
                            s
                        } else {
                            s.bg(p.hover).text_color(p.fg)
                        }
                    })
                    .on_click(move |_, w, cx| {
                        target.update(cx, |this, cx| {
                            this.apply_preset(preset_copy, w, cx);
                        });
                    })
                    .child(preset.label)
            }));

        let make_provider = |idx: usize, label: &'static str, id: &'static str| {
            let target = entity.clone();
            segmented_item(
                ("agent-provider", idx),
                label,
                provider == id,
                false,
                p,
                move |_, _, cx| {
                    target.update(cx, |this, cx| {
                        this.provider = id;
                        cx.notify();
                    });
                },
            )
        };
        let provider_toggle = segmented_track(
            p,
            [
                make_provider(0, "Responses", "openai-responses"),
                make_provider(1, "Chat", "openai-chat"),
                make_provider(2, "Anthropic", "anthropic"),
            ],
        );

        let backdrop_entity = entity.clone();
        let close_entity = entity.clone();
        let cancel_entity = entity.clone();
        let save_entity = entity.clone();
        let fetch_entity = entity.clone();
        let add_model_entity = entity.clone();
        let add_model_source = add_model_input.clone();

        let models_section = {
            let mut section = div()
                .pt_4()
                .border_t_1()
                .border_color(p.hair_soft)
                .flex()
                .flex_col()
                .gap_3();

            section = section.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_size(px(FONT_SIZE_BODY_SM))
                                            .font_semibold()
                                            .text_color(p.fg)
                                            .child("Models"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(FONT_SIZE_CAPTION))
                                            .text_color(p.fg3)
                                            .child(format!("({})", models.len())),
                                    ),
                            )
                            .when(!fetch_status.is_empty(), |row| {
                                row.child(
                                    div()
                                        .truncate()
                                        .text_size(px(FONT_SIZE_CAPTION))
                                        .text_color(p.fg3)
                                        .child(fetch_status.clone()),
                                )
                            }),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Button::new("fetch-models")
                                .small()
                                .ghost()
                                .rounded(px(RADIUS_XS))
                                .label(if fetching_models {
                                    "Fetching…"
                                } else {
                                    "Fetch /models"
                                })
                                .on_click(move |_, _, cx| {
                                    fetch_entity.update(cx, |this, cx| {
                                        this.query_models(cx);
                                    });
                                }),
                        ),
                    ),
            );

            section = section.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(Input::new(&add_model_input)))
                    .child(
                        Button::new("add-model-btn")
                            .small()
                            .ghost()
                            .rounded(px(RADIUS_XS))
                            .label("Add")
                            .on_click(move |_, w, cx| {
                                let raw = add_model_source.read(cx).value().to_string();
                                add_model_entity.update(cx, |this, cx| {
                                    this.add_model_id(raw, w, cx);
                                    this.add_model_input
                                        .update(cx, |i, cx| i.set_value(String::new(), w, cx));
                                });
                            }),
                    ),
            );

            if !fetched_models.is_empty() {
                section = section.child(div().flex().flex_wrap().gap_1p5().children(
                    fetched_models.iter().take(24).enumerate().map(|(ix, id)| {
                        let target = entity.clone();
                        let id_click = id.clone();
                        let already = models.iter().any(|m| m == id);
                        div()
                            .id(("fetched-model-chip", ix))
                            .px_2()
                            .py(px(2.))
                            .rounded(px(RADIUS_FULL))
                            .border_1()
                            .border_color(if already { p.accent } else { p.hair })
                            .bg(if already { p.accent_tint } else { p.surface })
                            .text_size(px(FONT_SIZE_CAPTION))
                            .text_color(if already { p.accent } else { p.fg2 })
                            .cursor_pointer()
                            .on_click(move |_, w, cx| {
                                target.update(cx, |this, cx| {
                                    this.add_model_id(id_click.clone(), w, cx);
                                });
                            })
                            .child(id.clone())
                    }),
                ));
            }

            if !models.is_empty() {
                section = section.child(div().flex().flex_col().gap_1().children(
                    models.iter().enumerate().map(|(ix, id)| {
                        let is_selected = selected_model.as_deref() == Some(id.as_str());
                        let is_default = active_model_id == *id;
                        let select_target = entity.clone();
                        let default_target = entity.clone();
                        let remove_target = entity.clone();
                        let id_sel = id.clone();
                        let id_def = id.clone();
                        let id_rm = id.clone();
                        let can_remove = models.len() > 1;
                        let mut item = div()
                            .id(("provider-model-item", ix))
                            .rounded(px(RADIUS_SM))
                            .bg(if is_selected {
                                p.surface
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .when(is_selected, |el| el.border_1().border_color(p.hair_soft))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .id(("provider-model-row", ix))
                                    .px_3()
                                    .py_1p5()
                                    .rounded(px(RADIUS_SM))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .cursor_pointer()
                                    .hover(|s| if is_selected { s } else { s.bg(p.hover) })
                                    .on_click(move |_, w, cx| {
                                        select_target.update(cx, |this, cx| {
                                            this.toggle_model(id_sel.clone(), w, cx);
                                        });
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Icon::new(if is_selected {
                                                    IconName::ChevronDown
                                                } else {
                                                    IconName::ChevronRight
                                                })
                                                .size(px(12.))
                                                .text_color(if is_selected {
                                                    p.fg2
                                                } else {
                                                    p.fg3
                                                }),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(FONT_SIZE_UI))
                                                    .when(is_selected, |el| el.font_medium())
                                                    .text_color(if is_selected {
                                                        p.fg
                                                    } else {
                                                        p.fg2
                                                    })
                                                    .child(id.clone()),
                                            )
                                            .when(is_default, |row| {
                                                row.child(pill_badge(
                                                    "Default",
                                                    p.accent_tint,
                                                    p.accent,
                                                ))
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .when(!is_default, |row| {
                                                row.child(
                                                    Button::new(("set-default-model", ix))
                                                        .small()
                                                        .ghost()
                                                        .rounded(px(RADIUS_XS))
                                                        .label("Default")
                                                        .on_click(move |_, w, cx| {
                                                            default_target.update(
                                                                cx,
                                                                |this, cx| {
                                                                    this.model.update(
                                                                        cx,
                                                                        |i, cx| {
                                                                            i.set_value(
                                                                                id_def.clone(),
                                                                                w,
                                                                                cx,
                                                                            )
                                                                        },
                                                                    );
                                                                    cx.notify();
                                                                },
                                                            );
                                                        }),
                                                )
                                            })
                                            .when(can_remove, |row| {
                                                row.child(
                                                    Button::new(("remove-model", ix))
                                                        .small()
                                                        .ghost()
                                                        .rounded(px(RADIUS_XS))
                                                        .label("Remove")
                                                        .on_click(move |_, w, cx| {
                                                            remove_target.update(cx, |this, cx| {
                                                                this.remove_model_id(&id_rm, w, cx);
                                                            });
                                                        }),
                                                )
                                            }),
                                    ),
                            );

                        if is_selected {
                            item = item.child(
                                div()
                                    .px_3()
                                    .py_3()
                                    .border_t_1()
                                    .border_color(p.hair_soft)
                                    .flex()
                                    .flex_col()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex()
                                            .items_end()
                                            .gap_3()
                                            .child(dialog_labeled_input(
                                                p,
                                                "Context window",
                                                None,
                                                &context_window,
                                            ))
                                            .child(dialog_labeled_input(
                                                p,
                                                "Max output tokens",
                                                None,
                                                &max_output_tokens,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .text_size(px(FONT_SIZE_CAPTION))
                                                    .font_medium()
                                                    .text_color(p.fg2)
                                                    .child("Input modalities"),
                                            )
                                            .child(div().flex().items_center().gap_1p5().children(
                                                INPUT_MODALITIES.iter().enumerate().map(
                                                    |(mix, modality)| {
                                                        let active = selected_modalities
                                                            .iter()
                                                            .any(|m| m == modality);
                                                        let target = entity.clone();
                                                        let m_owned = *modality;
                                                        let (icon, tooltip) = match *modality {
                                                            "text" => (IconName::Type, "Text"),
                                                            "image" => (IconName::Image, "Image"),
                                                            "audio" => {
                                                                (IconName::AudioLines, "Audio")
                                                            }
                                                            "pdf" => (IconName::FileText, "PDF"),
                                                            _ => (IconName::File, *modality),
                                                        };
                                                        Button::new(("modality-pill", mix))
                                                            .small()
                                                            .ghost()
                                                            .w(px(30.))
                                                            .h(px(28.))
                                                            .p_0()
                                                            .rounded(px(RADIUS_SM))
                                                            .border_1()
                                                            .border_color(if active {
                                                                p.accent
                                                            } else {
                                                                p.hair
                                                            })
                                                            .bg(if active {
                                                                p.accent_tint
                                                            } else {
                                                                p.surface
                                                            })
                                                            .tooltip(tooltip)
                                                            .icon(
                                                                Icon::new(icon)
                                                                    .size(px(14.))
                                                                    .text_color(if active {
                                                                        p.accent
                                                                    } else {
                                                                        p.fg3
                                                                    }),
                                                            )
                                                            .on_click(move |_, _, cx| {
                                                                target.update(cx, |this, cx| {
                                                                    this.toggle_modality(
                                                                        m_owned, cx,
                                                                    );
                                                                });
                                                            })
                                                    },
                                                ),
                                            )),
                                    ),
                            );
                        }

                        item
                    }),
                ));
            }
            section
        };

        Some(
            div()
                .id("provider-dialog-backdrop")
                .absolute()
                .inset_0()
                .bg(p.scrim)
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .on_mouse_down(gpui_kit::MouseButton::Left, move |_, _, cx| {
                    backdrop_entity.update(cx, |this, cx| this.close_model_form(cx));
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .id("provider-dialog-card")
                        .w(px(760.))
                        .max_w_full()
                        .h(px(640.))
                        .max_h_full()
                        .rounded(px(RADIUS_LG))
                        .bg(p.ground)
                        .border_1()
                        .border_color(p.hair)
                        .shadow_lg()
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation()
                        })
                        .child(
                            div()
                                .px_5()
                                .py_3()
                                .rounded_t(px(RADIUS_LG - 1.0))
                                .border_b_1()
                                .border_color(p.hair_soft)
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(15.))
                                        .font_semibold()
                                        .text_color(p.fg)
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .id("provider-dialog-close")
                                        .w(px(28.))
                                        .h(px(28.))
                                        .flex_shrink_0()
                                        .rounded(px(RADIUS_SM))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_color(p.fg2)
                                        .hover(|s| s.bg(p.hover).text_color(p.fg))
                                        .on_click(move |_, _, cx| {
                                            close_entity.update(cx, |this, cx| {
                                                this.close_model_form(cx);
                                            });
                                        })
                                        .child(Icon::new(IconName::X).size(px(15.))),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .overflow_hidden()
                                .flex()
                                .child(preset_sidebar)
                                .child(
                                    div()
                                        .id("provider-dialog-body")
                                        .flex_1()
                                        .min_w_0()
                                        .min_h_0()
                                        .overflow_y_scrollbar()
                                        .px_6()
                                        .py_5()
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
                                                        .text_size(px(FONT_SIZE_BODY_SM))
                                                        .font_semibold()
                                                        .text_color(p.fg)
                                                        .child("API protocol"),
                                                )
                                                .child(provider_toggle),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .gap_3()
                                                .child(dialog_labeled_input(
                                                    p,
                                                    "Name",
                                                    None,
                                                    &profile_name,
                                                ))
                                                .child(dialog_labeled_input(
                                                    p, "API key", None, &key,
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .flex()
                                                .flex_col()
                                                .gap_1()
                                                .child(div().flex().child(dialog_labeled_input(
                                                    p, "Base URL", None, &endpoint,
                                                )))
                                                .child(
                                                    div()
                                                        .h(px(16.))
                                                        .flex()
                                                        .items_center()
                                                        .truncate()
                                                        .text_size(px(11.))
                                                        .text_color(p.fg3)
                                                        .child(
                                                            resolved_endpoint
                                                                .as_deref()
                                                                .map(|url| {
                                                                    format!("Actual Endpoint {url}")
                                                                })
                                                                .unwrap_or_default(),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .gap_3()
                                                .child(dialog_labeled_input(
                                                    p,
                                                    "Timeout (s)",
                                                    None,
                                                    &timeout_secs,
                                                ))
                                                .child(dialog_labeled_input(
                                                    p,
                                                    "Max retries",
                                                    None,
                                                    &max_retries,
                                                )),
                                        )
                                        .child(models_section),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .bg(p.ground)
                                .px_5()
                                .py_3p5()
                                .rounded_b(px(RADIUS_LG - 1.0))
                                .border_t_1()
                                .border_color(p.hair_soft)
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(FONT_SIZE_CAPTION))
                                        .text_color(if error_text.is_some() {
                                            p.warn
                                        } else {
                                            p.fg3
                                        })
                                        .child(error_text.unwrap_or_else(|| {
                                            "Press Escape or Cancel to discard changes.".to_owned()
                                        })),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Button::new("cancel-model-form")
                                                .small()
                                                .ghost()
                                                .rounded(px(RADIUS_XS))
                                                .label("Cancel")
                                                .on_click(move |_, _, cx| {
                                                    cancel_entity.update(cx, |this, cx| {
                                                        this.close_model_form(cx);
                                                    });
                                                }),
                                        )
                                        .when(!checking, |row| {
                                            row.child(
                                                Button::new("save-agent")
                                                    .small()
                                                    .primary()
                                                    .rounded(px(RADIUS_XS))
                                                    .label("Save provider")
                                                    .on_click(move |_, w, cx| {
                                                        save_entity.update(cx, |this, cx| {
                                                            this.save(w, cx);
                                                        });
                                                    }),
                                            )
                                        }),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_tars_workspace(
        &mut self,
        p: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        match self.workspace_section(p, cx) {
            Some(sec) => sec.into_any_element(),
            None => div()
                .rounded(px(RADIUS_LG))
                .border_1()
                .border_color(p.hair)
                .bg(p.surface)
                .px_5()
                .py_4()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(FONT_SIZE_UI))
                        .font_medium()
                        .text_color(p.fg)
                        .child("No project folder selected"),
                )
                .child(
                    div()
                        .text_size(px(FONT_SIZE_CAPTION))
                        .text_color(p.fg2)
                        .child("Select a folder in the Agent panel to manage .tars/ profiles and trust approvals."),
                )
                .into_any_element(),
        }
    }

    fn render_tars_detail(
        &mut self,
        tab: TarsTab,
        p: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let config_label = self.tars_config_label();
        let make_tab = |target: TarsTab| {
            let entity = cx.entity().clone();
            segmented_item(
                ("tars-detail-tab", target.index()),
                target.label(),
                tab == target,
                false,
                p,
                move |_, _, cx| {
                    entity.update(cx, |this, cx| {
                        this.set_view(AgentView::Tars(target), cx);
                    });
                },
            )
        };
        let tab_bar = segmented_track(
            p,
            [make_tab(TarsTab::Connection), make_tab(TarsTab::Providers)],
        );

        let back_link = div().flex().child(
            div()
                .id("agent-breadcrumb-back")
                .px_1p5()
                .py_0p5()
                .ml(px(-6.))
                .rounded(px(RADIUS_SM))
                .cursor_pointer()
                .flex()
                .items_center()
                .gap_1()
                .text_size(px(FONT_SIZE_CAPTION))
                .text_color(p.fg2)
                .hover(|s| s.bg(p.hover).text_color(p.fg))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.set_view(AgentView::Overview, cx);
                }))
                .child(Icon::new(IconName::ArrowLeft).size(px(13.)))
                .child("Agents"),
        );

        let tab_body = match tab {
            TarsTab::Connection => self.render_tars_connection(p, cx).into_any_element(),
            TarsTab::Providers => self
                .render_tars_providers(p, config_label, cx)
                .into_any_element(),
        };

        let (status_color, status_text) = self.status_summary(cx);
        let title_row = div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .text_size(px(crate::theme::FONT_SIZE_HEADLINE_LG))
                    .font_semibold()
                    .text_color(p.fg)
                    .child("TARS"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .w(px(7.))
                            .h(px(7.))
                            .flex_shrink_0()
                            .rounded(px(RADIUS_FULL))
                            .bg(status_color),
                    )
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_CAPTION))
                            .text_color(p.fg2)
                            .child(status_text),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(back_link)
                    .child(title_row)
                    .child(div().flex().child(tab_bar)),
            )
            .child(tab_body)
    }
}

impl Render for AgentSettings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = MeraPalette::for_theme(cx.theme());
        if self.standalone_workspace {
            return div()
                .id("project-folder-options")
                .size_full()
                .bg(p.ground)
                .overflow_y_scrollbar()
                .child(
                    div()
                        .w_full()
                        .px_6()
                        .py_5()
                        .child(self.render_tars_workspace(&p, cx)),
                );
        }
        if self.view == AgentView::Library {
            return div()
                .id("agent-library")
                .size_full()
                .rounded_br(px(RADIUS_LG - 1.0))
                .bg(p.ground)
                .overflow_y_scrollbar()
                .child(
                    div()
                        .w_full()
                        .px_8()
                        .pt_2()
                        .pb_6()
                        .child(self.library_view(cx)),
                );
        }

        let body = match self.view {
            AgentView::Overview => self.render_overview(&p, cx).into_any_element(),
            AgentView::Tars(tab) => self.render_tars_detail(tab, &p, cx).into_any_element(),
            AgentView::Library => unreachable!(),
        };

        div()
            .id("agent-options")
            .size_full()
            .rounded_br(px(RADIUS_LG - 1.0))
            .bg(p.ground)
            .overflow_y_scrollbar()
            .child(div().w_full().px_8().pt_2().pb_6().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_limit_parsing_accepts_positive_or_blank_only() {
        assert_eq!(parse_token_limit("", "context window"), Ok(None));
        assert_eq!(parse_token_limit("   ", "max output"), Ok(None));
        assert_eq!(parse_token_limit(" 8192 ", "max output"), Ok(Some(8192)));
        assert_eq!(parse_token_limit("1", "context window"), Ok(Some(1)));
        for bad in ["0", "-1", "abc", "1.5", "99999999999999999999"] {
            let err = parse_token_limit(bad, "max output").unwrap_err();
            assert!(err.contains("max output"), "{err}");
            assert!(err.contains("positive"), "{err}");
        }
    }

    #[test]
    fn credential_alias_is_kept_only_when_the_loaded_profile_is_saved_again() {
        // Editing an existing profile keeps its alias even when it differs from the name.
        assert_eq!(
            credential_for_save(Some(("claude-work", Some("anthropic-main"))), "claude-work"),
            Some("anthropic-main".to_owned())
        );
        // A profile saved without an alias keeps the backend's implicit name rule.
        assert_eq!(credential_for_save(Some(("plain", None)), "plain"), None);
        // A new or renamed profile never inherits the loaded alias.
        assert_eq!(
            credential_for_save(Some(("claude-work", Some("anthropic-main"))), "other"),
            None
        );
        assert_eq!(credential_for_save(None, "fresh"), None);
    }

    #[test]
    fn anthropic_requires_a_positive_output_cap_before_saving() {
        assert!(validate_output_cap("anthropic", Some(8192)).is_ok());
        let err = validate_output_cap("anthropic", None).unwrap_err();
        assert!(err.contains("Max output tokens"), "{err}");
        assert!(validate_output_cap("openai-chat", None).is_ok());
        assert!(validate_output_cap("openai-responses", Some(1)).is_ok());
    }

    #[test]
    fn legacy_banner_names_the_install_and_keeps_legacy_files() {
        let text = legacy_banner_text(&LegacyDesktopInfo {
            config_path: PathBuf::from("/tmp/mera-tars/desktop.toml"),
            model: "gpt-old".into(),
            provider: "openai-responses".into(),
            endpoint: String::new(),
            has_key_file: true,
            extra_models: 0,
            key_file_count: 2,
        });
        assert!(text.contains("openai-responses"), "{text}");
        assert!(text.contains("gpt-old"), "{text}");
        assert!(text.contains("2 key file(s)"), "{text}");
        assert!(text.contains("auto-deletes legacy files"), "{text}");
    }

    #[test]
    fn parse_tars_update_output_handles_current_and_available_states() {
        let (avail, msg, ver) = parse_update_check(
            "tars 0.3.6 is already up to date (latest: v0.3.6).\n",
            "",
            true,
        );
        assert!(!avail);
        assert_eq!(msg, "Up to date");
        assert_eq!(ver.as_deref(), Some("0.3.6"));

        let (avail, msg, _) = parse_update_check(
            "",
            "Update available: v0.3.7. Re-run with --yes to install.",
            false,
        );
        assert!(avail);
        assert_eq!(msg, "Update available");

        let (avail, msg, ver) = parse_update_check("", "network unreachable", false);
        assert!(!avail);
        assert_eq!(msg, "network unreachable");
        assert_eq!(ver, None);
    }

    #[test]
    fn legacy_notice_hides_when_dismissed_migrated_or_covered() {
        let info = LegacyDesktopInfo {
            config_path: PathBuf::from("/tmp/mera-tars/desktop.toml"),
            model: "deepseek/deepseek-v4.1-flash".into(),
            provider: "openai-responses".into(),
            endpoint: String::new(),
            has_key_file: true,
            extra_models: 0,
            key_file_count: 1,
        };
        let profile = |name: &str, has_credential: bool| ModelProfileEntry {
            name: name.into(),
            provider: "openai-responses".into(),
            model: "deepseek/deepseek-v4.1-flash".into(),
            models: Vec::new(),
            model_limits: BTreeMap::new(),
            endpoint: None,
            credential: None,
            context_window: None,
            max_output_tokens: None,
            timeout_secs: None,
            max_model_attempts: None,
            auto_compact: true,
            has_credential,
        };

        assert!(!should_show_legacy_notice(None, &[], false));
        assert!(should_show_legacy_notice(Some(&info), &[], false));
        assert!(!should_show_legacy_notice(Some(&info), &[], true));
        assert!(!should_show_legacy_notice(
            Some(&info),
            &[profile("mera-migrated", false)],
            false
        ));
        assert!(!should_show_legacy_notice(
            Some(&info),
            &[profile("commandcode", true)],
            false
        ));
        assert!(should_show_legacy_notice(
            Some(&info),
            &[profile("commandcode", false)],
            false
        ));
    }
}
