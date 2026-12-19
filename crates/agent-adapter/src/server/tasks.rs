//! Hosted TARS tools. Never accept project IDs, actors or commands from the model.
use super::*;
use mera_app_host::tasks::{TaskRecord, TaskService};
use rmcp::model::Tool;

pub(super) const NAMES: [&str; 4] = ["task_submit", "task_list", "task_get", "task_cancel"];

fn actor() -> CommandActor {
    CommandActor::new(CommandActorKind::Agent).with_id("tars")
}

pub(super) fn tools() -> Vec<Tool> {
    let by_id = json!({"type":"object","properties":{"taskId":{"type":"string","minLength":1,"maxLength":128}},"required":["taskId"],"additionalProperties":false});
    let submit = json!({"type":"object","properties":{"requestId":{"type":"string","pattern":"^[a-zA-Z0-9_-]{1,64}$"}},"required":["requestId"],"additionalProperties":false});
    let list = json!({"type":"object","properties":{},"additionalProperties":false});
    NAMES.into_iter().zip([
        ("Queue a board summary (version and item count). Choose a unique requestId and reuse it only for retries.",submit),
        ("List the latest 32 TARS tasks for this project, newest first.",list),
        ("Get a TARS task by taskId including its result or failure.",by_id.clone()),
        ("Cancel a TARS project task by taskId. Finished tasks are unchanged.",by_id)
    ]).map(|(name,(description,schema))|Tool::new(name,description,Arc::new(schema.as_object().unwrap().clone()))).collect()
}

fn view(row: &TaskRecord) -> Value {
    json!({"taskId":row.id,"kind":row.kind,"state":row.state,"createdMs":row.created_ms,"updatedMs":row.updated_ms,"result":row.result,"failure":row.failure})
}

pub(super) async fn dispatch(
    service: &TaskService,
    project: &ProjectId,
    tool: &str,
    input: &Value,
    turn: mera_app_host::tasks::TaskTurn,
    disconnect: CancellationToken,
) -> Result<Value, &'static str> {
    const INVALID: &str = "Invalid task arguments";
    const UNKNOWN: &str = "Task unavailable";
    let args = input.as_object().ok_or(INVALID)?;
    if turn.stop.is_cancelled() || disconnect.is_cancelled() {
        return Err("Task request cancelled");
    }
    match tool {
        "task_submit" if args.len() == 1 => {
            let key = input["requestId"].as_str().ok_or(INVALID)?;
            tokio::select! {
                biased;
                _=disconnect.cancelled()=>Err("Disconnected"),
                row=service.submit_hosted(project,actor(),key,None,turn)=>row.map(|r|view(&r)).map_err(|_|"Cannot submit summary. Check requestId and project tasks.")
            }
        }
        "task_list" if args.is_empty() => {
            let rows = service.list(project).await.map_err(|_| UNKNOWN)?;
            let visible = rows
                .iter()
                .rev()
                .filter(|r| r.actor == actor())
                .take(32)
                .map(view)
                .collect::<Vec<_>>();
            Ok(json!({"tasks":visible}))
        }
        "task_get" | "task_cancel" if args.len() == 1 => {
            let id = input["taskId"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 128)
                .ok_or(INVALID)?;
            let owner = actor();
            let row = if tool == "task_cancel" {
                service.cancel_owned(project, id, owner.clone()).await
            } else {
                service.get(project, id).await
            }
            .map_err(|_| UNKNOWN)?;
            if row.actor != owner {
                return Err(UNKNOWN);
            }
            Ok(view(&row))
        }
        _ => Err(INVALID),
    }
}

#[tokio::test]
async fn hidden_records_and_untrusted_parameters() {
    use mera_app_host::{WorkspaceScope, tasks::TaskKind};
    let root = tempfile::tempdir().unwrap();
    let host = WorkspaceHost::try_with_defaults(WorkspaceScope::new("hosted-tools"), root.path())
        .await
        .unwrap();
    let project = ProjectId::new("default");
    let service = host.task_service();
    let human = service
        .submit(
            &project,
            CommandActor::new(CommandActorKind::Human),
            TaskKind::BoardSummary,
        )
        .await
        .unwrap();
    let call = |tool, input| {
        dispatch(
            service,
            &project,
            tool,
            input,
            Default::default(),
            Default::default(),
        )
    };
    let target = json!({"taskId":human.id});
    assert!(call("task_get", &target).await.is_err());
    assert!(call("task_cancel", &target).await.is_err());
    let empty = json!({});
    assert_eq!(
        call("task_list", &empty).await.unwrap(),
        json!({"tasks":[]})
    );
    let forged = json!({"requestId":"a","project":"another"});
    assert!(call("task_submit", &forged).await.is_err());
    let valid = json!({"requestId":"a"});
    let row = call("task_submit", &valid).await.unwrap();
    assert!(row["taskId"].is_string());
    for key in ["request", "project", "actor", "command", "stdout"] {
        assert!(row.get(key).is_none());
    }
    host.shutdown().await;
}
