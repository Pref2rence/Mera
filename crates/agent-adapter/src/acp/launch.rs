//! Direct launcher for the trusted first-party `tars acp` process.
//!
//! No host-side model proxy, no persistent `*.port` files, and no projected
//! temporary `config.toml` credentials. TARS connects directly to its configured
//! upstream providers via `~/.tars/config.toml` + `0600` `credentials.toml`.
//! OS-level sandboxing remains strictly on tool execution (`tars`'s `run_command`
//! and Mera's `offline_shell`), keeping `.tars/` write-protected.

use super::{Access, Result, Settings};
use mera_core::{model::ProjectId, project::WorkspaceFolder};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::{Child, Command};

const PASSTHROUGH_ENV: &[&str] = &[
    "PATH",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
    "no_proxy",
];

pub(super) struct Launch {
    profile_id: [u8; 32],
    binary: PathBuf,
    args: Vec<OsString>,
    tars_home: PathBuf,
    pub commands: Option<super::CommandScope>,
    pub access: Access,
    pub cwd: PathBuf,
    pub folders: Vec<WorkspaceFolder>,
    pub store: PathBuf,
}

fn config_fingerprint(binary: &Path, tars_home: &Path) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(binary.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(tars_home.as_os_str().as_encoded_bytes());
    hash.update([0]);
    if let Ok(bytes) = fs::read(tars_home.join("config.toml")) {
        hash.update(bytes);
    }
    hash.finalize().into()
}

impl Launch {
    pub fn same_profile(&self, s: &Settings) -> bool {
        let Ok(binary) = s.effective_binary() else {
            return false;
        };
        let Ok(tars_home) = s.tars_config_dir() else {
            return false;
        };
        binary
            .canonicalize()
            .is_ok_and(|path| config_fingerprint(&path, &tars_home) == self.profile_id)
    }

    pub fn spawn(&self) -> Result<Child> {
        let mut cmd = Command::new(&self.binary);
        cmd.args(&self.args)
            .current_dir(&self.cwd)
            .env_clear()
            .env("HOME", &self.store)
            .env("TARS_HOME", &self.tars_home)
            .env("TMPDIR", &self.store);
        for key in PASSTHROUGH_ENV {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
        if std::env::var_os("PATH").is_none() {
            cmd.env("PATH", "/usr/bin:/bin");
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "Cannot launch TARS ACP executable")
    }
}

pub fn unchanged(folders: &[WorkspaceFolder]) -> bool {
    folders.iter().all(|f| {
        let path = Path::new(f.path());
        path.is_absolute() && path.is_dir() && path.canonicalize().is_ok_and(|p| p == path)
    })
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if builder.create(dir).is_err() && !dir.is_dir() || dir.is_symlink() {
        return Err("Cannot open private TARS store");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(dir)
            .map_err(|_| "Cannot inspect TARS store")?
            .permissions()
            .mode()
            & 0o077
            != 0
        {
            return Err("TARS store must be private (0700)");
        }
    }
    Ok(())
}

pub(super) async fn prepare(
    s: &Settings,
    project: &ProjectId,
    folders: &[WorkspaceFolder],
    data: &Path,
    mcp: Option<u16>,
    _library: &super::Library,
    stop: super::CancellationToken,
) -> Result<Launch> {
    let selected = s.folder.as_ref();
    let tools = if let Some(selected) = selected {
        if !folders.contains(selected) {
            return Err("Select an authorized folder again");
        }
        let cwd = Path::new(selected.path());
        if folders.iter().any(|other| {
            other != selected
                && (cwd.starts_with(other.path()) || Path::new(other.path()).starts_with(cwd))
        }) {
            return Err("Choose a folder without overlapping authorized roots");
        }
        match s.access {
            Access::Read | Access::Commands => "read_file",
            Access::Edit => "read_file,write_file,edit_file",
        }
    } else {
        if s.access != Access::Read {
            return Err("Authorize a workspace folder for file edits or commands");
        }
        if mcp.is_none() {
            return Err("Enable Mera MCP to chat in canvas-only mode");
        }
        ""
    };
    if !unchanged(folders) {
        return Err("Workspace folder moved or missing");
    }
    let executable = s.effective_binary()?;
    if !executable.is_absolute() || !s.home.is_absolute() {
        return Err("Use absolute TARS paths");
    }
    let binary = executable
        .canonicalize()
        .map_err(|_| "Set MERA_TARS_BIN to a trusted TARS executable with ACP v1")?;
    let tars_home = s.tars_config_dir()?;
    let config_path = tars_home.join("config.toml");
    if !config_path.is_file() {
        return Err("Open Settings → TARS Model to configure a TARS Model Profile");
    }
    let app = s
        .app_data
        .canonicalize()
        .map_err(|_| "Cannot resolve app data")?;
    let data = data
        .canonicalize()
        .map_err(|_| "Cannot resolve project data")?;
    if s.home.starts_with(&app) || s.home.starts_with(&data) {
        return Err("Keep Mera TARS settings outside Mera app data");
    }
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if !s.home.is_dir() {
        builder
            .create(&s.home)
            .map_err(|_| "Cannot create Mera TARS home")?;
    }
    let home = s
        .home
        .canonicalize()
        .map_err(|_| "Cannot resolve Mera TARS home")?;
    for folder in folders {
        let root = Path::new(folder.path());
        if [&home, &app, &data, &binary]
            .iter()
            .any(|p| p.starts_with(root) || root.starts_with(p))
        {
            return Err("Choose a workspace separate from Mera data, TARS and its settings");
        }
    }

    let mut digest = Sha256::new();
    digest.update(data.as_os_str().as_encoded_bytes());
    digest.update([0]);
    digest.update(project.as_str().as_bytes());
    digest.update([0]);
    if let Some(selected) = selected {
        digest.update(&serde_json::to_vec(folders).map_err(|_| "Invalid folders")?);
        digest.update([0]);
        let first = folders.first();
        if Some(selected) != first || s.access != Access::Read {
            if s.access == Access::Commands {
                digest.update(b"offline-shell");
            }
            digest.update(tools.as_bytes());
            digest.update([0]);
            digest.update(selected.path().as_bytes());
        }
    } else {
        digest.update(b"canvas-only");
        digest.update([0]);
    }
    let stores = home.join("stores");
    let id = hex::encode(digest.finalize());
    let store = stores.join(&id);
    for dir in [&stores, &store] {
        ensure_private_dir(dir)?;
    }
    let cwd = if let Some(selected) = selected {
        PathBuf::from(selected.path())
    } else {
        let canvas_cwd = store.join("canvas-cwd");
        ensure_private_dir(&canvas_cwd)?;
        canvas_cwd
            .canonicalize()
            .map_err(|_| "Cannot resolve canvas-only workspace")?
    };

    let commands = if s.access == Access::Commands {
        let mut deny = vec![home.clone(), app.clone(), tars_home.clone()];
        if !data.starts_with(&app) {
            deny.push(data.clone());
        }
        for other in folders.iter().filter(|f| Some(*f) != selected) {
            deny.push(other.path().into());
        }
        Some(super::CommandScope::new(
            cwd.clone(),
            folders,
            deny,
            home,
            stop,
        )?)
    } else {
        None
    };

    let profile_id = config_fingerprint(&binary, &tars_home);
    let args: Vec<OsString> = vec![
        "acp".into(),
        "--allow-client-http-mcp".into(),
        "--config".into(),
        config_path.into(),
        "--store".into(),
        store.clone().into(),
        "--tools".into(),
        tools.into(),
    ];
    Ok(Launch {
        profile_id,
        binary,
        args,
        tars_home,
        commands,
        access: s.access,
        folders: folders.to_vec(),
        cwd,
        store,
    })
}
