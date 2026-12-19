mod library;
use super::AgentPanel;
use super::settings::{
    SettingsSection, segmented_item, segmented_track, setting_row, settings_card,
    settings_section_heading,
};
use crate::theme::{FONT_SIZE_CAPTION, FONT_SIZE_UI, MeraPalette, RADIUS_LG, RADIUS_SM};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, Styled as _, Window, div, px,
};
use mera_agent_adapter::acp::{ModelFields, Settings};
use std::path::{Path, PathBuf};

pub struct AgentSettings {
    editor: library::Editor,
    agent: Entity<AgentPanel>,
    settings: Result<Settings, &'static str>,
    binary: Entity<InputState>,
    model: Entity<InputState>,
    endpoint: Entity<InputState>,
    key: Entity<InputState>,
    responses: bool,
    context_window: Entity<InputState>,
    auto_compact: bool,
    import: bool,
    saved: bool,
    checking: bool,
    others: Option<Vec<ModelFields>>,
    removing: Option<usize>,
    capabilities: Option<String>,
    message: &'static str,
}

impl AgentSettings {
    pub fn new(
        data: PathBuf,
        agent: Entity<AgentPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = Settings::desktop(data);
        let current = settings.as_ref().ok().and_then(|s| s.current().ok());
        let saved = current.is_some();
        let (binary, fields) = current.unwrap_or_else(|| {
            (
                settings
                    .as_ref()
                    .map(|s| s.binary.clone())
                    .unwrap_or_default(),
                ModelFields {
                    provider: "openai-responses".into(),
                    model: String::new(),
                    context_window: None,
                    auto_compact: true,
                    endpoint: String::new(),
                },
            )
        });
        let editor = library::Editor::new(&settings, window, cx);
        let mut field = |value: String, hint: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value)
                    .placeholder(hint)
            })
        };
        Self {
            editor,
            others: settings
                .as_ref()
                .ok()
                .and_then(|s| s.other_models().ok().flatten()),
            removing: None,
            capabilities: None,
            agent,
            settings,
            binary: field(
                binary.to_string_lossy().to_string(),
                "/absolute/path/to/tars",
            ),
            model: field(fields.model, "Model ID"),
            context_window: field(
                fields
                    .context_window
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                "Optional token limit",
            ),
            auto_compact: fields.auto_compact,
            endpoint: field(fields.endpoint, "https://api.openai.com/v1/responses"),
            responses: fields.provider == "openai-responses",
            import: false,
            saved,
            checking: false,
            key: Self::empty_key(window, cx, saved),
            message: "",
        }
    }

    pub fn set_library_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.editor.open != open {
            self.editor.open = open;
            cx.notify();
        }
    }

    fn empty_key(window: &mut Window, cx: &mut Context<Self>, saved: bool) -> Entity<InputState> {
        cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(if saved {
                    "Leave blank to keep the stored key"
                } else {
                    "Enter API key"
                })
        })
    }

    fn import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match Settings::cli_default() {
            Ok(f) => {
                self.model
                    .update(cx, |i, cx| i.set_value(f.model, window, cx));
                self.endpoint
                    .update(cx, |i, cx| i.set_value(f.endpoint, window, cx));
                self.auto_compact = f.auto_compact;
                self.context_window.update(cx, |i, cx| {
                    i.set_value(
                        f.context_window.map(|v| v.to_string()).unwrap_or_default(),
                        window,
                        cx,
                    )
                });
                self.responses = f.provider == "openai-responses";
                self.key = Self::empty_key(window, cx, true);
                self.import = true;
                self.message = "Save to copy the default model and key from ~/.tars into Mera.";
            }
            Err(e) => self.message = e,
        }
        cx.notify();
    }

    fn check(&mut self, cx: &mut Context<Self>) {
        let mut turn = match self.agent.read(cx).check_connection(cx) {
            Ok(t) => t,
            Err(e) => {
                self.message = e;
                cx.notify();
                return;
            }
        };
        self.capabilities = None;
        self.checking = true;
        self.message = "Checking saved settings in the workspace sandbox…";
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut result = "TARS disconnected.";
            let mut capabilities = None;
            while let Some(event) = turn.events.recv().await {
                if let mera_agent_adapter::acp::Event::Capabilities(caps) = &event {
                    capabilities = Some(format!(
                        "TARS {}   ·   ACP v1   ·   HTTP MCP\nSessions   {}\nAgent inputs   {}",
                        caps.version,
                        caps.sessions.join(", "),
                        caps.prompts.join(", ")
                    ));
                }
                if let mera_agent_adapter::acp::Event::Finished(done) = event {
                    result = match done {
                        Ok("Ready") => "Connected to TARS via ACP v1. Model API not tested.",
                        Ok(status) | Err(status) => status,
                    };
                    break;
                }
            }
            _ = this.update(cx, |panel, cx| {
                panel.capabilities = capabilities;
                panel.message = result;
                panel.checking = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn change(&mut self, index: usize, remove: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(fields) = self.others.as_ref().and_then(|v| v.get(index)) else {
            return;
        };
        let Ok(settings) = &self.settings else { return };
        if self.agent.read(cx).busy() {
            self.message = "Wait for TARS to finish.";
        } else if remove && self.removing != Some(index) {
            self.removing = Some(index);
            self.message = "Remove this model and key? Conversation files will remain.";
        } else if remove {
            self.message = match settings.remove_model(fields) {
                Ok(()) => "Removed the model and key.",
                Err(e) => e,
            };
            self.removing = None;
            self.others = settings.other_models().ok().flatten();
        } else {
            match settings.activate_model(fields) {
                Ok(()) => {
                    *self = Self::new(settings.app_data.clone(), self.agent.clone(), window, cx);
                    self.agent.update(cx, |a, cx| a.settings_saved(cx));
                    self.message = "Switched model. File access is read-only.";
                }
                Err(e) => self.message = e,
            }
        }
        cx.notify();
    }

    fn save(&mut self, add: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent.read(cx).busy() {
            self.message = "Wait for TARS to finish before saving.";
            cx.notify();
            return;
        }
        let limit = self.context_window.read(cx).value();
        let context_window = match limit.trim() {
            "" => None,
            s => match s.parse::<u32>() {
                Ok(n) if n > 0 => Some(n),
                _ => {
                    self.message = "Enter a positive token limit or leave it blank.";
                    cx.notify();
                    return;
                }
            },
        };
        let fields = ModelFields {
            context_window,
            auto_compact: self.auto_compact,
            provider: if self.responses {
                "openai-responses"
            } else {
                "openai-chat"
            }
            .into(),
            model: self.model.read(cx).value().trim().into(),
            endpoint: self.endpoint.read(cx).value().trim().into(),
        };
        let result = self.settings.as_ref().map_err(|e| *e).and_then(|s| {
            s.save_model(
                Path::new(self.binary.read(cx).value().trim()),
                &fields,
                self.key.read(cx).value().trim(),
                self.import,
                add,
            )
        });
        self.message = match result {
            Ok(()) => {
                self.others = self
                    .settings
                    .as_ref()
                    .ok()
                    .and_then(|s| s.other_models().ok().flatten());
                self.capabilities = None;
                self.removing = None;
                self.saved = true;
                self.import = false;
                self.key = Self::empty_key(window, cx, true);
                self.agent.update(cx, |a, cx| a.settings_saved(cx));
                "Saved locally. Open TARS on the canvas to chat."
            }
            Err(e) => e,
        };
        cx.notify();
    }
}

impl Render for AgentSettings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = MeraPalette::for_theme(cx.theme());
        if self.editor.open {
            return div()
                .id("agent-library")
                .size_full()
                .bg(p.ground)
                .overflow_y_scrollbar()
                .child(div().w_full().px_8().py_6().child(self.library_view(cx)));
        }

        let field =
            |title: &'static str, hint: Option<&'static str>, input: &Entity<InputState>| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(FONT_SIZE_UI))
                                    .font_medium()
                                    .text_color(p.fg)
                                    .child(title),
                            )
                            .when_some(hint, |row, h| {
                                row.child(
                                    div()
                                        .text_size(px(FONT_SIZE_CAPTION))
                                        .text_color(p.fg3)
                                        .child(h),
                                )
                            }),
                    )
                    .child(Input::new(input))
            };

        let locked = std::env::var_os("MERA_TARS_BIN").is_some();
        let this_resp = cx.entity().clone();
        let this_chat = cx.entity().clone();
        let provider_toggle = segmented_track(
            &p,
            [
                segmented_item(
                    ("agent-provider", 0usize),
                    "Responses",
                    self.responses,
                    false,
                    &p,
                    move |_, _, cx| {
                        this_resp.update(cx, |this, cx| {
                            this.responses = true;
                            cx.notify();
                        });
                    },
                ),
                segmented_item(
                    ("agent-provider", 1usize),
                    "Chat Completions",
                    !self.responses,
                    false,
                    &p,
                    move |_, _, cx| {
                        this_chat.update(cx, |this, cx| {
                            this.responses = false;
                            cx.notify();
                        });
                    },
                ),
            ],
        );

        let key_title = "API key";
        let key_hint = if self.import {
            Some("Import from ~/.tars on save")
        } else if self.saved {
            Some("Stored locally outside sandbox")
        } else {
            Some("Keys stay outside the sandbox")
        };

        let compact_switch = Switch::new("auto-compact")
            .checked(self.auto_compact)
            .on_change(cx.listener(|this, checked, _, cx| {
                this.auto_compact = *checked;
                cx.notify();
            }));

        let connection_card = settings_card(
            &p,
            [
                div()
                    .px_5()
                    .py_3p5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(FONT_SIZE_UI))
                                            .font_medium()
                                            .text_color(p.fg)
                                            .child("Trusted TARS executable"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(FONT_SIZE_CAPTION))
                                            .text_color(p.fg3)
                                            .child(if locked {
                                                "Set by MERA_TARS_BIN"
                                            } else {
                                                "ACP v1"
                                            }),
                                    ),
                            )
                            .child(Input::new(&self.binary).disabled(locked)),
                    )
                    .child(field("Model", None, &self.model))
                    .child(field("Endpoint", Some("Full POST URL"), &self.endpoint))
                    .child(field(key_title, key_hint, &self.key))
                    .into_any_element(),
                setting_row(
                    &p,
                    "API protocol",
                    Some("Changing endpoint or protocol requires entering a new key.".into()),
                    provider_toggle,
                ),
                div()
                    .px_5()
                    .py_3()
                    .flex()
                    .items_end()
                    .gap_4()
                    .child(field(
                        "Context window",
                        Some("New conversations"),
                        &self.context_window,
                    ))
                    .into_any_element(),
                setting_row(
                    &p,
                    "Auto compact",
                    Some("Summarize older messages when approaching the token limit.".into()),
                    compact_switch,
                ),
            ],
        );

        let header_row = div()
            .flex()
            .items_start()
            .justify_between()
            .gap_4()
            .pr_10()
            .child(settings_section_heading(
                &p,
                SettingsSection::AgentModel.heading(),
                Some("Applies to all workspaces. Each model keeps its own history.".into()),
            ))
            .when(!self.checking, |row| {
                row.child(
                    div().pt_0p5().flex_shrink_0().child(
                        Button::new("import-default")
                            .small()
                            .ghost()
                            .label("Import TARS default")
                            .on_click(cx.listener(|this, _, w, cx| this.import(w, cx))),
                    ),
                )
            });

        let actions = div()
            .flex()
            .gap_2p5()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(FONT_SIZE_CAPTION))
                    .text_color(if self.message.is_empty() {
                        p.fg3
                    } else {
                        p.fg2
                    })
                    .child(if self.message.is_empty() {
                        "Files start read-only. Canvas tools always require approval."
                    } else {
                        self.message
                    }),
            )
            .when(!self.checking && self.saved, |row| {
                row.child(
                    Button::new("check-agent")
                        .small()
                        .ghost()
                        .label("Check connection")
                        .tooltip("Test saved settings with the selected folder. No model request.")
                        .on_click(cx.listener(|this, _, _, cx| this.check(cx))),
                )
            })
            .when(!self.checking && self.others.is_some(), |row| {
                row.child(
                    Button::new("add-model")
                        .small()
                        .ghost()
                        .label("Save as new")
                        .tooltip("Keep the current model and activate this one")
                        .on_click(cx.listener(|this, _, w, cx| this.save(true, w, cx))),
                )
            })
            .when(!self.checking, |row| {
                row.child(
                    Button::new("save-agent")
                        .small()
                        .primary()
                        .label("Save settings")
                        .on_click(cx.listener(|this, _, w, cx| this.save(false, w, cx))),
                )
            });

        let other_models_section = self
            .others
            .as_ref()
            .filter(|v| !v.is_empty())
            .map(|models| {
                let rows = models.iter().enumerate().map(|(ix, m)| {
                    let confirm = self.removing == Some(ix);
                    setting_row(
                        &p,
                        m.model.clone(),
                        Some(format!("{} · {}", m.provider, m.endpoint).into()),
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .when(!self.checking, |row| {
                                row.child(
                                    Button::new(("use-model", ix))
                                        .small()
                                        .ghost()
                                        .label(if confirm { "Cancel" } else { "Use" })
                                        .tooltip(if confirm {
                                            "Keep this model"
                                        } else {
                                            "Switch to saved settings and discard unsaved edits"
                                        })
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            if confirm {
                                                this.removing = None;
                                                this.message = "";
                                                cx.notify();
                                            } else {
                                                this.change(ix, false, w, cx);
                                            }
                                        })),
                                )
                                .child(
                                    Button::new(("remove-model", ix))
                                        .small()
                                        .ghost()
                                        .label(if confirm { "Confirm" } else { "Remove" })
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            this.change(ix, true, w, cx);
                                        })),
                                )
                            }),
                    )
                });
                div()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_UI))
                            .font_medium()
                            .text_color(p.fg)
                            .child("Other saved models"),
                    )
                    .child(settings_card(&p, rows))
            });

        div()
            .id("agent-options")
            .size_full()
            .bg(p.ground)
            .overflow_y_scrollbar()
            .child(
                div()
                    .w_full()
                    .px_8()
                    .py_6()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(header_row)
                    .child(connection_card)
                    .child(actions)
                    .when_some(self.capabilities.clone(), |col, info| {
                        col.child(
                            div()
                                .rounded(px(RADIUS_LG))
                                .border_1()
                                .border_color(p.hair)
                                .bg(p.surface)
                                .px_5()
                                .py_3p5()
                                .text_size(px(FONT_SIZE_CAPTION))
                                .text_color(p.fg2)
                                .child(info),
                        )
                    })
                    .when_some(other_models_section, |col, sec| col.child(sec))
                    .child(
                        div()
                            .rounded(px(RADIUS_SM))
                            .text_size(px(FONT_SIZE_CAPTION))
                            .text_color(p.fg3)
                            .child("Choose a workspace folder, edit access, or offline shell from the TARS composer on the canvas."),
                    ),
            )
    }
}
