mod form;
mod timeline;

use self::form::PendingElicitation;
use self::timeline::TimelineState;
use crate::state::BoardStore;
use crate::theme::{MeraPalette, RADIUS_SM, RADIUS_XS};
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
use mera_agent_adapter::acp::{
    Access, Action, Activity, Conversation, ElicitationResponse, Event, NoticeSeverity, Phase,
    RuntimeSnapshot, SessionControls, TimelineItem,
};
use mera_core::project::WorkspaceFolder;
use std::path::Path;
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
    timeline: TimelineState,
    active: bool,
    sessions: Vec<Conversation>,
    current: Option<String>,
    menu_open: bool,
    picker: bool,
    folder_open: bool,
    prompts: Option<Vec<(String, String)>>,
    mcp: bool,
    snapshot: Option<String>,
    session: Option<SessionControls>,
    scroll: ScrollHandle,
    approval: Option<(String, oneshot::Sender<bool>)>,
    elicitation: Option<PendingElicitation>,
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
                this.timeline.clear();
                this.input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                this.status = "Ready".into();
                this.approval = None;
                if let Some(mut form) = this.elicitation.take() {
                    form.send(ElicitationResponse::Cancel);
                }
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
            timeline: TimelineState::default(),
            active: false,
            sessions: vec![],
            current: None,
            menu_open: false,
            picker: false,
            folder_open: false,
            prompts: None,
            mcp: true,
            snapshot: None,
            session: None,
            scroll: ScrollHandle::new(),
            approval: None,
            elicitation: None,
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
        self.timeline.clear();
        self.current = None;
        self.snapshot = None;
        self.session = None;
        self.sessions.clear();
        self.prompts = None;
        self.picker = false;
        self.folder_open = false;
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
                        "Ready".into()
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
        self.folder_open = false;
        if let Some(prompt) = user {
            self.status = "Working…".into();
            self.timeline.push_user(prompt);
            self.menu_open = false;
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
                                    state.usage = old.usage;
                                }
                                panel.current = Some(state.id.clone());
                                panel.session = Some(state);
                            }
                            Event::Usage(used, size) => {
                                if let Some(state) = &mut panel.session {
                                    state.usage = Some((used, size));
                                }
                            }
                            Event::Notice(severity, message) => {
                                panel.timeline.push_notice(severity, message);
                            }
                            Event::Conversations(sessions, current) => {
                                panel.sessions = sessions;
                                panel.current = current;
                                panel.picker = true;
                                panel.menu_open = true;
                            }
                            Event::History(history) => {
                                panel.sessions = history.sessions;
                                panel.current = history.current;
                                if panel.current.is_none() {
                                    panel.session = None;
                                }
                                panel.timeline.load(history.items);
                                panel.picker = false;
                            }
                            Event::Text(text) => panel.timeline.push_text(text),
                            Event::Thought(text) => panel.timeline.push_thought(text),
                            Event::ToolUpdate(ev) => panel.timeline.push_tool(ev),
                            Event::Approval { preview, decision } => {
                                panel.status = "Approval required".into();
                                panel.approval = Some((preview, decision));
                            }
                            Event::Elicitation { form, decision } => {
                                panel.status = "Input required".into();
                                panel.elicitation = Some(PendingElicitation::new(form, decision));
                            }
                            Event::Finished(result) => {
                                panel.timeline.end_streams();
                                panel.status = result.unwrap_or_else(|e| e).into();
                                panel.running = false;
                                panel.approval = None;
                                if let Some(mut form) = panel.elicitation.take() {
                                    form.send(ElicitationResponse::Cancel);
                                }
                            }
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
        .detach();
    }

    fn decide(&mut self, allow: bool, cx: &mut Context<Self>) {
        if let Some((_, tx)) = self.approval.take() {
            let _ = tx.send(allow);
            self.status = "Working…".into();
            cx.notify();
        }
    }

    fn submit_elicitation(&mut self, cx: &mut Context<Self>) {
        if let Some(mut pending) = self.elicitation.take() {
            if let Some(response) = pending.build_response(cx) {
                pending.send(response);
                self.status = "Working…".into();
            } else {
                self.elicitation = Some(pending);
            }
            cx.notify();
        }
    }

    fn respond_elicitation(&mut self, response: ElicitationResponse, cx: &mut Context<Self>) {
        if let Some(mut pending) = self.elicitation.take() {
            pending.send(response);
            self.status = "Working…".into();
            cx.notify();
        }
    }

    fn render_header(&self, p: &MeraPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let a = &self.activity;
        let (dot_color, phase_label) = match a.phase {
            Phase::Connecting => (p.fg2, "Connecting"),
            Phase::Running => (p.agent, "Running"),
            Phase::Idle => (p.ok, "Idle"),
            Phase::Closing => (p.fg2, "Closing"),
            Phase::Disconnected => (p.fg3, ""),
        };
        let project = self
            .store
            .read(cx)
            .active_project()
            .map(|proj| proj.name.clone())
            .unwrap_or_default();
        let active_pill = if self.running && a.phase == Phase::Running {
            let mut parts = Vec::new();
            if !a.tools.is_empty() {
                parts.push(format!("{} tools", a.tools.len()));
            }
            if let Some(bg) = a.background.filter(|n| *n > 0) {
                parts.push(format!("{bg} bg"));
            }
            (!parts.is_empty()).then(|| parts.join(" · "))
        } else {
            (!phase_label.is_empty()).then(|| phase_label.to_owned())
        };

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .h(px(40.))
            .flex_shrink_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(div().text_xs().text_color(dot_color).child("●"))
                    .child(div().font_semibold().text_color(p.fg).child("TARS"))
                    .child(div().truncate().text_xs().text_color(p.fg3).child(project))
                    .when(!self.mcp, |row| {
                        row.child(
                            div()
                                .px_1p5()
                                .py(px(1.))
                                .rounded(px(RADIUS_XS))
                                .bg(p.ground)
                                .text_xs()
                                .text_color(p.fg2)
                                .child("MCP off"),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .flex_shrink_0()
                    .when_some(active_pill, |row, text| {
                        row.child(
                            div()
                                .px_1p5()
                                .py(px(2.))
                                .rounded(px(RADIUS_XS))
                                .bg(if self.running { p.agent_soft } else { p.ground })
                                .text_xs()
                                .text_color(if self.running { p.agent } else { p.fg2 })
                                .child(text),
                        )
                    })
                    .child(
                        Button::new("tars-menu-toggle")
                            .small()
                            .label(if self.menu_open { "Done" } else { "⋯" })
                            .on_click(cx.listener(|panel, _, _, cx| {
                                panel.menu_open = !panel.menu_open;
                                cx.notify();
                            })),
                    ),
            )
    }

    fn render_menu_drawer(&self, p: &MeraPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let idle = !self.running && !self.loading;
        let session_title = self
            .sessions
            .iter()
            .find(|row| Some(&row.id) == self.current.as_ref())
            .map(|row| row.title.clone())
            .unwrap_or_else(|| "Conversation".into());
        let usage =
            self.session.as_ref().and_then(|s| s.usage).map(|(u, sz)| {
                format!("Context ~{u} / {sz} ({:.0}%)", 100. * u as f64 / sz as f64)
            });

        div()
            .id("tars-menu-drawer")
            .max_h(px(280.))
            .overflow_y_scrollbar()
            .p_2()
            .rounded(px(RADIUS_SM))
            .bg(p.ground)
            .border_1()
            .border_color(p.hair)
            .flex()
            .flex_col()
            .gap_2()
            .text_xs()
            .text_color(p.fg2)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(div().flex_1().min_w_0().truncate().child(session_title))
                    .when(idle && self.selected.is_some(), |row| {
                        row.child(
                            Button::new("tars-history-toggle")
                                .small()
                                .label(if self.picker { "Hide" } else { "History" })
                                .on_click(cx.listener(|panel, _, _, cx| {
                                    panel.picker = !panel.picker;
                                    if panel.picker {
                                        panel.request(Action::List, cx);
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("tars-new")
                                .small()
                                .label("New")
                                .on_click(cx.listener(|panel, _, _, cx| {
                                    panel.request(Action::New, cx);
                                })),
                        )
                    }),
            )
            .when(self.picker, |col| {
                col.child(
                    div()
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
                            let title: String = row.title.chars().take(20).collect();
                            let date = row.updated.get(5..16).unwrap_or("").replace('T', " ");
                            Button::new(("tars-session", idx))
                                .small()
                                .label(format!("{mark}{title} · {date}"))
                                .on_click(cx.listener(move |panel, _, _, cx| {
                                    panel.request(Action::History(Some(id.clone())), cx);
                                }))
                        })),
                )
            })
            .when_some(usage, |col, text| col.child(text))
            .when_some(self.session.as_ref().filter(|_| idle), |col, state| {
                col.children(state.options.iter().map(|option| {
                    let key = option.key;
                    let title = if key == "mode" {
                        "Permissions (within sandbox)"
                    } else {
                        "Reasoning effort"
                    };
                    div().flex().flex_col().gap_1().child(title).child(
                        div().flex().flex_wrap().gap_1().children(
                            option.choices.iter().enumerate().map(|(ix, value)| {
                                let session = state.id.clone();
                                let value = value.clone();
                                Button::new((key, ix))
                                    .small()
                                    .when(value == option.current, |b| b.primary())
                                    .label(value.clone())
                                    .on_click(cx.listener(move |panel, _, _, cx| {
                                        panel.request(
                                            Action::Configure {
                                                session: session.clone(),
                                                key: key.to_owned(),
                                                value: value.clone(),
                                            },
                                            cx,
                                        );
                                    }))
                            }),
                        ),
                    )
                }))
            })
            .when_some(self.snapshot.clone(), |col, text| {
                col.child(
                    div()
                        .p_2()
                        .rounded(px(RADIUS_XS))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.hair)
                        .child(text),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        Button::new("agent-settings")
                            .small()
                            .label("Settings")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(OpenAgentSettings))),
                    )
                    .when(!self.running && self.activity.phase == Phase::Idle, |row| {
                        row.child(
                            Button::new("tars-disconnect")
                                .small()
                                .label("Disconnect")
                                .tooltip("Release the idle TARS process. Next message reconnects.")
                                .on_click(cx.listener(|panel, _, _, cx| {
                                    panel.store.read(cx).bridge().disconnect_agent();
                                })),
                        )
                    }),
            )
    }

    fn render_timeline_item(
        &self,
        index: usize,
        item: &TimelineItem,
        p: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        match item {
            TimelineItem::User { text } => div()
                .flex()
                .justify_end()
                .child(
                    div()
                        .max_w(px(300.))
                        .px_3()
                        .py_2()
                        .rounded(px(RADIUS_SM))
                        .bg(p.ground)
                        .border_1()
                        .border_color(p.hair)
                        .text_sm()
                        .text_color(p.fg)
                        .child(text.clone()),
                )
                .into_any_element(),
            TimelineItem::Assistant { text } => div()
                .text_sm()
                .text_color(p.fg)
                .child(text.clone())
                .into_any_element(),
            TimelineItem::Thought { text } => {
                let open = self.timeline.expanded_thoughts.contains(&index);
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .id(("thought-toggle", index))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(p.fg3)
                            .hover(|s| s.text_color(p.fg2))
                            .child(if open { "▾ Thought" } else { "▸ Thought" })
                            .on_click(cx.listener(move |panel, _, _, cx| {
                                panel.timeline.toggle_thought(index);
                                cx.notify();
                            })),
                    )
                    .when(open, |col| {
                        col.child(
                            div()
                                .p_2()
                                .rounded(px(RADIUS_XS))
                                .bg(p.ground)
                                .text_xs()
                                .text_color(p.fg2)
                                .child(text.clone()),
                        )
                    })
                    .into_any_element()
            }
            TimelineItem::Tool {
                id,
                title,
                status,
                path,
                detail,
                diff,
                ..
            } => {
                let open = self.timeline.expanded_tools.contains(id);
                let has_body = detail.is_some() || diff.is_some();
                let status_text = status.as_deref().unwrap_or("pending");
                let status_color = match status_text {
                    "completed" => p.ok,
                    "failed" => p.err,
                    "in_progress" => p.agent,
                    _ => p.fg3,
                };
                let short_path = path
                    .as_deref()
                    .and_then(|raw| Path::new(raw).file_name())
                    .and_then(|name| name.to_str())
                    .map(str::to_owned);
                let tool_id = id.clone();

                div()
                    .rounded(px(RADIUS_SM))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.hair)
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id(("tool-card", index))
                            .px_2p5()
                            .py_1p5()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .when(has_body, |row| {
                                row.cursor_pointer().hover(|s| s.bg(p.ground)).on_click(
                                    cx.listener(move |panel, _, _, cx| {
                                        panel.timeline.toggle_tool(&tool_id);
                                        cx.notify();
                                    }),
                                )
                            })
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if has_body { p.fg2 } else { p.fg3 })
                                            .child(if !has_body {
                                                "›"
                                            } else if open {
                                                "▾"
                                            } else {
                                                "▸"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .font_medium()
                                            .text_color(p.fg)
                                            .child(title.clone()),
                                    )
                                    .when_some(short_path, |row, name| {
                                        row.child(
                                            div()
                                                .truncate()
                                                .text_xs()
                                                .text_color(p.fg3)
                                                .child(name),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(status_color)
                                    .child(status_text.to_owned()),
                            ),
                    )
                    .when(open && has_body, |card| {
                        card.child(
                            div()
                                .id(("tool-body", index))
                                .max_h(px(220.))
                                .overflow_y_scrollbar()
                                .px_2p5()
                                .py_2()
                                .border_t_1()
                                .border_color(p.hair)
                                .bg(p.ground)
                                .flex()
                                .flex_col()
                                .gap_1()
                                .when_some(diff.clone(), |body, text| {
                                    body.children(text.lines().take(120).map(|line| {
                                        let color = if line.starts_with('+') {
                                            p.ok
                                        } else if line.starts_with('-') {
                                            p.err
                                        } else {
                                            p.fg2
                                        };
                                        div().text_xs().text_color(color).child(line.to_owned())
                                    }))
                                })
                                .when_some(detail.clone(), |body, text| {
                                    body.child(div().text_xs().text_color(p.fg2).child(text))
                                }),
                        )
                    })
                    .into_any_element()
            }
            TimelineItem::Notice { severity, text } => {
                let color = match severity {
                    NoticeSeverity::Info => p.fg3,
                    NoticeSeverity::Warning => p.warn,
                    NoticeSeverity::Error => p.err,
                };
                div()
                    .py_0p5()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .text_xs()
                            .text_color(color)
                            .child(format!("· {text} ·")),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_elicitation(&self, p: &MeraPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(pending) = &self.elicitation else {
            return div().into_any_element();
        };
        let can_submit = pending.build_response(cx).is_some();
        let fields: Vec<_> = pending
            .form
            .fields
            .iter()
            .enumerate()
            .map(|(field_ix, field)| {
                let key = field.key.clone();
                let title = if field.required {
                    format!("{} *", field.title)
                } else {
                    field.title.clone()
                };
                let control = match &field.kind {
                    mera_agent_adapter::acp::ElicitationKind::SingleSelect(options) => {
                        let current = pending.single.get(&field.key).cloned();
                        let buttons: Vec<_> = options
                            .iter()
                            .enumerate()
                            .map(|(ix, opt)| {
                                let field_key = key.clone();
                                let value = opt.clone();
                                let selected = current.as_deref() == Some(opt.as_str());
                                Button::new(("elicit-single", field_ix * 64 + ix))
                                    .small()
                                    .when(selected, |b| b.primary())
                                    .label(opt.clone())
                                    .on_click(cx.listener(move |panel, _, _, cx| {
                                        if let Some(form) = &mut panel.elicitation {
                                            form.set_single(&field_key, value.clone());
                                            cx.notify();
                                        }
                                    }))
                            })
                            .collect();
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .children(buttons)
                            .into_any_element()
                    }
                    mera_agent_adapter::acp::ElicitationKind::MultiSelect {
                        options,
                        max_items,
                        ..
                    } => {
                        let selected_set = pending.multi.get(&field.key);
                        let max = *max_items;
                        let buttons: Vec<_> = options
                            .iter()
                            .enumerate()
                            .map(|(ix, opt)| {
                                let field_key = key.clone();
                                let value = opt.clone();
                                let selected = selected_set.is_some_and(|s| s.contains(opt));
                                Button::new(("elicit-multi", field_ix * 64 + ix))
                                    .small()
                                    .when(selected, |b| b.primary())
                                    .label(opt.clone())
                                    .on_click(cx.listener(move |panel, _, _, cx| {
                                        if let Some(form) = &mut panel.elicitation {
                                            form.toggle_multi(&field_key, value.clone(), max);
                                            cx.notify();
                                        }
                                    }))
                            })
                            .collect();
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .children(buttons)
                            .into_any_element()
                    }
                    mera_agent_adapter::acp::ElicitationKind::Text => {
                        match pending.inputs.get(&key) {
                            Some(input) => Input::new(input).into_any_element(),
                            None => div().into_any_element(),
                        }
                    }
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xs().font_medium().text_color(p.fg).child(title))
                    .when_some(field.description.clone(), |col, desc| {
                        col.child(div().text_xs().text_color(p.fg3).child(desc))
                    })
                    .child(control)
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2p5()
            .rounded(px(RADIUS_SM))
            .bg(p.agent_soft)
            .border_1()
            .border_color(p.agent_line)
            .child(
                div()
                    .text_xs()
                    .font_medium()
                    .text_color(p.fg)
                    .child(pending.form.message.clone()),
            )
            .child(
                div()
                    .id("tars-elicitation-fields")
                    .max_h(px(220.))
                    .overflow_y_scrollbar()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(fields),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_1p5()
                    .child(
                        Button::new("tars-elicit-decline")
                            .small()
                            .label("Decline")
                            .on_click(cx.listener(|panel, _, _, cx| {
                                panel.respond_elicitation(ElicitationResponse::Decline, cx);
                            })),
                    )
                    .child(
                        Button::new("tars-elicit-submit")
                            .small()
                            .primary()
                            .disabled(!can_submit)
                            .label("Submit")
                            .on_click(cx.listener(|panel, _, _, cx| {
                                panel.submit_elicitation(cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_composer(&self, p: &MeraPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let access_label = match self.access {
            Access::Read => "Read",
            Access::Edit => "Edit",
            Access::Commands => "Shell",
        };
        let scope_label = match &self.selected {
            Some(folder) => {
                let name = Path::new(folder.path())
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("folder");
                format!("{name} · {access_label}")
            }
            None => "Add folder".into(),
        };
        let idle = !self.running && !self.loading;

        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .when(self.folder_open && idle, |col| {
                col.child(
                    div()
                        .p_2()
                        .rounded(px(RADIUS_SM))
                        .bg(p.ground)
                        .border_1()
                        .border_color(p.hair)
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .text_xs()
                        .text_color(p.fg2)
                        .when_some(self.selected.as_ref(), |box_el, folder| {
                            box_el.child(div().truncate().child(folder.path().to_owned()))
                        })
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_1()
                                .child(
                                    Button::new("tars-folder-add")
                                        .small()
                                        .label("Add folder")
                                        .on_click(cx.listener(|this, _, _, cx| this.folder(cx))),
                                )
                                .when(self.selected.is_some(), |row| {
                                    row.child(
                                        Button::new("tars-next")
                                            .small()
                                            .label("Next folder")
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.next_folder(cx)),
                                            ),
                                    )
                                    .child(
                                        Button::new("tars-access-read")
                                            .small()
                                            .when(self.access == Access::Read, |b| b.primary())
                                            .label("Read")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.access != Access::Read {
                                                    this.access = Access::Read;
                                                    this.changed_scope(cx);
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("tars-access-edit")
                                            .small()
                                            .when(self.access == Access::Edit, |b| b.primary())
                                            .label("Edit")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.access != Access::Edit {
                                                    this.access = Access::Edit;
                                                    this.changed_scope(cx);
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("tars-access-shell")
                                            .small()
                                            .disabled(!self.mcp)
                                            .when(self.access == Access::Commands, |b| b.primary())
                                            .label("Shell")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.access != Access::Commands {
                                                    this.access = Access::Commands;
                                                    this.changed_scope(cx);
                                                }
                                            })),
                                    )
                                }),
                        ),
                )
            })
            .when_some(self.prompts.as_ref(), |col, items| {
                col.child(
                    div()
                        .id("prompt-menu")
                        .max_h(px(120.))
                        .overflow_y_scrollbar()
                        .p_1p5()
                        .rounded(px(RADIUS_SM))
                        .bg(p.ground)
                        .border_1()
                        .border_color(p.hair)
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_1()
                                .children(items.iter().enumerate().map(|(ix, (trigger, desc))| {
                                    let prefix = trigger.clone();
                                    Button::new(("insert-prompt", ix))
                                        .small()
                                        .label(trigger.clone())
                                        .tooltip(desc.clone())
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            let draft = this.input.read(cx).value();
                                            this.input.update(cx, |input, cx| {
                                                input.set_value(format!("{prefix} {draft}"), w, cx);
                                            });
                                            this.prompts = None;
                                            cx.notify();
                                        }))
                                }))
                                .when(items.is_empty(), |el| {
                                    el.text_xs()
                                        .text_color(p.fg2)
                                        .child("Add a skill or command in Settings → Skills & MCP.")
                                }),
                        ),
                )
            })
            .child(
                div()
                    .p_2()
                    .rounded(px(RADIUS_SM))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.hair)
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(Input::new(&self.input))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        Button::new("tars-scope-toggle")
                                            .small()
                                            .label(scope_label)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.selected.is_none() {
                                                    this.folder(cx);
                                                } else {
                                                    this.folder_open = !this.folder_open;
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id("tars-model-link")
                                            .truncate()
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(p.fg3)
                                            .hover(|s| s.text_color(p.fg))
                                            .child(self.model.clone())
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(OpenAgentSettings);
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .flex_shrink_0()
                                    .when(idle, |row| {
                                        row.child(
                                            Button::new("tars-prompts")
                                                .small()
                                                .label("/")
                                                .tooltip("Insert skill or command")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_prompts(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("tars-send")
                                                .small()
                                                .primary()
                                                .label("Send")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.send(window, cx);
                                                })),
                                        )
                                    })
                                    .when(self.running, |row| {
                                        row.child(
                                            Button::new("tars-cancel")
                                                .small()
                                                .label("Stop")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.store.read(cx).bridge().stop_agent();
                                                    this.approval = None;
                                                    if let Some(mut form) = this.elicitation.take()
                                                    {
                                                        form.send(ElicitationResponse::Cancel);
                                                    }
                                                    this.status = "Stopping…".into();
                                                    cx.notify();
                                                })),
                                        )
                                    }),
                            ),
                    ),
            )
    }
}

impl Render for AgentPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(pending) = &mut self.elicitation {
            pending.ensure_inputs(window, cx);
        }
        let p = MeraPalette::for_theme(cx.theme());
        let empty = self.timeline.items.is_empty();
        let show_status = !matches!(self.status.as_str(), "Ready" | "Working…");
        let mut timeline_elements = Vec::with_capacity(self.timeline.items.len());
        for (ix, item) in self.timeline.items.iter().enumerate() {
            timeline_elements.push(self.render_timeline_item(ix, item, &p, cx));
        }

        div()
            .size_full()
            .flex()
            .flex_col()
            .px_3()
            .pb_3()
            .pt_1p5()
            .gap_2()
            .text_sm()
            .text_color(p.fg)
            .child(self.render_header(&p, cx))
            .when(self.menu_open, |col| {
                col.child(self.render_menu_drawer(&p, cx))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .id("tars-timeline")
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .py_1()
                    .when(empty, |col| {
                        col.justify_center().items_center().child(
                            div()
                                .p_4()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap_2()
                                .child(div().font_semibold().text_color(p.agent).child("TARS"))
                                .child(div().text_xs().text_color(p.fg2).child(
                                    if self.selected.is_none() {
                                        "Authorize a workspace folder to start chatting."
                                    } else {
                                        "Ask TARS to inspect your canvas or organize notes."
                                    },
                                ))
                                .when(self.selected.is_none() && !self.running, |el| {
                                    el.child(
                                        Button::new("tars-empty-folder")
                                            .small()
                                            .primary()
                                            .label("Add folder")
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.folder(cx)),
                                            ),
                                    )
                                }),
                        )
                    })
                    .children(timeline_elements),
            )
            .when_some(self.approval.as_ref(), |el, (preview, _)| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_2p5()
                        .rounded(px(RADIUS_SM))
                        .bg(p.agent_soft)
                        .border_1()
                        .border_color(p.agent_line)
                        .child(
                            div()
                                .id("tars-preview")
                                .max_h(px(210.))
                                .overflow_y_scrollbar()
                                .text_xs()
                                .text_color(p.fg)
                                .child(preview.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_1p5()
                                .child(Button::new("tars-reject").small().label("Reject").on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.decide(false, cx);
                                    }),
                                ))
                                .child(
                                    Button::new("tars-allow")
                                        .small()
                                        .primary()
                                        .label("Allow once")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.decide(true, cx);
                                        })),
                                ),
                        ),
                )
            })
            .child(self.render_elicitation(&p, cx))
            .when(show_status, |el| {
                el.child(div().text_xs().text_color(p.fg2).child(self.status.clone()))
            })
            .child(self.render_composer(&p, cx))
    }
}

fn runtime_summary(state: RuntimeSnapshot) -> String {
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
