use super::{Access, Result, Settings};
use mera_app_host::build_agent_workspace_sandbox_policy;
use mera_core::{model::ProjectId, project::WorkspaceFolder};
use mera_sandbox::{SandboxLaunch, resolve_sandbox_launch};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::{Child, Command};

pub(super) struct Launch {
    profile_id: [u8; 32],
    wrapper: SandboxLaunch,
    pub commands: Option<super::CommandScope>,
    pub access: Access,
    pub cwd: PathBuf,
    pub folders: Vec<WorkspaceFolder>,
    pub proxy: super::model::Proxy,
    pub store: PathBuf,
}
impl Drop for Launch {
    fn drop(&mut self) {
        self.wrapper.cleanup_synthetic_paths();
    }
}
fn profile_id(binary: &Path, model: &super::model::Model) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(binary.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(model.identity());
    hash.update([0, model.auto_compact as u8]);
    hash.update(model.context_window.unwrap_or_default().to_le_bytes());
    hash.update(model.key.as_bytes());
    hash.finalize().into()
}

impl Launch {
    pub fn same_profile(&self, s: &Settings) -> bool {
        s.effective().is_ok_and(|(binary, model)| {
            binary
                .canonicalize()
                .is_ok_and(|path| profile_id(&path, &model) == self.profile_id)
        })
    }

    pub fn spawn(&self) -> Result<Child> {
        Command::new(&self.wrapper.program)
            .args(&self.wrapper.args)
            .current_dir(&self.cwd)
            .env_clear()
            .envs(self.wrapper.env.iter().cloned())
            .env("HOME", &self.store)
            .env("TARS_HOME", self.proxy.dir.path())
            .env("MERA_MODEL_TOKEN", &self.proxy.token)
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", &self.store)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "Cannot launch sandboxed TARS")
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
    library: &super::Library,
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
    if !s.binary.is_absolute() || !s.home.is_absolute() {
        return Err("Use absolute TARS paths");
    }
    let (executable, model) = s.effective()?;
    let binary = executable
        .canonicalize()
        .map_err(|_| "Set MERA_TARS_BIN to a trusted TARS executable with ACP v1")?;
    let home = s
        .home
        .canonicalize()
        .map_err(|_| "Open Settings → TARS Model to configure TARS")?;
    let profile = home.join("profile");
    let app = s
        .app_data
        .canonicalize()
        .map_err(|_| "Cannot resolve app data")?;
    let data = data
        .canonicalize()
        .map_err(|_| "Cannot resolve project data")?;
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
    digest.update(model.identity());
    digest.update([0]);
    digest.update(data.as_os_str().as_encoded_bytes());
    digest.update([0]);
    digest.update(project.as_str().as_bytes());
    digest.update([0]);
    if let Some(selected) = selected {
        digest.update(&serde_json::to_vec(folders).map_err(|_| "Invalid folders")?);
        digest.update([0]);
        let first = folders.first();
        // Preserve existing read-only sessions for the first folder.
        if Some(selected) != first || s.access != Access::Read {
            if s.access == Access::Commands {
                digest.update(b"offline-shell");
            }
            digest.update(tools.as_bytes());
            digest.update([0]);
            digest.update(selected.path().as_bytes());
        }
    } else {
        // Keep canvas-only sessions independent from later folder authorizations.
        digest.update(b"canvas-only");
        digest.update([0]);
    }
    if home.starts_with(&app) || home.starts_with(&data) {
        return Err("Keep TARS settings outside Mera app data");
    }
    let stores = home.join("stores");
    let id = hex::encode(digest.finalize());
    let store = stores.join(&id);
    let port_file = home.join(format!("{id}.port"));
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
    let profile_id = profile_id(&binary, &model);
    let proxy = model.start(&store, &port_file, stop.clone()).await?;
    let sandbox_folders = selected.map(std::slice::from_ref).unwrap_or(&[]);
    let mut policy =
        build_agent_workspace_sandbox_policy(sandbox_folders, &app).with_allow_host_paths(false);
    if !data.starts_with(&app) {
        policy.deny_paths.push(data);
    }
    // With MCP disconnected the fixed two-port allowlist contains only the model port.
    policy.network =
        mera_sandbox::NetworkPolicy::AgentPorts([mcp.unwrap_or(proxy.port), proxy.port]);
    let skills = s.project_library(proxy.dir.path(), library)?;
    policy.read_only_paths.push(skills);
    policy.deny_paths.push(profile);
    if let Some(selected) = selected {
        for other in folders.iter().filter(|f| *f != selected) {
            policy.deny_paths.push(other.path().into());
        }
    } else {
        policy.read_only_paths.push(cwd.clone());
        for other in folders {
            policy.deny_paths.push(other.path().into());
        }
    }
    let commands = (s.access == Access::Commands)
        .then(|| {
            super::CommandScope::new(cwd.clone(), folders, policy.deny_paths.clone(), home, stop)
        })
        .transpose()?;
    if s.access != Access::Edit {
        policy.read_only_paths.append(&mut policy.read_write_paths);
    }
    let profile = proxy
        .dir
        .path()
        .canonicalize()
        .map_err(|_| "Cannot resolve agent profile")?;
    policy.read_only_paths.push(profile.clone());
    policy.read_write_paths.push(store.clone());
    let args: Vec<OsString> = vec![
        "acp".into(),
        "--allow-client-http-mcp".into(),
        "--config".into(),
        profile.join("config.toml").into(),
        "--store".into(),
        store.clone().into(),
        "--tools".into(),
        tools.into(),
    ];
    let wrapper = resolve_sandbox_launch(&binary, &args, &policy)
        .map_err(|_| "Agent workspace sandbox unavailable")?;
    Ok(Launch {
        profile_id,
        commands,
        access: s.access,
        wrapper,
        folders: folders.to_vec(),
        cwd,
        proxy,
        store,
    })
}
