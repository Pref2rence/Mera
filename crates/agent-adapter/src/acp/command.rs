//! A turn-scoped MCP tool. The host starts a sibling process so commands
//! never inherit the agent's listeners, store, or bearer tokens.
use super::{CancellationToken, Result, launch};
use mera_app_host::WorkspaceHost;
use mera_app_host::offline::OfflineRoot;
use mera_core::{model::ProjectId, project::WorkspaceFolder};
use rmcp::model::Tool;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};

pub(crate) const NAME: &str = "offline_shell";

pub(crate) fn tool() -> Tool {
    let schema = json!({"type":"object","properties":{"command":{"type":"string","minLength":1,"maxLength":768},"background":{"type":"boolean"}},"required":["command"],"additionalProperties":false});
    Tool::new(
        NAME,
        "Run a short /bin/sh command in the selected read-only workspace after approval. Offline. Write only to $TMPDIR. Only when requested, set background=true to queue in Mera and receive a task ID without output. 15 second limit.",
        Arc::new(schema.as_object().unwrap().clone()),
    )
}

pub(crate) fn script(input: &Value) -> Option<&str> {
    let command = input.get("command")?.as_str()?;
    (input.as_object()?.len()
        == match input.get("background") {
            None => 1,
            Some(Value::Bool(_)) => 2,
            _ => return None,
        }
        && !command.trim().is_empty()
        && command.len() <= 768
        && !command.contains('\0'))
    .then_some(command)
}

#[derive(Clone)]
pub struct Scope {
    pub(super) approvals: CancellationToken,
    root: OfflineRoot,
    folders: Vec<WorkspaceFolder>,
    stop: CancellationToken,
}

impl Scope {
    pub(super) fn new(
        cwd: PathBuf,
        folders: &[WorkspaceFolder],
        mut deny: Vec<PathBuf>,
        home: PathBuf,
        stop: CancellationToken,
    ) -> Result<Self> {
        deny.push(home);
        Ok(Self {
            approvals: CancellationToken::new(),
            root: OfflineRoot::new(cwd, deny)?,
            folders: folders.to_vec(),
            stop,
        })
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
        if input["background"] == true {
            use mera_core::command::{CommandActor, CommandActorKind};
            let grant = mera_app_host::offline::ApprovedCommand::new(
                project.clone(),
                self.root.clone(),
                folders,
                command.to_owned(),
                self.approvals.child_token(),
            )?;
            let row = workspace
                .task_service()
                .submit_approved(
                    CommandActor::new(CommandActorKind::Agent).with_id("tars"),
                    grant,
                )
                .await
                .map_err(|_| "Check Tasks before retrying this command")?;
            return Ok(json!({"taskId":row.id,"status":"queued"}));
        }
        self.root
            .execute(command, self.stop.clone(), disconnect)
            .await
    }
}
