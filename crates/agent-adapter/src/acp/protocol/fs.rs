//! ACP v1 `fs/write_text_file` client capability and handler.
//!
//! Mera advertises the ACP `fs` client capability only when the launch names
//! exactly one writable root: Edit access with the selected workspace folder
//! as the agent's working directory. An ACP agent that uses the standard
//! client file-system channel then writes text files through Mera instead of
//! its own file tools; every write is attributed to the live workspace turn
//! and recorded in file history before it lands. Real TARS edits files with
//! its own sandboxed tools, so this channel stays unused there.
//!
//! `fs/read_text_file` is never advertised and is refused like any other
//! unsupported request. The path checks here are the front line; the host
//! file history backend re-validates the folder, parent chain and target
//! under the project lock before writing.

use crate::acp::{Access, Gate, launch};
use mera_app_host::file_history::AcpWriteOutcome;
use mera_core::command::{CommandActor, CommandActorKind};
use mera_core::model::WorkspaceFolderId;
use mera_core::project::WorkspaceFolder;
use serde_json::{Value, json};
use std::path::{Component, Path};

pub(super) const METHOD: &str = "fs/write_text_file";

/// Longest accepted absolute `path`, in bytes.
const MAX_PATH_BYTES: usize = 4096;
/// Largest accepted `content` payload (1.8 MiB). The ACP line limit is 2 MiB
/// and a JSON-encoded string of this size still fits one request line.
const MAX_CONTENT_BYTES: usize = 1_800 * 1024;
/// Longest backend diagnostic echoed back to the agent.
const MAX_ERROR_BYTES: usize = 256;

/// ACP v1 `fs` client capability for the `initialize` handshake.
///
/// Returns `None` unless the launch can honour a write safely: `access` must
/// be [`Access::Edit`] and `cwd` must be one of the authorized `folders`. A
/// read-only, command, or canvas-only launch advertises no `fs` capability at
/// all, so the agent keeps its own tools. `readTextFile` is false because
/// Mera does not implement `fs/read_text_file`.
pub(super) fn capability(access: Access, folders: &[WorkspaceFolder], cwd: &Path) -> Option<Value> {
    if access != Access::Edit || !cwd.is_absolute() {
        return None;
    }
    if !folders.iter().any(|folder| Path::new(folder.path()) == cwd) {
        return None;
    }
    Some(json!({"readTextFile": false, "writeTextFile": true}))
}

struct Request<'a> {
    path: &'a str,
    content: &'a str,
}

fn parse(params: &Value) -> Option<Request<'_>> {
    let path = params.get("path")?.as_str()?;
    let content = params.get("content")?.as_str()?;
    if path.is_empty()
        || path.len() > MAX_PATH_BYTES
        || path.contains(char::is_control)
        || !Path::new(path).is_absolute()
    {
        return None;
    }
    if content.len() > MAX_CONTENT_BYTES {
        return None;
    }
    Some(Request { path, content })
}

/// Why an `fs/write_text_file` request was not answered with `{}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Failure {
    /// Malformed params: JSON-RPC `-32602`.
    Invalid,
    /// Refused by the workspace boundary or turn state: JSON-RPC `-32000`.
    Refused(&'static str),
    /// The host write failed: JSON-RPC `-32000` with a bounded diagnostic.
    Backend(String),
}

impl Failure {
    fn response(&self) -> (i64, String) {
        match self {
            Self::Invalid => (-32602, "Invalid fs/write_text_file request".to_owned()),
            Self::Refused(reason) => (-32000, format!("Cannot write file: {reason}")),
            Self::Backend(detail) => (-32000, format!("Cannot write file: {detail}")),
        }
    }
}

/// One validated write target inside the selected workspace folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) folder_id: WorkspaceFolderId,
    pub(super) rel_path: String,
}

/// Resolve an absolute agent-supplied path into the authorized folder id and
/// its normalised POSIX relative path.
///
/// The lexical path must sit under the canonical selected folder with only
/// normal components, the parent directory must already exist and must be
/// its own canonical path (so a symlinked parent cannot redirect the write),
/// and the target must be absent or a regular file (never a directory and
/// never a symlink, which is not followed).
pub(super) fn resolve_target(
    cwd: &Path,
    folders: &[WorkspaceFolder],
    raw_path: &str,
) -> Result<Target, Failure> {
    let folder = folders
        .iter()
        .find(|folder| Path::new(folder.path()) == cwd)
        .ok_or(Failure::Refused("the selected folder is not authorized"))?;
    let root = cwd
        .canonicalize()
        .map_err(|_| Failure::Refused("the selected folder is unavailable"))?;
    if !root.is_dir() || root != cwd {
        return Err(Failure::Refused("the selected folder is unavailable"));
    }
    let path = Path::new(raw_path);
    let rel = path
        .strip_prefix(&root)
        .map_err(|_| Failure::Refused("path is outside the selected folder"))?;
    let mut parts: Vec<&str> = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                let part = part
                    .to_str()
                    .ok_or(Failure::Refused("path is not valid UTF-8"))?;
                if part.contains('\\') {
                    return Err(Failure::Refused("path must use POSIX separators"));
                }
                parts.push(part);
            }
            _ => return Err(Failure::Refused("path is outside the selected folder")),
        }
    }
    let Some((file_name, parent_parts)) = parts.split_last() else {
        return Err(Failure::Refused("path is outside the selected folder"));
    };
    let mut parent = root.clone();
    for part in parent_parts {
        parent.push(part);
    }
    let canonical_parent = parent
        .canonicalize()
        .map_err(|_| Failure::Refused("parent folder is missing"))?;
    if !canonical_parent.is_dir() || canonical_parent != parent {
        return Err(Failure::Refused(
            "parent folder is not inside the selected folder",
        ));
    }
    let target = parent.join(file_name);
    match target.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(Failure::Refused("target is a symbolic link"));
        }
        Ok(meta) if meta.is_dir() => {
            return Err(Failure::Refused("target is a directory"));
        }
        Ok(meta) if !meta.is_file() => {
            return Err(Failure::Refused("target is not a regular file"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(Failure::Refused("cannot inspect the target file")),
    }
    Ok(Target {
        folder_id: folder.id().clone(),
        rel_path: parts.join("/"),
    })
}

fn bounded_error(error: &mera_app_host::AppHostError) -> String {
    let raw = error.to_string();
    let clean: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return "the workspace write failed".to_owned();
    }
    crate::acp::timeline::bound_utf8(trimmed, MAX_ERROR_BYTES)
}

/// Guard the live turn and boundary state, resolve the path and hand the write
/// to the host file history backend, which snapshots the previous content and
/// writes atomically under the project lock. Nothing is written here.
pub(super) async fn write_text_file(
    gate: &Gate,
    access: Access,
    cwd: &Path,
    folders: &[WorkspaceFolder],
    params: &Value,
) -> Result<AcpWriteOutcome, Failure> {
    let request = parse(params).ok_or(Failure::Invalid)?;
    if gate.stop.is_cancelled() {
        return Err(Failure::Refused("the turn ended"));
    }
    if gate.host.active_project() != gate.project {
        return Err(Failure::Refused("the workspace changed"));
    }
    if access != Access::Edit || !folders.iter().any(|folder| Path::new(folder.path()) == cwd) {
        return Err(Failure::Refused(
            "file writes are not enabled for this turn",
        ));
    }
    let current = gate
        .folders()
        .await
        .map_err(|_| Failure::Refused("the workspace changed"))?;
    if current != folders || !launch::unchanged(folders) {
        return Err(Failure::Refused("the workspace changed"));
    }
    // A write without a live turn would be recorded without attribution, so
    // it is refused instead of guessed.
    let Some(turn_id) = gate.turn_id() else {
        return Err(Failure::Refused("no active turn"));
    };
    let target = resolve_target(cwd, folders, request.path)?;
    let actor = CommandActor::new(CommandActorKind::Agent).with_id("tars");
    gate.host
        .workspace()
        .file_history()
        .acp_write_text_file(
            &gate.project,
            &target.folder_id,
            &target.rel_path,
            request.content,
            Some(turn_id),
            Some(actor),
        )
        .await
        .map_err(|error| Failure::Backend(bounded_error(&error)))
}

/// The complete JSON-RPC reply to one `fs/write_text_file` request. Every
/// failure is a JSON-RPC error response, never a transport failure, so the
/// agent connection stays alive.
pub(super) async fn write_reply(
    gate: &Gate,
    access: Access,
    cwd: &Path,
    folders: &[WorkspaceFolder],
    id: &Value,
    params: &Value,
) -> Value {
    match write_text_file(gate, access, cwd, folders, params).await {
        Ok(_) => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        Err(failure) => {
            let (code, message) = failure.response();
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostContext;
    use crate::acp::Gate;
    use mera_app_host::file_history::{SnapshotSource, TurnOutcome};
    use mera_app_host::{WorkspaceHost, WorkspaceHostBuilder, WorkspaceScope};
    use mera_core::model::ProjectId;
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, RwLock};
    use tokio_util::sync::CancellationToken;

    struct TestHost {
        workspace: Arc<WorkspaceHost>,
        active: RwLock<ProjectId>,
    }

    impl TestHost {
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
        _repo: tempfile::TempDir,
        workspace: Arc<WorkspaceHost>,
        host: Arc<TestHost>,
        gate: Arc<Gate>,
        project: ProjectId,
        folder: WorkspaceFolder,
        cwd: PathBuf,
        turn_id: String,
    }

    fn agent_actor() -> CommandActor {
        CommandActor::new(CommandActorKind::Agent).with_id("tars")
    }

    async fn fixture() -> Fixture {
        let temp = tempfile::tempdir().expect("temp dir");
        let workspace = Arc::new(
            WorkspaceHostBuilder::new(WorkspaceScope::new("test-acp-fs"), temp.path())
                .build()
                .await
                .expect("build workspace"),
        );
        let project = ProjectId::new("default");
        let repo = tempfile::tempdir().expect("workspace repo");
        fs::write(repo.path().join("notes.md"), "original").expect("seed workspace file");
        let folder = workspace
            .project_service()
            .add_folder(&project, repo.path())
            .await
            .expect("authorize folder");
        let cwd = PathBuf::from(folder.path());
        let turn_id = "turn-test-1".to_owned();
        let record = workspace
            .file_history()
            .begin_turn(&project, None, Some(turn_id.clone()), Some(agent_actor()))
            .await
            .expect("begin turn");
        assert!(record.baseline_complete, "fixture baseline scan completes");
        let host = Arc::new(TestHost {
            workspace: Arc::clone(&workspace),
            active: RwLock::new(project.clone()),
        });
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
        gate.set_turn_id(Some(turn_id.clone()));
        Fixture {
            _temp: temp,
            _repo: repo,
            workspace,
            host,
            gate,
            project,
            folder,
            cwd,
            turn_id,
        }
    }

    fn params(path: &Path, content: &str) -> Value {
        json!({"sessionId": "session-1", "path": path, "content": content})
    }

    async fn write(
        f: &Fixture,
        access: Access,
        path: &Path,
        content: &str,
    ) -> Result<AcpWriteOutcome, Failure> {
        write_text_file(
            &f.gate,
            access,
            &f.cwd,
            std::slice::from_ref(&f.folder),
            &params(path, content),
        )
        .await
    }

    #[test]
    fn fs_capability_needs_edit_access_and_the_selected_folder() {
        let folder = WorkspaceFolder::new(WorkspaceFolderId::new("folder-1"), "/work/project");
        let cwd = Path::new("/work/project");
        assert_eq!(
            capability(Access::Edit, std::slice::from_ref(&folder), cwd),
            Some(json!({"readTextFile": false, "writeTextFile": true}))
        );
        assert_eq!(
            capability(Access::Read, std::slice::from_ref(&folder), cwd),
            None
        );
        assert_eq!(
            capability(Access::Commands, std::slice::from_ref(&folder), cwd),
            None
        );
        // Canvas-only: the agent works in Mera's private canvas directory, so
        // no authorized folder matches its cwd.
        assert_eq!(
            capability(Access::Edit, &[], Path::new("/work/canvas-cwd")),
            None
        );
        // A selected folder that is not the agent's cwd is never advertised.
        assert_eq!(
            capability(
                Access::Edit,
                std::slice::from_ref(&folder),
                Path::new("/work/other")
            ),
            None
        );
        // A relative cwd cannot name an authorized root.
        assert_eq!(
            capability(
                Access::Edit,
                std::slice::from_ref(&folder),
                Path::new("project")
            ),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn writes_are_recorded_as_acp_snapshots_and_restore_in_order() {
        let f = fixture().await;
        let path = f.cwd.join("notes.md");

        let first = write(&f, Access::Edit, &path, "A").await.expect("write A");
        assert!(!first.created);
        assert_eq!(first.rel_path, "notes.md");
        assert_eq!(first.folder_id, f.folder.id().clone());
        assert!(first.pre_write_snapshot.is_some());
        assert_eq!(first.written_bytes, 1);
        assert_eq!(fs::read_to_string(&path).expect("read A"), "A");

        let second = write(&f, Access::Edit, &path, "B").await.expect("write B");
        assert!(!second.created);
        assert!(second.pre_write_snapshot.is_some());
        assert_eq!(fs::read_to_string(&path).expect("read B"), "B");

        let history = f.workspace.file_history();
        let records = history
            .list_history(&f.project, Some(f.folder.id()), Some("notes.md"))
            .await
            .expect("list history");
        let acp: Vec<_> = records
            .iter()
            .filter(|record| record.source == SnapshotSource::AcpWrite)
            .collect();
        assert_eq!(acp.len(), 2, "one pre-write snapshot per write");
        for record in &acp {
            assert_eq!(record.turn_id.as_deref(), Some(f.turn_id.as_str()));
            let actor = record.actor.as_ref().expect("actor");
            assert_eq!(actor.kind(), CommandActorKind::Agent);
            assert_eq!(actor.id(), Some("tars"));
            assert!(record.hash.is_some());
        }
        assert_ne!(
            acp[0].hash, acp[1].hash,
            "each pre-write snapshot stores the content it replaced"
        );

        // `list_history` is newest-first: the second write captured `A`, the
        // first captured `original`.
        let second_snapshot = acp[0].id.clone();
        let first_snapshot = acp[1].id.clone();
        history
            .restore_file(&f.project, &first_snapshot, None)
            .await
            .expect("restore first snapshot");
        assert_eq!(fs::read_to_string(&path).expect("restored"), "original");
        history
            .restore_file(&f.project, &second_snapshot, None)
            .await
            .expect("restore second snapshot");
        assert_eq!(fs::read_to_string(&path).expect("restored"), "A");

        // The turn still closes normally after writes.
        let record = history
            .finish_turn(&f.project, &f.turn_id, TurnOutcome::Completed)
            .await
            .expect("finish turn");
        assert!(
            record
                .changes
                .iter()
                .any(|change| change.rel_path == "notes.md")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_file_is_created_and_the_next_write_snapshots_it() {
        let f = fixture().await;
        let path = f.cwd.join("fresh.txt");

        let created = write(&f, Access::Edit, &path, "fresh")
            .await
            .expect("create file");
        assert!(created.created);
        assert!(created.pre_write_snapshot.is_none());
        assert_eq!(fs::read_to_string(&path).expect("created file"), "fresh");

        let rewritten = write(&f, Access::Edit, &path, "next")
            .await
            .expect("rewrite file");
        assert!(!rewritten.created);
        assert!(rewritten.pre_write_snapshot.is_some());
        assert_eq!(fs::read_to_string(&path).expect("rewritten file"), "next");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn paths_outside_the_selected_folder_leave_files_unchanged() {
        let f = fixture().await;
        let notes = f.cwd.join("notes.md");

        let outside = tempfile::tempdir().expect("outside dir");
        let outside_file = outside.path().join("notes.md");
        fs::write(&outside_file, "keep").expect("seed outside file");
        assert_eq!(
            write(&f, Access::Edit, &outside_file, "x")
                .await
                .unwrap_err(),
            Failure::Refused("path is outside the selected folder")
        );
        assert_eq!(fs::read_to_string(&outside_file).unwrap(), "keep");

        // Traversal that resolves back inside is still refused.
        let traversal = f.cwd.join("sub/../notes.md");
        assert_eq!(
            write(&f, Access::Edit, &traversal, "x").await.unwrap_err(),
            Failure::Refused("path is outside the selected folder")
        );
        let escaping = f.cwd.join("../notes.md");
        assert_eq!(
            write(&f, Access::Edit, &escaping, "x").await.unwrap_err(),
            Failure::Refused("path is outside the selected folder")
        );
        assert_eq!(fs::read_to_string(&notes).unwrap(), "original");

        // Missing parents are never invented for an agent write.
        let missing = f.cwd.join("missing/notes.md");
        assert_eq!(
            write(&f, Access::Edit, &missing, "x").await.unwrap_err(),
            Failure::Refused("parent folder is missing")
        );
        assert_eq!(fs::read_to_string(&notes).unwrap(), "original");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn directories_and_symlinks_are_never_written_through() {
        let f = fixture().await;
        let notes = f.cwd.join("notes.md");

        let dir = f.cwd.join("docs");
        fs::create_dir(&dir).expect("target directory");
        assert_eq!(
            write(&f, Access::Edit, &dir, "x").await.unwrap_err(),
            Failure::Refused("target is a directory")
        );
        assert_eq!(fs::read_to_string(&notes).unwrap(), "original");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = tempfile::tempdir().expect("outside dir");
            let outside_file = outside.path().join("notes.md");
            fs::write(&outside_file, "keep").expect("seed outside file");

            // A symlinked target is refused, not followed.
            let target_link = f.cwd.join("link.md");
            symlink(&notes, &target_link).expect("target symlink");
            assert_eq!(
                write(&f, Access::Edit, &target_link, "x")
                    .await
                    .unwrap_err(),
                Failure::Refused("target is a symbolic link")
            );
            assert_eq!(fs::read_to_string(&notes).unwrap(), "original");

            // A symlinked parent escaping the root is refused.
            let parent_link = f.cwd.join("escape");
            symlink(outside.path(), &parent_link).expect("parent symlink");
            assert_eq!(
                write(&f, Access::Edit, &parent_link.join("notes.md"), "x")
                    .await
                    .unwrap_err(),
                Failure::Refused("parent folder is not inside the selected folder")
            );
            assert_eq!(fs::read_to_string(&outside_file).unwrap(), "keep");
            assert!(!f.cwd.join("escape/notes.md.new").exists());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refused_turns_revoke_access_without_writing() {
        let f = fixture().await;
        let notes = f.cwd.join("notes.md");

        // Read and Commands launches never advertise nor serve file writes.
        for access in [Access::Read, Access::Commands] {
            assert_eq!(
                write(&f, access, &notes, "x").await.unwrap_err(),
                Failure::Refused("file writes are not enabled for this turn")
            );
        }
        // Canvas-only: the cwd is not an authorized folder.
        assert_eq!(
            write_text_file(
                &f.gate,
                Access::Edit,
                std::path::Path::new("/work/canvas-cwd"),
                std::slice::from_ref(&f.folder),
                &params(&notes, "x"),
            )
            .await
            .unwrap_err(),
            Failure::Refused("file writes are not enabled for this turn")
        );
        // A write with no live turn has nothing to attribute the snapshot to.
        f.gate.set_turn_id(None);
        assert_eq!(
            write(&f, Access::Edit, &notes, "x").await.unwrap_err(),
            Failure::Refused("no active turn")
        );
        f.gate.set_turn_id(Some(f.turn_id.clone()));
        // A cancelled turn refuses writes.
        f.gate.stop.cancel();
        assert_eq!(
            write(&f, Access::Edit, &notes, "x").await.unwrap_err(),
            Failure::Refused("the turn ended")
        );
        assert_eq!(fs::read_to_string(&notes).unwrap(), "original");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_revoked_folder_or_switched_project_refuses_writes() {
        let f = fixture().await;
        let notes = f.cwd.join("notes.md");
        f.workspace
            .project_service()
            .remove_folder(&f.project, f.folder.id())
            .await
            .expect("revoke folder");
        assert_eq!(
            write(&f, Access::Edit, &notes, "x").await.unwrap_err(),
            Failure::Refused("the workspace changed")
        );
        assert_eq!(fs::read_to_string(&notes).unwrap(), "original");

        // Switching the active project refuses writes even when the folder is
        // still authorized in the original project.
        let g = fixture().await;
        g.host.set_active("other");
        assert_eq!(
            write(&g, Access::Edit, &g.cwd.join("notes.md"), "x")
                .await
                .unwrap_err(),
            Failure::Refused("the workspace changed")
        );
        assert_eq!(
            fs::read_to_string(g.cwd.join("notes.md")).unwrap(),
            "original"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn malformed_requests_are_invalid_params() {
        let f = fixture().await;
        let folders = std::slice::from_ref(&f.folder);
        let path = f.cwd.join("notes.md");
        let call = |params: Value| {
            let gate = Arc::clone(&f.gate);
            let folders = folders.to_vec();
            let cwd = f.cwd.clone();
            async move { write_text_file(&gate, Access::Edit, &cwd, &folders, &params).await }
        };

        for params in [
            json!("not an object"),
            json!({}),
            json!({"path": path}),
            json!({"content": "x"}),
            json!({"path": 7, "content": "x"}),
            json!({"path": path, "content": 7}),
            json!({"path": "notes.md", "content": "x"}),
            json!({"path": f.cwd.join("nul\0.md"), "content": "x"}),
            json!({"path": f.cwd.join("new\nline.md"), "content": "x"}),
            json!({"path": format!("/{}", "a".repeat(MAX_PATH_BYTES)), "content": "x"}),
            json!({"path": path, "content": "x".repeat(MAX_CONTENT_BYTES + 1)}),
        ] {
            assert_eq!(call(params).await.unwrap_err(), Failure::Invalid);
        }
        // A valid absolute path outside every authorized folder is a refusal,
        // not malformed input.
        assert_eq!(
            call(json!({"path": "/", "content": "x"}))
                .await
                .unwrap_err(),
            Failure::Refused("path is outside the selected folder")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");

        // The reply envelope keeps the connection alive with -32602.
        let reply = write_reply(
            &f.gate,
            Access::Edit,
            &f.cwd,
            folders,
            &json!("req-1"),
            &json!({"path": "notes.md", "content": "x"}),
        )
        .await;
        assert_eq!(
            reply,
            json!({
                "jsonrpc": "2.0",
                "id": "req-1",
                "error": {"code": -32602, "message": "Invalid fs/write_text_file request"}
            })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn write_reply_reports_success_and_refusals() {
        let f = fixture().await;
        let folders = std::slice::from_ref(&f.folder);
        let path = f.cwd.join("reply.txt");
        let ok = write_reply(
            &f.gate,
            Access::Edit,
            &f.cwd,
            folders,
            &json!(7),
            &params(&path, "hello"),
        )
        .await;
        assert_eq!(ok, json!({"jsonrpc": "2.0", "id": 7, "result": {}}));
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");

        let refused = write_reply(
            &f.gate,
            Access::Read,
            &f.cwd,
            folders,
            &json!(8),
            &params(&path, "x"),
        )
        .await;
        assert_eq!(refused["id"], json!(8));
        assert_eq!(refused["error"]["code"], json!(-32000));
        assert_eq!(
            refused["error"]["message"],
            json!("Cannot write file: file writes are not enabled for this turn")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
    }
}
