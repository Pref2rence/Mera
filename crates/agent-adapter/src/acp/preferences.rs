//! Desktop-only metadata (trusted `tars` binary path) and clean transition from
//! legacy `desktop.toml` / `desktop-key-*` installs to native `~/.tars/config.toml`
//! + `tars auth`. Never silently deletes legacy user files.

use super::{
    Result, Settings,
    tars_config::{ModelProfileEntry, read_toml},
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use toml::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelFields {
    pub provider: String,
    pub model: String,
    pub context_window: Option<u32>,
    pub auto_compact: bool,
    pub endpoint: String,
}

/// Summary of a detected legacy `desktop.toml` / `desktop-key-*` installation.
/// Read-only; Mera never deletes these files automatically.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyDesktopInfo {
    pub config_path: PathBuf,
    pub model: String,
    pub provider: String,
    pub endpoint: String,
    pub has_key_file: bool,
    pub extra_models: usize,
    pub key_file_count: usize,
}

fn legacy_key_path(home: &Path, config: &Value) -> Result<PathBuf> {
    let name = config
        .get("key_file")
        .and_then(Value::as_str)
        .filter(|s| {
            s.starts_with("desktop-key-")
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .ok_or("Invalid desktop credential reference")?;
    Ok(home.join(name))
}

fn read_legacy_key(path: &Path) -> Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = path
            .symlink_metadata()
            .map_err(|_| "Missing legacy desktop key file")?;
        if !meta.is_file() || meta.permissions().mode() & 0o777 != 0o600 {
            return Err("Legacy key file must be a regular 0600 file");
        }
    }
    let creds = read_toml(path)?;
    creds
        .get("credentials")
        .and_then(|c| c.get("mera"))
        .and_then(|c| c.get("api_key"))
        .and_then(Value::as_str)
        .filter(|k| !k.is_empty())
        .map(str::to_owned)
        .ok_or("Missing API key in legacy desktop key file")
}

fn count_legacy_keys(home: &Path) -> usize {
    fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("desktop-key-"))
        })
        .count()
}

fn binary_file(home: &Path) -> PathBuf {
    home.join("tars-binary")
}

impl Settings {
    /// Resolve the trusted `tars` executable path (env override > saved desktop metadata > default).
    pub fn effective_binary(&self) -> Result<PathBuf> {
        if std::env::var_os("MERA_TARS_BIN").is_some() {
            return Ok(self.binary.clone());
        }
        let meta_path = binary_file(&self.home);
        if let Ok(raw) = fs::read_to_string(&meta_path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                if p.is_absolute() {
                    return Ok(p);
                }
            }
        }
        let legacy = self.home.join("desktop.toml");
        if legacy.is_file()
            && !legacy.is_symlink()
            && let Ok(doc) = read_toml(&legacy)
            && let Some(raw) = doc.get("binary").and_then(Value::as_str)
        {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                return Ok(p);
            }
        }
        Ok(self.binary.clone())
    }

    /// Persist the desktop-only trusted `tars` executable path in Mera's own storage.
    pub fn save_binary(&self, binary: &Path) -> Result<()> {
        if std::env::var_os("MERA_TARS_BIN").is_some() && binary != self.binary {
            return Err("MERA_TARS_BIN overrides the executable");
        }
        if !binary.is_absolute() || !binary.is_file() {
            return Err("Choose an absolute path to a trusted TARS executable");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if binary
                .metadata()
                .map_err(|_| "Cannot inspect TARS executable")?
                .permissions()
                .mode()
                & 0o111
                == 0
            {
                return Err("TARS file is not executable");
            }
        }
        if !self.home.is_absolute()
            || self.home.is_symlink()
            || self.home.starts_with(&self.app_data)
        {
            return Err("Use a private Mera TARS home outside app data");
        }
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        if !self.home.is_dir() {
            builder
                .create(&self.home)
                .map_err(|_| "Cannot create Mera TARS home")?;
        }
        let target = binary_file(&self.home);
        let text = format!("{}\n", binary.to_str().ok_or("Invalid executable path")?);
        let mut tmp = tempfile::Builder::new()
            .prefix("binary-")
            .tempfile_in(&self.home)
            .map_err(|_| "Cannot stage executable path")?;
        tmp.write_all(text.as_bytes())
            .and_then(|_| tmp.as_file().sync_all())
            .map_err(|_| "Cannot write executable path")?;
        tmp.persist(target)
            .map_err(|_| "Cannot save executable path")?;
        Ok(())
    }

    /// Detect a legacy `desktop.toml` / `desktop-key-*` installation without modifying or deleting it.
    pub fn legacy_desktop_install(&self) -> Option<LegacyDesktopInfo> {
        let config_path = self.home.join("desktop.toml");
        let meta = config_path.symlink_metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        let doc = read_toml(&config_path).ok()?;
        let default = doc.get("default_profile").and_then(Value::as_str)?;
        let prof = doc.get("profiles")?.get(default)?;
        let provider = prof.get("provider").and_then(Value::as_str)?.to_owned();
        let model = prof.get("model").and_then(Value::as_str)?.to_owned();
        let endpoint = prof
            .get("endpoint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let has_key_file = legacy_key_path(&self.home, &doc)
            .ok()
            .is_some_and(|p| p.is_file());
        let extra_models = doc
            .get("other_models")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        Some(LegacyDesktopInfo {
            config_path,
            model,
            provider,
            endpoint,
            has_key_file,
            extra_models,
            key_file_count: count_legacy_keys(&self.home),
        })
    }

    /// Explicitly migrate the active model from legacy `desktop.toml` + `desktop-key-*`
    /// into a named profile in this instance's `config.toml` and `tars auth`.
    ///
    /// Carries provider, model, endpoint, context window, output cap and auto
    /// compaction. Never modifies global `default_profile`, and never rewrites or
    /// deletes the legacy install files.
    pub fn migrate_legacy_desktop_profile(&self, target_profile: &str) -> Result<()> {
        let config_path = self.home.join("desktop.toml");
        if !config_path.is_file() || config_path.is_symlink() {
            return Err("No legacy desktop.toml found");
        }
        let doc = read_toml(&config_path)?;
        let default = doc
            .get("default_profile")
            .and_then(Value::as_str)
            .ok_or("Invalid legacy desktop.toml")?;
        let prof = doc
            .get("profiles")
            .and_then(|p| p.get(default))
            .ok_or("Missing profile in legacy desktop.toml")?;
        let provider = prof
            .get("provider")
            .and_then(Value::as_str)
            .ok_or("Missing provider in legacy desktop.toml")?;
        let model = prof
            .get("model")
            .and_then(Value::as_str)
            .ok_or("Missing model in legacy desktop.toml")?;
        let endpoint = prof
            .get("endpoint")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let context_window = prof
            .get("context_window")
            .and_then(Value::as_integer)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0);
        let max_output_tokens = prof
            .get("max_output_tokens")
            .and_then(Value::as_integer)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0);
        let auto_compact = prof
            .get("auto_compact")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let key_path = legacy_key_path(&self.home, &doc)?;
        let key = read_legacy_key(&key_path)?;
        // `credential: None` lets `save_model_profile` resolve the credential name:
        // an alias already stored for the target profile wins, else the profile name.
        let entry = ModelProfileEntry {
            name: target_profile.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            models: Vec::new(),
            model_limits: std::collections::BTreeMap::new(),
            endpoint,
            credential: None,
            context_window,
            max_output_tokens,
            timeout_secs: None,
            max_model_attempts: None,
            auto_compact,
            has_credential: true,
        };
        self.save_model_profile(&entry, Some(&key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_desktop_detection_is_read_only_and_preserves_files() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("mera-tars");
        fs::create_dir_all(&home).unwrap();
        let legacy_cfg = home.join("desktop.toml");
        let legacy_key = home.join("desktop-key-abc");
        fs::write(
            &legacy_cfg,
            "version = 1\nkey_file = \"desktop-key-abc\"\ndefault_profile = \"mera\"\n[profiles.mera]\nprovider = \"openai-responses\"\nmodel = \"gpt-old\"\nendpoint = \"https://example.org/v1/responses\"\n",
        )
        .unwrap();
        fs::write(&legacy_key, "[credentials.mera]\napi_key = \"sk-old\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&legacy_key, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let s = Settings {
            folder: None,
            access: Default::default(),
            binary: std::env::current_exe().unwrap(),
            home: home.clone(),
            tars_home: temp.path().join("tars-home"),
            app_data: temp.path().join("app"),
        };
        let info = s.legacy_desktop_install().unwrap();
        assert_eq!(info.model, "gpt-old");
        assert_eq!(info.provider, "openai-responses");
        assert!(info.has_key_file);
        assert_eq!(info.key_file_count, 1);
        // Never deletes legacy files.
        assert!(legacy_cfg.exists());
        assert!(legacy_key.exists());
    }
}
