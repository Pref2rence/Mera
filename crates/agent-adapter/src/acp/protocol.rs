mod desktop;
mod sessions;
use super::activity;
use super::agents;
use super::elicitation::{ElicitationForm, ElicitationResponse};
use super::runtime::{KEY, RuntimeSnapshot};
use super::timeline::{self, NoticeSeverity};
use super::{Action, Event, Gate, Result, launch::Launch};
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
    launch: Launch,
    secret: String,
    session: Option<String>,
    replay: sessions::Replay,
    runtime: bool,
    reporter: activity::Reporter,
    activity: bool,
    agents: bool,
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
                    _ => "Turn failed. Check saved state before retrying.",
                });
            };
            let params = &msg["params"];
            let matching = self
                .session
                .as_deref()
                .is_some_and(|sid| params["sessionId"] == sid);
            if msg.get("id").is_some() {
                let reply = if matching && method == "session/prompt" {
                    if name == "session/request_permission" {
                        let outcome = self.permission(params).await?;
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":{"outcome":outcome}})
                    } else if name == "elicitation/create" {
                        let result = self.elicitation(params).await?;
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":result})
                    } else {
                        json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"Unsupported request"}})
                    }
                } else {
                    json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"Unsupported request"}})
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
        let preview = match tool {
            Some(super::command::NAME) => {
                if self.launch.access != super::Access::Commands
                    || super::command::script(args).is_none()
                {
                    return Ok(cancelled);
                }
                let effect = if args["background"] == true {
                    "Background task in Mera. Continues after this turn. Only the task ID goes to the model."
                } else {
                    "Output goes to the model."
                };
                format!(
                    "Offline shell · {:?}\nRead-only files. {effect}\n{args:#}",
                    self.launch.cwd
                )
            }
            Some(name) if args.is_object() => format!("{name}\n{args:#}"),
            None if self.launch.access == super::Access::Edit
                && call["kind"] == "edit"
                && matches!(call["name"].as_str(), Some("write_file" | "edit_file")) =>
            {
                let path = call["locations"][0]["path"].as_str().ok_or(INVALID)?;
                let diff = call["content"][0]["content"]["text"]
                    .as_str()
                    .ok_or(INVALID)?;
                if std::path::Path::new(path)
                    .strip_prefix(&self.launch.cwd)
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
                self.tx
                    .send(Event::Notice(
                        NoticeSeverity::Warning,
                        "Denied unsupported or incomplete approval".into(),
                    ))
                    .await
                    .map_err(|_| IO_ERROR)?;
                return Ok(cancelled);
            }
        };
        let (decision, rx) = oneshot::channel();
        self.tx
            .send(Event::Approval { preview, decision })
            .await
            .map_err(|_| IO_ERROR)?;
        let approved = rx.await.unwrap_or(false) && !self.gate.stop.is_cancelled();
        if approved
            && (self.gate.folders().await? != self.launch.folders
                || !super::launch::unchanged(&self.launch.folders))
        {
            return Err("Workspace changed. Start a new turn.");
        }
        if approved && let Some(tool) = tool {
            self.gate
                .grants
                .lock()
                .map_err(|_| INVALID)?
                .push((tool.to_owned(), args.clone()));
        }
        Ok(json!({"outcome":"selected","optionId":if approved{yes}else{no}}))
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
        let init = self
            .rpc(
                1,
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "_meta": { (KEY): 1, (activity::KEY): 1, (agents::KEY): 1 },
                        "session": { "compaction": {}, "notices": {} },
                        "elicitation": { "form": {} }
                    }
                }),
            )
            .await?;
        if init["protocolVersion"] != 1
            || init["agentCapabilities"]["mcpCapabilities"]["http"] != true
        {
            return Err("Need TARS ACP v1 with HTTP MCP support");
        }
        self.activity = init["agentCapabilities"]["_meta"][activity::KEY] == 1;
        self.agents = init["agentCapabilities"]["_meta"][agents::KEY] == 1;
        self.runtime = init["agentCapabilities"]["_meta"][KEY] == 1;
        self.can_close = init["agentCapabilities"]["sessionCapabilities"]["close"].is_object();
        self.can_title = init["agentCapabilities"]["sessionCapabilities"]["title"].is_object();
        self.can_delete = init["agentCapabilities"]["sessionCapabilities"]["delete"].is_object();
        if matches!(action, Action::Inspect) {
            let caps = &init["agentCapabilities"];
            let mut sessions = Vec::new();
            if caps["loadSession"] == true {
                sessions.push("load")
            }
            for name in ["list", "resume", "close", "delete", "title"] {
                if caps["sessionCapabilities"][name].is_object() {
                    sessions.push(name)
                }
            }
            if self.runtime {
                sessions.push("runtime snapshot");
            }
            if self.activity {
                sessions.push("live activity");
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
            let compatible = ["list", "resume", "load"]
                .iter()
                .all(|s| sessions.contains(s));
            self.tx
                .send(Event::Capabilities(super::Capabilities {
                    version,
                    sessions,
                    prompts,
                }))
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
