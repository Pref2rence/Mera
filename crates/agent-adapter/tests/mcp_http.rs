//! End-to-end MCP tests: a real kernel-only workspace, the adapter on
//! 127.0.0.1:0, and the rmcp client over Streamable HTTP.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use mera_agent_adapter::{
    AgentAdapter, ConnectionBinding, ConnectionRegistry, ConnectionScope, HostContext,
};
use mera_app_host::{InvokeRequest, WorkspaceHost, WorkspaceHostBuilder, WorkspaceScope};
use mera_core::command::{CommandActor, CommandActorKind, CommandProvenance, OperationContext};
use mera_core::model::ProjectId;
use mera_core::project::ProjectMetadata;
use mera_core::task::CancelToken;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::service::RunningService;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use serde_json::{Value, json};

const TOKEN_ID: &str = "mcp-test";
const TOKEN_LABEL: &str = "MCP test";

struct TestHost {
    workspace: RwLock<Arc<WorkspaceHost>>,
    active: RwLock<ProjectId>,
}

impl TestHost {
    fn new(workspace: WorkspaceHost) -> Self {
        Self {
            workspace: RwLock::new(Arc::new(workspace)),
            active: RwLock::new(ProjectId::new("default")),
        }
    }

    fn replace_workspace(&self, workspace: WorkspaceHost) {
        *self.workspace.write().expect("workspace lock") = Arc::new(workspace);
    }

    fn set_active(&self, project: ProjectId) {
        *self.active.write().expect("active lock") = project;
    }
}

impl HostContext for TestHost {
    fn workspace(&self) -> Arc<WorkspaceHost> {
        Arc::clone(&self.workspace.read().expect("workspace lock"))
    }

    fn active_project(&self) -> ProjectId {
        self.active.read().expect("active lock").clone()
    }
}

struct Harness {
    _temp: tempfile::TempDir,
    base: PathBuf,
    host: Arc<TestHost>,
    registry: Arc<ConnectionRegistry>,
    adapter: AgentAdapter,
}

impl Harness {
    async fn start(scope: ConnectionScope) -> (Self, String) {
        let temp = tempfile::tempdir().expect("temp dir");
        let base = temp.path().to_path_buf();
        let workspace = build_host(&base).await;
        let host = Arc::new(TestHost::new(workspace));
        let registry = Arc::new(ConnectionRegistry::new());
        let token = registry.issue(ConnectionBinding {
            id: TOKEN_ID.to_owned(),
            label: TOKEN_LABEL.to_owned(),
            scope,
        });
        let adapter = AgentAdapter::start(
            "127.0.0.1:0".parse().expect("loopback address"),
            host.clone(),
            registry.clone(),
        )
        .await
        .expect("start adapter");
        let harness = Self {
            _temp: temp,
            base,
            host,
            registry,
            adapter,
        };
        (harness, token)
    }

    fn url(&self) -> String {
        format!("http://{}/mcp", self.adapter.local_addr())
    }

    fn board_path(&self, project: &str) -> PathBuf {
        self.base.join("projects").join(project).join("board.json")
    }

    async fn connect(&self, token: &str) -> RunningService<rmcp::RoleClient, ()> {
        let transport = StreamableHttpClientTransport::with_client(
            reqwest013::Client::new(),
            StreamableHttpClientTransportConfig::with_uri(self.url()).auth_header(token),
        );
        ().serve(transport).await.expect("MCP initialize")
    }

    /// Stop the server and wait for its task, so no listener outlives a test.
    async fn stop(self) {
        self.adapter.shutdown().await;
    }
}

async fn build_host(base: &Path) -> WorkspaceHost {
    WorkspaceHostBuilder::new(WorkspaceScope::new("test-agent-adapter"), base)
        .build()
        .await
        .expect("build workspace")
}

async fn create_project(host: &WorkspaceHost, id: &str) {
    host.project_service()
        .create_project(
            ProjectId::new(id),
            ProjectMetadata::new(
                "Adapter project",
                "agent adapter test project",
                "2026-01-01T00:00:00Z".into(),
                "2026-01-01T00:00:00Z".into(),
            ),
        )
        .await
        .expect("create project");
}

fn args(value: Value) -> serde_json::Map<String, Value> {
    value.as_object().expect("object arguments").clone()
}

fn note_contents(board: &Value) -> Vec<String> {
    // board.json stores items as an id-keyed object; board.read returns an array.
    let items: Vec<&Value> = match &board["items"] {
        Value::Array(items) => items.iter().collect(),
        Value::Object(items) => items.values().collect(),
        other => panic!("unexpected items: {other}"),
    };
    items
        .into_iter()
        .filter(|item| item["kind"]["type"] == "note")
        .map(|item| {
            item["kind"]["content"]
                .as_str()
                .expect("note content")
                .to_owned()
        })
        .collect()
}

fn read_board(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).expect("board file")).expect("board json")
}

/// Every `*.port` model-proxy marker file under `root`, recursively and never
/// following symlinks. The direct TARS architecture must leave none behind.
fn port_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "port") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

async fn activity_records(host: &WorkspaceHost, project: &ProjectId) -> Vec<Value> {
    let result = host
        .operation_service()
        .invoke(
            project,
            InvokeRequest {
                name: "activity.list".to_owned(),
                input: json!({ "limit": 50 }),
                context: OperationContext::new(
                    CommandActor::new(CommandActorKind::Human),
                    CommandProvenance::Direct,
                ),
                cancel: CancelToken::new(),
                run: None,
                input_sources: Default::default(),
            },
        )
        .await
        .expect("activity.list");
    result.output["records"]
        .as_array()
        .expect("records")
        .clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_list_projects_board_operations_with_asset_import_and_library_add() {
    let (harness, token) =
        Harness::start(ConnectionScope::Project(ProjectId::new("default"))).await;
    let client = harness.connect(&token).await;
    let tools = client.list_tools(None).await.expect("tools/list").tools;

    assert!(!tools.iter().any(|t| t.name.starts_with("task_")));
    let add = tools
        .iter()
        .find(|tool| tool.name == "board__add_notes")
        .expect("board__add_notes is listed");
    assert!(
        tools.iter().any(|tool| tool.name == "board__preview"),
        "board__preview is listed"
    );
    assert!(
        tools.iter().any(|tool| tool.name == "asset__import"),
        "asset__import is listed"
    );
    assert!(
        tools.iter().any(|tool| tool.name == "library__add"),
        "library__add is listed"
    );
    assert!(
        tools
            .iter()
            .any(|tool| tool.name == "project__list_folders"),
        "project__list_folders is listed"
    );
    assert!(
        tools.iter().all(|tool| tool.name != "project__add_folder"),
        "project__add_folder is never listed"
    );
    assert!(
        tools
            .iter()
            .all(|tool| tool.name != "project__remove_folder"),
        "project__remove_folder is never listed"
    );
    assert!(
        tools.iter().all(|tool| tool.name != "library__remove"),
        "library__remove is never listed"
    );
    assert!(
        tools.iter().all(|tool| tool.name != "library__purge"),
        "library__purge is never listed"
    );
    assert!(
        tools
            .iter()
            .any(|tool| tool.name == "dynamic_workflow__run"),
        "dynamic_workflow__run is listed"
    );
    assert!(
        tools.iter().any(|tool| tool.name == "script__python"),
        "script__python is listed"
    );
    assert!(
        tools
            .iter()
            .all(|tool| tool.name != "dynamic_workflow__resume"),
        "dynamic_workflow__resume is never listed"
    );

    let infos = harness
        .host
        .workspace()
        .operation_service()
        .list(&ProjectId::new("default"))
        .await;
    let spec = &infos
        .iter()
        .find(|info| info.spec.name == "board.add_notes")
        .expect("board.add_notes is registered")
        .spec;
    assert_eq!(add.description.as_deref(), Some(spec.description.as_str()));
    assert_eq!(
        Value::Object((*add.input_schema).clone()),
        spec.input_schema,
        "the projected input schema is the operation's schema"
    );
    assert_eq!(
        Value::Object((**add.output_schema.as_ref().expect("output schema")).clone(),),
        spec.output_schema,
        "the projected output schema is the operation's schema"
    );
    let hints = add.annotations.as_ref().expect("annotations");
    assert_eq!(hints.read_only_hint, Some(false));
    assert_eq!(hints.destructive_hint, Some(false));
    assert_eq!(hints.idempotent_hint, Some(false));
    assert_eq!(hints.open_world_hint, Some(false));

    client.cancel().await.expect("close client");
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn call_add_notes_writes_the_board_and_one_agent_activity_record() {
    let (harness, token) =
        Harness::start(ConnectionScope::Project(ProjectId::new("default"))).await;
    let client = harness.connect(&token).await;

    let result = client
        .call_tool(
            CallToolRequestParams::new("board__add_notes").with_arguments(args(json!({
                "notes": [
                    { "content": "First note" },
                    { "content": "Second note", "position": { "x": 500, "y": 0 } }
                ]
            }))),
        )
        .await
        .expect("tools/call");
    assert_eq!(result.is_error, Some(false));

    let structured = result
        .structured_content
        .as_ref()
        .expect("structured content")
        .clone();
    let text = result.content[0]
        .as_text()
        .expect("text content")
        .text
        .clone();
    assert_eq!(
        serde_json::from_str::<Value>(&text).expect("text content is JSON"),
        structured,
        "the text form carries the same structured result"
    );
    assert_eq!(
        structured["item_ids"].as_array().expect("item ids").len(),
        2
    );
    assert_eq!(structured["version"], json!(1));
    assert!(
        structured["history_entry_id"].is_string(),
        "the batch names its history entry"
    );

    let contents = note_contents(&read_board(&harness.board_path("default")));
    assert_eq!(contents, vec!["First note", "Second note"]);

    let records = activity_records(&harness.host.workspace(), &ProjectId::new("default")).await;
    assert_eq!(records.len(), 1, "exactly the board record is written");
    assert_eq!(records[0]["actor"]["kind"], json!("Agent"));
    assert_eq!(records[0]["actor"]["id"], json!(TOKEN_ID));
    assert_eq!(records[0]["actor"]["label"], json!(TOKEN_LABEL));

    client.cancel().await.expect("close client");
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn active_project_binding_follows_host_changes() {
    let (harness, token) = Harness::start(ConnectionScope::ActiveProject).await;
    {
        let workspace = harness.host.workspace();
        create_project(&workspace, "p1").await;
        create_project(&workspace, "p2").await;
    }
    let client = harness.connect(&token).await;

    harness.host.set_active(ProjectId::new("p1"));
    client
        .call_tool(
            CallToolRequestParams::new("board__add_notes")
                .with_arguments(args(json!({ "notes": [{ "content": "alpha" }] }))),
        )
        .await
        .expect("add to p1");

    harness.host.set_active(ProjectId::new("p2"));
    client
        .call_tool(
            CallToolRequestParams::new("board__add_notes")
                .with_arguments(args(json!({ "notes": [{ "content": "beta" }] }))),
        )
        .await
        .expect("add to p2");

    assert_eq!(
        note_contents(&read_board(&harness.board_path("p1"))),
        vec!["alpha"]
    );
    assert_eq!(
        note_contents(&read_board(&harness.board_path("p2"))),
        vec!["beta"]
    );

    client.cancel().await.expect("close client");
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn excluded_tool_returns_a_tool_error() {
    let (harness, token) =
        Harness::start(ConnectionScope::Project(ProjectId::new("default"))).await;
    let client = harness.connect(&token).await;

    let result = client
        .call_tool(
            CallToolRequestParams::new("dynamic_workflow__resume").with_arguments(args(json!({
                "run_id": "test-run"
            }))),
        )
        .await
        .expect("tools/call");
    assert_eq!(result.is_error, Some(true));
    let text = result.content[0]
        .as_text()
        .expect("text error")
        .text
        .clone();
    assert!(
        text.contains("not exposed"),
        "unexpected error text: {text}"
    );

    client.cancel().await.expect("close client");
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_asset_import_outside_folders_returns_a_tool_error_and_does_not_import() {
    let (harness, token) =
        Harness::start(ConnectionScope::Project(ProjectId::new("default"))).await;
    let client = harness.connect(&token).await;
    let source = harness.base.join("candidate.txt");
    fs::write(&source, "not imported").expect("write source");

    let result = client
        .call_tool(
            CallToolRequestParams::new("asset__import").with_arguments(args(json!({
                "paths": [source.to_string_lossy()]
            }))),
        )
        .await
        .expect("tools/call");
    assert_eq!(result.is_error, Some(true));
    let text = result.content[0]
        .as_text()
        .expect("text error")
        .text
        .clone();
    assert!(
        text.contains("outside workspace"),
        "unexpected error text: {text}"
    );
    assert_eq!(
        result
            .structured_content
            .as_ref()
            .expect("structured error")["code"],
        json!("ASSET/CALLER_PATH_OUTSIDE_WORKSPACE")
    );

    let listed = harness
        .host
        .workspace()
        .operation_service()
        .invoke(
            &ProjectId::new("default"),
            InvokeRequest {
                name: "asset.list".to_owned(),
                input: json!({}),
                context: OperationContext::new(
                    CommandActor::new(CommandActorKind::Human),
                    CommandProvenance::Direct,
                ),
                cancel: CancelToken::new(),
                run: None,
                input_sources: Default::default(),
            },
        )
        .await
        .expect("asset.list");
    assert_eq!(listed.output["assets"], json!([]), "nothing was imported");

    client.cancel().await.expect("close client");
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_item_returns_the_core_diagnostic_as_a_tool_error() {
    let (harness, token) =
        Harness::start(ConnectionScope::Project(ProjectId::new("default"))).await;
    let client = harness.connect(&token).await;

    let result = client
        .call_tool(
            CallToolRequestParams::new("board__remove_items").with_arguments(args(json!({
                "item_ids": ["missing-item"]
            }))),
        )
        .await
        .expect("tools/call");
    assert_eq!(result.is_error, Some(true));
    let text = result.content[0]
        .as_text()
        .expect("text error")
        .text
        .clone();
    assert!(
        text.contains("CORE/BOARD_ITEM_MISSING"),
        "unexpected text: {text}"
    );
    assert!(
        text.contains("board item does not exist"),
        "unexpected text: {text}"
    );
    assert_eq!(
        result
            .structured_content
            .as_ref()
            .expect("structured error")["code"],
        json!("CORE/BOARD_ITEM_MISSING")
    );

    client.cancel().await.expect("close client");
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_missing_tokens_wrong_tokens_and_foreign_origins_or_hosts() {
    let (harness, token) =
        Harness::start(ConnectionScope::Project(ProjectId::new("default"))).await;
    let http = reqwest013::Client::new();
    let url = harness.url();

    let missing = http.post(&url).send().await.expect("no token request");
    assert_eq!(missing.status(), reqwest013::StatusCode::UNAUTHORIZED);
    assert_eq!(
        missing.headers()["www-authenticate"],
        "Bearer",
        "401 advertises the scheme"
    );

    let wrong = http
        .post(&url)
        .header("Authorization", format!("Bearer {}", "0".repeat(64)))
        .send()
        .await
        .expect("wrong token request");
    assert_eq!(wrong.status(), reqwest013::StatusCode::UNAUTHORIZED);

    let foreign_origin = http
        .post(&url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Origin", "http://evil.example")
        .body("{}")
        .send()
        .await
        .expect("foreign origin request");
    assert_eq!(foreign_origin.status(), reqwest013::StatusCode::FORBIDDEN);

    let foreign_host = http
        .post(&url)
        .header("Authorization", format!("Bearer {token}"))
        .header(reqwest013::header::HOST, "evil.example")
        .body("{}")
        .send()
        .await
        .expect("foreign host request");
    assert_eq!(foreign_host.status(), reqwest013::StatusCode::FORBIDDEN);

    assert!(harness.registry.resolve(&token).is_some());
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rebuilt_workspace_sees_persisted_board_state() {
    let (harness, token) =
        Harness::start(ConnectionScope::Project(ProjectId::new("default"))).await;
    let client = harness.connect(&token).await;

    client
        .call_tool(
            CallToolRequestParams::new("board__add_notes")
                .with_arguments(args(json!({ "notes": [{ "content": "persisted" }] }))),
        )
        .await
        .expect("add note");

    let rebuilt = build_host(&harness.base).await;
    harness.host.replace_workspace(rebuilt);

    let read = client
        .call_tool(CallToolRequestParams::new("board__read").with_arguments(args(json!({}))))
        .await
        .expect("board__read");
    assert_eq!(read.is_error, Some(false));
    let structured = read.structured_content.expect("snapshot");
    assert_eq!(note_contents(&structured), vec!["persisted"]);

    client.cancel().await.expect("close client");
    harness.stop().await;
}

/// After an MCP board commit, a disconnect followed by a reopen of the project
/// from disk must surface the committed note exactly once, with one Agent
/// activity record and no duplicate on a further reopen/read.
#[tokio::test(flavor = "multi_thread")]
async fn disconnect_then_reopen_keeps_one_committed_note_and_one_agent_activity() {
    let project = ProjectId::new("default");
    let (harness, token) = Harness::start(ConnectionScope::Project(project.clone())).await;
    let client = harness.connect(&token).await;

    let commit = client
        .call_tool(
            CallToolRequestParams::new("board__add_notes")
                .with_arguments(args(json!({ "notes": [{ "content": "Committed once" }] }))),
        )
        .await
        .expect("tools/call board__add_notes");
    assert_eq!(commit.is_error, Some(false));
    let committed = commit.structured_content.expect("commit result");
    assert_eq!(
        committed["item_ids"].as_array().expect("item ids").len(),
        1,
        "one note was committed"
    );
    assert_eq!(committed["version"], json!(1));

    // Disconnect, then reopen the project from disk.
    client.cancel().await.expect("close client");
    let rebuilt = build_host(&harness.base).await;
    harness.host.replace_workspace(rebuilt);

    let reopened = harness.connect(&token).await;
    for attempt in 0..2 {
        let read = reopened
            .call_tool(CallToolRequestParams::new("board__read").with_arguments(args(json!({}))))
            .await
            .expect("board__read");
        assert_eq!(read.is_error, Some(false));
        let snapshot = read.structured_content.expect("snapshot");
        assert_eq!(
            note_contents(&snapshot),
            vec!["Committed once"],
            "reopen {attempt} sees the committed note exactly once"
        );
        assert_eq!(
            snapshot["version"],
            json!(1),
            "the board version reflects the single commit"
        );
        let records = activity_records(&harness.host.workspace(), &project).await;
        assert_eq!(records.len(), 1, "reopen {attempt} wrote no extra activity");
        assert_eq!(records[0]["actor"]["kind"], json!("Agent"));
        assert_eq!(records[0]["actor"]["id"], json!(TOKEN_ID));
    }

    // A second reopen from disk must not duplicate the note or the activity.
    let rebuilt = build_host(&harness.base).await;
    harness.host.replace_workspace(rebuilt);
    let read = reopened
        .call_tool(CallToolRequestParams::new("board__read").with_arguments(args(json!({}))))
        .await
        .expect("board__read after second reopen");
    assert_eq!(read.is_error, Some(false));
    let snapshot = read.structured_content.expect("snapshot");
    assert_eq!(note_contents(&snapshot), vec!["Committed once"]);
    assert_eq!(snapshot["version"], json!(1));
    let records = activity_records(&harness.host.workspace(), &project).await;
    assert_eq!(records.len(), 1, "the Agent record stays single");
    assert_eq!(records[0]["actor"]["kind"], json!("Agent"));
    assert_eq!(records[0]["actor"]["id"], json!(TOKEN_ID));
    assert_eq!(
        note_contents(&read_board(&harness.board_path("default"))),
        vec!["Committed once"],
        "board.json on disk holds one note"
    );

    reopened.cancel().await.expect("close client");
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fixed_project_binding_ignores_the_active_project() {
    let (harness, token) =
        Harness::start(ConnectionScope::Project(ProjectId::new("default"))).await;
    create_project(&harness.host.workspace(), "other").await;
    harness.host.set_active(ProjectId::new("other"));
    let client = harness.connect(&token).await;

    client
        .call_tool(
            CallToolRequestParams::new("board__add_notes")
                .with_arguments(args(json!({ "notes": [{ "content": "fixed scope" }] }))),
        )
        .await
        .expect("add note");

    assert_eq!(
        note_contents(&read_board(&harness.board_path("default"))),
        vec!["fixed scope"]
    );
    assert!(
        note_contents(&read_board(&harness.board_path("other"))).is_empty(),
        "the active project's board stayed empty"
    );

    client.cancel().await.expect("close client");
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_tool_returns_a_tool_error() {
    let (harness, token) =
        Harness::start(ConnectionScope::Project(ProjectId::new("default"))).await;
    let client = harness.connect(&token).await;

    let result = client
        .call_tool(CallToolRequestParams::new("nope__nope"))
        .await
        .expect("tools/call");
    assert_eq!(result.is_error, Some(true));
    let text = result.content[0]
        .as_text()
        .expect("text error")
        .text
        .clone();
    assert!(
        text.contains("not exposed"),
        "unexpected error text: {text}"
    );

    client.cancel().await.expect("close client");
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn revoked_token_is_rejected() {
    let (harness, token) =
        Harness::start(ConnectionScope::Project(ProjectId::new("default"))).await;
    assert!(harness.registry.revoke(&token));

    let response = reqwest013::Client::new()
        .post(harness.url())
        .header(reqwest013::header::AUTHORIZATION, format!("Bearer {token}"))
        .body("{}")
        .send()
        .await
        .expect("revoked token request");
    assert_eq!(response.status(), reqwest013::StatusCode::UNAUTHORIZED);

    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn initialize_issues_session_id_and_advertises_tool_list_changed() {
    let (harness, token) =
        Harness::start(ConnectionScope::Project(ProjectId::new("default"))).await;

    let response = reqwest013::Client::new()
        .post(harness.url())
        .header(reqwest013::header::AUTHORIZATION, format!("Bearer {token}"))
        .header(reqwest013::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest013::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "session-initialize-test", "version": "0.0.0" }
                }
            })
            .to_string(),
        )
        .send()
        .await
        .expect("raw initialize request");

    assert_eq!(response.status(), reqwest013::StatusCode::OK);
    assert!(
        response.headers().get("mcp-session-id").is_some(),
        "session-backed Streamable HTTP must issue an mcp-session-id header"
    );
    let raw = response.text().await.expect("initialize body");
    let json_line = raw
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap_or(raw.as_str());
    let body: Value = serde_json::from_str(json_line).expect("initialize json");
    assert_eq!(
        body["result"]["capabilities"]["tools"]["listChanged"],
        json!(true)
    );

    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mod_visibility_changes_push_tool_list_changed_notification() {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use mera_app_host::{InstalledModRecord, ModInstallSource, ModInventoryStore, ModStorePaths};
    use mod_sdk::Mod;
    use mod_sdk::package::{EntrypointSpec, ModPackageManifest, ModPermissions};
    use mod_sdk::testing::SampleMod;
    use rmcp::ClientHandler;
    use rmcp::service::{NotificationContext, RoleClient};
    use tokio::sync::Notify;

    #[derive(Clone)]
    struct NotifyingClient {
        count: Arc<AtomicUsize>,
        notify: Arc<Notify>,
    }

    impl ClientHandler for NotifyingClient {
        async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
            self.count.fetch_add(1, Ordering::SeqCst);
            self.notify.notify_waiters();
        }
    }

    let (harness, token) =
        Harness::start(ConnectionScope::Project(ProjectId::new("default"))).await;
    let workspace = harness.host.workspace();

    // Register SampleMod in the workspace's ModRegistry and mirror an installed record
    // with empty `agent_visible_operations` so ModManagerService controls visibility.
    let sample = Arc::new(SampleMod::new());
    let sample_manifest = sample.manifest().clone();
    workspace
        .mod_registry()
        .register_and_start(sample as Arc<dyn Mod>, workspace.event_bus())
        .await
        .expect("start sample mod");

    let app_data_root = harness.base.clone();
    let store = ModInventoryStore::new(ModStorePaths::new(&app_data_root));
    let mut inv = store.load().unwrap();
    inv.mods.insert(
        sample_manifest.id.clone(),
        InstalledModRecord {
            manifest: sample_manifest.clone(),
            package: ModPackageManifest {
                schema_version: 1,
                id: sample_manifest.id.clone(),
                version: sample_manifest.version.clone(),
                target: "noarch".to_owned(),
                api: sample_manifest.api.clone(),
                author: None,
                homepage: None,
                license: None,
                entrypoint: EntrypointSpec::Binary {
                    path: "bin/sample".to_owned(),
                },
                permissions: ModPermissions::default(),
            },
            source: ModInstallSource::LocalArchive {
                filename: "sample.rmod.tar.gz".to_owned(),
            },
            package_sha256: None,
            install_dir: app_data_root.clone(),
            enabled: true,
            installed_at: "2026-11-14T00:00:00Z".to_owned(),
            granted_permissions: ModPermissions::default(),
            agent_visible_operations: BTreeSet::new(),
        },
    );
    store.save(&inv).unwrap();

    // Build a fresh workspace sharing the registry over the persisted inventory so
    // `sample` starts hidden in `ModVisibilityTable`.
    let rebuilt =
        WorkspaceHostBuilder::new(WorkspaceScope::new("test-agent-adapter"), &harness.base)
            .event_bus(workspace.event_bus().clone())
            .mod_registry(Arc::clone(workspace.mod_registry()))
            .build()
            .await
            .expect("rebuild host with sample inventory");
    harness.host.replace_workspace(rebuilt);

    let count = Arc::new(AtomicUsize::new(0));
    let notify = Arc::new(Notify::new());
    let handler = NotifyingClient {
        count: Arc::clone(&count),
        notify: Arc::clone(&notify),
    };
    let transport = StreamableHttpClientTransport::with_client(
        reqwest013::Client::new(),
        StreamableHttpClientTransportConfig::with_uri(harness.url()).auth_header(&token),
    );
    let client = handler
        .serve(transport)
        .await
        .expect("connect notifying client");

    let initial_tools = client
        .list_tools(None)
        .await
        .expect("initial tools/list")
        .tools;
    assert!(
        initial_tools.iter().all(|t| t.name != "sample__echo"),
        "unapproved mod tool must stay hidden initially"
    );

    // Explicitly check `sample.echo` -> pushes notifications/tools/list_changed and exposes tool.
    let mut visible = BTreeSet::new();
    visible.insert("sample.echo".to_owned());
    harness
        .host
        .workspace()
        .mod_manager()
        .set_agent_visible_operations("sample", visible)
        .await
        .expect("enable sample.echo visibility");

    tokio::time::timeout(Duration::from_secs(5), async {
        while count.load(Ordering::SeqCst) < 1 {
            notify.notified().await;
        }
    })
    .await
    .expect("timed out waiting for notifications/tools/list_changed on enable");

    let tools_after_enable = client
        .list_tools(None)
        .await
        .expect("tools/list after enable")
        .tools;
    assert!(tools_after_enable.iter().any(|t| t.name == "sample__echo"));

    // Unchecking `sample.echo` pushes another notification and hides it again.
    harness
        .host
        .workspace()
        .mod_manager()
        .set_agent_visible_operations("sample", BTreeSet::new())
        .await
        .expect("disable sample.echo visibility");

    tokio::time::timeout(Duration::from_secs(5), async {
        while count.load(Ordering::SeqCst) < 2 {
            notify.notified().await;
        }
    })
    .await
    .expect("timed out waiting for notifications/tools/list_changed on disable");

    let tools_after_disable = client
        .list_tools(None)
        .await
        .expect("tools/list after disable")
        .tools;
    assert!(tools_after_disable.iter().all(|t| t.name != "sample__echo"));

    client.cancel().await.expect("close client");
    harness.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires MERA_TARS_BIN pointing to an ACP-capable TARS executable"]
async fn hosted_tars() {
    use mera_agent_adapter::acp::{Access, Event, Settings, Turn};
    let project = ProjectId::new("default");
    let (h, _) = Harness::start(ConnectionScope::Project(project.clone())).await;
    let folder = tempfile::tempdir().unwrap();
    let host = h.host.workspace();
    host.project_service()
        .add_folder(&project, folder.path())
        .await
        .unwrap();
    use axum::{Json, Router, routing::post};
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    // Mock only the model. Keep both protocol transports and the real board.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let waiting = Arc::new(tokio::sync::Notify::new());
    let signal = waiting.clone();
    let app = Router::new().route(
        "/chat",
        post(move |headers:axum::http::HeaderMap,Json(req): Json<Value>| {
            assert_eq!(headers["authorization"],"Bearer fake-test-only");
            let signal = signal.clone();
            async move {
                let messages=req["messages"].as_array().unwrap();
                let user=messages.iter().rev().find(|m|m["role"]=="user").map(|m|m["content"].as_str().unwrap_or("")).unwrap_or("");
                if user.contains("library-probe") {
                    let tools=req["tools"].as_array().unwrap();
                    let has=|prefix:&str|tools.iter().any(|t|t["function"]["name"].as_str().unwrap().starts_with(prefix));
                    let delta=if user=="Expanded library-probe" && has("load_skill") && !has("mcp_mera_") {
                        json!({"content":"command-ok"})
                    }else if user.starts_with("Call load_skill with name `brief`") && has("load_skill") && !has("mcp_mera_") {
                        if messages.last().unwrap()["role"]=="tool" {
                            if messages.last().unwrap().to_string().contains("fixture-skill-marker"){json!({"content":"skill-ok"})}else{json!({"content":"skill-failed"})}
                        }else{
                            json!({"tool_calls":[{"index":0,"type":"function","id":"load_brief","function":{"name":"load_skill","arguments":json!({"name":"brief"}).to_string()}}]})
                        }
                    }else if user=="/review library-probe" && !has("load_skill") && has("mcp_mera_") {
                        json!({"content":"paused-ok"})
                    }else if user=="disconnect library-probe" && !has("mcp_mera_") {
                        json!({"content":"disconnected"})
                    }else{json!({"content":format!("mismatch user={user} skill={} mcp={}",has("load_skill"),has("mcp_mera_"))})};
                    let reason=if delta["tool_calls"].is_array(){"tool_calls"}else{"stop"};
                    let answer=json!({"id":"local","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
                    let end=json!({"id":"local","choices":[{"index":0,"delta":{},"finish_reason":reason}]});
                    return ([("content-type","text/event-stream")],format!("data: {answer}\n\ndata: {end}\n\ndata: [DONE]\n\n"))
                }
                if req["model"]=="other-model" {
                    if req["stream"]!=true {
                        let summary=json!({"id":"summary","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"private summary"},"finish_reason":"stop"}]});
                        return ([("content-type","application/json")],summary.to_string())
                    }
                    let answer=json!({"id":"local","choices":[{"index":0,"delta":{"content":"done"},"finish_reason":null}]});
                    let end=json!({"id":"local","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":26000,"completion_tokens":10,"total_tokens":26010}});
                    return ([("content-type","text/event-stream")],format!("data: {answer}\n\ndata: {end}\n\ndata: [DONE]\n\n"))
                }
                let msgs = req["messages"].as_array().unwrap();
                let last = msgs.last().unwrap();
                let probe=&msgs.iter().rev().find(|m|m["role"]=="user").unwrap()["content"]; let task=probe.as_str().and_then(|s|s.strip_prefix("job "));
                let shell=probe=="shell probe" || probe=="background probe";
                let edit = msgs.iter().rev().find(|m|m["role"]=="user").unwrap()["content"]=="edit probe";
                let (delta, reason) = if edit && last["role"]=="tool" && msgs[msgs.len()-2]["tool_calls"][0]["function"]["name"]=="read_file" {
                    let args=json!({"path":"created.txt","edits":[{"old_text":"accepted","new_text":"updated"}]});
                    (json!({"tool_calls":[{"index":0,"type":"function","id":format!("edit_{}",msgs.len()),"function":{"name":"edit_file","arguments":args.to_string()}}]}),"tool_calls")
                } else if last["role"] == "tool" {
                    if shell || task.is_some() { (json!({"content":last["content"]}),"stop") }else{(json!({"content":"done"}), "stop")}
                } else if last["content"] == "cancel probe" {
                    signal.notify_one();
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    (json!({"content":"too late"}), "stop")
                } else {
                    let tools=req["tools"].as_array().unwrap();
                    let has=|name:&str|tools.iter().any(|t|t["function"]["name"]==name);
                    assert!(!has("run_command"));
                    assert_eq!(has("mcp_mera_offline_shell"),shell || task.is_some());
                    for tool in ["write_file","edit_file"] {assert_eq!(has(tool),edit || last["content"]=="file probe");}
                    let remove = last["content"].as_str().unwrap().strip_prefix("Remove ");
                    let name = if let Some(job)=task {
                        match job.split_whitespace().next().unwrap(){
                            "submit"=>"mcp_mera_task_submit","list"=>"mcp_mera_task_list","get"=>"mcp_mera_task_get","cancel"=>"mcp_mera_task_cancel",_=>unreachable!()
                        }
                    }else if shell {"mcp_mera_offline_shell"} else if edit {"read_file"} else if last["content"]=="file probe" {"write_file"} else if remove.is_some() {
                        "mcp_mera_board__remove_items"
                    } else {
                        "mcp_mera_board__add_notes"
                    };
                    let tools = req["tools"].as_array().unwrap();
                    assert!(tools.iter().any(|t| t["function"]["name"] == name));
                    let args = match remove {
                        _ if task==Some("list")=>json!({}),
                        _ if task==Some("submit")=>json!({"requestId":"summary-1"}),
                        _ if task.is_some()=>json!({"taskId":task.unwrap().split_whitespace().nth(1).unwrap()}),
                        _ if probe=="background probe"=>json!({"command":"cat created.txt && sleep 12","background":true,"requestId":"shell-1"}),
                        _ if shell=>json!({"command":"cat created.txt"}),
                        _ if name=="read_file"=>json!({"path":"created.txt"}),
                        _ if name=="write_file"=>json!({"path":"created.txt","content":"accepted"}),
                        Some(id) => json!({"item_ids":[id]}),
                        None => json!({"notes":[{"content":"A"},{"content":"B"},{"content":"C"}]}),
                    };
                    let call = json!({
                        "index":0,"type":"function","id":format!("call_{}",msgs.len()),
                        "function":{"name":name,"arguments":args.to_string()}
                    });
                    (json!({"tool_calls":[call]}), "tool_calls")
                };
                let frame = |delta: Value, reason: Value| {
                    json!({
                        "id":"local","choices":[{"index":0,"delta":delta,"finish_reason":reason}]
                    })
                };
                let text = frame(delta, Value::Null);
                let end = frame(json!({}), json!(reason));
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {text}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
                )
            }
        }),
    );
    let model = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    // Mera's own store/library home stays a separate temp dir. The pinned temp
    // `tars_home` holds `config.toml` and a 0600 `credentials.toml` directly, so
    // profile reads/writes and `tars auth` never reach real `~/.tars` or any
    // ambient `TARS_HOME`.
    let home = tempfile::tempdir().unwrap();
    let tars_home = tempfile::tempdir().unwrap();
    let tars_dir = tars_home.path();
    let skills_dir = home.path().join("library").join("skills");
    fs::create_dir_all(&skills_dir).unwrap();
    let skills_dir = fs::canonicalize(&skills_dir).unwrap();
    fs::write(
        tars_dir.join("config.toml"),
        format!(
            r#"version=1
default_profile="test"
[profiles.test]
provider="openai-chat"
model="fixture"
context_window=32000
endpoint="http://{addr}/chat"
skill_dirs=["{}"]
include_workspace_skills=false
"#,
            skills_dir.display()
        ),
    )
    .unwrap();
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(tars_dir.join("credentials.toml"))
        .unwrap()
        .write_all(b"version=1\n[credentials.test]\napi_key='fake-test-only'\n")
        .unwrap();
    let settings = Settings {
        folder: host
            .project_service()
            .folders(&project)
            .await
            .unwrap()
            .pop(),
        access: Access::Read,
        app_data: h.base.clone(),
        binary: std::env::var_os("MERA_TARS_BIN")
            .expect("set MERA_TARS_BIN to an ACP-capable TARS executable")
            .into(),
        home: home.path().into(),
        tars_home: tars_dir.to_path_buf(),
    };
    // The direct config/auth path is the pinned temp dir, never `~/.tars` or an
    // ambient `TARS_HOME`.
    assert_eq!(settings.tars_config_dir().unwrap(), tars_dir.to_path_buf());
    assert_eq!(
        settings.tars_config_path().unwrap(),
        tars_dir.join("config.toml")
    );
    assert_eq!(
        settings.global_default_profile().as_deref(),
        Some("test"),
        "the global default_profile starts as test"
    );
    let desktop = mera_agent_adapter::acp::Desktop::default();
    use mera_agent_adapter::acp::Phase;
    let activity = desktop.activity();
    assert_eq!(activity.borrow().phase, Phase::Disconnected);
    let mut pid = None;
    let mut saved = None;
    for i in 0..4 {
        let cancel = tokio_util::sync::CancellationToken::new();
        let prompt = match i {
            2 => "cancel probe".to_owned(),
            3 => {
                let board = read_board(&h.board_path("default"));
                let id = board["items"].as_object().unwrap().keys().next().unwrap();
                format!("Remove {id}")
            }
            _ => "Add three notes".to_owned(),
        };
        let mut turn = desktop.request(
            h.host.clone(),
            project.clone(),
            settings.clone(),
            Action::Prompt(prompt),
            cancel,
        );
        if i == 2 {
            tokio::time::timeout(std::time::Duration::from_secs(15), waiting.notified())
                .await
                .unwrap();
            turn.cancel();
        }
        let mut asked = false;
        loop {
            match turn.events.recv().await.unwrap() {
                Event::Runtime(_)
                | Event::Controls(_)
                | Event::Usage(..)
                | Event::Notice(..)
                | Event::Thought(_)
                | Event::Delegation(_)
                | Event::TurnChanges(_) => {}
                Event::Capabilities(_) | Event::Conversations(..) | Event::History(_) => {
                    panic!("unexpected replay")
                }
                Event::Text(text) => assert_eq!(text, "done"),
                Event::ToolUpdate(ev) => println!("tool {:?} {:?}", ev.title, ev.status),
                Event::Elicitation { decision, .. } => {
                    let _ = decision.send(mera_agent_adapter::acp::ElicitationResponse::Cancel);
                }
                Event::Approval { preview, decision } => {
                    {
                        let state = activity.borrow();
                        assert_eq!(state.phase, Phase::Running);
                        assert_eq!(state.background, Some(0));
                        assert_eq!(state.tools.len(), 1);
                        assert!(state.tools[0].title.contains("board__"));
                    }
                    let expected = if i == 3 {
                        "board__remove_items"
                    } else {
                        "board__add_notes"
                    };
                    assert!(preview.starts_with(expected));
                    assert!(!asked);
                    asked = true;
                    decision.send(i == 1).unwrap();
                }
                Event::WorkspaceTrustConfirmed { .. } => {}
                Event::Finished(result) => {
                    assert_eq!(result, Ok(if i == 2 { "Cancelled" } else { "Ready" }));
                    break;
                }
            }
        }
        let stores: Vec<_> = fs::read_dir(home.path().join("stores")).unwrap().collect();
        assert_eq!(stores.len(), 1);
        let id =
            fs::read_to_string(stores[0].as_ref().unwrap().path().join("mera-session")).unwrap();
        // Session continuity: every turn reuses the single persisted session
        // store, and the global default_profile is never mutated.
        assert_eq!(saved.get_or_insert(id.clone()), &id);
        assert_eq!(
            settings.global_default_profile().as_deref(),
            Some("test"),
            "turn {i} left the global default_profile at test"
        );
        assert_eq!(asked, i != 2);
        assert_eq!(
            activity.borrow().phase,
            if i == 2 {
                Phase::Disconnected
            } else {
                Phase::Idle
            }
        );
        assert!(activity.borrow().tools.is_empty());
        assert_eq!(activity.borrow().background, None);
        let current = desktop.idle_process_id();
        match i {
            0 => pid = Some(current.expect("parked process")),
            1 => assert_eq!(
                current, pid,
                "same process across turns while the config fingerprint is unchanged"
            ),
            2 => assert_eq!(current, None, "cancellation retires the process"),
            _ => assert_ne!(current.expect("reconnected"), pid.unwrap()),
        }
        assert_eq!(
            activity_records(&host, &project)
                .await
                .iter()
                .filter(|r| r["actor"]["id"] == "tars")
                .count(),
            usize::from(i > 0)
        );
    }
    assert_eq!(
        note_contents(&read_board(&h.board_path("default"))).len(),
        3
    );
    use mera_agent_adapter::acp::{Action, History};
    desktop.shutdown().await;
    assert_eq!(desktop.idle_process_id(), None);
    // Verify both the idle deadline and an explicit panel disconnect release
    // the parked direct ACP process. A transient lock on the slot is not proof
    // of cleanup, so wait for the child to be gone and the phase to settle.
    for explicit in [false, true] {
        let short = if explicit {
            mera_agent_adapter::acp::Desktop::default()
        } else {
            mera_agent_adapter::acp::Desktop::with_idle_timeout(std::time::Duration::from_millis(
                150,
            ))
        };
        let short_activity = short.activity();
        let mut restore = short.request(
            h.host.clone(),
            project.clone(),
            settings.clone(),
            Action::History(None),
            Default::default(),
        );
        loop {
            if let Event::Finished(result) = restore.events.recv().await.unwrap() {
                assert_eq!(result, Ok("Ready"));
                break;
            }
        }
        assert!(short.idle_process_id().is_some());
        if explicit {
            short.disconnect();
        }
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            while short.idle_process_id().is_some()
                || short_activity.borrow().phase != Phase::Disconnected
            {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("parked ACP process released");
        assert!(short.idle_process_id().is_none());
        assert_eq!(short_activity.borrow().phase, Phase::Disconnected);
    }
    // The direct architecture keeps TARS's config in the pinned temp dir and
    // writes no model-proxy `*.port` files under the Mera store home, the
    // TARS config dir or the app data.
    for root in [home.path(), tars_dir, h.base.as_path()] {
        let found = port_files(root);
        assert!(
            found.is_empty(),
            "no model-proxy port files under {}: {found:?}",
            root.display()
        );
    }
    let browse = |action| {
        let mut turn = Turn::request(
            h.host.clone(),
            project.clone(),
            settings.clone(),
            action,
            Default::default(),
        );
        async move {
            let mut history: Option<History> = None;
            loop {
                match turn.events.recv().await.unwrap() {
                    Event::Runtime(_) => {}
                    Event::Controls(state) => {
                        assert_eq!(state.usage.unwrap().1, 32000);
                        assert!(
                            state
                                .options
                                .iter()
                                .any(|o| o.key == "mode" && o.current == "ask")
                        );
                    }
                    Event::History(value) => history = Some(value),
                    Event::Finished(result) => {
                        result?;
                        return Ok::<_, &str>(history.unwrap());
                    }
                    _ => panic!("history must not prompt, stream live events or request approval"),
                }
            }
        }
    };
    // `list_model_profiles` reads the pinned temp `config.toml`; `has_credential`
    // comes from the real `tars auth list --json` run with `TARS_HOME` at that
    // temp dir and may be false if the subcommand fails, but the profile listing
    // itself must still work.
    let saved_profiles = settings.list_model_profiles().unwrap();
    assert!(!saved_profiles.is_empty());
    let saved_test = saved_profiles
        .iter()
        .find(|profile| profile.name == "test")
        .expect("the pinned test profile is listed");
    assert_eq!(saved_test.provider, "openai-chat");
    assert_eq!(saved_test.model, "fixture");
    assert_eq!(saved_test.context_window, Some(32000));
    assert_eq!(
        saved_test.endpoint,
        Some(format!("http://{addr}/chat")),
        "the endpoint comes from the pinned temp config.toml"
    );
    assert_eq!(
        settings.global_default_profile().as_deref(),
        Some("test"),
        "profile listing never mutates the global default_profile"
    );
    let original_profile = saved_test.clone();
    let history = browse(Action::History(None)).await.unwrap();
    assert_eq!(history.current, saved);
    assert_eq!(history.sessions.len(), 1);
    assert_eq!(fs::read_dir(home.path().join("stores")).unwrap().count(), 1);
    // Changing the active Model Profile changes the TARS config fingerprint
    // (and so the next process), but not the store: sessions stay continuous in
    // the same project/folder/access scope.
    let mut switched_profile = original_profile.clone();
    switched_profile.model = "other-model".into();
    settings
        .save_model_profile(&switched_profile, None)
        .unwrap();
    assert_eq!(
        settings.global_default_profile().as_deref(),
        Some("test"),
        "saving a Model Profile never mutates the global default_profile"
    );
    assert_eq!(
        settings
            .list_model_profiles()
            .unwrap()
            .iter()
            .find(|profile| profile.name == "test")
            .map(|profile| profile.model.as_str()),
        Some("other-model")
    );
    use mera_agent_adapter::acp::Instruction;
    let skill = Instruction {
        skill: true,
        enabled: true,
        name: "brief".into(),
        description: "Fixture skill".into(),
        body: "fixture-skill-marker".into(),
    };
    let command = Instruction {
        skill: false,
        enabled: true,
        name: "review".into(),
        description: "Fixture command".into(),
        body: "Expanded $ARGUMENTS".into(),
    };
    settings.save_instruction(&skill, None).unwrap();
    settings.save_instruction(&command, None).unwrap();
    let sync_commands = || {
        let target = tars_dir.join("commands");
        fs::create_dir_all(&target).unwrap();
        for entry in fs::read_dir(&target).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                fs::remove_file(entry.path()).unwrap();
            }
        }
        let source = home.path().join("library").join("commands");
        if let Ok(entries) = fs::read_dir(&source) {
            for entry in entries.flatten() {
                if entry.file_type().unwrap().is_file() {
                    fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
                }
            }
        }
    };
    sync_commands();
    settings.set_mcp(false).unwrap();
    for (prompt, expected) in [
        ("/review library-probe", "command-ok"),
        ("$brief library-probe", "skill-ok"),
        ("/review library-probe", "paused-ok"),
        ("disconnect library-probe", "disconnected"),
    ] {
        if expected == "disconnected" {
            settings.set_mcp(false).unwrap();
        }
        if expected == "paused-ok" {
            for item in [&skill, &command] {
                settings
                    .save_instruction(
                        &Instruction {
                            enabled: false,
                            ..item.clone()
                        },
                        Some(item),
                    )
                    .unwrap();
            }
            settings.set_mcp(true).unwrap();
        }
        sync_commands();
        let mut turn = desktop.request(
            h.host.clone(),
            project.clone(),
            settings.clone(),
            Action::Prompt(prompt.into()),
            Default::default(),
        );
        let mut answer = String::new();
        let mut snapshot = None;
        loop {
            match turn.events.recv().await.unwrap() {
                Event::Runtime(state) => snapshot = Some(state),
                Event::Text(text) => answer.push_str(&text),
                Event::Finished(done) => {
                    assert_eq!(done, Ok("Ready"));
                    break;
                }
                Event::Approval { .. } => panic!("unexpected permission"),
                _ => {}
            }
        }
        assert_eq!(answer, expected);
        let current = desktop.idle_process_id().expect("parked after prompt");
        if expected == "skill-ok" {
            assert_eq!(Some(current), pid);
        } else {
            assert_ne!(Some(current), pid);
        }
        pid = Some(current);
        let state = snapshot.expect("negotiated runtime");
        assert_eq!(state.background_tasks, 0);
        assert!(state.context.unwrap().conversation > 0);
        if expected == "skill-ok" {
            assert_eq!(state.loaded_skills, ["brief"]);
        }
        if expected == "paused-ok" {
            assert!(
                state
                    .mcp
                    .iter()
                    .any(|s| s.id == "mera" && s.ready && s.tools > 0)
            );
        } else {
            assert!(state.mcp.is_empty());
        }
    }
    desktop.shutdown().await;
    settings.set_mcp(true).unwrap();
    browse(Action::New).await.unwrap();
    let mut progress = Vec::new();
    for prompt in ["x".repeat(12000), "next".to_owned()] {
        let mut turn = Turn::start(
            h.host.clone(),
            project.clone(),
            settings.clone(),
            prompt,
            Default::default(),
        );
        let mut used = 0;
        let mut turn_records = 0;
        loop {
            match turn.events.recv().await.unwrap() {
                Event::Runtime(_) | Event::Controls(_) | Event::Thought(_) => {}
                Event::Text(text) => assert_eq!(text, "done"),
                Event::Usage(n, 32000) => used = n,
                Event::Notice(_, status) => progress.push(status),
                Event::TurnChanges(record) => {
                    assert_eq!(
                        record.outcome,
                        mera_app_host::file_history::TurnOutcome::Completed
                    );
                    assert!(record.changes.is_empty(), "{record:?}");
                    turn_records += 1;
                }
                Event::Finished(result) => {
                    assert_eq!(result, Ok("Ready"));
                    break;
                }
                _ => panic!("unexpected compaction event"),
            }
        }
        assert!(used >= 26000, "usage {used}");
        assert_eq!(
            turn_records, 1,
            "one file-history record per compaction prompt"
        );
    }
    assert_eq!(progress, ["Compacting context…", "Context compacted"]);
    settings
        .save_model_profile(&original_profile, None)
        .unwrap();
    assert_eq!(
        settings.global_default_profile().as_deref(),
        Some("test"),
        "restoring the Model Profile leaves default_profile at test"
    );
    assert_eq!(
        settings
            .list_model_profiles()
            .unwrap()
            .iter()
            .find(|profile| profile.name == "test")
            .map(|profile| profile.model.as_str()),
        Some("fixture")
    );
    let mut inspect = Turn::request(
        h.host.clone(),
        project.clone(),
        settings.clone(),
        Action::Inspect,
        Default::default(),
    );
    let Some(Event::Capabilities(caps)) = inspect.events.recv().await else {
        panic!("missing handshake")
    };
    assert!(caps.sessions.contains(&"resume") && caps.prompts.contains(&"images"));
    assert_ne!(caps.version, "unknown");
    assert!(matches!(
        inspect.events.recv().await,
        Some(Event::Runtime(_))
    ));
    assert!(matches!(
        inspect.events.recv().await,
        Some(Event::Conversations(..))
    ));
    while let Some(event) = inspect.events.recv().await {
        match event {
            Event::Runtime(_) => {}
            Event::Finished(result) => {
                assert_eq!(result, Ok("Ready"));
                break;
            }
            _ => panic!("unexpected inspect event"),
        }
    }
    let first = browse(Action::History(saved.clone())).await.unwrap();
    assert_eq!(first.current, saved);
    assert_eq!(first.sessions.len(), 2);
    assert!(
        first.items.iter().any(|item| matches!(
            item,
            mera_agent_adapter::acp::TimelineItem::User { text } if text.contains("Add three notes")
        )) && first.items.iter().any(|item| matches!(
            item,
            mera_agent_adapter::acp::TimelineItem::Assistant { text } if text.contains("done")
        )) && first.items.iter().any(|item| matches!(
            item,
            mera_agent_adapter::acp::TimelineItem::Tool { status: Some(status), .. } if status == "completed"
        )),
        "{:?}",
        first.items
    );
    let configure = |session: String, key: &str, value: &str| {
        let mut turn = Turn::request(
            h.host.clone(),
            project.clone(),
            settings.clone(),
            Action::Configure {
                session,
                key: key.into(),
                value: value.into(),
            },
            Default::default(),
        );
        async move {
            let mut controls = None;
            loop {
                match turn.events.recv().await.unwrap() {
                    Event::Runtime(_) => {}
                    Event::Controls(c) => controls = Some(c),
                    Event::Finished(done) => {
                        done?;
                        return Ok::<_, &str>(controls.unwrap());
                    }
                    _ => panic!("unexpected settings event"),
                }
            }
        }
    };
    let sid = saved.clone().unwrap();
    assert!(configure("stale".into(), "mode", "ask").await.is_err());
    assert!(configure(sid.clone(), "mode", "full-access").await.is_err());
    let read = configure(sid.clone(), "mode", "read-only").await.unwrap();
    assert_eq!(read.usage.unwrap().1, 32000);
    let off = configure(sid.clone(), "thought_level", "off")
        .await
        .unwrap();
    assert!(
        off.options
            .iter()
            .any(|o| o.key == "mode" && o.current == "read-only")
    );
    let ask = configure(sid.clone(), "mode", "ask").await.unwrap();
    assert!(
        ask.options
            .iter()
            .any(|o| o.key == "thought_level" && o.current == "off")
    );
    configure(sid, "thought_level", "default").await.unwrap();
    let new = browse(Action::New).await.unwrap();
    assert_eq!(new.sessions.len(), 3);
    assert_ne!(new.current, saved);
    assert!(new.items.is_empty());
    assert!(
        browse(Action::History(Some("unknown".into())))
            .await
            .is_err()
    );
    let mut list = Turn::request(
        h.host.clone(),
        project.clone(),
        settings.clone(),
        Action::List,
        Default::default(),
    );
    assert!(
        matches!(list.events.recv().await,Some(Event::Conversations(rows,current)) if rows.len()==3 && current==new.current)
    );
    assert!(matches!(
        list.events.recv().await,
        Some(Event::Finished(Ok("Ready")))
    ));
    let reopened = browse(Action::History(None)).await.unwrap();
    assert_eq!(reopened.current, new.current);
    assert!(reopened.items.is_empty());
    let restored = browse(Action::History(saved.clone())).await.unwrap();
    assert_eq!(restored.items, first.items);
    assert_eq!(browse(Action::History(None)).await.unwrap().current, saved);
    assert_eq!(
        activity_records(&host, &project)
            .await
            .iter()
            .filter(|r| r["actor"]["id"] == "tars")
            .count(),
        1
    );
    let extra = tempfile::tempdir().unwrap();
    for change_project in [false, true] {
        let mut pending = Turn::start(
            h.host.clone(),
            project.clone(),
            settings.clone(),
            "Add three notes".into(),
            Default::default(),
        );
        let mut asked = false;
        loop {
            match pending.events.recv().await.unwrap() {
                Event::Approval { decision, .. } => {
                    assert!(!asked);
                    asked = true;
                    if change_project {
                        h.host.set_active(ProjectId::new("other"));
                    } else {
                        host.project_service()
                            .add_folder(&project, extra.path())
                            .await
                            .unwrap();
                    }
                    let _ = decision.send(true);
                }
                Event::Finished(result) => {
                    assert!(result.is_err());
                    break;
                }
                _ => {}
            }
        }
        assert!(asked);
        assert_eq!(
            note_contents(&read_board(&h.board_path("default"))).len(),
            3
        );
    }
    assert_eq!(fs::read_dir(home.path().join("stores")).unwrap().count(), 2);
    h.host.set_active(project.clone());
    let mut selected = settings.clone();
    selected.folder = Some(
        host.project_service()
            .folders(&project)
            .await
            .unwrap()
            .into_iter()
            .find(|f| Path::new(f.path()) == extra.path().canonicalize().unwrap())
            .unwrap(),
    );
    let (prompt, filename, expected) = ("file probe", "created.txt", "accepted");
    selected.access = Access::Edit;
    for allow in [false, true] {
        let mut turn = Turn::start(
            h.host.clone(),
            project.clone(),
            selected.clone(),
            prompt.into(),
            Default::default(),
        );
        let mut asked = false;
        while let Some(event) = turn.events.recv().await {
            match event {
                Event::Approval { preview, decision } => {
                    assert!(preview.contains(filename), "{preview}");
                    assert!(preview.contains(expected), "{preview}");
                    asked = true;
                    decision.send(allow).unwrap();
                }
                Event::Finished(result) => {
                    assert_eq!(result, Ok("Ready"));
                    break;
                }
                Event::ToolUpdate(ev) => println!("{:?} {:?}", ev.title, ev.status),
                _ => {}
            }
        }
        assert!(asked, "{prompt}");
        assert!(!folder.path().join(filename).exists());
        assert_eq!(extra.path().join(filename).exists(), allow, "{prompt}");
    }
    assert_eq!(
        fs::read_to_string(extra.path().join(filename)).unwrap(),
        expected
    );
    let mut edit = Turn::start(
        h.host.clone(),
        project.clone(),
        selected.clone(),
        "edit probe".into(),
        Default::default(),
    );
    loop {
        match edit.events.recv().await.unwrap() {
            Event::Approval { preview, decision } => {
                assert!(
                    preview.contains("-accepted") && preview.contains("+updated"),
                    "{preview}"
                );
                decision.send(true).unwrap();
            }
            Event::Finished(result) => {
                assert_eq!(result, Ok("Ready"));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        fs::read_to_string(extra.path().join(filename)).unwrap(),
        "updated"
    );
    assert_eq!(fs::read_dir(home.path().join("stores")).unwrap().count(), 3);
    selected.access = Access::Commands;
    for (background, allow) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut turn = desktop.request_in_topic(
            h.host.clone(),
            project.clone(),
            selected.clone(),
            Action::Prompt(
                if background {
                    "background probe"
                } else {
                    "shell probe"
                }
                .into(),
            ),
            Default::default(),
            Some("fixture-topic".into()),
        );
        let mut reply = String::new();
        let mut asked = false;
        loop {
            match turn.events.recv().await.unwrap() {
                Event::Approval { preview, decision } => {
                    assert!(
                        !asked
                            && preview.contains("Offline shell")
                            && preview.contains("Background task") == background
                            && preview.contains("cat created.txt"),
                        "{preview}"
                    );
                    asked = true;
                    decision.send(allow).unwrap();
                }
                Event::Text(t) => reply.push_str(&t),
                Event::Finished(result) => {
                    assert_eq!(result, Ok("Ready"));
                    break;
                }
                _ => {}
            }
        }
        assert!(asked);
        assert_eq!(reply.contains("updated"), allow && !background, "{reply}");
        if background {
            let rows = host.task_service().list(&project).await.unwrap();
            assert_eq!(rows.len(), usize::from(allow));
            if allow {
                assert!(reply.contains(&rows[0].id), "{reply}");
            }
        }
    }
    // Each call opens a new ACP connection. Keep the shell busy so the summary queues.
    let shell_id = host.task_service().list(&project).await.unwrap()[0]
        .id
        .clone();
    let mut summary_id = String::new();
    for action in ["submit", "submit", "list", "get", "cancel"] {
        let prompt = match action {
            "get" | "cancel" => format!("job {action} {summary_id}"),
            _ => format!("job {action}"),
        };
        let mut turn = desktop.request_in_topic(
            h.host.clone(),
            project.clone(),
            selected.clone(),
            Action::Prompt(prompt),
            Default::default(),
            Some("fixture-topic".into()),
        );
        let mut reply = String::new();
        let mut asked = false;
        while let Some(event) = turn.events.recv().await {
            match event {
                Event::Approval { preview, decision } => {
                    assert!(
                        !asked && preview.contains(&format!("task_{action}")),
                        "{preview}"
                    );
                    asked = true;
                    decision.send(true).unwrap();
                }
                Event::Text(text) => reply.push_str(&text),
                Event::Finished(done) => {
                    assert_eq!(done, Ok("Ready"));
                    break;
                }
                _ => {}
            }
        }
        let rows = host.task_service().list(&project).await.unwrap();
        assert_eq!(rows.len(), 2, "{reply}");
        for row in &rows {
            let origin = row.origin.as_ref().expect("server-side origin");
            assert_eq!(origin.topic, "fixture-topic");
            assert!(!origin.session.is_empty());
        }
        assert_eq!(rows[0].origin, rows[1].origin);
        if summary_id.is_empty() {
            summary_id = rows[1].id.clone();
        }
        assert!(asked && reply.contains(&summary_id), "{action} {reply}");
        if action == "cancel" {
            assert!(reply.contains("Cancelled"), "{reply}");
        }
        if action == "list" {
            assert!(reply.contains(&shell_id), "{reply}");
        }
    }
    host.task_service()
        .cancel(&project, &shell_id)
        .await
        .unwrap();
    let stale = selected.folder.take().unwrap();
    selected.folder = Some(mera_core::project::WorkspaceFolder::new(
        stale.id().clone(),
        folder.path().to_string_lossy(),
    ));
    let mut denied = Turn::start(
        h.host.clone(),
        project.clone(),
        selected,
        prompt.into(),
        Default::default(),
    );
    assert!(matches!(
        denied.events.recv().await,
        Some(Event::Finished(Err("Select an authorized folder again")))
    ));
    model.abort();
    h.stop().await;
}
