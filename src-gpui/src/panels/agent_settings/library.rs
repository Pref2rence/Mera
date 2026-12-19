use super::*;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::input::{Textarea, TextareaState};
use mera_agent_adapter::acp::{Instruction, Library};

pub(super) struct Editor {
    pub open: bool,
    library: Result<Library, &'static str>,
    original: Option<Instruction>,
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
            name: cx.new(|cx| InputState::new(window, cx).placeholder("Name, e.g. canvas-review")),
            description: cx.new(|cx| InputState::new(window, cx).placeholder("Short description")),
            body: cx.new(|cx| TextareaState::new(window, cx).placeholder("Markdown instructions")),
            original: None,
            confirm_remove: false,
            skill: true,
            open: false,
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
        let top = div()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .font_semibold()
                    .text_color(p.agent)
                    .child("TARS  ·  Skills, commands & MCP"),
            )
            .child(
                Button::new("back-models")
                    .small()
                    .label("Model settings")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.editor.open = false;
                        cx.notify()
                    })),
            );
        let page = div().flex().flex_col().gap_3().child(top);
        let library = match &e.library {
            Ok(v) => v,
            Err(err) => return page.child(*err),
        };
        let mcp = library.mcp;
        let connection = div()
            .flex()
            .items_center()
            .gap_3()
            .rounded(px(RADIUS_SM))
            .bg(p.surface)
            .p_3()
            .child(
                div()
                    .flex_1()
                    .child(div().font_medium().child("Mera MCP"))
                    .child(div().text_xs().text_color(p.fg2).child(
                        "Canvas tools and offline shell require approval. Applies to all projects.",
                    )),
            )
            .child(
                Button::new("mcp-toggle")
                    .small()
                    .when(mcp, |b| b.primary())
                    .label(if mcp { "MCP · On" } else { "MCP · Off" })
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.modify_library(w, cx, |s| s.set_mcp(!mcp), false)
                    })),
            );
        let editing = e.original.is_some();
        let tabs = div()
            .flex()
            .items_center()
            .gap_2()
            .children(
                ["Skill", "Command"]
                    .into_iter()
                    .enumerate()
                    .map(|(ix, label)| {
                        Button::new(("entry-kind", ix))
                            .small()
                            .label(label)
                            .when(e.skill == (ix == 0), |b| b.primary())
                            .disabled(editing)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.editor.skill = ix == 0;
                                cx.notify()
                            }))
                    }),
            )
            .child(div().text_xs().text_color(p.fg2).child(if e.skill {
                "TARS can load this skill on demand. Start a prompt with $name to request it."
            } else {
                "Use /name with $ARGUMENTS or $1 … $9 in the template."
            }));
        let form = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(tabs)
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&e.name).disabled(editing)),
                    )
                    .child(div().flex_1().min_w_0().child(Input::new(&e.description))),
            )
            .child(Textarea::new(&e.body).h(px(90.)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().text_xs().text_color(p.agent).child(
                        if e.status.is_empty() {
                            "Use trusted instructions only. Enabled content can reach the model."
                        } else {
                            e.status
                        },
                    ))
                    .when_some(e.original.clone(), |row, original| {
                        row.child(Button::new("remove-entry").small()
                            .label(if e.confirm_remove {"Confirm removal"}else{"Remove"})
                            .on_click(cx.listener(move|this,_,w,cx|{
                                if this.editor.confirm_remove {
                                    this.modify_library(w,cx,|s|s.remove_instruction(&original),true);
                                }else{
                                    this.editor.confirm_remove=true;
                                    this.editor.status="Remove the saved file and discard edits? History will remain.";
                                    cx.notify();
                                }
                            })))
                        .child(
                            Button::new("cancel-edit").small().label("Cancel").on_click(
                                cx.listener(|this, _, w, cx| this.editor.fill(None, w, cx)),
                            ),
                        )
                    })
                    .child(
                        Button::new("save-entry").disabled(e.confirm_remove)
                            .primary()
                            .small()
                            .label(if editing {
                                "Save changes"
                            } else if e.skill {
                                "Add skill"
                            } else {
                                "Add command"
                            })
                            .on_click(cx.listener(|this, _, w, cx| this.save_instruction(w, cx))),
                    ),
            );
        let rows = library.items.iter().enumerate().map(|(ix, item)| {
            let edit = item.clone();
            let old = item.clone();
            div()
                .flex()
                .items_center()
                .gap_2()
                .border_t_1()
                .border_color(p.hair_strong)
                .pt_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(div().font_medium().truncate().child(item.trigger()))
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.fg2)
                                .truncate()
                                .child(item.description.clone()),
                        ),
                )
                .child(
                    Button::new(("edit-prompt", ix))
                        .small()
                        .label("Edit")
                        .disabled(editing)
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.editor.fill(Some(edit.clone()), w, cx)
                        })),
                )
                .child(
                    Button::new(("toggle-prompt", ix))
                        .small()
                        .label(if item.enabled { "Disable" } else { "Enable" })
                        .disabled(editing)
                        .on_click(cx.listener(move |this, _, w, cx| {
                            let updated = Instruction {
                                enabled: !old.enabled,
                                ..old.clone()
                            };
                            this.modify_library(
                                w,
                                cx,
                                |s| s.save_instruction(&updated, Some(&old)),
                                false,
                            )
                        })),
                )
        });
        page.child(connection)
            .child(form)
            .child(
                div()
                    .font_semibold()
                    .child(format!("Saved instructions  ·  {}", library.items.len())),
            )
            .children(rows)
    }
}
