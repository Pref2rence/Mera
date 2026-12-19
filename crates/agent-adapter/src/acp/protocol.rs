mod sessions;
use super::runtime::{KEY, RuntimeSnapshot};
use super::{Action, Event, Gate, Result, launch::Launch};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout},
    sync::{mpsc, oneshot},
    time::timeout,
};

const IO_ERROR: &str = "TARS disconnected. Check the ACP executable in Settings → Agent.";
const INVALID: &str = "Invalid ACP response";
const LIMIT: u64 = 2 * 1024 * 1024;

struct Client<'a> {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    tx: &'a mpsc::Sender<Event>,
    gate: &'a Gate,
    launch: &'a Launch,
    secret: &'a str,
    session: Option<String>,
    replay: sessions::Replay,
    runtime: bool,
    usage: Option<(u64, u64)>,
}

impl Client<'_> {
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
            let n = (&mut self.output)
                .take(LIMIT)
                .read_until(b'\n', &mut bytes)
                .await
                .map_err(|_| IO_ERROR)?;
            if n == 0 {
                return Err(IO_ERROR);
            }
            if bytes.last() != Some(&b'\n') {
                return Err("ACP message too large");
            }
            let line = std::str::from_utf8(&bytes).map_err(|_| INVALID)?;
            if line.contains(self.secret) {
                return Err("Refused sensitive ACP output");
            }
            let msg: Value = serde_json::from_str(line).map_err(|_| INVALID)?;
            if msg["jsonrpc"] != "2.0" {
                return Err(INVALID);
            }
            let Some(name) = msg["method"].as_str() else {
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
                    _ => "Turn failed. Check saved state before retrying.",
                });
            };
            let params = &msg["params"];
            let matching = self
                .session
                .as_deref()
                .is_some_and(|sid| params["sessionId"] == sid);
            if msg.get("id").is_some() {
                let reply = if matching
                    && name == "session/request_permission"
                    && method == "session/prompt"
                {
                    let outcome = self.permission(params).await?;
                    json!({"jsonrpc":"2.0","id":msg["id"],"result":{"outcome":outcome}})
                } else {
                    json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"Unsupported request"}})
                };
                self.write(reply).await?;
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
                let event = match u["sessionUpdate"].as_str() {
                    Some("compaction_update") => match u["status"].as_str() {
                        Some("in_progress") => Some(Event::Context("Compacting context…")),
                        Some("completed") => Some(Event::Context("Context compacted")),
                        Some("failed") => Some(Event::Context("Context compaction failed")),
                        Some("cancelled") => Some(Event::Context("Context compaction cancelled")),
                        _ => None,
                    },
                    Some("agent_message_chunk") => u["content"]["text"]
                        .as_str()
                        .map(|s| Event::Text(s.to_owned())),
                    Some("tool_call") => Some(Event::Tool(
                        u["title"].as_str().unwrap_or("Tool").to_owned(),
                    )),
                    Some("tool_call_update") => {
                        u["status"].as_str().map(|s| Event::Tool(s.to_owned()))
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
                format!(
                    "Offline shell · {:?}\nRead-only files. Output goes to the model.\n{args:#}",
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
                    .send(Event::Tool(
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

    // Last request before EOF. Missing diagnostics must never turn a
    // completed model call into a failure that invites a duplicate retry.
    async fn snapshot(&mut self) {
        let Some(id) = self.session.clone().filter(|_| self.runtime) else {
            return;
        };
        if let Ok(value) = self
            .rpc(8, "_tars/session/runtime", json!({"sessionId":id}))
            .await
            && let Some(state) = RuntimeSnapshot::parse(value, &id)
        {
            let _ = self.tx.send(Event::Runtime(state)).await;
        }
    }

    async fn open(&mut self, launch: &Launch, url: Option<&str>, action: &Action) -> Result<()> {
        let init = self
            .rpc(
                1,
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{"_meta":{(KEY):1},"session":{"compaction":{}}}}),
            )
            .await?;
        if init["protocolVersion"] != 1
            || init["agentCapabilities"]["mcpCapabilities"]["http"] != true
        {
            return Err("Need TARS ACP v1 with HTTP MCP support");
        }
        self.runtime = init["agentCapabilities"]["_meta"][KEY] == 1;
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
        let params = json!({"cwd":launch.cwd,"mcpServers":servers});
        self.select_session(params, action).await
    }
}

pub(super) async fn execute(
    launch: &Launch,
    gate: &Gate,
    tx: &mpsc::Sender<Event>,
    secret: &str,
    url: Option<&str>,
    action: Action,
) -> Result<&'static str> {
    let mut child = launch.spawn()?;
    let mut client = Client {
        input: child.stdin.take().ok_or(IO_ERROR)?,
        output: BufReader::new(child.stdout.take().ok_or(IO_ERROR)?),
        gate,
        launch,
        tx,
        secret,
        session: None,
        replay: Default::default(),
        runtime: false,
        usage: None,
    };
    let request = async {
        timeout(Duration::from_secs(30), client.open(launch, url, &action))
            .await
            .map_err(|_| "TARS startup timed out")??;
        let Action::Prompt(prompt) = action else {
            return Ok("Ready");
        };
        let params = json!({"sessionId":client.session,"prompt":[{"type":"text","text":prompt}]});
        let msg = client.rpc(3, "session/prompt", params).await?;
        match msg["stopReason"].as_str() {
            Some("end_turn") => Ok("Ready"),
            Some("cancelled") => Ok("Cancelled"),
            Some("refusal") => Ok("Declined"),
            Some("max_tokens" | "max_turn_requests") => Ok("Turn limit reached"),
            _ => Err(INVALID),
        }
    };
    let result = tokio::select! {
        biased;
        _=gate.stop.cancelled()=>Ok("Cancelled"),
        r=timeout(Duration::from_secs(900),request)=>r.unwrap_or(Err("Turn timed out")),
    };
    let cancelled = gate.stop.is_cancelled();
    // No new MCP dispatches once the prompt has settled or timed out.
    gate.stop.cancel();
    if matches!(result, Ok("Ready")) && !cancelled {
        let _ = timeout(Duration::from_secs(2), client.snapshot()).await;
    }
    if cancelled && client.session.is_some() {
        let _=client.write(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":client.session}})).await;
    }
    drop(client.input);
    let exit = timeout(Duration::from_secs(16), async {
        let _ = tokio::io::copy(&mut client.output, &mut tokio::io::sink()).await;
        child.wait().await
    })
    .await;
    if result.is_ok() && !matches!(exit,Ok(Ok(status)) if status.success()) {
        return Err("TARS shutdown failed. Verify saved state.");
    }
    result
}
