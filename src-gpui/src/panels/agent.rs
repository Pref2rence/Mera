use crate::state::BoardStore;
use crate::theme::{MeraPalette, RADIUS_SM};
use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    PathPromptOptions, Render, ScrollHandle, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, px,
};
use mera_agent_adapter::acp::{Access, Action, Activity, Conversation, Event, Phase};
use mera_core::project::WorkspaceFolder;

use tokio::sync::oneshot;

pub struct OpenAgentSettings;
impl gpui_kit::EventEmitter<OpenAgentSettings> for AgentPanel {}

pub struct AgentPanel {
    activity: Activity,
    model: String,
    store: Entity<BoardStore>,
    input: Entity<InputState>,
    epoch: u64,
    selected: Option<WorkspaceFolder>,
    loading: bool,
    access: Access,
    running: bool,
    status: String,
    history: String,
    active: bool,
    sessions: Vec<Conversation>,
    current: Option<String>,
    picker: bool,
    prompts: Option<Vec<(String, String)>>,
    mcp: bool,
    snapshot: Option<String>,
    session: Option<mera_agent_adapter::acp::SessionControls>,
    expanded: bool,
    scroll: ScrollHandle,
    approval: Option<(String, oneshot::Sender<bool>)>,
    _subs: Vec<Subscription>,
}

impl AgentPanel {
    pub fn new(store: Entity<BoardStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Ask TARS about this canvas…"));
        let epoch = store.read(cx).project_epoch();
        let enter = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.send(window, cx);
            }
        });
        let projects = cx.observe_in(&store, window, |this, store, window, cx| {
            let epoch = store.read(cx).project_epoch();
            if epoch != this.epoch {
                this.epoch = epoch;
                this.history.clear();
                this.input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                this.status = "Ready".into();
                this.approval = None;
                this.running = false;
                this.selected = None;
                this.next_folder(cx);
                cx.notify();
            }
        });
        let mut updates = store.read(cx).bridge().agent_activity();
        let activity = updates.borrow_and_update().clone();
        cx.spawn(async move |this, cx| {
            while updates.changed().await.is_ok() {
                let activity = updates.borrow_and_update().clone();
                if this
                    .update(cx, |panel, cx| {
                        panel.activity = activity;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let mut panel = Self {
            activity,
            model: Self::model_label(&store, cx),
            selected: None,
            loading: false,
            access: Access::Read,
            store,
            input,
            epoch,
            running: false,
            status: "Ready".into(),
            history: String::new(),
            active: false,
            sessions: vec![],
            current: None,
            picker: false,
            prompts: None,
            mcp: true,
            snapshot: None,
            session: None,
            expanded: false,
            scroll: ScrollHandle::new(),
            approval: None,
            _subs: vec![enter, projects],
        };
        panel.library_changed(cx);
        panel.next_folder(cx);
        panel
    }

    fn model_label(store: &Entity<BoardStore>, cx: &Context<Self>) -> String {
        mera_agent_adapter::acp::Settings::desktop(
            store.read(cx).bridge().app_data_dir().to_owned(),
        )
        .and_then(|s| s.current())
        .map(|(_, m)| m.model)
        .unwrap_or_else(|_| "Set up a model".into())
    }

    pub fn check_connection(
        &self,
        cx: &gpui_kit::App,
    ) -> Result<mera_agent_adapter::acp::Turn, &'static str> {
        let store = self.store.read(cx);
        let folder = self
            .selected
            .clone()
            .ok_or("Add a workspace folder on the canvas first.")?;
        store.bridge().start_agent(
            store.active_project_id().clone(),
            Action::Inspect,
            folder,
            Access::Read,
        )
    }

    fn library(
        &self,
        cx: &Context<Self>,
    ) -> Result<mera_agent_adapter::acp::Library, &'static str> {
        mera_agent_adapter::acp::Settings::desktop(
            self.store.read(cx).bridge().app_data_dir().to_owned(),
        )?
        .library()
    }
    pub fn library_changed(&mut self, cx: &mut Context<Self>) {
        self.store.read(cx).bridge().disconnect_agent();
        self.prompts = None;
        self.mcp = self.library(cx).is_ok_and(|l| l.mcp);
        if !self.mcp && self.access == Access::Commands {
            self.access = Access::Read;
            self.changed_scope(cx);
        }
        cx.notify();
    }

    fn toggle_prompts(&mut self, cx: &mut Context<Self>) {
        if self.prompts.take().is_none() {
            match self.library(cx) {
                Ok(l) => {
                    self.prompts = Some(
                        l.items
                            .into_iter()
                            .filter(|i| i.enabled)
                            .map(|i| (i.trigger(), i.description))
                            .collect(),
                    )
                }
                Err(e) => self.status = e.into(),
            }
        }
        cx.notify();
    }

    pub fn busy(&self) -> bool {
        self.running
    }
    pub fn settings_saved(&mut self, cx: &mut Context<Self>) {
        self.model = Self::model_label(&self.store, cx);
        self.access = Access::Read;
        self.changed_scope(cx);
    }

    pub fn deactivate(&mut self, cx: &mut Context<Self>) {
        self.store.read(cx).bridge().disconnect_agent();
        self.active = false;
    }

    pub fn activate(&mut self, cx: &mut Context<Self>) {
        self.active = true;
        if self.selected.is_some() && !self.loading && !self.running {
            self.request(Action::History(None), cx);
        }
    }

    fn changed_scope(&mut self, cx: &mut Context<Self>) {
        self.store.read(cx).bridge().disconnect_agent();
        self.history.clear();
        self.current = None;
        self.snapshot = None;
        self.session = None;
        self.expanded = false;
        self.sessions.clear();
        self.prompts = None;
        self.picker = false;
        if self.active {
            self.activate(cx);
        }
        cx.notify();
    }

    fn next_folder(&mut self, cx: &mut Context<Self>) {
        let epoch = self.epoch;
        let store = self.store.read(cx);
        let bridge = store.bridge().clone();
        let project = store.active_project_id().clone();
        self.loading = true;
        self.access = Access::Read;
        let workspace = bridge.desktop_host().workspace_arc();
        let task = bridge
            .runtime()
            .spawn(async move { workspace.project_service().folders(&project).await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            _ = this.update(cx, |panel, cx| {
                if panel.epoch != epoch {
                    return;
                }
                panel.loading = false;
                let previous = panel.selected.take();
                panel.status = match result {
                    Ok(Ok(folders)) if !folders.is_empty() => {
                        let next = folders
                            .iter()
                            .position(|f| Some(f) == previous.as_ref())
                            .map_or(0, |i| (i + 1) % folders.len());
                        panel.selected = Some(folders[next].clone());
                        format!("Folder {} of {}", next + 1, folders.len())
                    }
                    Ok(Ok(_)) => "Add a trusted workspace folder".into(),
                    _ => "Could not load folders".into(),
                };
                panel.changed_scope(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn folder(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Authorize project workspace folder".into()),
        });
        let epoch = self.epoch;
        let store = self.store.read(cx);
        let bridge = store.bridge().clone();
        let project = store.active_project_id().clone();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            if bridge.active_project_id() != project {
                return;
            }
            let result = bridge
                .runtime()
                .spawn({
                    let workspace = bridge.desktop_host().workspace_arc();
                    async move { workspace.project_service().add_folder(&project, path).await }
                })
                .await;
            _ = this.update(cx, |panel, cx| {
                if panel.epoch != epoch || panel.running || panel.loading {
                    return;
                }
                panel.status = match result {
                    Ok(Ok(folder)) => {
                        panel.selected = Some(folder);
                        panel.access = Access::Read;
                        panel.changed_scope(cx);
                        return;
                    }
                    _ => "Folder unavailable or already authorized".into(),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = self.input.read(cx).value().to_string();
        if self.running || self.loading || prompt.trim().is_empty() {
            return;
        }
        self.request(Action::Prompt(prompt), cx);
        if self.running {
            self.input.update(cx, |i, cx| i.set_value("", window, cx));
        }
    }

    fn request(&mut self, action: Action, cx: &mut Context<Self>) {
        if self.running || self.loading {
            return;
        }
        let configuring = matches!(action, Action::Configure { .. });
        let user = match &action {
            Action::Prompt(text) => Some(text.clone()),
            _ => None,
        };

        let store = self.store.read(cx);
        let bridge = store.bridge().clone();
        let project = store.active_project_id().clone();
        let Some(folder) = self.selected.clone() else {
            self.status = "Add a workspace folder first".into();
            cx.notify();
            return;
        };
        let mut turn = match bridge.start_agent(project, action, folder, self.access) {
            Ok(s) => s,
            Err(e) => {
                self.status = e.into();
                cx.notify();
                return;
            }
        };
        let epoch = self.epoch;
        self.scroll.scroll_to_bottom();
        self.running = true;
        self.prompts = None;
        self.picker = false;
        if let Some(prompt) = user {
            self.status = "Working…".into();
            self.history
                .push_str(&format!("\nYou   {prompt}\n\nTARS   "));
        } else if configuring {
            self.status = "Saving session settings…".into();
        } else {
            self.status = "Loading conversations…".into();
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            while let Some(event) = turn.events.recv().await {
                let finished = matches!(event, Event::Finished(_));
                if this
                    .update(cx, |panel, cx| {
                        if panel.epoch != epoch {
                            return false;
                        }
                        match event {
                            Event::Capabilities(_) => {}
                            Event::Runtime(state) => {
                                if panel.current.as_ref() == Some(&state.session_id) {
                                    panel.snapshot = Some(runtime_summary(state));
                                }
                            }
                            Event::Controls(mut state) => {
                                panel.snapshot = None;
                                if let Some(old) = &panel.session
                                    && old.id == state.id
                                    && state.usage.is_none()
                                {
                                    state.usage = old.usage
                                }
                                panel.current = Some(state.id.clone());
                                panel.session = Some(state);
                            }
                            Event::Usage(used, size) => {
                                if let Some(state) = &mut panel.session {
                                    state.usage = Some((used, size))
                                }
                            }
                            Event::Context(message) => {
                                panel.history.push_str(&format!("\n› {message}\n"))
                            }
                            Event::Conversations(sessions, current) => {
                                panel.sessions = sessions;
                                panel.current = current;
                                panel.picker = true;
                            }
                            Event::History(history) => {
                                panel.sessions = history.sessions;
                                panel.current = history.current;
                                if panel.current.is_none() {
                                    panel.session = None;
                                }
                                panel.history = history.transcript;
                                panel.picker = false;
                            }
                            Event::Text(text) => panel.history.push_str(&text),
                            Event::Tool(title) => panel.history.push_str(&format!("\n› {title}\n")),
                            Event::Approval { preview, decision } => {
                                panel.status = "Approval required".into();
                                panel.approval = Some((preview, decision));
                            }
                            Event::Finished(result) => {
                                panel.status = result.unwrap_or_else(|e| e).into();
                                panel.running = false;
                                panel.approval = None;
                                if !panel.history.is_empty() && !panel.history.ends_with('\n') {
                                    panel.history.push('\n');
                                }
                            }
                        }
                        if panel.history.len() > 65536 {
                            let start = panel
                                .history
                                .ceil_char_boundary(panel.history.len() - 49152);
                            panel.history.drain(..start);
                        }
                        panel.scroll.scroll_to_bottom();
                        cx.notify();
                        true
                    })
                    .ok()
                    != Some(true)
                    || finished
                {
                    break;
                }
            }
        })
        .detach()
    }

    fn activity_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = MeraPalette::for_theme(cx.theme());
        let a = &self.activity;
        let (label, color) = match a.phase {
            Phase::Connecting => ("Connecting…", p.fg2),
            Phase::Running => ("Running", p.agent),
            Phase::Idle => ("Connected · Idle", p.ok),
            Phase::Closing => ("Disconnecting…", p.fg2),
            Phase::Disconnected => ("Disconnected", p.fg3),
        };
        let live = self.running && a.phase == Phase::Running;
        let head = div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().text_color(color).child(format!("●  {label}")))
            .when(live, |row| {
                row.when_some(a.background, |row, count| {
                    row.child(format!("Background · {count}"))
                })
            })
            .when(!self.running && a.phase == Phase::Idle, |row| {
                row.justify_between().child(
                    Button::new("tars-disconnect")
                        .small()
                        .label("Disconnect")
                        .tooltip("Release the idle TARS process. The next message reconnects.")
                        .on_click(cx.listener(|panel, _, _, cx| {
                            panel.store.read(cx).bridge().disconnect_agent()
                        })),
                )
            });
        div()
            .flex()
            .flex_col()
            .gap_1()
            .text_xs()
            .text_color(p.fg2)
            .child(head)
            .when(
                live && (!a.tools.is_empty() || a.completed + a.failed > 0),
                |col| {
                    let more = if a.truncated { " · Partial list" } else { "" };
                    col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .rounded(px(RADIUS_SM))
                            .bg(p.ground)
                            .p_2()
                            .child(format!(
                                "Tools · {} active · {} done · {} failed{more}",
                                a.tools.len(),
                                a.completed,
                                a.failed
                            ))
                            .when(!a.tools.is_empty(), |card| {
                                card.child(
                                    div()
                                        .id("active-tars-tools")
                                        .max_h(px(76.))
                                        .overflow_y_scrollbar()
                                        .children(a.tools.iter().map(|tool| {
                                            let state =
                                                if tool.running { "Running" } else { "Pending" };
                                            div()
                                                .truncate()
                                                .text_color(p.fg)
                                                .child(format!("{state}  ·  {}", tool.title))
                                        })),
                                )
                            }),
                    )
                },
            )
    }

    fn session_controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(state) = &self.session else {
            return div().when(self.selected.is_some() && !self.running, |el| {
                el.text_xs()
                    .child("Choose New to set permissions and reasoning before sending.")
            });
        };
        let p = MeraPalette::for_theme(cx.theme());
        let summary = state
            .options
            .iter()
            .map(|o| o.current.as_str())
            .collect::<Vec<_>>()
            .join(" · ");
        let usage = state.usage.map(|(used, size)| {
            format!(
                "Context ~{used} / {size} tokens · {:.0}%",
                100. * used as f64 / size as f64
            )
        });
        let idle = !self.running && !self.loading;
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(format!("TARS · {summary}")),
            )
            .when(idle, |row| {
                row.child(
                    Button::new("session-options")
                        .small()
                        .label(if self.expanded { "Done" } else { "Session" })
                        .on_click(cx.listener(|panel, _, _, cx| {
                            panel.expanded = !panel.expanded;
                            cx.notify();
                        })),
                )
            });
        let rows = state.options.iter().map(|option| {
            let key = option.key;
            let title = if key == "mode" {
                "Permissions · within the workspace sandbox"
            } else {
                "Reasoning effort"
            };
            let buttons = option.choices.iter().enumerate().map(|(ix, value)| {
                let session = state.id.clone();
                let value = value.clone();
                Button::new((key, ix))
                    .small()
                    .when(value == option.current, |b| b.primary())
                    .label(value.clone())
                    .on_click(cx.listener(move |panel, _, _, cx| {
                        let action = Action::Configure {
                            session: session.clone(),
                            key: key.to_owned(),
                            value: value.clone(),
                        };
                        panel.request(action, cx);
                    }))
            });
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(title)
                .child(div().flex().flex_wrap().gap_1().children(buttons))
        });
        div()
            .flex()
            .flex_col()
            .gap_1()
            .text_xs()
            .text_color(p.fg2)
            .child(header)
            .when_some(usage, |row, usage| row.child(usage))
            .when(self.expanded && idle, |col| {
                let options = div()
                    .id("tars-session-details")
                    .max_h(px(310.))
                    .overflow_y_scrollbar()
                    .p_2()
                    .rounded(px(RADIUS_SM))
                    .bg(p.surface)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(rows)
                    .when_some(self.snapshot.clone(), |el, text| {
                        el.child(div().text_color(p.fg2).child("Last TARS snapshot"))
                            .child(text)
                    });
                col.child(options.when(state.usage.is_none(), |el| {
                    el.child("Usage unavailable. Set a context window for new chats in Settings.")
                }))
            })
    }

    fn decide(&mut self, allow: bool, cx: &mut Context<Self>) {
        if let Some((_, tx)) = self.approval.take() {
            let _ = tx.send(allow);
            self.status = "Working…".into();
            cx.notify()
        }
    }
}

impl Render for AgentPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = MeraPalette::for_theme(cx.theme());
        let project = self
            .store
            .read(cx)
            .active_project()
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .child(div().font_semibold().text_color(p.agent).child("TARS"))
            .when(!self.mcp, |row| {
                row.child(div().text_xs().text_color(p.fg2).child("Mera MCP off"))
            })
            .child(div().text_xs().text_color(p.fg3).child(project));
        let intro=div().p_3().rounded(px(RADIUS_SM)).bg(p.agent_soft).text_color(p.fg)
            .child(if self.selected.is_none() {
                "Add a trusted workspace folder to get started."
            } else {
                "Ask TARS to inspect your canvas or arrange notes. Review each Mera tool call before it runs."
            });
        let session_title = self
            .sessions
            .iter()
            .find(|row| Some(&row.id) == self.current.as_ref())
            .map(|row| row.title.clone())
            .unwrap_or_else(|| "Conversation".into());
        let conversations = div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .child(session_title),
            )
            .when(
                !self.running && !self.loading && self.selected.is_some(),
                |row| {
                    row.child(
                        Button::new("tars-history-toggle")
                            .small()
                            .label(if self.picker { "Close" } else { "History" })
                            .on_click(cx.listener(|panel, _, _, cx| {
                                panel.picker = !panel.picker;
                                if panel.picker {
                                    panel.request(Action::List, cx);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("tars-new").small().label("New").on_click(
                            cx.listener(|panel, _, _, cx| panel.request(Action::New, cx)),
                        ),
                    )
                },
            );
        let transcript = div()
            .flex_1()
            .min_h_0()
            .id("tars-history")
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .when(self.history.is_empty(), |el| el.child(intro))
            .child(self.history.clone());
        let controls = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div().text_xs().text_color(p.fg2).child(
                    self.selected
                        .as_ref()
                        .map(|f| f.path().to_owned())
                        .unwrap_or_else(|| "No folder selected".into()),
                ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(match self.access {
                        Access::Read => "Read only",
                        Access::Edit => "Ask to edit",
                        Access::Commands => "Offline shell",
                    })
                    .when(!self.running && !self.loading, |row| {
                        row.child(
                            Button::new("tars-next")
                                .small()
                                .label("Next folder")
                                .on_click(cx.listener(|panel, _, _, cx| panel.next_folder(cx))),
                        )
                        .when(self.selected.is_some(), |row| {
                            row.child(
                                Button::new("tars-mode")
                                    .small()
                                    .label(if self.access == Access::Edit {
                                        "Read only"
                                    } else {
                                        "Edit"
                                    })
                                    .on_click(cx.listener(|panel, _, _, cx| {
                                        panel.access = match panel.access {
                                            Access::Read | Access::Commands => Access::Edit,
                                            Access::Edit => Access::Read,
                                        };
                                        panel.changed_scope(cx);
                                    })),
                            )
                            .child(
                                Button::new("tars-shell")
                                    .disabled(!self.mcp)
                                    .small()
                                    .label(if self.access == Access::Commands {
                                        "Read only"
                                    } else {
                                        "Shell"
                                    })
                                    .on_click(cx.listener(|panel, _, _, cx| {
                                        panel.access = if panel.access == Access::Commands {
                                            Access::Read
                                        } else {
                                            Access::Commands
                                        };
                                        panel.changed_scope(cx);
                                    })),
                            )
                        })
                    }),
            );
        let actions =
            div()
                .flex()
                .justify_between()
                .when(!self.running && !self.loading, |el| {
                    el.child(
                        Button::new("tars-folder")
                            .small()
                            .label("Add folder")
                            .on_click(cx.listener(|this, _, _, cx| this.folder(cx))),
                    )
                    .child(
                        Button::new("tars-prompts")
                            .small()
                            .label(if self.prompts.is_some() {
                                "Close"
                            } else {
                                "Prompts"
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_prompts(cx))),
                    )
                    .child(
                        Button::new("tars-send")
                            .small()
                            .primary()
                            .label("Send")
                            .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                    )
                })
                .when(self.running, |el| {
                    el.child(Button::new("tars-cancel").small().label("Stop").on_click(
                        cx.listener(|this, _, _, cx| {
                            this.store.read(cx).bridge().stop_agent();
                            this.approval = None;
                            this.status = "Stopping…".into();
                            cx.notify()
                        }),
                    ))
                });
        div()
            .size_full()
            .flex()
            .flex_col()
            .p_3()
            .gap_3()
            .text_sm()
            .text_color(p.fg)
            .child(header)
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(p.fg2)
                            .child(self.model.clone()),
                    )
                    .child(
                        Button::new("agent-settings")
                            .small()
                            .label("Settings")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(OpenAgentSettings))),
                    ),
            )
            .child(self.activity_row(cx))
            .child(controls)
            .child(conversations)
            .when(!self.picker, |el| el.child(self.session_controls(cx)))
            .when(self.picker, |el| {
                el.child(
                    div()
                        .id("tars-sessions")
                        .max_h(px(190.))
                        .overflow_y_scrollbar()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .when(self.sessions.is_empty(), |list| {
                            list.child("No saved conversations")
                        })
                        .children(self.sessions.iter().enumerate().map(|(idx, row)| {
                            let id = row.id.clone();
                            let mark = if Some(&id) == self.current.as_ref() {
                                "✓ "
                            } else {
                                ""
                            };
                            let title: String = row.title.chars().take(16).collect();
                            let date = row.updated.get(5..16).unwrap_or("").replace('T', " ");
                            Button::new(("tars-session", idx))
                                .small()
                                .label(format!(
                                    "{mark}{title} · {date} UTC · {}",
                                    row.id
                                        .get(row.id.len().saturating_sub(5)..)
                                        .unwrap_or(&row.id)
                                ))
                                .on_click(cx.listener(move |panel, _, _, cx| {
                                    panel.request(Action::History(Some(id.clone())), cx)
                                }))
                        })),
                )
            })
            .child(transcript)
            .child(div().text_xs().text_color(p.fg2).child(self.status.clone()))
            .when_some(self.approval.as_ref(), |el, (preview, _)| {
                let reject = Button::new("tars-reject")
                    .small()
                    .label("Reject")
                    .on_click(cx.listener(|this, _, _, cx| this.decide(false, cx)));
                let allow = Button::new("tars-allow")
                    .small()
                    .primary()
                    .label("Allow once")
                    .on_click(cx.listener(|this, _, _, cx| this.decide(true, cx)));
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_2()
                        .rounded(px(RADIUS_SM))
                        .bg(p.ground)
                        .child(
                            div()
                                .id("tars-preview")
                                .max_h(px(210.))
                                .overflow_y_scrollbar()
                                .text_xs()
                                .child(preview.clone()),
                        )
                        .child(div().flex().gap_2().child(reject).child(allow)),
                )
            })
            .child(Input::new(&self.input))
            .when_some(self.prompts.as_ref(), |col, items| {
                let buttons = items.iter().enumerate().map(|(ix, (trigger, desc))| {
                    let prefix = trigger.clone();
                    Button::new(("insert-prompt", ix))
                        .small()
                        .label(trigger.clone())
                        .tooltip(desc.clone())
                        .on_click(cx.listener(move |this, _, w, cx| {
                            let draft = this.input.read(cx).value();
                            this.input.update(cx, |input, cx| {
                                input.set_value(format!("{prefix} {draft}"), w, cx)
                            });
                            this.prompts = None;
                            cx.notify()
                        }))
                });
                col.child(
                    div()
                        .id("prompt-menu")
                        .max_h(px(120.))
                        .overflow_y_scrollbar()
                        .child(div().flex().flex_wrap().gap_1().children(buttons).when(
                            items.is_empty(),
                            |el| {
                                el.text_xs()
                                    .child("Add a skill or command in Settings → Skills & MCP.")
                            },
                        )),
                )
            })
            .child(actions)
    }
}

fn runtime_summary(state: mera_agent_adapter::acp::RuntimeSnapshot) -> String {
    let loaded = if state.loaded_skills.is_empty() {
        "None".to_owned()
    } else {
        state.loaded_skills.join(", ")
    };
    let mut lines = vec![
        format!(
            "Skills · {} available · Loaded · {loaded}",
            state.available_skills
        ),
        format!("Background tasks · {}", state.background_tasks),
    ];
    if state.mcp.is_empty() {
        lines.push("MCP · No servers".into());
    }
    for server in state.mcp {
        let status = if !server.enabled {
            "disabled"
        } else if server.ready {
            "ready"
        } else {
            "unavailable"
        };
        lines.push(format!(
            "MCP · {} · {status} · {} tools",
            server.id, server.tools
        ));
    }
    if state.truncated {
        lines.push("Only the first 128 entries per list are shown.".into());
    }
    if let Some(c) = state.context {
        let compact = if c.auto_compact { "on" } else { "off" };
        lines.extend([
            format!("Estimated tokens · Auto compact {compact}"),
            format!(
                "Chat {} · Tools {} · Media {}",
                c.conversation, c.tools, c.media
            ),
            format!(
                "System {} · Instructions {} · Environment {}",
                c.system, c.instructions, c.environment
            ),
            format!(
                "Skills and agents {} · Summaries {}",
                c.skills_agents, c.summaries
            ),
        ]);
    }
    lines.join("\n")
}
