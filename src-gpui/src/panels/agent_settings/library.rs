use super::*;
use crate::theme::{FONT_SIZE_CAPTION, FONT_SIZE_UI, RADIUS_LG};
use gpui_kit::component::Disableable as _;
use gpui_kit::component::input::{Textarea, TextareaState};
use mera_agent_adapter::acp::{Instruction, Library};

pub(super) struct Editor {
    library: Result<Library, &'static str>,
    original: Option<Instruction>,
    form_open: bool,
    confirm_remove: bool,
    skill: bool,
    name: Entity<InputState>,
    description: Entity<InputState>,
    body: Entity<TextareaState>,
    status: &'static str,
}

impl Editor {
    pub fn new(
        settings: &Result<Settings, &'static str>,
        window: &mut Window,
        cx: &mut Context<AgentSettings>,
    ) -> Self {
        Self {
            library: settings
                .as_ref()
                .map_err(|e| *e)
                .and_then(Settings::library),
            name: cx.new(|cx| InputState::new(window, cx).placeholder("e.g. canvas-review")),
            description: cx.new(|cx| InputState::new(window, cx).placeholder("Short description")),
            body: cx.new(|cx| TextareaState::new(window, cx).placeholder("Markdown instructions")),
            original: None,
            form_open: false,
            confirm_remove: false,
            skill: true,
            status: "",
        }
    }

    fn fill(
        &mut self,
        item: Option<Instruction>,
        window: &mut Window,
        cx: &mut Context<AgentSettings>,
    ) {
        self.confirm_remove = false;
        self.form_open = item.is_some();
        self.original = item;
        let (name, description, body) = if let Some(i) = &self.original {
            self.skill = i.skill;
            (i.name.clone(), i.description.clone(), i.body.clone())
        } else {
            Default::default()
        };
        self.name.update(cx, |i, cx| i.set_value(name, window, cx));
        self.description
            .update(cx, |i, cx| i.set_value(description, window, cx));
        self.body.update(cx, |i, cx| i.set_value(body, window, cx));
        self.status = "";
        cx.notify();
    }

    fn open_new(&mut self, window: &mut Window, cx: &mut Context<AgentSettings>) {
        self.fill(None, window, cx);
        self.form_open = true;
        cx.notify();
    }
}

impl AgentSettings {
    fn modify_library(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&Settings) -> Result<(), &'static str>,
        clear: bool,
    ) {
        if self.agent.read(cx).busy() || self.checking {
            self.editor.status = "Wait for TARS to finish.";
        } else if let Ok(s) = &self.settings {
            match change(s) {
                Err(e) => self.editor.status = e,
                Ok(()) => {
                    if clear {
                        self.editor.fill(None, window, cx);
                    }
                    self.editor.library = s.library();
                    self.editor.confirm_remove = false;
                    self.editor.status =
                        "Saved for all projects. Start a new chat for skills in older sessions.";
                    self.agent.update(cx, |a, cx| a.library_changed(cx));
                }
            }
        }
        cx.notify();
    }

    fn save_instruction(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let e = &self.editor;
        let old = e.original.clone();
        let entry = Instruction {
            skill: e.skill,
            name: e.name.read(cx).value().trim().into(),
            description: e.description.read(cx).value().trim().into(),
            body: e.body.read(cx).value().to_string(),
            enabled: old.as_ref().is_none_or(|o| o.enabled),
        };
        self.modify_library(w, cx, |s| s.save_instruction(&entry, old.as_ref()), true)
    }

    pub(super) fn library_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = MeraPalette::for_theme(cx.theme());
        let e = &self.editor;
        let heading = settings_section_heading(
            &p,
            SettingsSection::AgentLibrary.heading(),
            Some("Manage reusable skills, slash commands, and the Mera MCP bridge.".into()),
        );
        let page = div().flex().flex_col().gap_4().child(heading);
        let library = match &e.library {
            Ok(v) => v,
            Err(err) => {
                return page.child(
                    div()
                        .rounded(px(RADIUS_LG))
                        .border_1()
                        .border_color(p.hair)
                        .bg(p.surface)
                        .px_5()
                        .py_4()
                        .text_size(px(FONT_SIZE_UI))
                        .text_color(p.fg2)
                        .child(*err),
                );
            }
        };

        let mcp = library.mcp;
        let mcp_card = settings_card(
            &p,
            [setting_row(
                &p,
                "Mera Canvas MCP",
                Some("Expose canvas tools to enabled agents with per-call approval.".into()),
                Switch::new("mcp-toggle")
                    .checked(mcp)
                    .on_change(cx.listener(move |this, checked, w, cx| {
                        let next = *checked;
                        this.modify_library(w, cx, |s| s.set_mcp(next), false);
                    })),
            )],
        );

        let editing = e.original.is_some();
        let this_skill = cx.entity().clone();
        let this_cmd = cx.entity().clone();
        let kind_toggle = segmented_track(
            &p,
            [
                segmented_item(
                    ("entry-kind", 0usize),
                    "Skill",
                    e.skill,
                    editing,
                    &p,
                    move |_, _, cx| {
                        this_skill.update(cx, |this, cx| {
                            this.editor.skill = true;
                            cx.notify();
                        });
                    },
                ),
                segmented_item(
                    ("entry-kind", 1usize),
                    "Command",
                    !e.skill,
                    editing,
                    &p,
                    move |_, _, cx| {
                        this_cmd.update(cx, |this, cx| {
                            this.editor.skill = false;
                            cx.notify();
                        });
                    },
                ),
            ],
        );

        let editor_card = settings_card(
            &p,
            [
                setting_row(
                    &p,
                    if editing {
                        "Edit instruction"
                    } else {
                        "New instruction"
                    },
                    Some(
                        if e.skill {
                            "Loaded on demand. Prefix a prompt with $name to invoke."
                        } else {
                            "Invoke with /name using $ARGUMENTS or $1 … $9."
                        }
                        .into(),
                    ),
                    kind_toggle,
                ),
                div()
                    .px_5()
                    .py_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_size(px(FONT_SIZE_UI))
                                            .font_medium()
                                            .text_color(p.fg)
                                            .child("Name"),
                                    )
                                    .child(Input::new(&e.name).disabled(editing)),
                            )
                            .child(labeled_input(&p, "Description", None, &e.description)),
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
                                    .child("Instructions"),
                            )
                            .child(Textarea::new(&e.body).h(px(110.))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(FONT_SIZE_CAPTION))
                                    .text_color(if e.status.is_empty() {
                                        p.fg3
                                    } else {
                                        p.fg2
                                    })
                                    .child(if e.status.is_empty() {
                                        "Use trusted instructions only."
                                    } else {
                                        e.status
                                    }),
                            )
                            .when_some(e.original.clone(), |row, original| {
                                row.child(
                                    Button::new("remove-entry")
                                        .small()
                                        .ghost()
                                        .label(if e.confirm_remove {
                                            "Confirm removal"
                                        } else {
                                            "Remove"
                                        })
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            if this.editor.confirm_remove {
                                                this.modify_library(
                                                    w,
                                                    cx,
                                                    |s| s.remove_instruction(&original),
                                                    true,
                                                );
                                            } else {
                                                this.editor.confirm_remove = true;
                                                this.editor.status = "Remove the saved file and discard edits? History will remain.";
                                                cx.notify();
                                            }
                                        })),
                                )
                            })
                            .child(
                                Button::new("cancel-edit")
                                    .small()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, w, cx| {
                                        this.editor.fill(None, w, cx);
                                    })),
                            )
                            .child(
                                Button::new("save-entry")
                                    .disabled(e.confirm_remove)
                                    .primary()
                                    .small()
                                    .label(if editing {
                                        "Save changes"
                                    } else if e.skill {
                                        "Add skill"
                                    } else {
                                        "Add command"
                                    })
                                    .on_click(
                                        cx.listener(|this, _, w, cx| this.save_instruction(w, cx)),
                                    ),
                            ),
                    )
                    .into_any_element(),
            ],
        );

        let saved_section = if library.items.is_empty() {
            div()
                .rounded(px(RADIUS_LG))
                .border_1()
                .border_color(p.hair)
                .bg(p.surface)
                .px_5()
                .py_4()
                .text_size(px(FONT_SIZE_CAPTION))
                .text_color(p.fg3)
                .child("No saved skills or commands yet.")
                .into_any_element()
        } else {
            let rows = library.items.iter().enumerate().map(|(ix, item)| {
                let edit = item.clone();
                let old = item.clone();
                setting_row(
                    &p,
                    item.trigger(),
                    Some(item.description.clone().into()),
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            Button::new(("edit-prompt", ix))
                                .small()
                                .ghost()
                                .label("Edit")
                                .disabled(editing)
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.editor.fill(Some(edit.clone()), w, cx);
                                })),
                        )
                        .child(
                            Switch::new(("toggle-prompt", ix))
                                .checked(item.enabled)
                                .disabled(editing)
                                .on_change(cx.listener(move |this, checked, w, cx| {
                                    let updated = Instruction {
                                        enabled: *checked,
                                        ..old.clone()
                                    };
                                    this.modify_library(
                                        w,
                                        cx,
                                        |s| s.save_instruction(&updated, Some(&old)),
                                        false,
                                    );
                                })),
                        ),
                )
            });
            settings_card(&p, rows)
        };

        page.child(mcp_card)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .text_size(px(FONT_SIZE_UI))
                                    .font_medium()
                                    .text_color(p.fg)
                                    .child(format!("Saved instructions ({})", library.items.len())),
                            )
                            .when(!e.form_open, |row| {
                                row.child(
                                    Button::new("new-instruction")
                                        .small()
                                        .primary()
                                        .label("New instruction")
                                        .on_click(cx.listener(|this, _, w, cx| {
                                            this.editor.open_new(w, cx);
                                        })),
                                )
                            }),
                    )
                    .child(saved_section),
            )
            .when(e.form_open, |col| col.child(editor_card))
    }
}
