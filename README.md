<div align="center">

<img src="assets/brand/mera-app-icon.svg" width="88" height="88" alt="Mera" />

# Mera

**An agent-native workbench for creative projects**
**Materials, notes, recipes and dynamic workflows on one canvas, in a single Rust + React workspace.**

[![License: GPL-3.0-or-later](https://img.shields.io/badge/License-GPL--3.0--or--later-blue?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.100%2B-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)
[![Bun](https://img.shields.io/badge/Bun-black?style=flat-square&logo=bun)](https://bun.sh)
[![Tauri 2](https://img.shields.io/badge/Tauri-2-purple?style=flat-square&logo=tauri)](https://tauri.app)

</div>

Creative projects sprawl: reference material in one place, tools and scripts in
another, outputs in a folder, decisions in a chat log. Mera keeps the whole
project in one place. Each project is an infinite canvas holding source
materials, notes, collections, recipes and dynamic workflow runs, driven by
humans and agents through one operation pipeline and extensible out-of-process
mods (`mod-sdk`).

The goal is an agent as the main way to work: you describe what you want, and
it gathers and organizes material, composes operations and recipes, runs them
and iterates with you. The GPUI canvas hosts TARS as its default
agent. The operator adapter exposes project operations to TARS as MCP tools.
Manual editing remains available without an agent.

## TARS in GPUI (preview)

Open **Settings → Agent** or **Canvas → TARS → Settings** in `mera-gpui`.
Enter a trusted absolute path to TARS with ACP v1 and HTTP MCP support.
Choose **Import TARS default** to preview the default model from `~/.tars`,
or enter the model, protocol, full endpoint and API key manually.
**Save settings** copies the selection to Mera for all projects and returns
file access to read-only. It leaves CLI files untouched. Import is a snapshot.
A blank key reuses the stored credential only for the same protocol and endpoint.
After the first save, **Save as new** keeps the current model and activates
the edited one. **Save settings** replaces the current entry. **Use model**
switches to a saved entry and discards unsaved edits. All entries share the
executable. **Remove** asks for confirmation and deletes the inactive model
and its Mera key file, keeping conversation files for later reuse.
Mera writes `desktop.toml` and a separate private `desktop-key-*` file (0600) per model
under `~/.mera-tars`. The saved settings take precedence over the manual profile.
`MERA_TARS_BIN` overrides the saved executable.
After adding a folder, **Check TARS** verifies the saved executable, sandbox,
ACP handshake and session list without sending a model request or creating a
session. The report shows the version, session operations and input types
advertised by the agent. The canvas composer currently sends text only.

For manual setup or an existing profile, follow steps 1–2. Otherwise start at step 3.

1. Choose a trusted, absolute path to a TARS executable supporting ACP v1,
   session list, load, resume and HTTP MCP. Set `MERA_TARS_BIN` if it is outside
   `~/.local/bin/tars`. TARS runs locally and is installed separately.
2. Create a dedicated `~/.mera-tars/profile/config.toml` with your TARS model
   profile. Set `default_profile` and give that profile an explicit `model`,
   `provider` (`openai-chat` or `openai-responses`) and full POST `endpoint`
   (HTTPS, no credentials, query or fragment). HTTP on 127.0.0.1 is for
   trusted local fixtures with disposable keys only. Use a private `credentials.toml` beside it (mode 0600). For example,
   with a profile named `work`, run
   `TARS_HOME="$HOME/.mera-tars/profile" "$MERA_TARS_BIN" auth set work` after
   setting the executable path. Mera reads the stored key by profile name or
   `credential`. It rejects `api_key_env` and projects only the model name,
   protocol and local proxy settings into the agent profile.
   The child uses a cleared environment. It cannot use keys from your shell.
   Set `MERA_TARS_HOME` to change the absolute parent of `profile/` and `stores/`.
3. Run `cargo run -p mera-gpui`, open **Canvas → TARS**, and use **Add folder**
   to authorize a trusted project folder if needed. **Next folder** cycles
   through authorized folders and resets file access to read-only. The panel
   shows the current root. Keep roots disjoint and separate from the executable,
   agent home and Mera data. Ask TARS to add three notes in one batch.
4. Review the proposed tool and arguments. **Allow once** grants one matching
   call. **Reject** denies it. Incomplete MCP argument previews are denied.
   **Stop** cancels the turn. It cannot reverse a completed change. Use canvas
   undo for board changes.

Open **Settings → Agent → Skills & MCP** to add, edit, pause or remove
trusted Markdown instructions for all projects. The desktop library lives
under `~/.mera-tars/library` and is separate from CLI files. It accepts
up to 128 single-file entries of 64 KiB each. Keep secrets out of them.

- **Skill** supplies a description for model selection and instructions
  for TARS to load on demand. Start a prompt with `$brief` to explicitly
  request the enabled skill named `brief`. Ordinary prompts pass through.
  New sessions use the managed skill directory with workspace discovery
  disabled. Older sessions retain their saved roots. Choose **New** to
  use the desktop library in that case.
- **Command** defines a prompt template. For example, save
  `Review $ARGUMENTS` as `review`, then type `/review the layout`.
  TARS expands arguments without executing a shell. **Prompts** inserts
  an enabled trigger before the current draft. Review before sending.
  Disabling or removing an entry does not erase earlier conversations.
- **Mera MCP** controls the built-in connection for subsequent turns.
  Turning it off also disables **Shell**. File access remains governed by
  the selected workspace mode. The separate development MCP server is
  unaffected. External MCP servers are not configurable here.

The hosted preview requires macOS Seatbelt. Linux and Windows launches fail
closed until equivalent network restrictions are available. Tauri has no
TARS panel yet. Each turn restricts outbound TCP to the local MCP and model
proxy ports. Mera issues separate temporary tokens, attaches the upstream
key itself and refuses redirects. Requests are limited to 16 MiB. Model
requests can include file contents and tool results. Trust the provider
and the host profile directory.

With the TARS runtime extension, GPUI keeps one **Read only** connection
for up to two minutes between prompts. The process retains read access to
the selected folder during that time. Tokens are connection-scoped. Each
turn clears tool grants and disables model forwarding before going idle.
Closing the panel releases an idle connection. Changing the conversation,
project, folder, model settings, instructions or MCP connection starts a
fresh process on the next request. Cancellation or failure retires the
connection. Mera never automatically resends an interrupted prompt.
**Edit**, **Shell** and agents without the extension use one process per request.

The TARS panel shows the ACP process state separately from the last turn
result. **Disconnect** releases the idle process without deleting the chat.
During a prompt, the panel tracks pending and running tools by call ID,
plus completed and failed counts. It tracks up to 32 simultaneous calls.
When both sides negotiate `tars.dev/sessionActivity`, the background count
updates during prompts at 500 ms sampling intervals. Short tasks can be
missed. The last session snapshot remains available under **Session**.

Each turn uses one selected folder. **Read only** allows `read_file`.
**Edit** grants the trusted TARS process OS write access to that
folder and enables `write_file` and `edit_file` in ask mode. Review the
target and diff before approving each change. Diffs over 64 KiB are refused.
File changes are outside canvas undo.

**Shell** keeps the workspace read-only and adds the hosted `offline_shell`
MCP tool. Review every command and its working directory before granting
one run. Mera runs `/bin/sh -c` in a separate offline Seatbelt process with
a cleared environment, system tools and a disposable writable `$TMPDIR`.
The agent's own `run_command` remains disabled. Foreground output goes to the
model and can include sensitive workspace files. Only run trusted commands.
Foreground execution is the default. For a background check, ask TARS to use
`background: true` with a unique `requestId`. The approval prompt explicitly identifies background
execution. Mera returns a task ID and discards stdout and stderr. Check
**Tasks** for completion or cancellation. Changing the project or access
scope revokes command grants and can interrupt a running command. Closing
Mera interrupts execution. Restarting never replays a command.
Both modes limit scripts to 768 bytes, runtime to 15 seconds and captured
stdout and stderr to 16 KiB each.
The manual MCP server does not offer this tool.

Canvas operations still require MCP approval in all modes. TARS
can write its private store. Mera data and the host model profile remain
inaccessible to the agent.

Switch folders and file access only between turns. Each selection uses a
separate session, also scoped by project, authorized folder set, provider,
model and endpoint. Switching back resumes that session. Keep the matching
`.port` file under the agent home. Saved sessions require that port to be free.
Opening the TARS panel restores the selected conversation for the current
folder and access mode. **History** lists conversations in that scope.
Choose a row to load it or **New** to start a separate conversation.
The selection survives restart. The panel starts in read-only mode, so
return to the same folder and mode to find earlier editing or shell chats.
Replay shows recent user and assistant text and tool status, with attachment
placeholders and a 64 KiB display limit. It does not send a model prompt or
repeat tool calls. If a saved conversation cannot load, use **History** to
select another or choose **New**.
If a request fails, inspect the canvas before retrying.

Choose **Session** in an open conversation to change TARS permissions or
reasoning effort. Use **New** to set them before the first prompt. TARS
saves these settings per conversation. Mera offers only **read-only** and
**ask** within the selected sandbox. Neither expands host access. Reasoning
choices come from TARS and may vary in support at the model endpoint.

When TARS supports the optional `_tars/session/runtime` extension, **Session**
also shows the last snapshot of loaded skills, available skill count, MCP
readiness and tool counts, active background task count and a breakdown of
estimated tokens. These estimates can differ from provider usage. Mera
requests this snapshot after opening a chat, changing session options or
completing a turn. The snapshot does not refresh while idle. Older agents keep the standard controls.

In **Settings → Agent**, set the model's **Context window** in tokens and
choose **Auto compact** for new conversations. Existing conversations keep
their saved limits. Leave the window blank if unknown. TARS reports estimated
usage when available. Automatic compaction may use the model to summarize
older messages. The panel shows progress during the turn.

To exercise the complete Rust adapter with a local model fixture, set
`MERA_TARS_BIN` and run
`cargo test -p mera-agent-adapter --test mcp_http hosted_tars -- --ignored`.

## Architecture

### Host-owned background tasks

`WorkspaceHost::task_service()` supports submit, list, get and cancel for
project tasks. The first supported job, `BoardSummary`, records the board
version and item count at execution time. This host API is independent of
ACP connections. In the GPUI TARS panel, open **Tasks** and choose
**Summarize board**. The drawer refreshes while work is pending and lets
you cancel unfinished jobs. Reopen it or choose **Refresh** to reload
project history. The TARS background count is a separate last reported
value. Only the hosted Shell tool can submit approved background commands.
The project journal stores status without command text, output or credentials.

When Mera MCP is enabled, hosted TARS can request four additional tools.
Each call requires approval. The manual MCP endpoint does not expose them.
TARS can see its own jobs across conversations in the current project.
Human-created jobs remain private to the desktop.

| Tool | Input | Result |
| --- | --- | --- |
| `task_submit` | `requestId` | Queue a board summary and return the persisted task ID |
| `task_list` | None | Latest 32 TARS tasks, newest first |
| `task_get` | `taskId` | Current state, board result or failure |
| `task_cancel` | `taskId` | Cancel pending or running work, preserving terminal results |

For submissions and background Shell requests, use 1–64 ASCII letters,
digits, underscores or hyphens as the request ID. Retry the same request
with the same ID after a lost response. Mera matches the project, actor,
request ID and payload across restarts. A different payload with the same
ID is rejected. The journal keeps digests with the task until eviction.
After eviction, reuse can create a new job. Stopping a prompt does not
cancel an accepted job. Use **Tasks** or approve `task_cancel`.

GPUI records the originating desktop topic and ACP session for new TARS
jobs. Completion, failure and cancellation appear as a result card in
that topic even when the Tasks drawer is closed. Restore an archived
topic to see its cards. **Use result** appends the summary to your draft.
Review it before sending. Mera does not start a model turn automatically.

The host signals journal changes after saving. The desktop checks retained
tasks when it opens or switches projects and saves each card and its task
ID in the same timeline snapshot. A retry keeps the original destination.
If saving fails, **Refresh** in Tasks retries delivery while the record is
retained. Manual jobs and older jobs without a topic remain in Tasks.

In **Tasks**, choose **Enable daily** to schedule one read-only board
summary per day for this project. It runs at 09:00 in the system time
zone recorded when you enable it. The schedule starts disabled. Disable
and re-enable it to adopt a new time zone. Mera shows the next date and
most recent skipped date. It skips occurrences missed while closed, ones
at least a minute late after sleep, and ones without space in the queue.
**Disable daily** stops future occurrences. Cancel already queued work
separately. Daily summaries run locally without a model call, shell
command, or permission grant.

Each project has a single FIFO worker and a single writer for
`projects/<id>/tasks.json`. A workspace runs at most two jobs at once.
A queue holds up to 256 records, evicting the oldest terminal record when
full. Each record includes the submitting actor. The host persists the
running state before execution and the result before reporting completion.
At workspace startup queued jobs resume and unfinished running jobs become
failed with `Interrupted`. A damaged queue stays untouched. Deleting a
project stops its worker and removes its task history.

### One operation pipeline for humans and the agent

Humans and the agent operate the same pipeline in `mera-app-host`. Canvas
edits go through `BoardCommand` and operation invocations go through
`OperationService`; changes can be previewed, undone and redone, and every
change records who made it (`CommandActor`). The agent is a peer operator that
shares the user's domain model and operation paths - not a chatbot bolted onto
an editor, and not an external tool that only sees an API.

TARS reaches the same operations through a session-specific MCP connection. Editing, saving and undo/redo work fully without an agent.

### Project, Board and Mods

A **Project** is the top-level container. Its **Board** is the persisted canvas
document; board items reference assets, collections, recipes, dynamic workflow
runs, or hold notes. External capabilities are supplied by sandboxed
out-of-process **Mods** over JSON-RPC (`mod-sdk`).

### Desktop app

The engine runs as a **desktop app** with the canvas editor (`src-tauri`).

## Stack

| Layer             | Technology               |
| ----------------- | ------------------------ |
| Domain / host     | Rust 2024 workspace      |
| Desktop host      | Tauri 2                  |
| Extensibility     | Sandboxed mods (`mod-sdk`) |
| UI                | React 19 + Vite 7 (Bun)  |

## Requirements

- Rust MSRV **1.100**
- Bun
- Platform prerequisites for **Tauri 2** (see the Tauri docs for your OS)

## Quick start

```bash
# Desktop host (Vite HMR + Tauri window)
cd ui && bun install && cd ..
cd src-tauri && cargo tauri dev

# Parallel GPUI desktop shell
cargo run -p mera-gpui

# Frontend build only
cd ui && bun run build
```

## Workspace layout

All 10 active Cargo workspace members are listed here; `Cargo.toml` `[workspace]`
is the authority. Legacy AIGC, Burn, worker, and static-workflow crates are
consolidated in `crates/aigc/` as a read-only source archive excluded from the
workspace.

```text
src-tauri/                mera - Tauri 2 desktop shell, thin IPC layer
src-gpui/                 mera-gpui - parallel GPUI + gpui-kit desktop shell (in-process app-host)
crates/core/              mera-core - project, board, collections, workflow/command models, history, events
crates/config/            mera-config - workspace config, path layout, storage budget config
crates/mod-sdk/           mod-sdk - mod manifest, interface, JSON-RPC protocol, SDK, registry, process host, conformance kit
crates/sandbox/           mera-sandbox - cross-platform OS sandbox drivers, resource limits, and process-group runner
mods/text/                text-mod - first-party text mod: six deterministic document operations over the mod protocol
crates/app-host/          mera-app-host - WorkspaceHost, Project/Board/Library/Collection/Recipe/DynamicWorkflow/ModManager/StorageBudget services
crates/agent-adapter/     mera-agent-adapter - operator adapter: MCP tools and TARS ACP client
crates/package-installer/ mera-package-installer - shared TUF Ed25519 verification, safe archive extraction, atomic staging/promote
crates/aigc/              sealed read-only archive of 10 AIGC/worker/runtime crates (excluded from workspace)
ui/                       React 19 + Vite 7 frontend, Bun-managed
assets/                   brand icons and static assets
```

`src-tauri/` is the thin desktop host adapter driving the `mera-app-host`
facade; domain logic lives under `crates/`, and the first-party text mod lives
under `mods/text/`.

No workspace crate depends on an agent stack. The open-source agent kernel
lives in the sibling repository `../agent-stack-oss` (`Causa`: `causa`,
`causa-kernel`, `causa-protocol`, `causa-runtime`, `causa-provider`,
`causa-extension`). Agents reach the operation pipeline through
`mera-agent-adapter` above `mera-app-host`: it serves the operation table as an
MCP server, does not depend on Causa, and only desktop entry crates (`src-tauri`, `src-gpui`) depend on it.

## Conventions

Repository conventions - enforced layering, module layout, commit titles,
generated catalogs, dependency policy - are in [AGENTS.md](AGENTS.md)
`Conventions`. Do not keep a second copy here.

## Local data

Generated build outputs, runtime workspaces, local configuration, and private
planning notes are intentionally ignored by git. Put local runtime files under a
workspace base path (for example `--base-path ./workspace`) rather than
committing them.

See [AGENTS.md](AGENTS.md) for the full workspace map and agent conventions.

## Status

Mera is in active development; internal APIs and document schemas will still
change. Where it stands today:

- The Project, Board, Library, Collection, Recipe, Dynamic Workflow, Storage
  Budget, and Mod Manager systems are implemented in Rust with a React three-pane
  workbench UI.
- First-party and third-party capabilities run as sandboxed out-of-process mods
  via `mod-sdk`; legacy AIGC/Burn crates are sealed in `crates/aigc/` pending
  future AIGC mod isolation.
- `mera-agent-adapter` serves the operation table as MCP tools over a loopback
  connection; the desktop app starts it in development from `MERA_MCP_PORT` and
  `MERA_MCP_TOKEN`. When enabled, GPUI starts its own private MCP connection for TARS
  independently of these development settings.

## License

Mera is licensed under **GPL-3.0-or-later**. See [LICENSE](LICENSE).
Opening a pull request is assumed to signal agreement with these
licensing terms.
