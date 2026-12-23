//! One serialized connection per desktop. A zero idle timeout keeps the
//! one-shot API synchronous with process and adapter shutdown.
use super::{Client, INVALID};
use crate::acp::*;
use mera_app_host::file_history::TurnOutcome;
use mera_core::command::{CommandActor, CommandActorKind};
use serde_json::json;
use tokio::{io::BufReader, process::Child, time::timeout};

type Slot = Arc<tokio::sync::Mutex<Option<Live>>>;

const MAX_IDLE: Duration = Duration::from_secs(120);
/// Grace window for an ACP child to exit after `session/cancel`.
const AGENT_GRACEFUL_STOP: Duration = Duration::from_secs(5);
/// Bound on waiting after a forced child kill before continuing.
const AGENT_FORCED_STOP: Duration = Duration::from_secs(2);

pub struct Desktop {
    reporter: activity::Reporter,
    idle_timeout: Duration,
    slot: Slot,
    generation: Mutex<CancellationToken>,
}

impl Default for Desktop {
    fn default() -> Self {
        Self::with_idle_timeout(MAX_IDLE)
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl Desktop {
    /// Shorter leases are supported, including zero for a one-shot connection.
    pub fn with_idle_timeout(timeout: Duration) -> Self {
        Self {
            reporter: Default::default(),
            slot: Default::default(),
            generation: Default::default(),
            idle_timeout: timeout.min(MAX_IDLE),
        }
    }

    pub fn activity(&self) -> tokio::sync::watch::Receiver<Activity> {
        self.reporter.subscribe()
    }

    /// Retire the idle process or prevent the current request from keeping it.
    pub fn disconnect(&self) {
        std::mem::take(&mut *self.generation.lock().unwrap()).cancel();
    }

    /// Diagnostics for a parked connection. Never wait for an active prompt.
    pub fn idle_process_id(&self) -> Option<u32> {
        let slot = self.slot.try_lock().ok()?;
        slot.as_ref()?.child.id()
    }

    pub async fn shutdown(&self) {
        self.disconnect();
        let mut slot = self.slot.lock().await;
        if let Some(live) = slot.take() {
            let _ = live.close().await;
        }
    }

    pub fn request(
        &self,
        host: Arc<dyn HostContext>,
        project: ProjectId,
        settings: Settings,
        action: Action,
        stop: CancellationToken,
    ) -> Turn {
        self.request_in_topic(host, project, settings, action, stop, None)
    }

    pub fn request_in_topic(
        &self,
        host: Arc<dyn HostContext>,
        project: ProjectId,
        settings: Settings,
        action: Action,
        stop: CancellationToken,
        topic: Option<String>,
    ) -> Turn {
        let (tx, events) = mpsc::channel(128);
        let (cancel_agent_tx, cancel_agent_rx) = mpsc::channel(16);
        let settled = CancellationToken::new();
        let done = settled.clone();
        let slot = self.slot.clone();
        let generation = self.generation.lock().unwrap().clone();
        let cancel = stop.clone();
        let lease = Lease {
            reporter: self.reporter.clone(),
            generation,
            timeout: self.idle_timeout,
            cancel_agent_rx: Some(cancel_agent_rx),
        };
        tokio::spawn(async move {
            let gate = Arc::new(Gate {
                topic,
                session: Default::default(),
                turn: Default::default(),
                host,
                project,
                stop: CancellationToken::new(),
                commands: Default::default(),
                grants: Mutex::default(),
            });
            let result = run(slot, lease, gate, settings, action, &tx, cancel).await;
            done.cancel();
            let _ = tx.send(Event::Finished(result)).await;
        });
        Turn {
            events,
            stop,
            settled,
            cancel_agent: Some(cancel_agent_tx),
        }
    }
}

struct Lease {
    reporter: activity::Reporter,
    generation: CancellationToken,
    timeout: Duration,
    cancel_agent_rx: Option<mpsc::Receiver<String>>,
}

struct Live {
    client: Client,
    child: Child,
    adapter: Option<AgentAdapter>,
    registry: Arc<ConnectionRegistry>,
    settings: Settings,
    library: Library,
    generation: CancellationToken,
    idle: CancellationToken,
    next_id: u32,
}

impl Live {
    async fn start(
        gate: Arc<Gate>,
        settings: Settings,
        lease: Lease,
        tx: &mpsc::Sender<Event>,
    ) -> Result<Self> {
        let folders = gate.folders().await?;
        let approvals = gate.workspace().task_service().command_scope();
        let data = gate.workspace().config().paths().base_path().to_path_buf();
        let registry = Arc::new(ConnectionRegistry::new());
        let token = registry.issue(ConnectionBinding {
            id: "tars".into(),
            label: "TARS".into(),
            scope: ConnectionScope::Project(gate.project.clone()),
        });
        let library = settings.library()?;
        if !library.mcp && settings.access == Access::Commands {
            return Err("Enable Mera MCP to use offline shell");
        }
        let adapter = if library.mcp {
            Some(
                AgentAdapter::start(([127, 0, 0, 1], 0).into(), gate.clone(), registry.clone())
                    .await
                    .map_err(|_| "Cannot start local Mera tools")?,
            )
        } else {
            None
        };
        let (launch, mut child) = match launch::prepare(
            &settings,
            &gate.project,
            &folders,
            &data,
            adapter.as_ref().map(|a| a.local_addr().port()),
            &library,
            gate.stop.clone(),
        )
        .await
        .and_then(|launch| {
            let child = launch.spawn()?;
            Ok((launch, child))
        }) {
            Ok(pair) => pair,
            Err(error) => {
                gate.stop.cancel();
                registry.revoke(&token);
                if let Some(a) = adapter {
                    let _ = a.shutdown().await;
                }
                return Err(error);
            }
        };
        if let Some(mut scope) = launch.commands.clone() {
            scope.approvals = approvals;
            let _ = gate.commands.set(scope);
        }
        let client = Client {
            input: child.stdin.take().expect("piped stdin"),
            output: BufReader::new(child.stdout.take().expect("piped stdout")),
            gate,
            selection: None,
            launch,
            tx: tx.clone(),
            secret: token,
            session: None,
            replay: Default::default(),
            reporter: lease.reporter,
            activity: false,
            agents: false,
            workspace_trust: false,
            cancel_rx: None,
            next_cancel_id: 10_000,
            pending_cancels: Default::default(),
            runtime: false,
            can_close: false,
            can_title: false,
            can_delete: false,
            usage: None,
        };
        Ok(Self {
            client,
            child,
            adapter,
            registry,
            settings,
            library,
            generation: lease.generation,
            idle: Default::default(),
            next_id: 10,
        })
    }

    async fn valid(&mut self) -> bool {
        let c = &self.client;
        !self.generation.is_cancelled()
            && matches!(self.child.try_wait(), Ok(None))
            && c.still_selected()
            && c.gate.folders().await.as_ref() == Ok(&c.launch.folders)
            && launch::unchanged(&c.launch.folders)
    }

    async fn close(mut self) -> Result<()> {
        let mut c = self.client;
        c.reporter.phase(Phase::Closing);
        self.registry.revoke(&c.secret);
        if !c.gate.stop.is_cancelled() && matches!(self.child.try_wait(), Ok(None)) {
            let _ = c.close_session(self.next_id + 2).await;
        }
        c.gate.stop.cancel();
        drop(c.input);
        let exit = timeout(Duration::from_secs(16), async {
            let _ = tokio::io::copy(&mut c.output, &mut tokio::io::sink()).await;
            self.child.wait().await
        })
        .await;
        if let Some(a) = self.adapter {
            let _ = timeout(Duration::from_secs(2), a.shutdown()).await;
        }
        c.reporter.phase(Phase::Disconnected);
        if matches!(exit, Ok(Ok(status)) if status.success()) {
            Ok(())
        } else {
            Err("TARS shutdown failed. Verify saved state.")
        }
    }

    async fn execute(&mut self, action: Action, reuse: bool) -> Result<&'static str> {
        let client = &mut self.client;
        if !reuse {
            let url = self
                .adapter
                .as_ref()
                .map(|a| format!("http://{}/mcp", a.local_addr()));
            timeout(
                Duration::from_secs(30),
                client.open(url.as_deref(), &action),
            )
            .await
            .map_err(|_| "TARS startup timed out")??;
        }
        let (prompt, attachments) = match action {
            Action::Prompt(prompt) => {
                client.selection = None;
                (prompt, Vec::new())
            }
            Action::PromptWithAttachments { text, attachments } => {
                client.selection = SelectionTarget::from_attachments(&attachments)?;
                (text, attachments)
            }
            _ => {
                client.selection = None;
                return Ok("Ready");
            }
        };
        *client.gate.session.lock().map_err(|_| INVALID)? = client.session.clone();
        client.reporter.phase(Phase::Running);
        let prompt = self.library.expand_skill(prompt);
        let blocks = prompt::to_wire_blocks(prompt, attachments);
        let params = json!({"sessionId":client.session,"prompt":blocks});
        self.next_id += 1;
        let msg = client.rpc(self.next_id, "session/prompt", params).await?;
        match msg["stopReason"].as_str() {
            Some("end_turn") => Ok("Ready"),
            Some("cancelled") => Ok("Cancelled"),
            Some("refusal") => Ok("Declined"),
            Some("max_tokens" | "max_turn_requests") => Ok("Turn limit reached"),
            _ => Err(INVALID),
        }
    }
}

async fn run(
    slot: Slot,
    mut lease: Lease,
    gate: Arc<Gate>,
    settings: Settings,
    action: Action,
    tx: &mpsc::Sender<Event>,
    cancel: CancellationToken,
) -> Result<&'static str> {
    let cancel_agent_rx = lease.cancel_agent_rx.take();
    match &action {
        Action::Prompt(text) => prompt::validate_prompt(text, &[])?,
        Action::PromptWithAttachments { text, attachments } => {
            prompt::validate_prompt(text, attachments)?
        }
        _ => {}
    }
    let mut current = slot.lock().await;
    let mut previous = current.take();
    let reuse = if let Some(live) = previous.as_mut() {
        live.idle.cancel();
        matches!(
            action,
            Action::Prompt(_) | Action::PromptWithAttachments { .. }
        ) && live.settings == settings
            && gate.active_project() == gate.project
            && live.client.gate.project == gate.project
            && live.client.gate.topic == gate.topic
            && Arc::ptr_eq(&live.client.gate.workspace(), &gate.workspace())
            && live.valid().await
            && settings.library().as_ref() == Ok(&live.library)
            && live.client.launch.same_profile(&settings)
    } else {
        false
    };
    if !reuse && let Some(old) = previous.take() {
        old.close().await?;
    }
    let idle_timeout = lease.timeout;
    let mut live = match previous {
        Some(mut live) => {
            live.client.tx = tx.clone();
            live.client.cancel_rx = cancel_agent_rx;
            live.client.pending_cancels.clear();
            live
        }
        None if cancel.is_cancelled() => return Ok("Cancelled"),
        None => {
            let reporter = lease.reporter.clone();
            reporter.phase(Phase::Connecting);
            let mut started = Live::start(gate.clone(), settings, lease, tx)
                .await
                .inspect_err(|_| reporter.phase(Phase::Disconnected))?;
            started.client.cancel_rx = cancel_agent_rx;
            started
        }
    };
    let folders = live.client.launch.folders.clone();

    // Only prompt actions are workspace turns. A turn records file history:
    // a baseline scan before the agent runs and an end scan after it. Other
    // actions (inspect, configure, list, history, new, rename, delete) never
    // create turn records or scans.
    let prompt_turn = matches!(
        action,
        Action::Prompt(_) | Action::PromptWithAttachments { .. }
    );
    let mut turn_id: Option<String> = None;
    let mut refusal: Option<Result<&'static str>> = None;
    if prompt_turn {
        let id = next_turn_id();
        let actor = CommandActor::new(CommandActorKind::Agent).with_id("tars");
        let file_history = gate.workspace().file_history().clone();
        let scan_cancel = mera_core::task::CancelToken::new();
        let mut begin = Box::pin(file_history.begin_turn_with_cancel(
            &gate.project,
            gate.topic.clone(),
            Some(id.clone()),
            Some(actor),
            scan_cancel.clone(),
        ));
        let begin_result = tokio::select! {
            result = &mut begin => result,
            _ = cancel.cancelled() => {
                // Cancel the baseline scan, then wait for the scan to persist
                // its incomplete record before deciding the turn outcome.
                scan_cancel.cancel();
                let _ = file_history.cancel_turn_scan(&gate.project, &id);
                begin.await
            }
        };
        match begin_result {
            Ok(record) if record.baseline_complete => {
                // ACP `fs/write_text_file` writes are attributed to this turn
                // while the prompt runs.
                live.client.gate.set_turn_id(Some(id.clone()));
                turn_id = Some(id);
            }
            Ok(record) => {
                // An incomplete baseline cannot anchor a turn, so TARS does
                // not run. The UI still sees the incomplete record.
                let _ = tx.send(Event::TurnChanges(record)).await;
                refusal = Some(if cancel.is_cancelled() {
                    Ok("Cancelled")
                } else {
                    Err("Cannot record workspace file history")
                });
            }
            Err(_) => {
                refusal = Some(if cancel.is_cancelled() {
                    Ok("Cancelled")
                } else {
                    Err("Cannot record workspace file history")
                });
            }
        }
    }
    let mut revoked = false;
    let result = match refusal {
        Some(refusal) => refusal,
        // A cancel that arrived while the baseline was scanned still ends the
        // turn without running the agent.
        None if turn_id.is_some() && cancel.is_cancelled() => Ok("Cancelled"),
        None => {
            let monitor = async {
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if gate.folders().await.as_ref() != Ok(&folders) || !launch::unchanged(&folders)
                    {
                        break;
                    }
                }
            };
            let mut result = tokio::select! {
                biased;
                _=cancel.cancelled()=>Ok("Cancelled"),
                _=monitor=>{
                    revoked = true;
                    Err("Workspace changed. Start a new turn.")
                },
                r=timeout(Duration::from_secs(900),live.execute(action,reuse))=>r.unwrap_or(Err("Turn timed out")),
            };
            if matches!(result, Ok("Ready"))
                && !cancel.is_cancelled()
                && (gate.active_project() != gate.project
                    || gate.folders().await.as_ref() != Ok(&folders)
                    || !launch::unchanged(&folders))
            {
                result = Err("Workspace changed. Start a new turn.");
            }
            result
        }
    };
    let client = &mut live.client;
    client.cancel_rx = None;
    client.pending_cancels.clear();
    client.gate.grants.lock().unwrap().clear();

    // Stop the agent before `finish_turn` scans the workspace: a timed-out,
    // failed or cancelled turn must not leave a child process still mutating
    // files while the end boundary scan runs.
    let mut forced_kill = false;
    if revoked {
        // The workspace changed, so the launch is no longer valid: kill it
        // without waiting for a graceful shutdown.
        let _ = live.child.start_kill();
        forced_kill = true;
    }
    if abnormal_stop_required(&result, cancel.is_cancelled()) {
        client.gate.stop.cancel();
        let has_session = client.session.is_some();
        if let Some(session) = client.session.clone() {
            let message =
                json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}});
            let _ = client.write(message).await;
        }
        if !forced_kill {
            if has_session {
                // Give the agent a bounded grace window to honour
                // `session/cancel` and exit on its own.
                if !wait_for_child_exit(&mut live.child, AGENT_GRACEFUL_STOP).await {
                    let _ = live.child.start_kill();
                    forced_kill = true;
                }
            } else {
                // No session to cancel: stop the idle child directly.
                let _ = live.child.start_kill();
                forced_kill = true;
            }
        }
        if forced_kill {
            let _ = wait_for_child_exit(&mut live.child, AGENT_FORCED_STOP).await;
        }
    }
    // Every path after a complete baseline closes its turn record, including
    // errors, cancellation, timeouts and workspace revocation. The record is
    // sent before returning so the desktop wrapper's `Finished` always
    // follows it.
    if let Some(id) = turn_id.take() {
        let outcome = turn_outcome(&result, cancel.is_cancelled());
        let finished = gate
            .workspace()
            .file_history()
            .finish_turn(&gate.project, &id, outcome)
            .await;
        client.gate.set_turn_id(None);
        match finished {
            Ok(record) => {
                let _ = tx.send(Event::TurnChanges(record)).await;
            }
            Err(_) => {
                let _ = tx
                    .send(Event::Notice(
                        NoticeSeverity::Warning,
                        "File history for this turn is incomplete. Changes could not be recorded; check the workspace before relying on file history."
                            .into(),
                    ))
                    .await;
            }
        }
    }
    if matches!(result, Ok("Ready"))
        && !cancel.is_cancelled()
        && timeout(Duration::from_secs(2), client.snapshot(live.next_id + 1))
            .await
            .unwrap_or(false)
        && !idle_timeout.is_zero()
        && !cancel.is_cancelled()
        && live.settings.access == Access::Read
        && !live.generation.is_cancelled()
    {
        live.client.reporter.phase(Phase::Idle);
        live.next_id += 1;
        live.idle = CancellationToken::new();
        tokio::spawn(watch_idle(
            slot.clone(),
            live.idle.clone(),
            live.generation.clone(),
            idle_timeout,
        ));
        *current = Some(live);
    } else {
        let closed = live.close().await;
        if close_overrides_result(&result, forced_kill) {
            closed?
        }
    }
    result
}

/// Whether a turn result requires stopping the agent child before the end
/// boundary scan. Only a normal stop leaves the agent alive for reuse.
fn abnormal_stop_required(result: &Result<&'static str>, cancelled: bool) -> bool {
    cancelled || !matches!(*result, Ok("Ready" | "Declined" | "Turn limit reached"))
}

/// A close failure only overrides the turn result when the child was not
/// intentionally force-killed while stopping an abnormal turn.
fn close_overrides_result(result: &Result<&'static str>, forced_kill: bool) -> bool {
    result.is_ok() && !forced_kill
}

/// Poll `try_wait` until the child exits or `limit` elapses. Returns whether
/// the child was observed to exit.
async fn wait_for_child_exit(child: &mut Child, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(_) => return false,
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// File history outcome of one hosted prompt turn. A normal stop is a
/// completed turn, an agent or user cancellation is cancelled, and every
/// other failure (timeout, revoked workspace, transport error) is failed.
fn turn_outcome(result: &Result<&'static str>, cancelled: bool) -> TurnOutcome {
    if cancelled {
        return TurnOutcome::Cancelled;
    }
    match *result {
        Ok("Ready" | "Declined" | "Turn limit reached") => TurnOutcome::Completed,
        Ok("Cancelled") => TurnOutcome::Cancelled,
        _ => TurnOutcome::Failed,
    }
}

fn next_turn_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("turn-{nanos:x}-{:x}", rand::random::<u64>())
}

async fn watch_idle(
    slot: Slot,
    idle: CancellationToken,
    generation: CancellationToken,
    duration: Duration,
) {
    let expiry = tokio::time::sleep(duration);
    tokio::pin!(expiry);
    loop {
        let retire = tokio::select! {
            _=idle.cancelled()=>return,
            _=generation.cancelled()=>true,
            _=&mut expiry=>true,
            _=tokio::time::sleep(Duration::from_millis(500))=>false,
        };
        let mut guard = slot.lock().await;
        if idle.is_cancelled() {
            return;
        }
        let Some(live) = guard.as_mut() else { return };
        if retire || !live.valid().await {
            if let Some(live) = guard.take() {
                let _ = live.close().await;
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_outcome_maps_results_and_cancellation() {
        let completed: [Result<&'static str>; 3] =
            [Ok("Ready"), Ok("Declined"), Ok("Turn limit reached")];
        for done in completed {
            assert_eq!(turn_outcome(&done, false), TurnOutcome::Completed);
        }
        assert_eq!(
            turn_outcome(&Ok("Cancelled"), false),
            TurnOutcome::Cancelled
        );
        assert_eq!(turn_outcome(&Ok("Ready"), true), TurnOutcome::Cancelled);
        assert_eq!(turn_outcome(&Ok("Cancelled"), true), TurnOutcome::Cancelled);
        assert_eq!(
            turn_outcome(&Err("Turn timed out"), false),
            TurnOutcome::Failed
        );
        assert_eq!(
            turn_outcome(&Err("Workspace changed. Start a new turn."), false),
            TurnOutcome::Failed
        );
        assert_eq!(
            turn_outcome(&Err("TARS disconnected."), true),
            TurnOutcome::Cancelled
        );
        assert_eq!(turn_outcome(&Ok("unexpected"), false), TurnOutcome::Failed);
    }

    #[test]
    fn turn_ids_are_unique_and_prefixed() {
        let first = next_turn_id();
        let second = next_turn_id();
        assert!(first.starts_with("turn-"));
        assert!(first.len() <= 64);
        assert_ne!(first, second);
    }

    #[test]
    fn abnormal_stop_is_required_for_errors_and_cancellation() {
        assert!(!abnormal_stop_required(&Ok("Ready"), false));
        assert!(!abnormal_stop_required(&Ok("Declined"), false));
        assert!(!abnormal_stop_required(&Ok("Turn limit reached"), false));
        assert!(abnormal_stop_required(&Ok("Ready"), true));
        assert!(abnormal_stop_required(&Ok("Cancelled"), false));
        assert!(abnormal_stop_required(&Ok("Cancelled"), true));
        assert!(abnormal_stop_required(&Err("Turn timed out"), false));
        assert!(abnormal_stop_required(
            &Err("Workspace changed. Start a new turn."),
            false
        ));
        assert!(abnormal_stop_required(&Err("TARS disconnected."), false));
        assert!(abnormal_stop_required(&Ok("unexpected"), false));
    }

    #[test]
    fn close_failure_only_overrides_non_forced_ok_results() {
        assert!(close_overrides_result(&Ok("Cancelled"), false));
        assert!(!close_overrides_result(&Ok("Cancelled"), true));
        assert!(!close_overrides_result(&Ok("Ready"), true));
        assert!(!close_overrides_result(&Err("Turn timed out"), false));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_exit_polling_observes_exit_and_reaps_a_killed_child() {
        let mut quick = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        assert!(wait_for_child_exit(&mut quick, Duration::from_secs(5)).await);

        let mut slow = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 30")
            .spawn()
            .unwrap();
        assert!(!wait_for_child_exit(&mut slow, Duration::from_millis(50)).await);
        let _ = slow.start_kill();
        assert!(wait_for_child_exit(&mut slow, Duration::from_secs(5)).await);
    }
}
