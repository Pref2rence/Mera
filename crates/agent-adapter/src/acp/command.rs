//! A turn-scoped MCP tool. The host starts a sibling process so commands
//! never inherit the agent's listeners, store, or bearer tokens.
use super::{CancellationToken, Result, launch};
use mera_app_host::WorkspaceHost;
use mera_core::{model::ProjectId, project::WorkspaceFolder};
use mera_sandbox::{
    SandboxCancelToken, SandboxExecRequest, SandboxPolicy, SandboxProfileKind, run_sandboxed,
};
use rmcp::model::Tool;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};

pub(crate) const NAME: &str = "offline_shell";

pub(crate) fn tool() -> Tool {
    let schema = json!({"type":"object","properties":{"command":{"type":"string","minLength":1,"maxLength":768}},"required":["command"],"additionalProperties":false});
    Tool::new(
        NAME,
        "Run a short /bin/sh command in the selected read-only workspace after approval. Offline. Write only to $TMPDIR. No background tasks. 15 second limit.",
        Arc::new(schema.as_object().unwrap().clone()),
    )
}

pub(crate) fn script(input: &Value) -> Option<&str> {
    let command = input.get("command")?.as_str()?;
    (input.as_object()?.len() == 1
        && !command.trim().is_empty()
        && command.len() <= 768
        && !command.contains('\0'))
    .then_some(command)
}

#[derive(Clone)]
pub struct Scope {
    cwd: PathBuf,
    folders: Vec<WorkspaceFolder>,
    deny: Vec<PathBuf>,
    stop: CancellationToken,
}

impl Scope {
    pub(super) fn new(
        cwd: PathBuf,
        folders: &[WorkspaceFolder],
        mut deny: Vec<PathBuf>,
        home: PathBuf,
        stop: CancellationToken,
    ) -> Self {
        deny.push(home);
        Self {
            cwd,
            folders: folders.to_vec(),
            deny,
            stop,
        }
    }

    pub(crate) async fn run(
        &self,
        input: &Value,
        disconnect: CancellationToken,
        workspace: &WorkspaceHost,
        project: &ProjectId,
    ) -> Result<Value> {
        let command = script(input).ok_or("Invalid shell command")?;
        let folders = workspace
            .project_service()
            .folders(project)
            .await
            .map_err(|_| "Cannot verify folders")?;
        if !cfg!(target_os = "macos")
            || folders != self.folders
            || !launch::unchanged(&folders)
            || self.stop.is_cancelled()
            || disconnect.is_cancelled()
        {
            return Err("Command scope expired");
        }
        self.execute(command, disconnect).await
    }

    async fn execute(&self, command: &str, disconnect: CancellationToken) -> Result<Value> {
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
        let stop = self.stop.clone();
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

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn time_limit_and_child_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let scope = Scope {
            cwd: dir.path().canonicalize().unwrap(),
            folders: vec![],
            deny: vec![],
            stop: CancellationToken::new(),
        };
        let background = scope.execute("sleep 30 & echo finished", Default::default());
        let out = tokio::time::timeout(Duration::from_secs(5), background)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out["stdout"], "finished\n");
        let out = scope.execute("sleep 30", Default::default()).await.unwrap();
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
        let scope = Scope {
            cwd: cwd.clone(),
            folders: vec![],
            deny: vec![],
            stop: stop.clone(),
        };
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
        let out = scope.execute(&script, Default::default()).await.unwrap();
        assert_eq!(out["exitCode"], 0, "{out}");
        assert_eq!(out["stdout"], "visible");
        assert!(!cwd.join("forbidden").exists());
        let out = scope
            .execute("yes x | head -c 20000", Default::default())
            .await
            .unwrap();
        assert_eq!(out["truncated"], true);
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            stop.cancel();
        };
        let (out, _) = tokio::join!(scope.execute("sleep 30", Default::default()), cancel);
        assert_eq!(out.unwrap()["reason"], "cancelled");
    }
}
