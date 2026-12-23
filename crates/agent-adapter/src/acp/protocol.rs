mod desktop;
mod fs;
mod sessions;
use super::activity;
use super::agents;
use super::elicitation::{ElicitationForm, ElicitationResponse};
use super::runtime::{KEY, RuntimeSnapshot};
use super::timeline::{self, NoticeSeverity};
use super::{Action, Capabilities, Event, Gate, Result, launch::Launch, selection};
pub use desktop::Desktop;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout},
    sync::{mpsc, oneshot},
    time::timeout,
};

const IO_ERROR: &str = "TARS disconnected. Check the ACP executable in Settings → TARS Model.";
const INVALID: &str = "Invalid ACP response";
const LIMIT: u64 = 2 * 1024 * 1024;

struct Client {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    tx: mpsc::Sender<Event>,
    gate: std::sync::Arc<Gate>,
    selection: Option<selection::SelectionTarget>,
    launch: Launch,
    secret: String,
    session: Option<String>,
    replay: sessions::Replay,
    runtime: bool,
    reporter: activity::Reporter,
    activity: bool,
    agents: bool,
    workspace_trust: bool,
    cancel_rx: Option<mpsc::Receiver<String>>,
    next_cancel_id: u32,
    pending_cancels: HashSet<u32>,
    can_close: bool,
    can_title: bool,
    can_delete: bool,
    usage: Option<(u64, u64)>,
}

impl Client {
    async fn write(&mut self, msg: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&msg).map_err(|_| INVALID)?;
        bytes.push(b'\n');
        timeout(Duration::from_secs(5), self.input.write_all(&bytes))
            .await
            .map_err(|_| IO_ERROR)?
            .map_err(|_| IO_ERROR)
    }

    async fn rpc(&mut self, id: u32, method: &str, params: Value) -> Result<Value> {
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            let n = if method == "session/prompt"
                && self.agents
                && let Some(mut cancel_rx) = self.cancel_rx.take()
            {
                let mut limited = (&mut self.output).take(LIMIT);
                let read = tokio::select! {
                    biased;
                    maybe_op = cancel_rx.recv() => {
                        self.cancel_rx = Some(cancel_rx);
                        if let Some(op_id) = maybe_op && let Some(sid) = self.session.clone() {
                            let cancel_id = self.next_cancel_id;
                            self.next_cancel_id = self.next_cancel_id.wrapping_add(1).max(10_000);
                            self.pending_cancels.insert(cancel_id);
                            self.write(json!({
                                "jsonrpc": "2.0",
                                "id": cancel_id,
                                "method": agents::CANCEL_METHOD,
                                "params": { "sessionId": sid, "operationId": op_id }
                            })).await?;
                        }
                        continue;
                    }
                    r = limited.read_until(b'\n', &mut bytes) => r,
                };
                if self.cancel_rx.is_none() {
                    self.cancel_rx = Some(cancel_rx);
                }
                read.map_err(|_| IO_ERROR)?
            } else {
                (&mut self.output)
                    .take(LIMIT)
                    .read_until(b'\n', &mut bytes)
                    .await
                    .map_err(|_| IO_ERROR)?
            };
            if n == 0 {
                return Err(IO_ERROR);
            }
            if bytes.last() != Some(&b'\n') {
                return Err("ACP message too large");
            }
            let line = std::str::from_utf8(&bytes).map_err(|_| INVALID)?;
            if line.contains(&self.secret) {
                return Err("Refused sensitive ACP output");
            }
            let msg: Value = serde_json::from_str(line).map_err(|_| INVALID)?;
            if msg["jsonrpc"] != "2.0" {
                return Err(INVALID);
            }
            let Some(name) = msg["method"].as_str() else {
                if let Some(reply_id) = msg["id"].as_u64().and_then(|v| u32::try_from(v).ok())
                    && self.pending_cancels.remove(&reply_id)
                {
                    continue;
                }
                if msg["id"] != id {
                    return Err(INVALID);
                }
                return msg.get("result").cloned().ok_or(match method {
                    "initialize" => "TARS must support ACP v1",
                    "session/new" => {
                        "Could not create session. Check TARS profile, model and credentials."
                    }
                    "session/set_config_option" => {
                        "Could not save TARS settings. Reload the conversation."
                    }
                    "session/list" => "Cannot list TARS conversations",
                    "session/load" => "Cannot load conversation history",
                    "session/resume" => "Could not resume saved TARS session",
                    "session/set_title" => "Cannot rename TARS conversation",
                    "session/delete" => "Cannot delete TARS conversation",
                    super::runtime::WORKSPACE_TRUST_METHOD => {
                        "Trust confirmation rejected (hash mismatch, symlink, or invalid file)"
                    }
                    _ => "Turn failed. Check saved state before retrying.",
                });
            };
            let params = &msg["params"];
            let matching = self
                .session
                .as_deref()
                .is_some_and(|sid| params["sessionId"] == sid);
            if msg.get("id").is_some() {
                let reply = match ClientRequest::classify(matching, method, name) {
                    ClientRequest::Permission => {
                        let outcome = self.permission(params).await?;
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":{"outcome":outcome}})
                    }
                    ClientRequest::Elicitation => {
                        let result = self.elicitation(params).await?;
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":result})
                    }
                    ClientRequest::FsWrite => {
                        fs::write_reply(
                            &self.gate,
                            self.launch.access,
                            &self.launch.cwd,
                            &self.launch.folders,
                            &msg["id"],
                            params,
                        )
                        .await
                    }
                    ClientRequest::Unsupported => unsupported_request(&msg["id"]),
                };
                self.write(reply).await?;
            } else if matching
                && method == "session/prompt"
                && self.activity
                && name == "_tars/session/activity"
            {
                if let Some(count) = params["backgroundTasks"].as_u64() {
                    self.reporter.background(count);
                }
            } else if matching
                && method == "session/prompt"
                && self.agents
                && name == agents::NOTIFICATION
            {
                if let Some(ev) = agents::parse_event(params) {
                    self.tx
                        .send(Event::Delegation(ev))
                        .await
                        .map_err(|_| "Panel closed")?;
                }
            } else if matching && name == "session/update" {
                let u = &params["update"];
                if u["sessionUpdate"] == "usage_update" {
                    if let (Some(used), Some(size)) = (u["used"].as_u64(), u["size"].as_u64())
                        && size > 0
                    {
                        self.usage = Some((used, size));
                        if method == "session/prompt" {
                            self.tx
                                .send(Event::Usage(used, size))
                                .await
                                .map_err(|_| IO_ERROR)?;
                        }
                    }
                    continue;
                }
                if method == "session/load" {
                    self.replay.push(u);
                    continue;
                }
                if method == "session/prompt"
                    && matches!(
                        u["sessionUpdate"].as_str(),
                        Some("tool_call" | "tool_call_update")
                    )
                {
                    self.reporter.tool(u);
                }
                let event = match u["sessionUpdate"].as_str() {
                    Some("compaction_update") => match u["status"].as_str() {
                        Some("in_progress") => Some(Event::Notice(
                            NoticeSeverity::Info,
                            "Compacting context…".into(),
                        )),
                        Some("completed") => Some(Event::Notice(
                            NoticeSeverity::Info,
                            "Context compacted".into(),
                        )),
                        Some("failed") => Some(Event::Notice(
                            NoticeSeverity::Warning,
                            "Context compaction failed".into(),
                        )),
                        Some("cancelled") => Some(Event::Notice(
                            NoticeSeverity::Info,
                            "Context compaction cancelled".into(),
                        )),
                        _ => None,
                    },
                    Some("notice") => timeline::parse_notice(u)
                        .map(|(severity, text)| Event::Notice(severity, text)),
                    Some("agent_message_chunk") => u["content"]["text"]
                        .as_str()
                        .map(|s| Event::Text(s.to_owned())),
                    Some("agent_thought_chunk") => u["content"]["text"]
                        .as_str()
                        .map(|s| Event::Thought(s.to_owned())),
                    Some("tool_call" | "tool_call_update") => {
                        timeline::parse_tool_event(u, method == "session/prompt")
                            .map(Event::ToolUpdate)
                    }
                    _ => None,
                };
                if let Some(event) = event {
                    self.tx.send(event).await.map_err(|_| "Panel closed")?;
                }
            }
        }
    }

    async fn permission(&self, p: &Value) -> Result<Value> {
        Gate::permission(
            &self.gate,
            self.selection.as_ref(),
            self.launch.access,
            &self.launch.cwd,
            &self.launch.folders,
            &self.tx,
            p,
        )
        .await
    }

    async fn elicitation(&self, p: &Value) -> Result<Value> {
        let Some(form) = ElicitationForm::parse(p) else {
            return Ok(json!({"action": "cancel"}));
        };
        let (decision, rx) = oneshot::channel();
        self.tx
            .send(Event::Elicitation {
                form: form.clone(),
                decision,
            })
            .await
            .map_err(|_| IO_ERROR)?;
        let response = tokio::select! {
            biased;
            _ = self.gate.stop.cancelled() => ElicitationResponse::Cancel,
            reply = rx => reply.unwrap_or(ElicitationResponse::Cancel),
        };
        if self.gate.stop.is_cancelled() || self.gate.host.active_project() != self.gate.project {
            return Ok(json!({"action": "cancel"}));
        }
        Ok(form.to_result(response))
    }

    async fn close_session(&mut self, request_id: u32) -> bool {
        let Some(id) = self.session.clone().filter(|_| self.can_close) else {
            return false;
        };
        timeout(
            Duration::from_secs(5),
            self.rpc(request_id, "session/close", json!({"sessionId": id})),
        )
        .await
        .is_ok_and(|res| res.is_ok())
    }

    // Last request before EOF. Missing diagnostics must never turn a
    // completed model call into a failure that invites a duplicate retry.
    async fn snapshot(&mut self, request_id: u32) -> bool {
        let Some(id) = self.session.clone().filter(|_| self.runtime) else {
            return false;
        };
        if let Ok(value) = self
            .rpc(request_id, "_tars/session/runtime", json!({"sessionId":id}))
            .await
            && let Some(state) = RuntimeSnapshot::parse(value, &id)
        {
            return self.tx.send(Event::Runtime(state)).await.is_ok();
        }
        false
    }

    async fn open(&mut self, url: Option<&str>, action: &Action) -> Result<()> {
        let mut capabilities = json!({
            "_meta": {
                (KEY): 1,
                (super::runtime::WORKSPACE_TRUST_KEY): 1,
                (activity::KEY): 1,
                (agents::KEY): 1
            },
            "session": { "compaction": {}, "notices": {} },
            "elicitation": { "form": {} }
        });
        // Advertise the ACP `fs` client capability only when this launch has
        // one authorized writable root that matches the agent's cwd.
        if super::launch::unchanged(&self.launch.folders)
            && let Some(fs) =
                fs::capability(self.launch.access, &self.launch.folders, &self.launch.cwd)
        {
            capabilities["fs"] = fs;
        }
        let init = self
            .rpc(
                1,
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": capabilities
                }),
            )
            .await?;
        let extensions = Extensions::negotiate(&init)?;
        self.activity = extensions.activity;
        self.agents = extensions.agents;
        self.runtime = extensions.runtime;
        self.workspace_trust = extensions.workspace_trust;
        self.can_close = extensions.close;
        self.can_title = extensions.title;
        self.can_delete = extensions.delete;
        if matches!(action, Action::Inspect) {
            let report = inspect_report(&init, &extensions);
            let compatible = conversations_supported(&report);
            self.tx
                .send(Event::Capabilities(report))
                .await
                .map_err(|_| IO_ERROR)?;
            if !compatible {
                return Err("TARS requires session list, load and resume support");
            }
        }
        let servers:Vec<_>=url.into_iter().map(|url|json!({"name":"mera","type":"http","url":url,"headers":[{"name":"Authorization","value":format!("Bearer {}",self.secret)}]})).collect();
        let params = json!({"cwd":self.launch.cwd,"mcpServers":servers});
        self.select_session(params, action).await
    }
}

/// What Mera does with an agent-initiated JSON-RPC request (a message that
/// carries an `id`). Only requests inside the live `session/prompt` RPC for
/// the current session are served; everything else gets the standard
/// `-32601` unsupported-method error and the connection stays alive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClientRequest {
    Permission,
    Elicitation,
    FsWrite,
    Unsupported,
}

impl ClientRequest {
    fn classify(matching: bool, method: &str, name: &str) -> Self {
        if !matching || method != "session/prompt" {
            return Self::Unsupported;
        }
        match name {
            "session/request_permission" => Self::Permission,
            "elicitation/create" => Self::Elicitation,
            fs::METHOD => Self::FsWrite,
            _ => Self::Unsupported,
        }
    }
}

fn unsupported_request(id: &Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported request"}})
}

/// Optional ACP extensions Mera may use. Every flag is off unless the agent
/// advertised exactly that capability in its `initialize` result, so an older
/// binary that omits `_meta` or `sessionCapabilities` keeps standard single-turn
/// ACP v1 behavior: no `session/close`, no runtime snapshot (and therefore no
/// idle connection reuse), no sub-agent cancellation and no rename or delete.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Extensions {
    /// `_meta` `tars.dev/sessionRuntime`: enables `_tars/session/runtime`.
    runtime: bool,
    /// `_meta` `tars.dev/sessionActivity`: enables `_tars/session/activity`.
    activity: bool,
    /// `_meta` `tars.dev/sessionAgents`: enables sub-agent events and cancel.
    agents: bool,
    /// `_meta` `tars.dev/workspaceTrust`: enables workspace trust summary and RPC.
    workspace_trust: bool,
    /// `sessionCapabilities.close`: enables `session/close`.
    close: bool,
    /// `sessionCapabilities.title`: enables `session/set_title`.
    title: bool,
    /// `sessionCapabilities.delete`: enables `session/delete`.
    delete: bool,
}

impl Extensions {
    /// ACP v1 with HTTP MCP is the baseline Mera cannot work without; the
    /// optional extensions are read only after that check passes.
    fn negotiate(init: &Value) -> Result<Self> {
        if init["protocolVersion"] != 1
            || init["agentCapabilities"]["mcpCapabilities"]["http"] != true
        {
            return Err("Need TARS ACP v1 with HTTP MCP support");
        }
        let caps = &init["agentCapabilities"];
        let sessions = &caps["sessionCapabilities"];
        Ok(Self {
            runtime: caps["_meta"][KEY] == 1,
            activity: caps["_meta"][activity::KEY] == 1,
            agents: caps["_meta"][agents::KEY] == 1,
            workspace_trust: caps["_meta"][super::runtime::WORKSPACE_TRUST_KEY] == 1,
            close: sessions["close"].is_object(),
            title: sessions["title"].is_object(),
            delete: sessions["delete"].is_object(),
        })
    }
}

/// The **Check** report in Settings → Agent. It lists only advertised items, so
/// an older agent simply reports fewer rows and an unusable version falls back
/// to `unknown`.
fn inspect_report(init: &Value, extensions: &Extensions) -> Capabilities {
    let caps = &init["agentCapabilities"];
    let sessions_caps = &caps["sessionCapabilities"];
    let mut sessions = Vec::new();
    if caps["loadSession"] == true {
        sessions.push("load")
    }
    for (name, advertised) in [
        ("list", sessions_caps["list"].is_object()),
        ("resume", sessions_caps["resume"].is_object()),
        ("close", extensions.close),
        ("delete", extensions.delete),
        ("title", extensions.title),
    ] {
        if advertised {
            sessions.push(name)
        }
    }
    if extensions.runtime {
        sessions.push("runtime snapshot");
    }
    if extensions.activity {
        sessions.push("live activity");
    }
    if extensions.workspace_trust {
        sessions.push("workspace trust");
    }
    let mut prompts = vec!["text"];
    for (name, label) in [
        ("image", "images"),
        ("audio", "audio"),
        ("embeddedContext", "embedded context"),
    ] {
        if caps["promptCapabilities"][name] == true {
            prompts.push(label)
        }
    }
    let version = init["agentInfo"]["version"]
        .as_str()
        .filter(|s| {
            s.len() <= 48
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        })
        .unwrap_or("unknown")
        .to_owned();
    Capabilities {
        version,
        sessions,
        prompts,
    }
}

/// Conversations need listing, loading and resuming before **Check** reports
/// success. These are baseline ACP v1 features, not optional extensions.
fn conversations_supported(report: &Capabilities) -> bool {
    ["list", "resume", "load"]
        .iter()
        .all(|name| report.sessions.contains(name))
}

/// Check a board write against the frozen selection and the live board.
async fn verify_selection(
    gate: &Gate,
    selection: Option<&selection::SelectionTarget>,
    tool: Option<&str>,
    args: &Value,
) -> Result<()> {
    let Some(target) = selection else {
        return Ok(());
    };
    let Some(name) = tool.filter(|name| selection::SelectionTarget::is_board_write(name)) else {
        return Ok(());
    };
    if target.project != gate.project.as_str() {
        return Err("selection belongs to another project");
    }
    let board = gate
        .host
        .workspace()
        .board_service()
        .snapshot(&gate.project)
        .await
        .map_err(|_| "cannot verify the board version for this selection")?;
    selection::validate_board_write(target, name, args, board.version().get())
}

async fn deny_board_write(tx: &mpsc::Sender<Event>, reason: &str) -> Result<()> {
    tx.send(Event::Notice(
        NoticeSeverity::Warning,
        format!("Denied board write: {reason}"),
    ))
    .await
    .map_err(|_| IO_ERROR)
}

impl Gate {
    /// The ACP `session/request_permission` decision path. Every input the
    /// client used to read from itself is explicit, so the production code runs
    /// unchanged in offline tests.
    async fn permission(
        &self,
        selection: Option<&selection::SelectionTarget>,
        access: super::Access,
        cwd: &std::path::Path,
        folders: &[mera_core::project::WorkspaceFolder],
        tx: &mpsc::Sender<Event>,
        p: &Value,
    ) -> Result<Value> {
        let cancelled = json!({"outcome":"cancelled"});
        let call = &p["toolCall"];
        let title = call["title"].as_str().unwrap_or_default();
        let tool = title
            .strip_prefix("MCP mera/")
            .filter(|name| !name.is_empty());
        let args = &call["rawInput"];
        let options = p["options"].as_array().ok_or(INVALID)?;
        let choice = |kind: &str| {
            options
                .iter()
                .find(|v| v["kind"] == kind)
                .and_then(|v| v["optionId"].as_str())
        };
        let (Some(yes), Some(no)) = (choice("allow_once"), choice("reject_once")) else {
            return Ok(cancelled);
        };
        if yes == no {
            return Ok(cancelled);
        }
        // A cancelled turn must not open new approvals; a switched project
        // invalidates the turn deterministically.
        if self.stop.is_cancelled() {
            return Ok(cancelled);
        }
        if self.host.active_project() != self.project {
            return Err("Workspace changed. Start a new turn.");
        }
        if let Err(reason) = verify_selection(self, selection, tool, args).await {
            deny_board_write(tx, reason).await?;
            return Ok(cancelled);
        }
        let preview = match tool {
            Some(super::command::NAME) => {
                if access != super::Access::Commands || super::command::script(args).is_none() {
                    return Ok(cancelled);
                }
                let effect = if args["background"] == true {
                    "Background task in Mera. Continues after this turn. Only the task ID goes to the model."
                } else {
                    "Output goes to the model."
                };
                format!("Offline shell · {cwd:?}\nRead-only files. {effect}\n{args:#}")
            }
            Some(name) if args.is_object() => format!("{name}\n{args:#}"),
            None if access == super::Access::Edit
                && call["kind"] == "edit"
                && matches!(call["name"].as_str(), Some("write_file" | "edit_file")) =>
            {
                let path = call["locations"][0]["path"].as_str().ok_or(INVALID)?;
                let diff = call["content"][0]["content"]["text"]
                    .as_str()
                    .ok_or(INVALID)?;
                if std::path::Path::new(path)
                    .strip_prefix(cwd)
                    .map_or(true, |rel| {
                        rel.as_os_str().is_empty()
                            || rel
                                .components()
                                .any(|part| !matches!(part, std::path::Component::Normal(_)))
                    })
                    || diff.is_empty()
                    || diff.len() > 65536
                {
                    return Ok(cancelled);
                }
                format!("File change · {path:?}\n{diff}")
            }
            None if yes == "repair"
                && no == "keep"
                && title.starts_with("Repair interrupted turn:") =>
            {
                format!(
                    "{title}\nOnly conversation history will be repaired. Previous side effects may remain. Continue?"
                )
            }
            _ => {
                tx.send(Event::Notice(
                    NoticeSeverity::Warning,
                    "Denied unsupported or incomplete approval".into(),
                ))
                .await
                .map_err(|_| IO_ERROR)?;
                return Ok(cancelled);
            }
        };
        if self.stop.is_cancelled() {
            return Ok(cancelled);
        }
        if self.host.active_project() != self.project {
            return Err("Workspace changed. Start a new turn.");
        }
        let (decision, rx) = oneshot::channel();
        tx.send(Event::Approval { preview, decision })
            .await
            .map_err(|_| IO_ERROR)?;
        let approved = tokio::select! {
            biased;
            _ = self.stop.cancelled() => false,
            reply = rx => reply.unwrap_or(false),
        };
        if self.stop.is_cancelled() {
            return Ok(cancelled);
        }
        if self.host.active_project() != self.project {
            return Err("Workspace changed. Start a new turn.");
        }
        if approved && (self.folders().await? != folders || !super::launch::unchanged(folders)) {
            return Err("Workspace changed. Start a new turn.");
        }
        // A board write approved against a frozen selection must still match the
        // live board when the grant is handed out: the target may have been
        // deleted or the board changed while the approval prompt was open.
        if approved && let Err(reason) = verify_selection(self, selection, tool, args).await {
            deny_board_write(tx, reason).await?;
            return Ok(cancelled);
        }
        if approved && let Some(tool) = tool {
            self.grants
                .lock()
                .map_err(|_| INVALID)?
                .push((tool.to_owned(), args.clone()));
        }
        Ok(json!({"outcome":"selected","optionId":if approved{yes}else{no}}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostContext;
    use crate::acp::Access;
    use mera_app_host::{WorkspaceHost, WorkspaceHostBuilder, WorkspaceScope};
    use mera_core::board::{BoardCommand, BoardItemKind, BoardItemPosition, BoardItemSize};
    use mera_core::command::{CommandActor, CommandActorKind, CommandProvenance, OperationContext};
    use mera_core::model::{BoardItemId, ProjectId};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, RwLock};
    use tokio_util::sync::CancellationToken;

    /// Test host with a switchable active project, like the desktop host.
    struct TestHost {
        workspace: Arc<WorkspaceHost>,
        active: RwLock<ProjectId>,
    }

    impl TestHost {
        fn new(workspace: Arc<WorkspaceHost>, active: &str) -> Self {
            Self {
                workspace,
                active: RwLock::new(ProjectId::new(active)),
            }
        }

        fn set_active(&self, project: &str) {
            *self.active.write().expect("active project lock") = ProjectId::new(project);
        }
    }

    impl HostContext for TestHost {
        fn workspace(&self) -> Arc<WorkspaceHost> {
            Arc::clone(&self.workspace)
        }

        fn active_project(&self) -> ProjectId {
            self.active.read().expect("active project lock").clone()
        }
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        workspace: Arc<WorkspaceHost>,
        host: Arc<TestHost>,
        project: ProjectId,
        gate: Arc<Gate>,
        tx: mpsc::Sender<Event>,
        rx: mpsc::Receiver<Event>,
        cwd: PathBuf,
    }

    async fn fixture() -> Fixture {
        let temp = tempfile::tempdir().expect("temp dir");
        let base = temp.path().to_path_buf();
        let workspace = Arc::new(
            WorkspaceHostBuilder::new(WorkspaceScope::new("test-acp-protocol"), &base)
                .build()
                .await
                .expect("build workspace"),
        );
        // The kernel seeds a `default` project (with an empty board) that the
        // desktop host activates, so tests reuse it instead of creating one.
        let project = ProjectId::new("default");
        let host = Arc::new(TestHost::new(Arc::clone(&workspace), "default"));
        let dyn_host: Arc<dyn HostContext> = host.clone();
        let gate = Arc::new(Gate {
            topic: None,
            session: Default::default(),
            turn: Default::default(),
            host: dyn_host,
            project: project.clone(),
            stop: CancellationToken::new(),
            commands: Default::default(),
            grants: Mutex::new(Vec::new()),
        });
        let (tx, rx) = mpsc::channel::<Event>(8);
        Fixture {
            _temp: temp,
            workspace,
            host,
            project,
            gate,
            tx,
            rx,
            cwd: base,
        }
    }

    fn context() -> OperationContext {
        OperationContext::new(
            CommandActor::new(CommandActorKind::Human).with_id("acp-test"),
            CommandProvenance::Direct,
        )
    }

    async fn board_version(workspace: &WorkspaceHost, project: &ProjectId) -> u64 {
        workspace
            .board_service()
            .snapshot(project)
            .await
            .expect("board snapshot")
            .version()
            .get()
    }

    async fn add_note(workspace: &WorkspaceHost, project: &ProjectId, id: &str) -> u64 {
        let _ = workspace
            .board_service()
            .apply_commands(
                project,
                &context(),
                None,
                vec![BoardCommand::AddItem {
                    item_id: BoardItemId::new(id),
                    kind: BoardItemKind::Note {
                        content: "note".into(),
                    },
                    position: BoardItemPosition::new(0, 0),
                    size: BoardItemSize::new(240, 120),
                }],
            )
            .await
            .expect("add board item");
        board_version(workspace, project).await
    }

    async fn remove_note(workspace: &WorkspaceHost, project: &ProjectId, id: &str) -> u64 {
        let _ = workspace
            .board_service()
            .apply_commands(
                project,
                &context(),
                None,
                vec![BoardCommand::RemoveItem {
                    item_id: BoardItemId::new(id),
                }],
            )
            .await
            .expect("remove board item");
        board_version(workspace, project).await
    }

    fn frozen_selection(version: u64, item: &str) -> selection::SelectionTarget {
        selection::SelectionTarget::new(
            "default",
            version,
            vec![selection::SelectionItem {
                id: item.to_owned(),
                kind: "Note".into(),
                asset_id: None,
                position: (10, 20),
                size: (240, 120),
                summary: "committed note".into(),
            }],
        )
    }

    fn board_write(base_version: u64) -> Value {
        json!({
            "toolCall": {
                "title": "MCP mera/board__add_notes",
                "rawInput": {
                    "notes": [{"content": "added by the model"}],
                    "base_version": base_version,
                },
            },
            "options": [
                {"kind": "allow_once", "optionId": "allow"},
                {"kind": "reject_once", "optionId": "reject"},
            ],
        })
    }

    fn write_args(params: &Value) -> Value {
        params["toolCall"]["rawInput"].clone()
    }

    fn grant_count(f: &Fixture) -> usize {
        f.gate.grants.lock().expect("grants").len()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rejected_board_write_creates_no_grant() {
        let mut f = fixture().await;
        let version = add_note(&f.workspace, &f.project, "note-1").await;
        let target = frozen_selection(version, "note-1");
        let params = board_write(version);
        let (outcome, ()) = tokio::join!(
            f.gate
                .permission(Some(&target), Access::Read, &f.cwd, &[], &f.tx, &params),
            async {
                let Event::Approval { decision, .. } = f.rx.recv().await.expect("approval") else {
                    panic!("expected an approval request");
                };
                decision.send(false).expect("reject");
            }
        );
        assert_eq!(
            outcome.expect("permission result"),
            json!({"outcome":"selected","optionId":"reject"})
        );
        assert_eq!(grant_count(&f), 0);
        assert!(
            !f.gate
                .authorize_tool("board__add_notes", &write_args(&params))
        );
        assert_eq!(board_version(&f.workspace, &f.project).await, version);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_while_waiting_for_approval_creates_no_grant() {
        let mut f = fixture().await;
        let version = add_note(&f.workspace, &f.project, "note-1").await;
        let target = frozen_selection(version, "note-1");
        let params = board_write(version);
        let (outcome, ()) = tokio::join!(
            f.gate
                .permission(Some(&target), Access::Read, &f.cwd, &[], &f.tx, &params),
            async {
                let Event::Approval { .. } = f.rx.recv().await.expect("approval") else {
                    panic!("expected an approval request");
                };
                f.gate.stop.cancel();
            }
        );
        assert_eq!(
            outcome.expect("permission result"),
            json!({"outcome":"cancelled"})
        );
        assert_eq!(grant_count(&f), 0);
        assert_eq!(board_version(&f.workspace, &f.project).await, version);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn project_switch_while_waiting_for_approval_creates_no_grant() {
        let mut f = fixture().await;
        let version = add_note(&f.workspace, &f.project, "note-1").await;
        let target = frozen_selection(version, "note-1");
        let params = board_write(version);
        let (outcome, ()) = tokio::join!(
            f.gate
                .permission(Some(&target), Access::Read, &f.cwd, &[], &f.tx, &params),
            async {
                let Event::Approval { decision, .. } = f.rx.recv().await.expect("approval") else {
                    panic!("expected an approval request");
                };
                f.host.set_active("other");
                decision.send(true).expect("approve");
            }
        );
        assert_eq!(
            outcome.expect_err("project switch must invalidate the pending approval"),
            "Workspace changed. Start a new turn."
        );
        assert_eq!(grant_count(&f), 0);
        assert_eq!(board_version(&f.workspace, &f.project).await, version);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleted_target_before_approval_is_denied_without_prompt_or_grant() {
        let mut f = fixture().await;
        let version = add_note(&f.workspace, &f.project, "note-1").await;
        let target = frozen_selection(version, "note-1");
        assert_eq!(
            remove_note(&f.workspace, &f.project, "note-1").await,
            version + 1
        );
        let params = board_write(version);
        let outcome = f
            .gate
            .permission(Some(&target), Access::Read, &f.cwd, &[], &f.tx, &params)
            .await;
        assert_eq!(
            outcome.expect("permission result"),
            json!({"outcome":"cancelled"})
        );
        let Event::Notice(NoticeSeverity::Warning, text) = f.rx.try_recv().expect("denial notice")
        else {
            panic!("expected a warning notice");
        };
        assert_eq!(
            text,
            "Denied board write: board write is stale; the board changed after the selection was attached"
        );
        // No approval prompt was shown for the stale target.
        assert!(f.rx.try_recv().is_err());
        assert_eq!(grant_count(&f), 0);
        assert!(
            !f.gate
                .authorize_tool("board__add_notes", &write_args(&params))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn board_change_after_approval_is_denied_without_grant() {
        let mut f = fixture().await;
        let version = add_note(&f.workspace, &f.project, "note-1").await;
        let target = frozen_selection(version, "note-1");
        let params = board_write(version);
        let workspace = Arc::clone(&f.workspace);
        let project = f.project.clone();
        let (outcome, ()) = tokio::join!(
            f.gate
                .permission(Some(&target), Access::Read, &f.cwd, &[], &f.tx, &params),
            async {
                let Event::Approval { decision, .. } = f.rx.recv().await.expect("approval") else {
                    panic!("expected an approval request");
                };
                assert_eq!(
                    remove_note(&workspace, &project, "note-1").await,
                    version + 1
                );
                decision.send(true).expect("approve");
            }
        );
        assert_eq!(
            outcome.expect("permission result"),
            json!({"outcome":"cancelled"})
        );
        let Event::Notice(NoticeSeverity::Warning, text) = f.rx.try_recv().expect("denial notice")
        else {
            panic!("expected a warning notice");
        };
        assert_eq!(
            text,
            "Denied board write: board write is stale; the board changed after the selection was attached"
        );
        assert_eq!(grant_count(&f), 0);
        assert!(
            !f.gate
                .authorize_tool("board__add_notes", &write_args(&params))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn approved_matching_board_write_grants_exactly_once() {
        let mut f = fixture().await;
        let version = add_note(&f.workspace, &f.project, "note-1").await;
        let target = frozen_selection(version, "note-1");
        let params = board_write(version);
        let (outcome, ()) = tokio::join!(
            f.gate
                .permission(Some(&target), Access::Read, &f.cwd, &[], &f.tx, &params),
            async {
                let Event::Approval { decision, .. } = f.rx.recv().await.expect("approval") else {
                    panic!("expected an approval request");
                };
                decision.send(true).expect("approve");
            }
        );
        assert_eq!(
            outcome.expect("permission result"),
            json!({"outcome":"selected","optionId":"allow"})
        );
        assert_eq!(grant_count(&f), 1);
        let args = write_args(&params);
        assert!(f.gate.authorize_tool("board__add_notes", &args));
        assert!(!f.gate.authorize_tool("board__add_notes", &args));
        // The gate only hands out a grant; it never writes the board itself.
        assert_eq!(board_version(&f.workspace, &f.project).await, version);
        assert_eq!(grant_count(&f), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn revoked_folder_invalidates_pending_approval_without_touching_files() {
        let mut f = fixture().await;
        let repo = tempfile::tempdir().expect("workspace repo");
        let folder = f
            .workspace
            .project_service()
            .add_folder(&f.project, repo.path())
            .await
            .expect("authorize folder");
        let version = add_note(&f.workspace, &f.project, "note-1").await;
        let target = frozen_selection(version, "note-1");
        let params = board_write(version);
        let workspace = Arc::clone(&f.workspace);
        let project = f.project.clone();
        let folder_id = folder.id().clone();
        let folders = vec![folder.clone()];
        let cwd = folder.path();
        let (outcome, ()) = tokio::join!(
            f.gate.permission(
                Some(&target),
                Access::Edit,
                std::path::Path::new(cwd),
                &folders,
                &f.tx,
                &params
            ),
            async {
                let Event::Approval { decision, .. } = f.rx.recv().await.expect("approval") else {
                    panic!("expected an approval request");
                };
                workspace
                    .project_service()
                    .remove_folder(&project, &folder_id)
                    .await
                    .expect("revoke folder");
                decision.send(true).expect("approve");
            }
        );
        assert_eq!(
            outcome.expect_err("revoked folder must invalidate the approval"),
            "Workspace changed. Start a new turn."
        );
        assert_eq!(grant_count(&f), 0);
        assert!(
            repo.path().is_dir(),
            "revoking folder authorization never deletes files"
        );
    }

    #[test]
    fn client_request_dispatch_serves_only_supported_prompt_methods() {
        assert_eq!(
            ClientRequest::classify(true, "session/prompt", "session/request_permission"),
            ClientRequest::Permission
        );
        assert_eq!(
            ClientRequest::classify(true, "session/prompt", "elicitation/create"),
            ClientRequest::Elicitation
        );
        assert_eq!(
            ClientRequest::classify(true, "session/prompt", "fs/write_text_file"),
            ClientRequest::FsWrite
        );
        // Mera does not implement fs/read_text_file: the capability advertises
        // it false and the request is refused like any unsupported method.
        assert_eq!(
            ClientRequest::classify(true, "session/prompt", "fs/read_text_file"),
            ClientRequest::Unsupported
        );
        assert_eq!(
            ClientRequest::classify(true, "session/prompt", "terminal/create"),
            ClientRequest::Unsupported
        );
        // Requests outside the live prompt RPC, or for another session, are
        // never served.
        assert_eq!(
            ClientRequest::classify(true, "session/new", "fs/write_text_file"),
            ClientRequest::Unsupported
        );
        assert_eq!(
            ClientRequest::classify(false, "session/prompt", "fs/write_text_file"),
            ClientRequest::Unsupported
        );
        assert_eq!(
            ClientRequest::classify(false, "session/prompt", "elicitation/create"),
            ClientRequest::Unsupported
        );
        assert_eq!(
            unsupported_request(&json!(5)),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "error": {"code": -32601, "message": "Unsupported request"}
            })
        );
    }

    // Optional `_tars/*` extension negotiation against older agent binaries.
    // No real older TARS binary ships in the workspace, so these drive the
    // negotiation used by `Client::open` from recorded `initialize` results.
    /// An older agent: ACP v1 with HTTP MCP and the baseline session features
    /// Mera needs, and nothing else. No `_meta` extensions, no
    /// `close`/`title`/`delete`, no `promptCapabilities` and no `agentInfo`.
    fn legacy_initialize() -> Value {
        json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "mcpCapabilities": { "http": true },
                "sessionCapabilities": { "list": {}, "resume": {} }
            }
        })
    }

    /// A current agent advertising every optional extension.
    fn extended_initialize() -> Value {
        json!({
            "protocolVersion": 1,
            "agentInfo": { "name": "tars", "version": "1.2.3-rc+4" },
            "agentCapabilities": {
                "loadSession": true,
                "mcpCapabilities": { "http": true },
                "_meta": {
                    (KEY): 1,
                    (crate::acp::runtime::WORKSPACE_TRUST_KEY): 1,
                    (activity::KEY): 1,
                    (agents::KEY): 1
                },
                "sessionCapabilities": {
                    "list": {}, "resume": {}, "close": {}, "delete": {}, "title": {}
                },
                "promptCapabilities": {
                    "image": true, "audio": false, "embeddedContext": true
                }
            }
        })
    }

    #[test]
    fn legacy_agent_negotiates_with_every_optional_extension_off() {
        let init = legacy_initialize();
        let extensions = Extensions::negotiate(&init).expect("legacy agent negotiates");
        assert_eq!(extensions, Extensions::default());
        assert!(
            !extensions.runtime
                && !extensions.activity
                && !extensions.agents
                && !extensions.workspace_trust
        );
        assert!(!extensions.close && !extensions.title && !extensions.delete);

        let report = inspect_report(&init, &extensions);
        assert_eq!(report.version, "unknown");
        assert_eq!(report.sessions, ["load", "list", "resume"]);
        assert_eq!(report.prompts, ["text"]);
        assert!(
            conversations_supported(&report),
            "the compatibility check succeeds"
        );
    }

    #[test]
    fn initialize_without_http_mcp_is_refused() {
        let base = "Need TARS ACP v1 with HTTP MCP support";
        let mut no_http = legacy_initialize();
        no_http["agentCapabilities"]["mcpCapabilities"]["http"] = json!(false);
        assert_eq!(Extensions::negotiate(&no_http).unwrap_err(), base);

        // Optional extensions never replace the HTTP MCP baseline.
        let mut extended = extended_initialize();
        extended["agentCapabilities"]
            .as_object_mut()
            .expect("capabilities object")
            .remove("mcpCapabilities");
        assert_eq!(Extensions::negotiate(&extended).unwrap_err(), base);

        let mut future = extended_initialize();
        future["protocolVersion"] = json!(2);
        assert_eq!(Extensions::negotiate(&future).unwrap_err(), base);

        let mut missing = legacy_initialize();
        missing
            .as_object_mut()
            .expect("initialize object")
            .remove("protocolVersion");
        assert_eq!(Extensions::negotiate(&missing).unwrap_err(), base);
    }

    #[test]
    fn optional_extensions_are_enabled_only_when_exactly_negotiated() {
        let init = extended_initialize();
        let all = Extensions::negotiate(&init).expect("extended agent negotiates");
        assert_eq!(
            all,
            Extensions {
                runtime: true,
                activity: true,
                agents: true,
                workspace_trust: true,
                close: true,
                title: true,
                delete: true,
            }
        );
        let report = inspect_report(&init, &all);
        assert_eq!(report.version, "1.2.3-rc+4");
        assert_eq!(
            report.sessions,
            [
                "load",
                "list",
                "resume",
                "close",
                "delete",
                "title",
                "runtime snapshot",
                "live activity",
                "workspace trust"
            ]
        );
        assert_eq!(report.prompts, ["text", "images", "embedded context"]);

        // Only the negotiated value `1` enables an extension: a boolean, a
        // later version or a weaker session capability leaves it off, so no
        // optional request is sent on a guess.
        let mut drifted = init.clone();
        drifted["agentCapabilities"]["_meta"][KEY] = json!(true);
        drifted["agentCapabilities"]["_meta"][crate::acp::runtime::WORKSPACE_TRUST_KEY] = json!(2);
        drifted["agentCapabilities"]["_meta"][activity::KEY] = json!(2);
        drifted["agentCapabilities"]["_meta"][agents::KEY] = json!("1");
        drifted["agentCapabilities"]["sessionCapabilities"]["close"] = json!(true);
        drifted["agentCapabilities"]["sessionCapabilities"]["title"] = json!("yes");
        drifted["agentCapabilities"]["sessionCapabilities"]["delete"] = json!(1);
        let extensions = Extensions::negotiate(&drifted).expect("still negotiates");
        assert_eq!(
            extensions,
            Extensions {
                runtime: false,
                activity: false,
                agents: false,
                workspace_trust: false,
                close: false,
                title: false,
                delete: false,
            }
        );
        let report = inspect_report(&drifted, &extensions);
        assert_eq!(report.sessions, ["load", "list", "resume"]);
        assert_eq!(report.prompts, ["text", "images", "embedded context"]);

        // One extension alone stays isolated from the other two.
        let mut single = legacy_initialize();
        single["agentCapabilities"]["_meta"] = json!({ (agents::KEY): 1 });
        let extensions = Extensions::negotiate(&single).expect("one extension negotiates");
        assert_eq!(
            extensions,
            Extensions {
                agents: true,
                ..Extensions::default()
            }
        );
        assert_eq!(
            inspect_report(&single, &extensions).sessions,
            ["load", "list", "resume"]
        );
    }

    #[test]
    fn compatibility_check_requires_list_load_and_resume() {
        let init = extended_initialize();
        let extensions = Extensions::negotiate(&init).expect("extended agent negotiates");
        assert!(conversations_supported(&inspect_report(&init, &extensions)));

        let mut no_load = init.clone();
        no_load["agentCapabilities"]["loadSession"] = json!(false);
        assert!(!conversations_supported(&inspect_report(
            &no_load,
            &extensions
        )));

        let mut no_resume = init.clone();
        no_resume["agentCapabilities"]["sessionCapabilities"]["resume"] = json!(true);
        assert!(!conversations_supported(&inspect_report(
            &no_resume,
            &extensions
        )));

        let mut no_list = init.clone();
        no_list["agentCapabilities"]["sessionCapabilities"]
            .as_object_mut()
            .expect("session capabilities object")
            .remove("list");
        assert!(!conversations_supported(&inspect_report(
            &no_list,
            &extensions
        )));
    }

    #[test]
    fn inspect_report_falls_back_to_an_unknown_version() {
        let extensions = Extensions::negotiate(&extended_initialize()).expect("negotiates");
        let long = "9".repeat(49);
        for version in ["1.2.3\nfake", "0.1;drop", long.as_str()] {
            let mut init = extended_initialize();
            init["agentInfo"]["version"] = json!(version);
            assert_eq!(inspect_report(&init, &extensions).version, "unknown");
        }
        assert_eq!(
            inspect_report(&extended_initialize(), &extensions).version,
            "1.2.3-rc+4"
        );
    }
}
