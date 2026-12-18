//! Desktop overrides are independent of both CLI and hand-written profiles.
//! Publish the config last so an interrupted save cannot pair a key with a new URL.
use super::{
    Result, Settings,
    model::{Model, read},
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use toml::Value;

#[derive(Clone, PartialEq, Eq)]
pub struct ModelFields {
    pub provider: String,
    pub model: String,
    pub endpoint: String,
}

impl From<&Model> for ModelFields {
    fn from(m: &Model) -> Self {
        Self {
            provider: m.provider.clone(),
            model: m.name.clone(),
            endpoint: m.endpoint.to_string(),
        }
    }
}

fn cli() -> Result<Model> {
    let home = std::env::home_dir().ok_or("Home directory unavailable")?;
    Model::load(&home.join(".tars"))
}

fn credential(home: &Path, config: &Value) -> Result<PathBuf> {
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

fn write_private(home: &Path, prefix: &str, contents: &str) -> Result<tempfile::NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .prefix(prefix)
        .tempfile_in(home)
        .map_err(|_| "Cannot create private settings")?;
    file.write_all(contents.as_bytes())
        .and_then(|_| file.as_file().sync_all())
        .map_err(|_| "Cannot write settings")?;
    Ok(file)
}

impl Settings {
    pub fn cli_default() -> Result<ModelFields> {
        cli().map(|m| ModelFields::from(&m))
    }
    pub fn current(&self) -> Result<(PathBuf, ModelFields)> {
        self.effective()
            .map(|(path, m)| (path, ModelFields::from(&m)))
    }
    fn override_config(&self) -> Result<Option<Value>> {
        let path = self.home.join("desktop.toml");
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Ok(m) if m.is_file() => read(&path).map(Some),
            _ => Err("Cannot open desktop.toml"),
        }
    }
    pub(super) fn effective(&self) -> Result<(PathBuf, Model)> {
        if let Some(config) = self.override_config()? {
            let key = credential(&self.home, &config)?;
            let binary = if std::env::var_os("MERA_TARS_BIN").is_some() {
                self.binary.clone()
            } else {
                config
                    .get("binary")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .ok_or("Invalid TARS executable path")?
            };
            return Ok((binary, Model::from_config(&config, &key)?));
        }
        let profile = self.home.join("profile");
        if profile.is_symlink()
            || profile.join("config.toml").is_symlink()
            || !profile.join("config.toml").is_file()
        {
            return Err("Open Settings → Agent to configure TARS");
        }
        Ok((self.binary.clone(), Model::load(&profile)?))
    }

    pub fn save(&self, binary: &Path, fields: &ModelFields, key: &str, import: bool) -> Result<()> {
        if !cfg!(target_os = "macos") {
            return Err("Hosted TARS requires macOS");
        }
        if !binary.is_absolute() || !binary.is_file() {
            return Err("Choose an absolute path to a trusted TARS executable");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if binary
                .metadata()
                .map_err(|_| "Cannot inspect TARS")?
                .permissions()
                .mode()
                & 0o111
                == 0
            {
                return Err("TARS file is not executable");
            }
        }
        if std::env::var_os("MERA_TARS_BIN").is_some() && binary != self.binary {
            return Err("MERA_TARS_BIN overrides the executable");
        }
        if !self.home.is_absolute()
            || self.home.is_symlink()
            || self.home.starts_with(&self.app_data)
        {
            return Err("Use a private TARS home outside app data");
        }
        let key = if key.is_empty() {
            let old = if import {
                cli()?
            } else {
                self.effective()
                    .map_err(|_| "Enter an API key or import TARS defaults")?
                    .1
            };
            if old.endpoint.as_str() != fields.endpoint || old.provider != fields.provider {
                return Err("Enter a new key when changing endpoint or protocol");
            }
            old.key
        } else {
            key.to_owned()
        };
        if key.trim().is_empty() || key.contains(char::is_control) {
            return Err("Invalid API key");
        }
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        if !self.home.is_dir() {
            builder
                .create(&self.home)
                .map_err(|_| "Cannot create TARS home")?;
        }
        let previous = self
            .override_config()?
            .map(|c| credential(&self.home, &c))
            .transpose()?;
        let quote = |s: &str| Value::String(s.to_owned()).to_string();
        let secret = write_private(
            &self.home,
            "desktop-key-",
            &format!("[credentials.mera]\napi_key={}\n", quote(&key)),
        )?;
        let text = format!(
            "version=1\nbinary={}\nkey_file={}\ndefault_profile='mera'\n[profiles.mera]\nprovider={}\nmodel={}\nendpoint={}\n",
            quote(binary.to_str().ok_or("Invalid executable path")?),
            quote(secret.path().file_name().unwrap().to_str().unwrap()),
            quote(&fields.provider),
            quote(&fields.model),
            quote(&fields.endpoint)
        );
        let config = write_private(&self.home, "desktop-config-", &text)?;
        Model::from_config(&read(config.path())?, secret.path())?;
        let (_, path) = secret.keep().map_err(|_| "Cannot save credential")?;
        if config.persist(self.home.join("desktop.toml")).is_err() {
            let _ = fs::remove_file(path);
            return Err("Cannot save agent settings");
        }
        if let Some(old) = previous {
            let _ = fs::remove_file(old);
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn desktop_profile_round_trips_without_retargeting_secrets() {
        let temp = tempfile::tempdir().unwrap();
        let s = Settings {
            home: temp.path().join("agent"),
            app_data: temp.path().join("data"),
            binary: std::env::current_exe().unwrap(),
            folder: None,
            access: Default::default(),
        };
        let mut f = ModelFields {
            provider: "openai-responses".into(),
            model: "test".into(),
            endpoint: "https://example.org/responses".into(),
        };
        let save = |f: &ModelFields, key: &str| s.save(&s.binary, f, key, false);
        let first = "test-'\"-private";
        save(&f, first).unwrap();
        let config = s.home.join("desktop.toml");
        assert!(!fs::read_to_string(&config).unwrap().contains("private"));
        let path = credential(&s.home, &read(&config).unwrap()).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(s.current().unwrap().1 == f);
        f.model = "second".into();
        save(&f, "").unwrap();
        assert!(!path.exists());
        assert!(s.effective().unwrap().1.key == first);
        let before = fs::read(&config).unwrap();
        f.endpoint = "https://other.example/responses".into();
        assert!(save(&f, "").is_err());
        f.endpoint = "http://insecure.example/".into();
        assert!(save(&f, "new").is_err());
        assert_eq!(fs::read(config).unwrap(), before);
        assert_eq!(fs::read_dir(&s.home).unwrap().count(), 2);
        assert!(s.effective().unwrap().1.key == first);
    }
}
