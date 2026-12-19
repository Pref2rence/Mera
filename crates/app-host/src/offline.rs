//! Shared offline runner. The caller owns approval and project scope.
use mera_sandbox::{
    SandboxCancelToken, SandboxExecRequest, SandboxPolicy, SandboxProfileKind, run_sandboxed,
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone)]
pub struct OfflineRoot {
    cwd: PathBuf,
    deny: Vec<PathBuf>,
    identity: (u64, u64),
}

fn identity(path: &Path) -> Result<(u64, u64)> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        if path.is_absolute() && path.canonicalize().is_ok_and(|p| p == path) {
            let m = path.metadata().map_err(|_| "Missing command root")?;
            if m.is_dir() {
                return Ok((m.dev(), m.ino()));
            }
        }
    }
    let _ = path;
    Err("Invalid or unsupported command root")
}

impl OfflineRoot {
    pub fn new(cwd: PathBuf, deny: Vec<PathBuf>) -> Result<Self> {
        Ok(Self {
            identity: identity(&cwd)?,
            cwd,
            deny,
        })
    }
    pub async fn execute(
        &self,
        command: &str,
        stop: CancellationToken,
        disconnect: CancellationToken,
    ) -> Result<Value> {
        if command.trim().is_empty() || command.len() > 768 || command.contains('\0') {
            return Err("Invalid shell command");
        }
        if stop.is_cancelled() || disconnect.is_cancelled() || identity(&self.cwd)? != self.identity
        {
            return Err("Command scope expired");
        }
        let temp = tempfile::tempdir().map_err(|_| "Cannot create command scratch")?;
        let scratch = temp.path().canonicalize().map_err(|_| "Invalid scratch")?;
        if scratch.starts_with(&self.cwd) {
            return Err("Scratch overlaps workspace");
        }
        let mut policy = SandboxPolicy::for_script_step(vec![self.cwd.clone()], scratch.clone());
        policy.profile = SandboxProfileKind::AgentCommand;
        policy.allow_landlock_fallback = false;
        policy.deny_paths = self.deny.clone();
        policy.limits.wall_timeout = Some(Duration::from_secs(15));
        let cancel = SandboxCancelToken::new();
        let request = SandboxExecRequest::new(policy, "/bin/sh")
            .with_args(["-c".into(), command.into()])
            .with_working_dir(self.cwd.clone())
            .with_env("PATH", "/usr/bin:/bin")
            .with_env("HOME", &scratch)
            .with_env("TMPDIR", &scratch)
            .with_output_limits(16384, 16384)
            .with_cancel(cancel.clone());

        let dropped = CancellationToken::new();
        let _guard = dropped.clone().drop_guard();
        // Keep supervision alive if the MCP request future itself disappears.
        let out = tokio::spawn(async move {
            let _scratch = temp;
            let run = run_sandboxed(request);
            tokio::pin!(run);
            tokio::select! {
                biased;
                _=stop.cancelled()=>cancel.cancel(),
                _=disconnect.cancelled()=>cancel.cancel(),
                _=dropped.cancelled()=>cancel.cancel(),
                result=&mut run=>return result,
            }
            run.await
        })
        .await
        .map_err(|_| "Command supervision failed")?
        .map_err(|_| "Offline sandbox unavailable")?;
        Ok(
            json!({"exitCode":out.exit_status.and_then(|s|s.code()),"reason":out.termination_reason,
            "stdout":String::from_utf8_lossy(&out.stdout),"stderr":String::from_utf8_lossy(&out.stderr),
            "truncated":out.stdout_truncated || out.stderr_truncated}),
        )
    }
}

use crate::tasks::{TaskFailure, TaskResult};
use mera_core::{
    model::ProjectId,
    project::{Project, WorkspaceFolder},
};

/// Single-use capability created by the trusted caller after exact approval.
/// Deliberately neither Clone nor serializable.
pub struct ApprovedCommand {
    pub(crate) project: ProjectId,
    root: OfflineRoot,
    folders: Vec<WorkspaceFolder>,
    command: String,
    revoked: CancellationToken,
}

impl ApprovedCommand {
    pub fn new(
        project: ProjectId,
        root: OfflineRoot,
        folders: Vec<WorkspaceFolder>,
        command: String,
        revoked: CancellationToken,
    ) -> Result<Self> {
        if revoked.is_cancelled()
            || !folders.iter().any(|f| Path::new(f.path()) == root.cwd)
            || command.trim().is_empty()
            || command.len() > 768
            || command.contains('\0')
        {
            return Err("Invalid command approval");
        }
        Ok(Self {
            project,
            root,
            folders,
            command,
            revoked,
        })
    }

    pub(crate) fn fingerprint(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        Sha256::digest(
            serde_json::to_vec(&(
                &self.command,
                &self.root.cwd,
                self.root.identity,
                &self.folders,
            ))
            .expect("validated UTF-8 command scope"),
        )
        .into()
    }

    pub(crate) async fn run(
        self,
        path: &Path,
        cancel: CancellationToken,
    ) -> std::result::Result<TaskResult, TaskFailure> {
        let expired = TaskFailure::ApprovalExpired;
        if path.is_symlink() {
            return Err(expired);
        }
        let owner: Project = crate::document_store::read_document(path, "project")
            .await
            .map_err(|_| expired)?
            .ok_or(expired)?;
        if owner.id() != &self.project
            || owner.folders() != self.folders
            || cancel.is_cancelled()
            || self.revoked.is_cancelled()
            || identity(&self.root.cwd).ok() != Some(self.root.identity)
        {
            return Err(expired);
        }
        let result = self
            .root
            .execute(&self.command, self.revoked.clone(), cancel)
            .await
            .map_err(|_| TaskFailure::CommandFailed)?;
        if self.revoked.is_cancelled() {
            return Err(expired);
        }
        if result["reason"] == "timed_out" {
            return Err(TaskFailure::TimedOut);
        }
        if result["exitCode"] != 0 {
            return Err(TaskFailure::CommandFailed);
        }
        Ok(TaskResult::OfflineShell)
    }
}
#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn rejects_replaced_directory_and_revoked_grant() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("root");
        std::fs::create_dir(&path).unwrap();
        let root = OfflineRoot::new(path.clone(), vec![]).unwrap();
        let stop = CancellationToken::new();
        stop.cancel();
        assert!(
            root.execute("true", stop, Default::default())
                .await
                .is_err()
        );
        std::fs::rename(&path, path.with_file_name("old")).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(
            root.execute("true", Default::default(), Default::default())
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn time_limit_and_child_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let scope = OfflineRoot::new(dir.path().canonicalize().unwrap(), vec![]).unwrap();
        let background = scope.execute(
            "sleep 30 & echo finished",
            Default::default(),
            Default::default(),
        );
        let out = tokio::time::timeout(Duration::from_secs(5), background)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out["stdout"], "finished\n");
        let out = scope
            .execute("sleep 30", Default::default(), Default::default())
            .await
            .unwrap();
        assert_eq!(out["reason"], "timed_out");
    }

    #[tokio::test]
    async fn command_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap().join("root");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join("in"), "visible").unwrap();
        std::fs::write(dir.path().join("private"), "secret").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = CancellationToken::new();
        let scope = OfflineRoot::new(cwd.clone(), vec![]).unwrap();
        let script = format!(
            r#"
            cat in || exit 1
            echo ok > "$TMPDIR/test" || exit 2
            if cat ../private; then exit 3; fi
            if touch forbidden; then exit 4; fi
            if nc -z -w 1 127.0.0.1 {port}; then exit 5; fi
            test -z "$MERA_MODEL_TOKEN$TARS_HOME" || exit 6
        "#
        );
        let out = scope
            .execute(&script, Default::default(), Default::default())
            .await
            .unwrap();
        assert_eq!(out["exitCode"], 0, "{out}");
        assert_eq!(out["stdout"], "visible");
        assert!(!cwd.join("forbidden").exists());
        let out = scope
            .execute(
                "yes x | head -c 20000",
                Default::default(),
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(out["truncated"], true);
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            stop.cancel();
        };
        let (out, _) = tokio::join!(
            scope.execute("sleep 30", stop.clone(), Default::default()),
            cancel
        );
        assert_eq!(out.unwrap()["reason"], "cancelled");
    }
}
