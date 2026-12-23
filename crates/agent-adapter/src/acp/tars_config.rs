//! Native TARS user-global config (`$TARS_HOME/config.toml`, `~/.tars/config.toml`
//! by default) and the `tars auth` wrapper.
//!
//! Each [`Settings`] pins its TARS config directory in `Settings::tars_home`, so
//! reading or editing a profile never depends on process-wide environment state.
//! Secrets are managed exclusively through `tars auth` (`set --stdin`, `list`,
//! `remove`, `path`) and never placed on CLI argv, in logs, or inside workspace
//! `.tars/` directories. Editing named `[profiles.<name>]` entries merges into the
//! stored table, keeps fields Mera does not manage, and never mutates
//! `default_profile` in `config.toml`.

use super::{Result, Settings};
use reqwest::Url;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use toml::Value;

pub const SUPPORTED_PROVIDERS: [&str; 3] = ["openai-responses", "openai-chat", "anthropic"];

/// Supported per-model input modalities exposed in the profile editor.
pub const INPUT_MODALITIES: [&str; 4] = ["text", "image", "audio", "pdf"];

/// Provider whose API rejects a request that does not declare an output cap.
pub const ANTHROPIC_PROVIDER: &str = "anthropic";

/// Vendor preset for one-click provider configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub provider: &'static str,
    pub endpoint: &'static str,
    pub default_model: &'static str,
    pub default_context_window: Option<u32>,
    pub default_max_output_tokens: Option<u32>,
}

/// Built-in vendor presets mirroring common TARS provider setups.
pub const PROVIDER_PRESETS: [ProviderPreset; 6] = [
    ProviderPreset {
        id: "custom",
        label: "Custom",
        provider: "openai-responses",
        endpoint: "",
        default_model: "",
        default_context_window: None,
        default_max_output_tokens: None,
    },
    ProviderPreset {
        id: "openai",
        label: "OpenAI",
        provider: "openai-responses",
        endpoint: "https://api.openai.com/v1",
        default_model: "gpt-4.1",
        default_context_window: Some(1_047_576),
        default_max_output_tokens: Some(32_768),
    },
    ProviderPreset {
        id: "anthropic",
        label: "Anthropic",
        provider: "anthropic",
        endpoint: "https://api.anthropic.com/v1",
        default_model: "claude-sonnet-4-20250514",
        default_context_window: Some(200_000),
        default_max_output_tokens: Some(8_192),
    },
    ProviderPreset {
        id: "deepseek",
        label: "DeepSeek",
        provider: "openai-chat",
        endpoint: "https://api.deepseek.com/v1",
        default_model: "deepseek-chat",
        default_context_window: Some(128_000),
        default_max_output_tokens: Some(8_192),
    },
    ProviderPreset {
        id: "openrouter",
        label: "OpenRouter",
        provider: "openai-chat",
        endpoint: "https://openrouter.ai/api/v1",
        default_model: "anthropic/claude-sonnet-4",
        default_context_window: Some(200_000),
        default_max_output_tokens: Some(8_192),
    },
    ProviderPreset {
        id: "ollama",
        label: "Ollama",
        provider: "openai-chat",
        endpoint: "http://127.0.0.1:11434/v1",
        default_model: "llama3.2",
        default_context_window: Some(128_000),
        default_max_output_tokens: None,
    },
];

/// Per-model token limits and input modality declarations stored under
/// `[profiles.<name>.model_limits."<model_id>"]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelLimitEntry {
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub input_modalities: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelProfileEntry {
    pub name: String,
    pub provider: String,
    pub model: String,
    pub models: Vec<String>,
    pub model_limits: BTreeMap<String, ModelLimitEntry>,
    pub endpoint: Option<String>,
    pub credential: Option<String>,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub timeout_secs: Option<u32>,
    pub max_model_attempts: Option<u32>,
    pub auto_compact: bool,
    pub has_credential: bool,
}

impl ModelProfileEntry {
    pub fn effective_credential_name(&self) -> &str {
        self.credential.as_deref().unwrap_or(&self.name)
    }
}

pub fn valid_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    name.len() <= 64
        && first.is_ascii_alphanumeric()
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn validate_provider(provider: &str) -> Result<()> {
    if SUPPORTED_PROVIDERS.contains(&provider) {
        Ok(())
    } else {
        Err("Choose openai-responses, openai-chat, or anthropic")
    }
}

pub fn validate_endpoint(endpoint: &str) -> Result<()> {
    let parsed = Url::parse(endpoint).map_err(|_| "Invalid model endpoint")?;
    let ok_scheme = parsed.scheme() == "https"
        || (parsed.scheme() == "http" && parsed.host_str() == Some("127.0.0.1"));
    if !ok_scheme
        || parsed.password().is_some()
        || !parsed.username().is_empty()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("Use HTTPS or HTTP on 127.0.0.1 without URL credentials, query or fragment");
    }
    Ok(())
}

/// Protocol request path appended to a base endpoint URL.
pub fn provider_endpoint_path(provider: &str) -> &'static str {
    match provider {
        "openai-responses" => "/responses",
        "openai-chat" => "/chat/completions",
        "anthropic" => "/messages",
        _ => "",
    }
}

/// Remove any known protocol path suffix (`/responses`, `/chat/completions`,
/// `/messages`) and trailing slashes so the endpoint input shows only the base URL.
pub fn strip_endpoint_protocol_suffix(endpoint: &str) -> &str {
    let trimmed = endpoint.trim().trim_end_matches('/');
    for suffix in ["/chat/completions", "/responses", "/messages"] {
        if let Some(prefix) = trimmed.strip_suffix(suffix) {
            return prefix.trim_end_matches('/');
        }
    }
    trimmed
}

/// Build the full request endpoint URL from a base URL and selected API protocol.
pub fn resolve_endpoint(base_endpoint: &str, provider: &str) -> Option<String> {
    let base = strip_endpoint_protocol_suffix(base_endpoint);
    if base.is_empty() {
        return None;
    }
    Some(format!("{base}{}", provider_endpoint_path(provider)))
}

/// Derive the `/models` GET URL from a provider request endpoint.
pub fn models_endpoint(endpoint: &str) -> Result<String> {
    let trimmed = endpoint.trim();
    validate_endpoint(trimmed)?;
    let mut url = Url::parse(trimmed).map_err(|_| "Invalid model endpoint")?;
    let path = url.path().trim_end_matches('/');
    let next_path = if let Some(prefix) = path.strip_suffix("/chat/completions") {
        format!("{prefix}/models")
    } else if let Some(prefix) = path.strip_suffix("/responses") {
        format!("{prefix}/models")
    } else if let Some(prefix) = path.strip_suffix("/messages") {
        format!("{prefix}/models")
    } else if path.ends_with("/models") {
        path.to_owned()
    } else if path.is_empty() {
        "/v1/models".to_owned()
    } else {
        format!("{path}/models")
    };
    url.set_path(&next_path);
    Ok(url.to_string())
}

/// Query `<endpoint>/models` and return sorted, deduplicated model IDs.
pub async fn fetch_models(
    endpoint: &str,
    api_key: Option<&str>,
    provider: &str,
) -> std::result::Result<Vec<String>, String> {
    let url = models_endpoint(endpoint).map_err(str::to_owned)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("Failed to initialize HTTP client: {e}"))?;
    let mut req = client.get(&url);
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        if provider == ANTHROPIC_PROVIDER {
            req = req
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01");
        } else {
            req = req.bearer_auth(key);
        }
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Request to {url} failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("{url} returned HTTP {status}"));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Failed reading /models response: {e}"))?;
    let body: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Invalid /models JSON response: {e}"))?;
    let mut ids: Vec<String> = body
        .get("data")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(serde_json::Value::as_str))
                .map(str::trim)
                .filter(|id| !id.is_empty() && !id.contains(char::is_control))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return Err(format!("No models returned from {url}"));
    }
    Ok(ids)
}

/// Run [`fetch_models`] on a dedicated single-threaded Tokio runtime so GUI
/// executors without a Tokio reactor (such as GPUI) can await the result safely.
pub fn fetch_models_in_thread(
    endpoint: String,
    api_key: Option<String>,
    provider: &'static str,
) -> tokio::sync::oneshot::Receiver<std::result::Result<Vec<String>, String>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("Failed to start HTTP runtime: {e}"))
            .and_then(|rt| rt.block_on(fetch_models(&endpoint, api_key.as_deref(), provider)));
        let _ = tx.send(result);
    });
    rx
}

pub(super) fn read_toml(path: &Path) -> Result<Value> {
    let meta = path
        .symlink_metadata()
        .map_err(|_| "Cannot read TARS config.toml")?;
    if !meta.is_file() {
        return Err("TARS config.toml must be a regular file");
    }
    fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .ok_or("Cannot parse TARS config.toml")
}

fn write_atomic_toml(path: &Path, value: &Value) -> Result<()> {
    let parent = path.parent().ok_or("Invalid TARS config directory")?;
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if !parent.is_dir() {
        builder
            .create(parent)
            .map_err(|_| "Cannot create TARS config directory")?;
    }
    let text = toml::to_string_pretty(value).map_err(|_| "Cannot serialize TARS config.toml")?;
    let mut tmp = tempfile::Builder::new()
        .prefix("config-")
        .tempfile_in(parent)
        .map_err(|_| "Cannot stage TARS config.toml")?;
    tmp.write_all(text.as_bytes())
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|_| "Cannot write TARS config.toml")?;
    tmp.persist(path)
        .map_err(|_| "Cannot persist TARS config.toml")?;
    Ok(())
}

/// The `tars auth` credential name a `[profiles.<name>]` table resolves to: its
/// non-empty `credential` alias when one is stored, else the profile name.
fn profile_credential_name(profile_name: &str, table: Option<&Value>) -> String {
    table
        .and_then(Value::as_table)
        .and_then(|t| t.get("credential"))
        .and_then(Value::as_str)
        .filter(|alias| !alias.is_empty())
        .unwrap_or(profile_name)
        .to_owned()
}

/// Resolve the desktop TARS config directory once: a non-empty `TARS_HOME`
/// environment value, else `~/.tars`.
pub(super) fn default_tars_config_dir() -> Result<PathBuf> {
    if let Some(raw) = std::env::var_os("TARS_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(raw));
    }
    let home = std::env::home_dir().ok_or("Home directory unavailable")?;
    Ok(home.join(".tars"))
}

/// Validate every field of a Model Profile before any config or `tars auth` write,
/// so an invalid entry can never leave a half-written profile or a stray credential.
fn validate_entry(entry: &ModelProfileEntry) -> Result<()> {
    if !valid_identifier(&entry.name) {
        return Err("Profile name must be 1..=64 ASCII letters, digits, '_' or '-'");
    }
    validate_provider(&entry.provider)?;
    if entry.model.trim().is_empty() || entry.model.contains(char::is_control) {
        return Err("Enter a model ID");
    }
    if let Some(endpoint) = entry.endpoint.as_deref().map(str::trim)
        && !endpoint.is_empty()
    {
        validate_endpoint(endpoint)?;
    }
    if let Some(credential) = entry.credential.as_deref()
        && !valid_identifier(credential)
    {
        return Err("Credential name must be 1..=64 ASCII letters, digits, '_' or '-'");
    }
    if entry.context_window == Some(0) {
        return Err("Context window must be a positive token count");
    }
    if entry.max_output_tokens == Some(0) {
        return Err("Max output tokens must be a positive token count");
    }
    if entry.timeout_secs == Some(0) {
        return Err("Timeout must be a positive number of seconds");
    }
    if entry.max_model_attempts == Some(0) {
        return Err("Max retries must be a positive count");
    }
    for limits in entry.model_limits.values() {
        if limits.context_window == Some(0) {
            return Err("Model context window must be a positive token count");
        }
        if limits.max_output_tokens == Some(0) {
            return Err("Model max output tokens must be a positive token count");
        }
    }
    if entry.provider == ANTHROPIC_PROVIDER && entry.max_output_tokens.is_none() {
        return Err("Set Anthropic max_output_tokens (a positive token count) before saving");
    }
    Ok(())
}

impl Settings {
    /// The TARS config directory pinned by this instance (resolved once by
    /// [`Settings::desktop`]); never re-reads the process environment.
    pub fn tars_config_dir(&self) -> Result<PathBuf> {
        Ok(self.tars_home.clone())
    }

    pub fn tars_config_path(&self) -> Result<PathBuf> {
        Ok(self.tars_config_dir()?.join("config.toml"))
    }

    fn auth_command(&self) -> Result<Command> {
        let binary = self.effective_binary()?;
        let config_dir = self.tars_config_dir()?;
        let mut cmd = Command::new(binary);
        cmd.arg("auth")
            .env("TARS_HOME", config_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        Ok(cmd)
    }

    pub fn auth_path(&self) -> Result<PathBuf> {
        let out = self
            .auth_command()?
            .arg("path")
            .output()
            .map_err(|_| "Cannot run `tars auth path`")?;
        if !out.status.success() {
            return Err("`tars auth path` failed");
        }
        let text = String::from_utf8(out.stdout).map_err(|_| "Invalid `tars auth path` output")?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("Empty `tars auth path` output");
        }
        Ok(PathBuf::from(trimmed))
    }

    pub fn auth_list(&self) -> Result<Vec<String>> {
        let out = self
            .auth_command()?
            .args(["list", "--json"])
            .output()
            .map_err(|_| "Cannot run `tars auth list --json`")?;
        if !out.status.success() {
            return Err("`tars auth list --json` failed");
        }
        let parsed: serde_json::Value =
            serde_json::from_slice(&out.stdout).map_err(|_| "Invalid `tars auth list` JSON")?;
        let names = parsed
            .as_array()
            .or_else(|| parsed["credentials"].as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        item.as_str()
                            .or_else(|| item["name"].as_str())
                            .map(str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(names)
    }

    /// Store a secret via `tars auth set <name> --stdin` without ever placing the
    /// secret on argv, in environment variables, or in error messages.
    pub fn auth_set(&self, name: &str, secret: &str) -> Result<()> {
        if !valid_identifier(name) {
            return Err("Credential name must be 1..=64 ASCII letters, digits, '_' or '-'");
        }
        if secret.trim().is_empty() || secret.contains(char::is_control) {
            return Err("Invalid API key");
        }
        let mut cmd = self.auth_command()?;
        cmd.args(["set", name, "--stdin"]).stdin(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|_| "Cannot run `tars auth set --stdin`")?;
        if let Some(mut stdin) = child.stdin.take() {
            let written = stdin
                .write_all(secret.as_bytes())
                .and_then(|_| stdin.write_all(b"\n"))
                .and_then(|_| stdin.flush());
            drop(stdin);
            if written.is_err() {
                let _ = child.wait();
                return Err("Failed to send API key to `tars auth set --stdin`");
            }
        }
        let status = child
            .wait()
            .map_err(|_| "Cannot wait for `tars auth set`")?;
        if !status.success() {
            return Err("`tars auth set` failed");
        }
        Ok(())
    }

    pub fn auth_remove(&self, name: &str) -> Result<()> {
        if !valid_identifier(name) {
            return Err("Credential name must be 1..=64 ASCII letters, digits, '_' or '-'");
        }
        let out = self
            .auth_command()?
            .args(["remove", name])
            .output()
            .map_err(|_| "Cannot run `tars auth remove`")?;
        if !out.status.success() {
            return Err("`tars auth remove` failed");
        }
        Ok(())
    }

    /// Read named `[profiles.<name>]` entries from this instance's
    /// `config.toml` without mutating anything. A positive `max_output_tokens`
    /// is surfaced so the editor can round-trip an existing cap.
    pub fn list_model_profiles(&self) -> Result<Vec<ModelProfileEntry>> {
        let cfg_path = self.tars_config_path()?;
        if !cfg_path.exists() {
            return Ok(Vec::new());
        }
        let doc = read_toml(&cfg_path)?;
        let stored_creds = self.auth_list().unwrap_or_default();
        let Some(profiles) = doc.get("profiles").and_then(Value::as_table) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(profiles.len());
        for (name, item) in profiles {
            let Some(table) = item.as_table() else {
                continue;
            };
            let provider = table
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let model = table
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let endpoint = table
                .get("endpoint")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let credential = table
                .get("credential")
                .and_then(Value::as_str)
                .filter(|alias| !alias.is_empty())
                .map(str::to_owned);
            let context_window = table
                .get("context_window")
                .and_then(Value::as_integer)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0);
            let max_output_tokens = table
                .get("max_output_tokens")
                .and_then(Value::as_integer)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0);
            let auto_compact = table
                .get("auto_compact")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let timeout_secs = table
                .get("timeout_secs")
                .and_then(Value::as_integer)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0);
            let max_model_attempts = table
                .get("max_model_attempts")
                .and_then(Value::as_integer)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0);
            let mut models: Vec<String> = table
                .get("models")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if !model.is_empty() && !models.iter().any(|m| m == &model) {
                models.insert(0, model.clone());
            }
            let mut model_limits = BTreeMap::new();
            if let Some(limits_table) = table.get("model_limits").and_then(Value::as_table) {
                for (model_id, raw_entry) in limits_table {
                    let Some(lt) = raw_entry.as_table() else {
                        continue;
                    };
                    let ctx_win = lt
                        .get("context_window")
                        .and_then(Value::as_integer)
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|n| *n > 0);
                    let max_out = lt
                        .get("max_output_tokens")
                        .and_then(Value::as_integer)
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|n| *n > 0);
                    let input_modalities = lt
                        .get("input_modalities")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    model_limits.insert(
                        model_id.clone(),
                        ModelLimitEntry {
                            context_window: ctx_win,
                            max_output_tokens: max_out,
                            input_modalities,
                        },
                    );
                }
            }
            let cred_name = credential.as_deref().unwrap_or(name.as_str());
            let has_credential = stored_creds.iter().any(|c| c == cred_name);
            out.push(ModelProfileEntry {
                name: name.clone(),
                provider,
                model,
                models,
                model_limits,
                endpoint,
                credential,
                context_window,
                max_output_tokens,
                timeout_secs,
                max_model_attempts,
                auto_compact,
                has_credential,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Save or update a single named `[profiles.<name>]` in this instance's
    /// `config.toml` without ever modifying `default_profile`.
    ///
    /// Validation is complete before anything is written. An existing
    /// `[profiles.<name>]` table is merged in place, so fields Mera does not
    /// manage (including provider-native keys) survive the edit: `provider`,
    /// `model` and `auto_compact` are updated, while `endpoint`,
    /// `context_window` and `max_output_tokens` are set when `Some` and removed
    /// when `None`. An `anthropic` profile must carry a positive
    /// `max_output_tokens`, because the provider rejects a request without an
    /// output cap.
    ///
    /// Credential resolution: an explicit `entry.credential` wins, except that
    /// a stored alias differing from the profile name is never replaced by the
    /// profile name itself. When `api_key` is provided it is stored first via
    /// `tars auth set <effective name> --stdin` (fail-closed); the effective
    /// name is the resolved alias, else the profile name. A `credential` key is
    /// written only when an alias exists or a key is stored, so a new profile
    /// without a key keeps TARS' own default credential name.
    pub fn save_model_profile(
        &self,
        entry: &ModelProfileEntry,
        api_key: Option<&str>,
    ) -> Result<()> {
        validate_entry(entry)?;
        let endpoint = entry
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let cfg_path = self.tars_config_path()?;
        let mut doc = if cfg_path.exists() {
            read_toml(&cfg_path)?
        } else {
            let mut root = toml::map::Map::new();
            root.insert("version".into(), Value::Integer(1));
            Value::Table(root)
        };
        let stored_alias = doc
            .get("profiles")
            .and_then(|profiles| profiles.get(entry.name.as_str()))
            .and_then(Value::as_table)
            .and_then(|table| table.get("credential"))
            .and_then(Value::as_str)
            .filter(|alias| !alias.is_empty())
            .map(str::to_owned);
        // A stored alias that differs from the profile name is authoritative:
        // a caller filling the alias field with the profile name cannot clobber
        // the credential the profile already points at.
        let requested_alias = entry.credential.clone().filter(|alias| {
            !(*alias == entry.name
                && stored_alias
                    .as_deref()
                    .is_some_and(|stored| stored != alias))
        });
        let alias = requested_alias.or(stored_alias);
        let secret = api_key.filter(|s| !s.is_empty());
        let credential_name = alias.clone().unwrap_or_else(|| entry.name.clone());
        if let Some(secret) = secret {
            self.auth_set(&credential_name, secret)?;
        }

        let root = doc.as_table_mut().ok_or("Invalid TARS config.toml root")?;
        // Never overwrite or create `default_profile` on an existing config.
        let profiles = root
            .entry("profiles".to_owned())
            .or_insert_with(|| Value::Table(toml::map::Map::new()))
            .as_table_mut()
            .ok_or("Invalid [profiles] table in TARS config.toml")?;
        if !profiles.contains_key(entry.name.as_str()) {
            profiles.insert(entry.name.clone(), Value::Table(toml::map::Map::new()));
        }
        let table = profiles
            .get_mut(entry.name.as_str())
            .and_then(Value::as_table_mut)
            .ok_or("Invalid profile entry in TARS config.toml")?;
        table.insert("provider".into(), Value::String(entry.provider.clone()));
        table.insert("model".into(), Value::String(entry.model.trim().to_owned()));
        table.insert("auto_compact".into(), Value::Boolean(entry.auto_compact));
        match endpoint {
            Some(endpoint) => {
                table.insert("endpoint".into(), Value::String(endpoint.to_owned()));
            }
            None => {
                table.remove("endpoint");
            }
        }
        for (key, limit) in [
            ("context_window", entry.context_window),
            ("max_output_tokens", entry.max_output_tokens),
            ("timeout_secs", entry.timeout_secs),
            ("max_model_attempts", entry.max_model_attempts),
        ] {
            match limit {
                Some(limit) => {
                    table.insert(key.into(), Value::Integer(i64::from(limit)));
                }
                None => {
                    table.remove(key);
                }
            }
        }
        let mut models_list: Vec<String> = entry
            .models
            .iter()
            .map(|m| m.trim())
            .filter(|m| !m.is_empty() && !m.contains(char::is_control))
            .map(str::to_owned)
            .collect();
        let active_model = entry.model.trim();
        if !active_model.is_empty() && !models_list.iter().any(|m| m == active_model) {
            models_list.insert(0, active_model.to_owned());
        }
        if !models_list.is_empty() {
            table.insert(
                "models".into(),
                Value::Array(models_list.into_iter().map(Value::String).collect()),
            );
        }
        if !entry.model_limits.is_empty() {
            let limits_table = table
                .entry("model_limits".to_owned())
                .or_insert_with(|| Value::Table(toml::map::Map::new()))
                .as_table_mut()
                .ok_or("Invalid [profiles.<name>.model_limits] table in TARS config.toml")?;
            for (model_id, limits) in &entry.model_limits {
                let model_table = limits_table
                    .entry(model_id.clone())
                    .or_insert_with(|| Value::Table(toml::map::Map::new()))
                    .as_table_mut()
                    .ok_or("Invalid model_limits entry in TARS config.toml")?;
                match limits.context_window {
                    Some(v) => {
                        model_table.insert("context_window".into(), Value::Integer(i64::from(v)));
                    }
                    None => {
                        model_table.remove("context_window");
                    }
                }
                match limits.max_output_tokens {
                    Some(v) => {
                        model_table
                            .insert("max_output_tokens".into(), Value::Integer(i64::from(v)));
                    }
                    None => {
                        model_table.remove("max_output_tokens");
                    }
                }
                if limits.input_modalities.is_empty() {
                    model_table.remove("input_modalities");
                } else {
                    model_table.insert(
                        "input_modalities".into(),
                        Value::Array(
                            limits
                                .input_modalities
                                .iter()
                                .cloned()
                                .map(Value::String)
                                .collect(),
                        ),
                    );
                }
            }
        }
        if alias.is_some() || secret.is_some() {
            table.insert("credential".into(), Value::String(credential_name));
        }
        write_atomic_toml(&cfg_path, &doc)
    }

    /// Remove a named Model Profile from `config.toml` without touching
    /// `default_profile` (refuses to delete the currently configured `default_profile`).
    ///
    /// `remove_credential` only deletes the credential the profile resolved to
    /// (its `credential` alias when present, else the profile name), and only
    /// when no remaining profile still resolves to that same credential name:
    /// several profiles may share one `tars auth` alias, so removing one of
    /// them must never delete a credential the others still need.
    pub fn remove_model_profile(&self, name: &str, remove_credential: bool) -> Result<()> {
        if !valid_identifier(name) {
            return Err("Invalid profile name");
        }
        let cfg_path = self.tars_config_path()?;
        if !cfg_path.exists() {
            return Err("No TARS config.toml found");
        }
        let mut doc = read_toml(&cfg_path)?;
        let root = doc.as_table_mut().ok_or("Invalid TARS config.toml root")?;
        if root.get("default_profile").and_then(Value::as_str) == Some(name) {
            return Err("Cannot remove the global default_profile from Mera");
        }
        let removed = root
            .get_mut("profiles")
            .and_then(Value::as_table_mut)
            .and_then(|profiles| profiles.remove(name))
            .ok_or("Profile not found")?;
        let cred = profile_credential_name(name, Some(&removed));
        let still_referenced =
            root.get("profiles")
                .and_then(Value::as_table)
                .is_some_and(|profiles| {
                    profiles
                        .iter()
                        .any(|(other, table)| profile_credential_name(other, Some(table)) == cred)
                });
        write_atomic_toml(&cfg_path, &doc)?;
        if remove_credential && !still_referenced {
            let _ = self.auth_remove(&cred);
        }
        Ok(())
    }

    /// Read the global `default_profile` name for display.
    pub fn global_default_profile(&self) -> Option<String> {
        let cfg_path = self.tars_config_path().ok()?;
        let doc = read_toml(&cfg_path).ok()?;
        doc.get("default_profile")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    /// Explicitly update the global `default_profile` in `config.toml`.
    /// Rejects unknown profile names and leaves all other fields untouched.
    pub fn set_global_default_profile(&self, name: &str) -> Result<()> {
        if !valid_identifier(name) {
            return Err("Invalid profile name");
        }
        let cfg_path = self.tars_config_path()?;
        if !cfg_path.exists() {
            return Err("No TARS config.toml found");
        }
        let mut doc = read_toml(&cfg_path)?;
        let root = doc.as_table_mut().ok_or("Invalid TARS config.toml root")?;
        let exists = root
            .get("profiles")
            .and_then(Value::as_table)
            .is_some_and(|profiles| profiles.contains_key(name));
        if !exists {
            return Err("Profile not found");
        }
        root.insert("default_profile".into(), Value::String(name.to_owned()));
        write_atomic_toml(&cfg_path, &doc)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn set_global_default_profile_switches_existing_profile_and_rejects_missing() {
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), Some(EXISTING_CONFIG), &["claude-work"]);
        assert_eq!(
            fx.settings.global_default_profile().as_deref(),
            Some("keep-me")
        );
        assert!(fx.settings.set_global_default_profile("missing").is_err());
        assert_eq!(
            fx.settings.global_default_profile().as_deref(),
            Some("keep-me")
        );
        fx.settings
            .set_global_default_profile("anthropic-work")
            .unwrap();
        assert_eq!(
            fx.settings.global_default_profile().as_deref(),
            Some("anthropic-work")
        );
    }

    #[test]
    fn save_model_profile_round_trip_keeps_default_profile_and_rejects_bad_provider_or_endpoint() {
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), Some(EXISTING_CONFIG), &["claude-work"]);

        // Anthropic is a supported provider, the key goes over stdin (never argv),
        // and the existing global default_profile survives the save.
        let secret = "sk-ant-another-super-secret-value";
        fx.settings
            .save_model_profile(&anthropic_entry("anthropic-work", Some(8192)), Some(secret))
            .unwrap();
        assert_eq!(fx.argv().trim(), "auth set claude-work --stdin");
        assert!(!fx.argv().contains(secret), "secret leaked onto argv");
        assert_eq!(fx.stdin().trim(), secret);
        assert!(
            !fs::read_to_string(fx.config_path())
                .unwrap()
                .contains(secret)
        );
        let saved = fx.config();
        assert_eq!(saved["default_profile"].as_str(), Some("keep-me"));
        assert_eq!(
            saved["profiles"]["anthropic-work"]["provider"].as_str(),
            Some("anthropic")
        );
        assert_eq!(
            saved["profiles"]["anthropic-work"]["max_output_tokens"].as_integer(),
            Some(8192)
        );
        assert_eq!(
            saved["profiles"]["keep-me"]["model"].as_str(),
            Some("gpt-keep")
        );

        // Unsupported providers and unusable endpoints are rejected before any
        // config write, leaving the stored file and `tars auth` untouched.
        let mut bad_provider = anthropic_entry("other", Some(1024));
        bad_provider.provider = "unknown".into();
        let err = fx
            .settings
            .save_model_profile(&bad_provider, None)
            .unwrap_err();
        assert!(err.contains("openai-responses"), "unexpected error: {err}");
        for endpoint in [
            "http://remote.example/v1",
            "https://user:pass@api.example/v1",
            "https://api.example/v1?key=1",
        ] {
            let mut entry = anthropic_entry("other", Some(1024));
            entry.endpoint = Some(endpoint.into());
            let err = fx.settings.save_model_profile(&entry, None).unwrap_err();
            assert!(
                err.contains("HTTPS"),
                "unexpected error for {endpoint}: {err}"
            );
        }
        assert_eq!(fx.config(), saved);
        assert_eq!(fx.argv().trim(), "auth set claude-work --stdin");
        assert_eq!(fx.stdin().trim(), secret);
    }

    #[test]
    fn removing_a_profile_whose_credential_is_shared_keeps_the_credential_and_default_profile() {
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), Some(SHARED_CREDENTIAL_CONFIG), &["shared-key"]);
        fx.settings
            .remove_model_profile("anthropic-work", true)
            .unwrap();

        // No `tars auth remove`: the alias is still referenced by `keep-me`.
        assert!(
            !fx.argv().contains("remove"),
            "shared credential was removed: {}",
            fx.argv()
        );
        let doc = fx.config();
        assert!(doc["profiles"].get("anthropic-work").is_none());
        assert_eq!(doc["default_profile"].as_str(), Some("keep-me"));
        assert_eq!(
            doc["profiles"]["keep-me"]["credential"].as_str(),
            Some("shared-key")
        );
        assert_eq!(
            doc["profiles"]["keep-me"]["model"].as_str(),
            Some("gpt-keep")
        );
        // Unrelated profiles are untouched.
        assert_eq!(
            doc["profiles"]["solo"]["credential"].as_str(),
            Some("solo-key")
        );
    }

    #[test]
    fn removing_a_profile_keeps_a_credential_another_profile_resolves_by_name() {
        let config = r#"version = 1

[profiles.alias-holder]
provider = "openai-chat"
model = "gpt-5"
credential = "by-name"

[profiles.by-name]
provider = "openai-chat"
model = "gpt-5-mini"
"#;
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), Some(config), &["by-name"]);
        fx.settings
            .remove_model_profile("alias-holder", true)
            .unwrap();

        // `by-name` resolves to the same credential through its own profile
        // name, so the alias must survive the removal.
        assert!(
            !fx.argv().contains("remove"),
            "credential still used by name was removed: {}",
            fx.argv()
        );
        let doc = fx.config();
        assert!(doc["profiles"].get("alias-holder").is_none());
        assert_eq!(
            doc["profiles"]["by-name"]["model"].as_str(),
            Some("gpt-5-mini")
        );
    }

    #[test]
    fn removing_the_last_profile_with_a_unique_credential_removes_it_via_auth() {
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), Some(SHARED_CREDENTIAL_CONFIG), &["solo-key"]);
        // An explicit alias is removed under the alias name, not the profile name.
        fx.settings.remove_model_profile("solo", true).unwrap();
        // Without an alias the credential name defaults to the profile name.
        fx.settings.remove_model_profile("plain", true).unwrap();
        assert_eq!(
            fx.argv().trim(),
            "auth remove solo-key
auth remove plain"
        );
        let doc = fx.config();
        assert!(doc["profiles"].get("solo").is_none());
        assert!(doc["profiles"].get("plain").is_none());
        assert_eq!(doc["default_profile"].as_str(), Some("keep-me"));
        assert_eq!(
            doc["profiles"]["keep-me"]["credential"].as_str(),
            Some("shared-key")
        );
    }

    #[test]
    fn removing_a_profile_without_remove_credential_never_calls_tars_auth() {
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), Some(SHARED_CREDENTIAL_CONFIG), &["solo-key"]);
        fx.settings.remove_model_profile("solo", false).unwrap();
        assert_eq!(fx.argv(), "");
        assert!(fx.config()["profiles"].get("solo").is_none());
    }

    /// Stored instance with two profiles, a global `default_profile` Mera must
    /// leave alone, an Anthropic credential alias, and provider-native fields
    /// the settings UI does not manage.
    const EXISTING_CONFIG: &str = r#"version = 1
default_profile = "keep-me"

[profiles.keep-me]
provider = "openai-chat"
model = "gpt-keep"

[profiles.anthropic-work]
provider = "anthropic"
model = "claude-sonnet-4"
endpoint = "https://api.anthropic.com/v1/messages"
credential = "claude-work"
context_window = 200000
max_output_tokens = 8192
auto_compact = true
native_flag = "keep"

[profiles.anthropic-work.headers]
x-native = "keep"
"#;

    /// Profiles that share one `tars auth` credential alias, plus one profile
    /// with a unique alias and one whose credential name defaults to its own name.
    const SHARED_CREDENTIAL_CONFIG: &str = r#"version = 1
default_profile = "keep-me"

[profiles.keep-me]
provider = "openai-chat"
model = "gpt-keep"
credential = "shared-key"

[profiles.anthropic-work]
provider = "anthropic"
model = "claude-sonnet-4"
max_output_tokens = 8192
credential = "shared-key"

[profiles.solo]
provider = "openai-chat"
model = "gpt-5"
credential = "solo-key"

[profiles.plain]
provider = "openai-chat"
model = "gpt-5-mini"
"#;

    /// One isolated TARS instance: `config.toml` inside its own `tars_home`,
    /// plus a fake `tars` binary that logs argv and stdin instead of storing
    /// any real credential.
    struct Fixture {
        settings: Settings,
        argv_log: PathBuf,
        stdin_log: PathBuf,
    }

    fn fixture(temp: &Path, config: Option<&str>, credentials: &[&str]) -> Fixture {
        let tars_home = temp.join("tars-home");
        fs::create_dir_all(&tars_home).unwrap();
        if let Some(text) = config {
            fs::write(tars_home.join("config.toml"), text).unwrap();
        }
        let argv_log = temp.join("argv.log");
        let stdin_log = temp.join("stdin.log");
        let fake_tars = temp.join("fake-tars");
        let listed = serde_json::to_string(credentials).unwrap();
        fs::write(
            &fake_tars,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> '{argv}'
if [ "$2" = "set" ]; then
  cat >> '{stdin}'
elif [ "$2" = "list" ]; then
  echo '{listed}'
elif [ "$2" = "path" ]; then
  echo "$TARS_HOME/credentials.toml"
fi
"#,
                argv = argv_log.display(),
                stdin = stdin_log.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_tars, fs::Permissions::from_mode(0o755)).unwrap();
        let home = temp.join("mera-tars");
        fs::create_dir_all(&home).unwrap();
        let settings = Settings {
            folder: None,
            access: Default::default(),
            binary: fake_tars,
            home,
            app_data: temp.join("app"),
            tars_home,
        };
        Fixture {
            settings,
            argv_log,
            stdin_log,
        }
    }

    impl Fixture {
        fn config_path(&self) -> PathBuf {
            self.settings.tars_home.join("config.toml")
        }
        fn config(&self) -> Value {
            read_toml(&self.config_path()).unwrap()
        }
        fn argv(&self) -> String {
            fs::read_to_string(&self.argv_log).unwrap_or_default()
        }
        fn stdin(&self) -> String {
            fs::read_to_string(&self.stdin_log).unwrap_or_default()
        }
    }

    fn anthropic_entry(name: &str, max_output_tokens: Option<u32>) -> ModelProfileEntry {
        ModelProfileEntry {
            name: name.to_owned(),
            provider: "anthropic".into(),
            model: "claude-sonnet-4".into(),
            models: Vec::new(),
            model_limits: BTreeMap::new(),
            endpoint: Some("https://api.anthropic.com/v1/messages".into()),
            credential: None,
            context_window: Some(200_000),
            max_output_tokens,
            timeout_secs: None,
            max_model_attempts: None,
            auto_compact: true,
            has_credential: true,
        }
    }

    #[test]
    fn editing_an_anthropic_profile_preserves_alias_native_fields_and_output_cap() {
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), Some(EXISTING_CONFIG), &["claude-work"]);
        fx.settings
            .save_model_profile(&anthropic_entry("anthropic-work", Some(8192)), None)
            .unwrap();

        let doc = fx.config();
        assert_eq!(doc["default_profile"].as_str(), Some("keep-me"));
        assert_eq!(doc["version"].as_integer(), Some(1));
        assert_eq!(
            doc["profiles"]["keep-me"]["model"].as_str(),
            Some("gpt-keep")
        );
        let profile = &doc["profiles"]["anthropic-work"];
        assert_eq!(profile["provider"].as_str(), Some("anthropic"));
        assert_eq!(profile["model"].as_str(), Some("claude-sonnet-4"));
        assert_eq!(
            profile["endpoint"].as_str(),
            Some("https://api.anthropic.com/v1/messages")
        );
        assert_eq!(profile["credential"].as_str(), Some("claude-work"));
        assert_eq!(profile["context_window"].as_integer(), Some(200_000));
        assert_eq!(profile["max_output_tokens"].as_integer(), Some(8192));
        assert_eq!(profile["auto_compact"].as_bool(), Some(true));
        assert_eq!(profile["native_flag"].as_str(), Some("keep"));
        assert_eq!(profile["headers"]["x-native"].as_str(), Some("keep"));
        // No key was entered, so `tars auth` was never invoked.
        assert_eq!(fx.argv(), "");
        assert_eq!(fx.stdin(), "");
    }

    #[test]
    fn anthropic_save_without_max_output_tokens_is_rejected_before_any_write() {
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), Some(EXISTING_CONFIG), &["claude-work"]);
        let before = fs::read(fx.config_path()).unwrap();
        let entry = anthropic_entry("anthropic-work", None);
        let err = fx
            .settings
            .save_model_profile(&entry, Some("sk-never-stored"))
            .unwrap_err();
        assert!(err.contains("max_output_tokens"), "unexpected error: {err}");
        assert_eq!(fs::read(fx.config_path()).unwrap(), before);
        assert_eq!(fx.argv(), "");
        assert_eq!(fx.stdin(), "");

        // A zero cap is not "present": Anthropic needs a positive token count,
        // and the rejection is just as side-effect free.
        let entry = anthropic_entry("anthropic-work", Some(0));
        let err = fx
            .settings
            .save_model_profile(&entry, Some("sk-never-stored"))
            .unwrap_err();
        assert!(err.contains("positive"), "unexpected error: {err}");
        assert_eq!(fs::read(fx.config_path()).unwrap(), before);
        assert_eq!(fx.argv(), "");
        assert_eq!(fx.stdin(), "");
    }

    #[test]
    fn saving_a_key_uses_the_profile_name_for_a_new_profile_and_the_stored_alias_otherwise() {
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), None, &[]);
        let entry = ModelProfileEntry {
            name: "fresh-profile".into(),
            provider: "openai-chat".into(),
            model: "gpt-5".into(),
            models: Vec::new(),
            model_limits: BTreeMap::new(),
            endpoint: None,
            credential: None,
            context_window: Some(128_000),
            max_output_tokens: Some(4096),
            timeout_secs: None,
            max_model_attempts: None,
            auto_compact: false,
            has_credential: false,
        };
        let secret = "sk-fresh-secret-value";
        fx.settings
            .save_model_profile(&entry, Some(secret))
            .unwrap();
        assert_eq!(fx.argv().trim(), "auth set fresh-profile --stdin");
        assert!(!fx.argv().contains(secret), "secret leaked onto argv");
        assert_eq!(fx.stdin().trim(), secret);
        let doc = fx.config();
        assert_eq!(doc["version"].as_integer(), Some(1));
        assert!(doc.get("default_profile").is_none());
        let profile = &doc["profiles"]["fresh-profile"];
        assert_eq!(profile["provider"].as_str(), Some("openai-chat"));
        assert_eq!(profile["credential"].as_str(), Some("fresh-profile"));
        assert_eq!(profile["context_window"].as_integer(), Some(128_000));
        assert_eq!(profile["max_output_tokens"].as_integer(), Some(4096));
        assert_eq!(profile["auto_compact"].as_bool(), Some(false));
        assert!(profile.get("endpoint").is_none());

        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), Some(EXISTING_CONFIG), &["claude-work"]);
        let secret = "sk-ant-replacement-secret";
        fx.settings
            .save_model_profile(&anthropic_entry("anthropic-work", Some(8192)), Some(secret))
            .unwrap();
        assert_eq!(fx.argv().trim(), "auth set claude-work --stdin");
        assert!(!fx.argv().contains(secret), "secret leaked onto argv");
        assert_eq!(fx.stdin().trim(), secret);
        let doc = fx.config();
        assert_eq!(
            doc["profiles"]["anthropic-work"]["credential"].as_str(),
            Some("claude-work")
        );
        assert_eq!(
            doc["profiles"]["anthropic-work"]["max_output_tokens"].as_integer(),
            Some(8192)
        );
        assert_eq!(doc["default_profile"].as_str(), Some("keep-me"));
    }

    #[test]
    fn profile_name_never_replaces_a_differing_stored_credential_alias() {
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), Some(EXISTING_CONFIG), &["claude-work"]);
        // A caller that fills the alias field with the profile name.
        let mut entry = anthropic_entry("anthropic-work", Some(8192));
        entry.credential = Some("anthropic-work".into());
        let secret = "sk-another-secret";
        fx.settings
            .save_model_profile(&entry, Some(secret))
            .unwrap();
        assert_eq!(fx.argv().trim(), "auth set claude-work --stdin");
        assert_eq!(fx.stdin().trim(), secret);
        let doc = fx.config();
        assert_eq!(
            doc["profiles"]["anthropic-work"]["credential"].as_str(),
            Some("claude-work")
        );
        assert_eq!(doc["default_profile"].as_str(), Some("keep-me"));
    }

    #[test]
    fn new_profile_without_key_or_alias_leaves_the_credential_to_tars() {
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), None, &[]);
        let entry = ModelProfileEntry {
            name: "local-profile".into(),
            provider: "openai-responses".into(),
            model: "gpt-5".into(),
            models: Vec::new(),
            model_limits: BTreeMap::new(),
            endpoint: Some("http://127.0.0.1:8080/v1/responses".into()),
            credential: None,
            context_window: None,
            max_output_tokens: Some(1024),
            timeout_secs: None,
            max_model_attempts: None,
            auto_compact: true,
            has_credential: false,
        };
        fx.settings.save_model_profile(&entry, None).unwrap();
        let doc = fx.config();
        let profile = &doc["profiles"]["local-profile"];
        assert!(profile.get("credential").is_none());
        assert!(profile.get("context_window").is_none());
        assert_eq!(profile["max_output_tokens"].as_integer(), Some(1024));
        assert_eq!(
            profile["endpoint"].as_str(),
            Some("http://127.0.0.1:8080/v1/responses")
        );
        assert_eq!(fx.argv(), "");
        assert_eq!(fx.stdin(), "");
    }

    #[test]
    fn list_model_profiles_surfaces_output_caps_and_credential_aliases() {
        let config = r#"version = 1

[profiles.anthropic-work]
provider = "anthropic"
model = "claude-sonnet-4"
credential = "claude-work"
context_window = 200000
max_output_tokens = 8192

[profiles.named-key]
provider = "openai-chat"
model = "gpt-5"
max_output_tokens = 0

[profiles.starved]
provider = "openai-responses"
model = "gpt-ghost"
credential = "missing-key"
max_output_tokens = -1

[profiles.blank-alias]
provider = "openai-chat"
model = "gpt-blank"
credential = ""
"#;
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), Some(config), &["claude-work", "named-key"]);
        let entries = fx.settings.list_model_profiles().unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            ["anthropic-work", "blank-alias", "named-key", "starved"]
        );

        let anthropic = &entries[0];
        assert_eq!(anthropic.max_output_tokens, Some(8192));
        assert_eq!(anthropic.context_window, Some(200_000));
        assert_eq!(anthropic.credential.as_deref(), Some("claude-work"));
        assert!(anthropic.has_credential);
        assert_eq!(anthropic.effective_credential_name(), "claude-work");

        // An empty alias falls back to the profile name instead of `""`.
        let blank = &entries[1];
        assert_eq!(blank.credential, None);
        assert!(!blank.has_credential);
        assert_eq!(blank.effective_credential_name(), "blank-alias");

        // Credential name defaults to the profile name; a zero cap is ignored.
        let named = &entries[2];
        assert_eq!(named.max_output_tokens, None);
        assert!(named.has_credential);
        assert_eq!(named.effective_credential_name(), "named-key");

        // A negative cap is ignored and an unknown alias is reported as missing.
        let starved = &entries[3];
        assert_eq!(starved.max_output_tokens, None);
        assert!(!starved.has_credential);
        assert_eq!(starved.effective_credential_name(), "missing-key");
    }

    #[test]
    fn legacy_desktop_migration_carries_the_output_cap_and_leaves_legacy_files_alone() {
        let temp = tempfile::tempdir().unwrap();
        let fx = fixture(temp.path(), None, &["anthropic-legacy"]);
        let legacy_cfg = fx.settings.home.join("desktop.toml");
        let legacy_key = fx.settings.home.join("desktop-key-abc");
        fs::write(
            &legacy_cfg,
            "version = 1\nkey_file = \"desktop-key-abc\"\ndefault_profile = \"mera\"\n\
             [profiles.mera]\nprovider = \"anthropic\"\nmodel = \"claude-sonnet-4\"\n\
             endpoint = \"https://api.anthropic.com/v1/messages\"\ncontext_window = 200000\n\
             max_output_tokens = 8192\nauto_compact = false\n",
        )
        .unwrap();
        fs::write(
            &legacy_key,
            "[credentials.mera]\napi_key = \"sk-legacy-secret\"\n",
        )
        .unwrap();
        fs::set_permissions(&legacy_key, fs::Permissions::from_mode(0o600)).unwrap();
        let legacy_cfg_bytes = fs::read(&legacy_cfg).unwrap();
        let legacy_key_bytes = fs::read(&legacy_key).unwrap();

        fx.settings
            .migrate_legacy_desktop_profile("anthropic-legacy")
            .unwrap();

        // Legacy install files stay byte-identical: Mera never rewrites or deletes them.
        assert_eq!(fs::read(&legacy_cfg).unwrap(), legacy_cfg_bytes);
        assert_eq!(fs::read(&legacy_key).unwrap(), legacy_key_bytes);
        let doc = fx.config();
        let profile = &doc["profiles"]["anthropic-legacy"];
        assert_eq!(profile["provider"].as_str(), Some("anthropic"));
        assert_eq!(profile["model"].as_str(), Some("claude-sonnet-4"));
        assert_eq!(
            profile["endpoint"].as_str(),
            Some("https://api.anthropic.com/v1/messages")
        );
        assert_eq!(profile["context_window"].as_integer(), Some(200_000));
        assert_eq!(profile["max_output_tokens"].as_integer(), Some(8192));
        assert_eq!(profile["auto_compact"].as_bool(), Some(false));
        assert_eq!(profile["credential"].as_str(), Some("anthropic-legacy"));
        // The global default_profile is never invented or edited by migration.
        assert!(doc.get("default_profile").is_none());
        assert_eq!(fx.argv().trim(), "auth set anthropic-legacy --stdin");
        assert!(
            !fx.argv().contains("sk-legacy-secret"),
            "secret leaked onto argv"
        );
        assert_eq!(fx.stdin().trim(), "sk-legacy-secret");
    }

    #[test]
    fn resolve_endpoint_appends_protocol_suffix_and_strips_existing() {
        assert_eq!(
            resolve_endpoint("https://api.openai.com/v1", "openai-responses").as_deref(),
            Some("https://api.openai.com/v1/responses")
        );
        assert_eq!(
            resolve_endpoint("https://api.openai.com/v1/responses", "openai-chat").as_deref(),
            Some("https://api.openai.com/v1/chat/completions")
        );
        assert_eq!(
            resolve_endpoint("https://api.anthropic.com/v1/", "anthropic").as_deref(),
            Some("https://api.anthropic.com/v1/messages")
        );
        assert_eq!(
            strip_endpoint_protocol_suffix("https://openrouter.ai/api/v1/chat/completions"),
            "https://openrouter.ai/api/v1"
        );
        assert_eq!(resolve_endpoint("   ", "openai-chat"), None);
    }
}
