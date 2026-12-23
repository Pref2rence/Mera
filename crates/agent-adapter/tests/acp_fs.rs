//! End-to-end verification of the ACP `fs/write_text_file` channel against a
//! deterministic mock ACP agent.
//!
//! The default test run skips this test. Its real prerequisites are macOS and a
//! `python3` on `PATH` for the mock agent script (`#!/usr/bin/env python3`):
//! the test spawns a real ACP child process over stdio. No loopback model proxy
//! and no Seatbelt sandbox are involved on this mock path; the agent never
//! contacts a model (its endpoint is only validated as config), and Mera serves
//! `fs/write_text_file` in-process. Every directory the test touches is a
//! `tempfile` dir: Mera's own store/library home, the app data, the workspace
//! folder and the pinned TARS config dir (`tars_home`). Run it on macOS with:
//!
//! ```text
//! cargo test -p mera-agent-adapter --test acp_fs --locked --offline -- --ignored
//! ```
//!
//! The mock agent advertises ACP v1 with HTTP MCP, refuses to prompt unless
//! Mera advertised `fs: { readTextFile: false, writeTextFile: true }`, then
//! writes one text file through `fs/write_text_file` and confirms that
//! `fs/read_text_file` is refused with `-32601`. The test asserts the file
//! content, the attributed `AcpWrite` snapshot and that `Event::TurnChanges`
//! arrives before `Event::Finished`.

#![cfg(target_os = "macos")]

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mera_agent_adapter::HostContext;
use mera_agent_adapter::acp::{Access, Action, Desktop, Event, Settings};
use mera_app_host::file_history::{SnapshotSource, TurnOutcome};
use mera_app_host::{WorkspaceHost, WorkspaceHostBuilder, WorkspaceScope};
use mera_core::model::ProjectId;

struct TestHost {
    workspace: Arc<WorkspaceHost>,
    active: ProjectId,
}

impl HostContext for TestHost {
    fn workspace(&self) -> Arc<WorkspaceHost> {
        Arc::clone(&self.workspace)
    }

    fn active_project(&self) -> ProjectId {
        self.active.clone()
    }
}

const MOCK_AGENT: &str = r#"#!/usr/bin/env python3
# Minimal ACP v1 agent used by Mera's ignored fs/write_text_file end-to-end
# test. It never calls a model; it checks the client capability, writes one
# file through the client and confirms fs/read_text_file is unsupported.
import json
import sys

TARGET = @TARGET@
CONTENT = @CONTENT@

def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()

def read():
    line = sys.stdin.readline()
    if not line:
        return None
    return json.loads(line)

def reply(req_id, result=None, error=None):
    message = {"jsonrpc": "2.0", "id": req_id}
    if error is None:
        message["result"] = result
    else:
        message["error"] = error
    send(message)

def config_options():
    return [{
        "type": "select",
        "id": "mode",
        "currentValue": "ask",
        "options": [{"value": "ask"}, {"value": "read-only"}],
    }]

def wait_for(req_id):
    while True:
        message = read()
        if message is None:
            sys.exit(0)
        if message.get("id") == req_id:
            return message

fs_advertised = False

while True:
    message = read()
    if message is None:
        break
    method = message.get("method")
    req_id = message.get("id")
    params = message.get("params") or {}
    if method == "initialize":
        capabilities = (params.get("clientCapabilities") or {}).get("fs") or {}
        fs_advertised = (
            capabilities.get("writeTextFile") is True
            and capabilities.get("readTextFile") is False
        )
        reply(req_id, {
            "protocolVersion": 1,
            "agentInfo": {"name": "mock-acp", "version": "1.0.0"},
            "agentCapabilities": {
                "loadSession": True,
                "mcpCapabilities": {"http": True},
                "sessionCapabilities": {"list": {}, "resume": {}},
            },
        })
    elif method == "session/new":
        reply(req_id, {"sessionId": "mock-session", "configOptions": config_options()})
    elif method == "session/load":
        reply(req_id, {"sessionId": "mock-session", "configOptions": config_options()})
    elif method == "session/list":
        reply(req_id, {"sessions": [{
            "sessionId": "mock-session",
            "cwd": params.get("cwd"),
            "title": "Mock session",
            "updatedAt": "2026-01-01T00:00:00Z",
        }]})
    elif method == "session/close":
        reply(req_id, {})
    elif method == "session/prompt":
        if not fs_advertised:
            reply(req_id, {"stopReason": "refusal"})
            continue
        session = params.get("sessionId")
        send({
            "jsonrpc": "2.0",
            "id": 9001,
            "method": "fs/write_text_file",
            "params": {"sessionId": session, "path": TARGET, "content": CONTENT},
        })
        written = wait_for(9001)
        if "error" in written or written.get("result") != {}:
            reply(req_id, {"stopReason": "refusal"})
            continue
        send({
            "jsonrpc": "2.0",
            "id": 9002,
            "method": "fs/read_text_file",
            "params": {"sessionId": session, "path": TARGET},
        })
        read_back = wait_for(9002)
        if (read_back.get("error") or {}).get("code") != -32601:
            reply(req_id, {"stopReason": "refusal"})
            continue
        reply(req_id, {"stopReason": "end_turn"})
    elif req_id is not None:
        reply(req_id, error={"code": -32601, "message": "Unsupported request"})
"#;

fn json_string(value: &str) -> String {
    serde_json::to_string(value).expect("json string")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "spawns the mock ACP agent via `#!/usr/bin/env python3` (macOS + python3 on PATH; no model proxy or Seatbelt)"]
async fn mock_acp_fs_write_text_file_e2e() {
    let app = tempfile::tempdir().expect("app data dir");
    let workspace = Arc::new(
        WorkspaceHostBuilder::new(WorkspaceScope::new("test-acp-fs-e2e"), app.path())
            .build()
            .await
            .expect("build workspace"),
    );
    let project = ProjectId::new("default");
    let repo = tempfile::tempdir().expect("workspace repo");
    let folder = workspace
        .project_service()
        .add_folder(&project, repo.path())
        .await
        .expect("authorize folder");
    // `add_folder` stores the canonical root: on macOS a temp dir is `/var/...`
    // but only `/private/var/...` is canonical. Seed and address the target
    // through the folder path the host returned, and leave the file present so
    // `fs/write_text_file` resolves strictly inside the canonical root.
    let target = Path::new(folder.path()).join("notes.md");
    fs::write(&target, "original").expect("seed file");

    let bin_dir = tempfile::tempdir().expect("binary dir");
    let binary = bin_dir.path().join("mock-acp");
    let script = MOCK_AGENT
        .replace(
            "@TARGET@",
            &json_string(target.to_str().expect("utf-8 path")),
        )
        .replace("@CONTENT@", &json_string("written by mock ACP"));
    fs::write(&binary, script).expect("write mock agent");
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).expect("chmod mock agent");

    // Pinned TARS config dir: `tars_home` itself holds `config.toml` and the
    // 0600 `credentials.toml`, so profile reads never depend on an ambient
    // `TARS_HOME` or real `~/.tars`. The mock agent never calls the model, so
    // the endpoint is only validated (the launcher checks `config.toml` exists)
    // and never contacted.
    let home = tempfile::tempdir().expect("mera tars home");
    let tars_home = tempfile::tempdir().expect("tars config dir");
    let profile = tars_home.path();
    fs::write(
        profile.join("config.toml"),
        "version=1\ndefault_profile=\"test\"\n[profiles.test]\nprovider=\"openai-chat\"\nmodel=\"fixture\"\ncontext_window=32000\nendpoint=\"http://127.0.0.1:1/chat\"\n",
    )
    .expect("write profile config");
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(profile.join("credentials.toml"))
        .expect("create credentials")
        .write_all(b"version=1\n[credentials.test]\napi_key='fake-test-only'\n")
        .expect("write credentials");
    // Mera's own store/library home stays separate from the TARS config dir.
    // Keep the MCP server off so the test needs no adapter port either.
    let library = home.path().join("library");
    fs::create_dir(&library).expect("library dir");
    fs::write(library.join("mcp-off"), "").expect("disable MCP");

    let settings = Settings {
        folder: Some(folder),
        access: Access::Edit,
        binary,
        home: home.path().into(),
        tars_home: tars_home.path().into(),
        app_data: app.path().into(),
    };
    let host = Arc::new(TestHost {
        workspace: Arc::clone(&workspace),
        active: project.clone(),
    });
    let desktop = Desktop::default();
    let mut turn = desktop.request(
        host,
        project.clone(),
        settings,
        Action::Prompt("write notes".into()),
        Default::default(),
    );
    let mut changes = None;
    let mut order = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(60), turn.events.recv())
            .await
            .expect("turn event timeout")
            .expect("turn channel closed");
        match event {
            Event::TurnChanges(record) => {
                assert!(changes.is_none(), "one turn record per prompt");
                assert!(order.is_empty(), "TurnChanges precedes Finished");
                changes = Some(record);
                order.push("changes");
            }
            Event::Finished(result) => {
                assert_eq!(result, Ok("Ready"));
                order.push("finished");
                break;
            }
            Event::Notice(severity, text) => panic!("unexpected notice {severity:?}: {text}"),
            Event::Controls(_) | Event::History(_) | Event::Runtime(_) | Event::Usage(..) => {}
            Event::Capabilities(_) | Event::Conversations(..) => panic!("unexpected replay"),
            Event::Text(_)
            | Event::Thought(_)
            | Event::ToolUpdate(_)
            | Event::Delegation(_)
            | Event::WorkspaceTrustConfirmed { .. } => {}
            Event::Approval { .. } | Event::Elicitation { .. } => panic!("unexpected prompt"),
        }
    }
    assert_eq!(order, ["changes", "finished"]);
    let record = changes.expect("turn changes record");
    assert_eq!(record.outcome, TurnOutcome::Completed);
    assert!(record.baseline_complete && record.end_complete);
    assert!(
        record
            .changes
            .iter()
            .any(|change| change.rel_path == "notes.md"),
        "the turn records the ACP-written file"
    );
    assert_eq!(
        fs::read_to_string(&target).expect("read written file"),
        "written by mock ACP"
    );
    let history = workspace.file_history();
    let records = history
        .list_history(&project, None, Some("notes.md"))
        .await
        .expect("list history");
    let acp: Vec<_> = records
        .iter()
        .filter(|record| record.source == SnapshotSource::AcpWrite)
        .collect();
    assert_eq!(acp.len(), 1);
    assert_eq!(acp[0].turn_id.as_deref(), Some(record.id.as_str()));
    assert_eq!(
        acp[0].actor.as_ref().and_then(|actor| actor.id()),
        Some("tars")
    );
    desktop.shutdown().await;
    assert!(desktop.idle_process_id().is_none());
}
