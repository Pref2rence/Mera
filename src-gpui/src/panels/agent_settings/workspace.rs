//! Workspace `.tars/workspace.toml`, unified `.tars/agents/*.md`, and negotiated
//! per-artifact trust confirmation UI inside Agent Settings.

use super::*;
use gpui_kit::component::input::{Textarea, TextareaState};
use mera_agent_adapter::acp::{
    ArtifactDigestInfo, CommandsTrust, Event, WorkspaceAgentMeta, WorkspaceAgentProfile,
    WorkspaceAgentsTrust, WorkspaceConfigTrust, WorkspaceRuntimeInfo,
    workspace_profiles::{
        list_workspace_agent_profiles, read_workspace_config, remove_workspace_agent_profile,
        write_workspace_agent_profile, write_workspace_config,
    },
};

/// How many profiles a single trust-row summary lists before eliding the rest.
const MAX_SUMMARY_ENTRIES: usize = 4;
/// How many names a single tools/MCP list shows before eliding the rest.
const MAX_LISTED_NAMES: usize = 6;

/// Status text for a trust row, with a readable fallback when TARS omits it.
fn status_or_unknown(status: &str) -> &str {
    let trimmed = status.trim();
    if trimmed.is_empty() {
        "unknown"
    } else {
        trimmed
    }
}

/// Join a name list, eliding the tail so one trust row stays short.
fn names_summary(names: Option<&Vec<String>>) -> Option<String> {
    let items: Vec<&str> = names?
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    if items.is_empty() {
        return None;
    }
    let shown: Vec<&str> = items.iter().take(MAX_LISTED_NAMES).copied().collect();
    let mut text = shown.join(", ");
    if items.len() > shown.len() {
        text.push_str(&format!(" +{}", items.len() - shown.len()));
    }
    Some(text)
}

/// What one workspace agent profile changes for a session: its prompt mode,
/// the tools and MCP servers it may use, and the Model Profile it pins.
fn agent_meta_summary(meta: &WorkspaceAgentMeta) -> String {
    let name = meta.name.trim();
    let name = if name.is_empty() { "unnamed" } else { name };
    let mode = meta.system_prompt_mode.trim();
    let mode = if mode.is_empty() { "unknown" } else { mode };
    let mut parts = vec![format!("prompt {mode}")];
    if let Some(tools) = names_summary(meta.tools.as_ref()) {
        parts.push(format!("tools {tools}"));
    }
    if let Some(mcp) = names_summary(meta.mcp.as_ref()) {
        parts.push(format!("MCP {mcp}"));
    }
    if let Some(profile) = meta
        .model_profile
        .as_deref()
        .map(str::trim)
        .filter(|profile| !profile.is_empty())
    {
        parts.push(format!("model.profile {profile}"));
    }
    format!("{name} ({})", parts.join(", "))
}

/// Trust summary for `.tars/workspace.toml`: its status, the Agent Profile it
/// selects as `default_profile`, and whether it requires workspace agents.
fn workspace_config_summary(trust: &WorkspaceConfigTrust) -> String {
    let mut parts = vec![status_or_unknown(&trust.status).to_owned()];
    match trust
        .default_profile
        .as_deref()
        .map(str::trim)
        .filter(|profile| !profile.is_empty())
    {
        Some(profile) => parts.push(format!("default_profile {profile}")),
        None => parts.push("no default_profile".to_owned()),
    }
    if trust.requires_workspace_agents {
        parts.push("requires workspace agents".to_owned());
    }
    parts.join(" · ")
}

/// Trust summary for `.tars/agents/*.md`: one entry per profile with its
/// session impact, plus an explicit warning when a profile replaces TARS's
/// built-in system prompt.
fn workspace_agents_summary(trust: &WorkspaceAgentsTrust) -> String {
    let mut parts = vec![status_or_unknown(&trust.status).to_owned()];
    if trust.profiles.is_empty() {
        parts.push("no workspace profiles".to_owned());
    }
    for meta in trust.profiles.iter().take(MAX_SUMMARY_ENTRIES) {
        parts.push(agent_meta_summary(meta));
    }
    let hidden = trust.profiles.len().saturating_sub(MAX_SUMMARY_ENTRIES);
    if hidden > 0 {
        parts.push(format!("+{hidden} more"));
    }
    if trust.truncated {
        parts.push("list truncated".to_owned());
    }
    if trust
        .profiles
        .iter()
        .any(|meta| meta.system_prompt_mode.trim() == "replace_all")
    {
        parts.push(
            "WARNING: replace_all replaces the built-in system prompt (TARS host contract)"
                .to_owned(),
        );
    }
    parts.join(" · ")
}

/// Trust summary for a rule file that grants no session feature of its own:
/// its status plus a short note of what it governs.
fn artifact_governance_summary(trust: &ArtifactDigestInfo, governs: &str) -> String {
    format!("{} · governs {governs}", status_or_unknown(&trust.status))
}

/// Trust summary for `.tars/commands/*.md`: status and how many slash commands
/// the workspace contributes.
fn commands_summary(trust: &CommandsTrust) -> String {
    let unit = if trust.count == 1 {
        "command"
    } else {
        "commands"
    };
    format!(
        "{} · {} {unit}",
        status_or_unknown(&trust.status),
        trust.count
    )
}

/// Note shown when TARS truncated the artifact list, so a partial summary is
/// never read as the complete trust state.
fn runtime_truncation_note(truncated: bool) -> Option<&'static str> {
    truncated.then_some("TARS returned a truncated list; this trust summary may be incomplete.")
}

pub(super) struct WorkspaceEditor {
    pub folder: Option<PathBuf>,
    pub default_profile: Entity<InputState>,
    pub agent_name: Entity<InputState>,
    pub agent_desc: Entity<InputState>,
    pub agent_tools: Entity<InputState>,
    pub agent_mcp: Entity<InputState>,
    pub agent_model_profile: Entity<InputState>,
    pub agent_body: Entity<TextareaState>,
    pub replace_all: bool,
    pub agents: Vec<WorkspaceAgentProfile>,
    pub trust_info: Option<WorkspaceRuntimeInfo>,
    pub status: String,
    pub trusting: bool,
}

impl WorkspaceEditor {
    pub fn new(
        folder: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<AgentSettings>,
    ) -> Self {
        let existing_cfg = folder
            .as_deref()
            .and_then(|p| read_workspace_config(p).ok().flatten())
            .unwrap_or_default();
        let agents = folder
            .as_deref()
            .and_then(|p| list_workspace_agent_profiles(p).ok())
            .unwrap_or_default();
        let mut field = |value: String, hint: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value)
                    .placeholder(hint)
            })
        };
        Self {
            folder,
            default_profile: field(
                existing_cfg.default_profile.unwrap_or_default(),
                "Profile name (e.g. reviewer)",
            ),
            agent_name: field(String::new(), "e.g. reviewer"),
            agent_desc: field(String::new(), "Short description"),
            agent_tools: field(String::new(), "Optional: read_file, write_file"),
            agent_mcp: field(String::new(), "Optional: mera"),
            agent_model_profile: field(String::new(), "Optional Model Profile name"),
            agent_body: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("System prompt instructions (no API keys or endpoints)")
            }),
            replace_all: false,
            agents,
            trust_info: None,
            status: String::new(),
            trusting: false,
        }
    }

    pub fn reload(&mut self) {
        if let Some(folder) = self.folder.as_deref() {
            self.agents = list_workspace_agent_profiles(folder).unwrap_or_default();
        }
    }
}

impl AgentSettings {
    pub(super) fn save_workspace_default(&mut self, cx: &mut Context<Self>) {
        let Some(folder) = self.ws.folder.clone() else {
            return;
        };
        let raw = self.ws.default_profile.read(cx).value().trim().to_owned();
        let mut cfg = read_workspace_config(&folder)
            .ok()
            .flatten()
            .unwrap_or_default();
        cfg.default_profile = (!raw.is_empty()).then_some(raw);
        self.ws.status = match write_workspace_config(&folder, &cfg) {
            Ok(()) => "Saved .tars/workspace.toml (.tars/.gitignore keeps *). Confirm trust via TARS below.".into(),
            Err(e) => e.into(),
        };
        cx.notify();
    }

    pub(super) fn save_workspace_agent(&mut self, cx: &mut Context<Self>) {
        let Some(folder) = self.ws.folder.clone() else {
            return;
        };
        let split_csv = |val: &str| -> Vec<String> {
            val.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let mp = self
            .ws
            .agent_model_profile
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let profile = WorkspaceAgentProfile {
            name: self.ws.agent_name.read(cx).value().trim().to_owned(),
            description: self.ws.agent_desc.read(cx).value().trim().to_owned(),
            system_prompt_mode: if self.ws.replace_all {
                "replace_all"
            } else {
                "append"
            }
            .into(),
            tools: split_csv(&self.ws.agent_tools.read(cx).value()),
            mcp: split_csv(&self.ws.agent_mcp.read(cx).value()),
            model_profile: (!mp.is_empty()).then_some(mp),
            body: self.ws.agent_body.read(cx).value().to_string(),
        };
        self.ws.status = match write_workspace_agent_profile(&folder, &profile) {
            Ok(()) => {
                self.ws.reload();
                "Saved .tars/agents profile. Confirm trust via TARS before activating.".into()
            }
            Err(e) => e.into(),
        };
        cx.notify();
    }

    pub(super) fn remove_workspace_agent(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(folder) = self.ws.folder.clone() else {
            return;
        };
        self.ws.status = match remove_workspace_agent_profile(&folder, &name) {
            Ok(()) => {
                self.ws.reload();
                "Removed workspace Agent Profile.".into()
            }
            Err(e) => e.into(),
        };
        cx.notify();
    }

    pub(super) fn refresh_workspace_trust(&mut self, cx: &mut Context<Self>) {
        let mut turn = match self.agent.read(cx).check_connection(cx) {
            Ok(t) => t,
            Err(e) => {
                self.ws.status = e.into();
                cx.notify();
                return;
            }
        };
        self.ws.trusting = true;
        self.ws.status = "Inspecting workspace .tars/ trust state via ACP…".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut info = None;
            let mut done_msg = "Done.".to_owned();
            while let Some(event) = turn.events.recv().await {
                match event {
                    Event::Runtime(snap) => info = snap.workspace.map(|w| *w),
                    Event::Finished(Ok("Ready")) => {
                        if info.is_none() {
                            done_msg = "Start a conversation in this workspace before checking trust state.".to_owned();
                        }
                        break;
                    }
                    Event::Finished(Ok(s) | Err(s)) => {
                        done_msg = s.into();
                        break;
                    }
                    _ => {}
                }
            }
            _ = this.update(cx, |panel, cx| {
                panel.ws.trusting = false;
                if let Some(ws) = info {
                    panel.ws.trust_info = Some(ws);
                    panel.ws.status = "Loaded trust state from TARS.".into();
                } else {
                    panel.ws.status = done_msg;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn confirm_trust(
        &mut self,
        artifact: &'static str,
        sha256: String,
        cx: &mut Context<Self>,
    ) {
        let mut turn =
            match self
                .agent
                .read(cx)
                .trust_workspace_artifact(artifact.to_owned(), sha256, cx)
            {
                Ok(t) => t,
                Err(e) => {
                    self.ws.status = e.into();
                    cx.notify();
                    return;
                }
            };
        self.ws.trusting = true;
        self.ws.status = format!("Confirming {artifact} via _tars/workspace/trust…");
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut info = None;
            let mut outcome = format!("Confirmed {artifact}. New sessions will use it.");
            while let Some(event) = turn.events.recv().await {
                match event {
                    Event::Runtime(snap) => info = snap.workspace.map(|w| *w),
                    Event::WorkspaceTrustConfirmed {
                        artifact,
                        requires_restart,
                        ..
                    } => {
                        outcome = if requires_restart {
                            format!("Trusted {artifact}. Applies to new sessions.")
                        } else {
                            format!("Trusted {artifact}.")
                        };
                    }
                    Event::Finished(Err(e)) => {
                        outcome = e.into();
                        break;
                    }
                    Event::Finished(Ok(_)) => break,
                    _ => {}
                }
            }
            _ = this.update(cx, |panel, cx| {
                panel.ws.trusting = false;
                if let Some(ws) = info {
                    panel.ws.trust_info = Some(ws);
                }
                panel.ws.status = outcome;
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn workspace_section(
        &self,
        p: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let folder = self.ws.folder.as_ref()?;
        let label = folder
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace")
            .to_owned();

        let this_append = cx.entity().clone();
        let this_replace = cx.entity().clone();
        let mode_toggle = segmented_track(
            p,
            [
                segmented_item(
                    ("ws-prompt-mode", 0usize),
                    "Append",
                    !self.ws.replace_all,
                    false,
                    p,
                    move |_, _, cx| {
                        this_append.update(cx, |this, cx| {
                            this.ws.replace_all = false;
                            cx.notify();
                        });
                    },
                ),
                segmented_item(
                    ("ws-prompt-mode", 1usize),
                    "Replace all",
                    self.ws.replace_all,
                    false,
                    p,
                    move |_, _, cx| {
                        this_replace.update(cx, |this, cx| {
                            this.ws.replace_all = true;
                            cx.notify();
                        });
                    },
                ),
            ],
        );

        let trust_rows = self.ws.trust_info.as_ref().and_then(|info| {
            let art = info.artifacts.as_ref()?;
            let mut rows = Vec::new();
            let items: [(&'static str, &str, &str, Option<String>, String); 4] = [
                (
                    "workspace_config",
                    ".tars/workspace.toml",
                    art.workspace_config.status.as_str(),
                    art.workspace_config.sha256.clone(),
                    workspace_config_summary(&art.workspace_config),
                ),
                (
                    "workspace_agents",
                    ".tars/agents/*.md",
                    art.workspace_agents.status.as_str(),
                    art.workspace_agents.sha256.clone(),
                    workspace_agents_summary(&art.workspace_agents),
                ),
                (
                    "permissions_toml",
                    ".tars/permissions.toml",
                    art.permissions_toml.status.as_str(),
                    art.permissions_toml.sha256.clone(),
                    artifact_governance_summary(&art.permissions_toml, "tool and permission rules"),
                ),
                (
                    "workspace_mcp",
                    ".tars/mcp.json",
                    art.workspace_mcp.status.as_str(),
                    art.workspace_mcp.sha256.clone(),
                    artifact_governance_summary(&art.workspace_mcp, "workspace MCP servers"),
                ),
            ];
            for (idx, (kind, title, status, sha, summary)) in items.into_iter().enumerate() {
                let needs_trust = matches!(status, "untrusted" | "modified");
                // The summary already carries the status, so the row's control
                // slot holds the Trust button or nothing at all.
                let control = if needs_trust
                    && let Some(digest) = sha
                    && !self.ws.trusting
                {
                    Button::new(("trust-artifact", idx))
                        .small()
                        .ghost()
                        .label("Trust")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.confirm_trust(kind, digest.clone(), cx);
                        }))
                        .into_any_element()
                } else {
                    div().into_any_element()
                };
                if summary.contains("WARNING: replace_all") {
                    rows.push(
                        div()
                            .w_full()
                            .px_5()
                            .py_3p5()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(FONT_SIZE_UI))
                                            .font_medium()
                                            .text_color(p.fg)
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(FONT_SIZE_CAPTION))
                                            .text_color(p.warn)
                                            .child(summary),
                                    ),
                            )
                            .child(div().flex_shrink_0().child(control))
                            .into_any_element(),
                    );
                } else {
                    rows.push(setting_row(p, title, Some(summary.into()), control));
                }
            }
            if art.commands.count > 0 {
                rows.push(setting_row(
                    p,
                    ".tars/commands/*.md",
                    Some(commands_summary(&art.commands).into()),
                    div().into_any_element(),
                ));
            }
            if let Some(note) = runtime_truncation_note(info.truncated) {
                rows.push(setting_row(
                    p,
                    "Artifact list",
                    Some(note.into()),
                    div().into_any_element(),
                ));
            }
            Some(rows)
        });

        let saved_agents = self
            .ws
            .agents
            .iter()
            .enumerate()
            .map(|(ix, prof)| {
                let name = prof.name.clone();
                let mut meta = prof.description.clone();
                if prof.system_prompt_mode == "replace_all" {
                    meta.push_str(" · [replace_all]");
                }
                if let Some(mp) = &prof.model_profile {
                    meta.push_str(&format!(" · model.profile={mp}"));
                }
                setting_row(
                    p,
                    prof.name.clone(),
                    Some(meta.into()),
                    Button::new(("rm-ws-agent", ix))
                        .small()
                        .ghost()
                        .label("Remove")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.remove_workspace_agent(name.clone(), cx);
                        })),
                )
            })
            .collect::<Vec<_>>();

        Some(
            div()
                .flex()
                .flex_col()
                .gap_4()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_size(px(FONT_SIZE_UI))
                                        .font_medium()
                                        .text_color(p.fg)
                                        .child(format!("Workspace: {label}")),
                                )
                                .child(
                                    div()
                                        .text_size(px(FONT_SIZE_CAPTION))
                                        .text_color(p.fg3)
                                        .child("Stored in .tars/ inside this folder. No endpoints or API keys are ever written here."),
                                ),
                        )
                        .child(
                            Button::new("refresh-ws-trust")
                                .small()
                                .ghost()
                                .label("Check trust")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_workspace_trust(cx);
                                })),
                        ),
                )
                .child(settings_card(
                    p,
                    [
                        div()
                            .px_5()
                            .py_3p5()
                            .flex()
                            .items_end()
                            .gap_2p5()
                            .child(labeled_input(
                                p,
                                "Default agent profile",
                                Some(".tars/workspace.toml"),
                                &self.ws.default_profile,
                            ))
                            .child(
                                div().flex_shrink_0().child(
                                    Button::new("save-ws-default")
                                        .small()
                                        .primary()
                                        .label("Set default")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.save_workspace_default(cx);
                                        })),
                                ),
                            )
                            .into_any_element(),
                        setting_row(
                            p,
                            "System prompt mode",
                            Some(
                                if self.ws.replace_all {
                                    "WARNING: replace_all removes TARS's built-in host contract."
                                } else {
                                    "append adds instructions after TARS's host contract."
                                }
                                .into(),
                            ),
                            mode_toggle,
                        ),
                        div()
                            .px_5()
                            .py_3p5()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .gap_3()
                                    .child(labeled_input(
                                        p,
                                        "Name",
                                        Some(".tars/agents/<name>.md"),
                                        &self.ws.agent_name,
                                    ))
                                    .child(labeled_input(
                                        p,
                                        "Description",
                                        None,
                                        &self.ws.agent_desc,
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap_3()
                                    .child(labeled_input(
                                        p,
                                        "Tools",
                                        Some("Comma-separated"),
                                        &self.ws.agent_tools,
                                    ))
                                    .child(labeled_input(
                                        p,
                                        "MCP servers",
                                        Some("Comma-separated"),
                                        &self.ws.agent_mcp,
                                    ))
                                    .child(labeled_input(
                                        p,
                                        "Model profile",
                                        Some("Optional"),
                                        &self.ws.agent_model_profile,
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_size(px(FONT_SIZE_UI))
                                            .font_medium()
                                            .text_color(p.fg)
                                            .child("Instructions (Markdown)"),
                                    )
                                    .child(Textarea::new(&self.ws.agent_body).h(px(90.))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(FONT_SIZE_CAPTION))
                                            .text_color(if self.ws.status.is_empty() {
                                                p.fg3
                                            } else {
                                                p.fg2
                                            })
                                            .child(if self.ws.status.is_empty() {
                                                "No endpoints or API keys are ever stored in .tars/.".to_owned()
                                            } else {
                                                self.ws.status.clone()
                                            }),
                                    )
                                    .child(
                                        Button::new("save-ws-agent")
                                            .small()
                                            .primary()
                                            .label("Save Agent Profile")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.save_workspace_agent(cx);
                                            })),
                                    ),
                            )
                            .into_any_element(),
                    ],
                ))
                .when(!saved_agents.is_empty(), |col| {
                    col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(FONT_SIZE_UI))
                                    .font_medium()
                                    .text_color(p.fg)
                                    .child("Saved Agent Profiles"),
                            )
                            .child(settings_card(p, saved_agents)),
                    )
                })
                .when_some(trust_rows, |col, rows| {
                    col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(FONT_SIZE_UI))
                                    .font_medium()
                                    .text_color(p.fg)
                                    .child("Trust & Governance"),
                            )
                            .child(settings_card(p, rows)),
                    )
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(name: &str, mode: &str) -> WorkspaceAgentMeta {
        WorkspaceAgentMeta {
            name: name.into(),
            system_prompt_mode: mode.into(),
            tools: None,
            mcp: None,
            model_profile: None,
        }
    }

    fn agents(status: &str, profiles: Vec<WorkspaceAgentMeta>) -> WorkspaceAgentsTrust {
        WorkspaceAgentsTrust {
            status: status.into(),
            sha256: Some("digest".into()),
            profiles,
            truncated: false,
        }
    }

    #[test]
    fn workspace_config_summary_names_the_default_profile_and_agent_requirement() {
        let trust = WorkspaceConfigTrust {
            status: "trusted".into(),
            sha256: Some("digest".into()),
            default_profile: Some("reviewer".into()),
            requires_workspace_agents: true,
            active: true,
            diff: None,
        };
        let summary = workspace_config_summary(&trust);
        assert_eq!(
            summary,
            "trusted · default_profile reviewer · requires workspace agents"
        );

        let bare = WorkspaceConfigTrust {
            default_profile: None,
            requires_workspace_agents: false,
            ..trust
        };
        assert_eq!(
            workspace_config_summary(&bare),
            "trusted · no default_profile"
        );
        // A blank profile name is treated as absent rather than rendered empty.
        let blank = WorkspaceConfigTrust {
            default_profile: Some("   ".into()),
            status: String::new(),
            ..bare
        };
        assert_eq!(
            workspace_config_summary(&blank),
            "unknown · no default_profile"
        );
    }

    #[test]
    fn workspace_agents_summary_shows_tools_mcp_and_model_profile() {
        let mut reviewer = agent("reviewer", "append");
        reviewer.tools = Some(vec!["read_file".into(), " ".into(), "write_file".into()]);
        reviewer.mcp = Some(vec!["mera".into()]);
        reviewer.model_profile = Some("claude-work".into());
        let trust = agents("untrusted", vec![reviewer]);
        let summary = workspace_agents_summary(&trust);
        assert!(summary.starts_with("untrusted · "), "{summary}");
        assert!(
            summary.contains("reviewer (prompt append, tools read_file, write_file, MCP mera, model.profile claude-work)"),
            "{summary}"
        );
        assert!(!summary.contains("WARNING"), "{summary}");

        // Optional impact fields are omitted rather than rendered as empty lists.
        let plain = agents("trusted", vec![agent("plain", "append")]);
        assert_eq!(
            workspace_agents_summary(&plain),
            "trusted · plain (prompt append)"
        );
    }

    #[test]
    fn workspace_agents_summary_warns_when_a_profile_replaces_the_system_prompt() {
        let summary = workspace_agents_summary(&agents(
            "trusted",
            vec![
                agent("reviewer", "append"),
                agent("override", "replace_all"),
            ],
        ));
        assert!(
            summary.contains("override (prompt replace_all)"),
            "{summary}"
        );
        assert!(
            summary.contains("WARNING: replace_all replaces the built-in system prompt"),
            "{summary}"
        );
    }

    #[test]
    fn trust_summaries_handle_missing_and_truncated_data() {
        // No profiles at all still renders a clear row.
        let empty = agents("trusted", Vec::new());
        assert_eq!(
            workspace_agents_summary(&empty),
            "trusted · no workspace profiles"
        );
        // A truncated profile list is called out and long lists are elided.
        let mut truncated = agents(
            "untrusted",
            (0..6)
                .map(|ix| agent(&format!("p{ix}"), "append"))
                .collect(),
        );
        truncated.truncated = true;
        let summary = workspace_agents_summary(&truncated);
        assert!(summary.contains("+2 more"), "{summary}");
        assert!(summary.contains("list truncated"), "{summary}");
        assert!(!summary.contains("p4"), "{summary}");
        // Missing status and missing per-profile fields fall back safely.
        let mut partial = agent("", "");
        partial.tools = Some(Vec::new());
        partial.model_profile = Some("  ".into());
        assert_eq!(
            workspace_agents_summary(&agents("", vec![partial])),
            "unknown · unnamed (prompt unknown)"
        );
        assert_eq!(
            runtime_truncation_note(true),
            Some("TARS returned a truncated list; this trust summary may be incomplete.")
        );
        assert_eq!(runtime_truncation_note(false), None);
    }

    #[test]
    fn rule_and_command_rows_state_what_the_artifact_governs() {
        let permissions = ArtifactDigestInfo {
            status: "modified".into(),
            sha256: Some("digest".into()),
        };
        assert_eq!(
            artifact_governance_summary(&permissions, "tool and permission rules"),
            "modified · governs tool and permission rules"
        );
        let mcp = ArtifactDigestInfo {
            status: "trusted".into(),
            sha256: None,
        };
        assert_eq!(
            artifact_governance_summary(&mcp, "workspace MCP servers"),
            "trusted · governs workspace MCP servers"
        );
        assert_eq!(
            commands_summary(&CommandsTrust {
                status: "trusted".into(),
                count: 1,
            }),
            "trusted · 1 command"
        );
        assert_eq!(
            commands_summary(&CommandsTrust {
                status: String::new(),
                count: 3,
            }),
            "unknown · 3 commands"
        );
    }

    #[test]
    fn long_name_lists_are_elided_in_a_single_row() {
        let mut wide = agent("wide", "append");
        wide.tools = Some((0..8).map(|ix| format!("tool{ix}")).collect());
        let listed = names_summary(wide.tools.as_ref()).expect("tools");
        assert_eq!(listed, "tool0, tool1, tool2, tool3, tool4, tool5 +2");
        assert_eq!(names_summary(Some(&Vec::new())), None);
        assert_eq!(names_summary(None), None);
    }
}
