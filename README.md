<div align="center">

<img src="assets/brand/mera-app-icon.svg" width="88" height="88" alt="Mera" />

# Mera

**One canvas. Humans, agents, and mods in sync.**

[![License: GPL-3.0-or-later](https://img.shields.io/badge/License-GPL--3.0--or--later-blue?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.100%2B-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)

</div>

- **One canvas.** Keep your materials, notes, and workflows together.
- **Bring your own agent.** We ship [**TARS**](https://github.com/Pref2rence/tars) — *but yours are good enough.*
- **Extend with Mods.** Add sandboxed capabilities without slowing down.

As of commit `a610380`, Mera has moved from Tauri 2 to GPUI (`mera-gpui` +
`gpui-kit`) as its sole desktop shell.

## Requirements

- Rust MSRV **1.100** (edition 2024)

## Quick start

```bash
# Run the GPUI desktop shell
cargo run -p mera-gpui

# Build release binaries
cargo build --release -p mera-gpui -p text-mod --locked
```

For full CI gates and checks, see [AGENTS.md](AGENTS.md).

## Bring your own Agents

Mera ships [**TARS**](https://github.com/Pref2rence/tars) as the default agent,
and works with any agent over ACP. Project operations are exposed as MCP tools
through `mera-agent-adapter`, while manual editing, undo/redo, and mods remain
fully available without an agent.

## Workspace layout

`Cargo.toml` `[workspace]` is the authority for the 9 active members; legacy
AIGC/Burn/worker crates are sealed in `crates/aigc/` and excluded from the
workspace.

```text
src-gpui/   GPUI + gpui-kit desktop shell (in-process app-host)
crates/     Core domain, host, sandbox, mod SDK, installer and operator adapter crates
mods/       First-party out-of-process mods (text-mod)
assets/     Brand assets, icons and tokenizers
```

`src-gpui/` stays a thin shell over `mera-app-host`. Only `src-gpui` depends on
`mera-agent-adapter`.
## Status

Mera is in active development; internal APIs and document schemas may change rapidly.

- Core workbench domains (Project, Board, Library, Collection, Recipe, Dynamic
  Workflow, Storage Budget, Mod Manager, File History and Tasks) are implemented
  in Rust with the `mera-gpui` UI.
- First-party and third-party capabilities run as sandboxed out-of-process mods
  via `mod-sdk`; legacy AIGC/Burn inference engine crates remain sealed in `crates/aigc/`.

## Conventions

Enforced layering, module layout, commit titles and dependency policy live in
[AGENTS.md](AGENTS.md)

## License

Mera is licensed under **GPL-3.0-or-later**. See [LICENSE](LICENSE).
