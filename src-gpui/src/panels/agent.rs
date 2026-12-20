mod form;
mod store;
mod tasks;
mod timeline;

use self::form::PendingElicitation;
use self::store::ProjectTimeline;
use self::timeline::TimelineState;
use crate::prefs::PersistedAgentSurface;
use crate::state::BoardStore;
use crate::theme::{
    FONT_SIZE_CAPTION, FONT_SIZE_UI, MeraPalette, RADIUS_FULL, RADIUS_SM, RADIUS_XL, RADIUS_XS,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, ImageCacheError, ImageSource,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    div, px,
};
use mera_agent_adapter::acp::{
    Access, Action, Activity, Conversation, ElicitationResponse, Event, MAX_ATTACHMENTS_PER_PROMPT,
    MAX_IMAGE_BYTES, NoticeSeverity, Phase, PromptAttachment, RuntimeSnapshot, SelectionItem,
    SelectionTarget, SessionControls, TimelineItem, encode_image_attachment,
};
use mera_core::board::{BoardItem, BoardItemKind};
use mera_core::model::{BoardItemId, HistoryEntryId};
use mera_core::project::WorkspaceFolder;
use std::path::Path;
use tokio::sync::oneshot;

pub struct OpenAgentSettings;
impl gpui_kit::EventEmitter<OpenAgentSettings> for AgentPanel {}

pub struct AgentSurfaceRequest(pub PersistedAgentSurface);
impl gpui_kit::EventEmitter<AgentSurfaceRequest> for AgentPanel {}

pub struct LocateBoardItems(pub Vec<BoardItemId>);
impl gpui_kit::EventEmitter<LocateBoardItems> for AgentPanel {}

pub struct PinReplyToCanvas(pub String);
impl gpui_kit::EventEmitter<PinReplyToCanvas> for AgentPanel {}

struct PendingApproval {
    id: u64,
    preview: String,
    decision: oneshot::Sender<bool>,
}

#[derive(Default)]
struct ApprovalSlot {
    next_id: u64,
    current: Option<PendingApproval>,
}

impl ApprovalSlot {
    fn offer(&mut self, preview: String, decision: oneshot::Sender<bool>) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        if let Some(old) = self.current.take() {
            let _ = old.decision.send(false);
        }
        let id = self.next_id;
        self.current = Some(PendingApproval {
            id,
            preview,
            decision,
        });
        id
    }

    fn decide(&mut self, id: u64, allow: bool) -> bool {
        if self
            .current
            .as_ref()
            .is_some_and(|pending| pending.id == id)
        {
            if let Some(pending) = self.current.take() {
                let _ = pending.decision.send(allow);
            }
            true
        } else {
            false
        }
    }

    fn cancel(&mut self) -> bool {
        match self.current.take() {
            Some(pending) => {
                let _ = pending.decision.send(false);
                true
            }
            None => false,
        }
    }

    fn clear(&mut self) -> bool {
        self.cancel()
    }

    fn pending(&self) -> Option<&PendingApproval> {
        self.current.as_ref()
    }

    fn is_pending(&self) -> bool {
        self.current.is_some()
    }
}

pub struct AgentPanel {
    jobs: tasks::Drawer,
    activity: Activity,
    model: String,
    model_ready: bool,
    store: Entity<BoardStore>,
    input: Entity<TextareaState>,
    input_focused: bool,
    epoch: u64,
    surface: PersistedAgentSurface,
    minibar_expanded: bool,
    attachments: Vec<PromptAttachment>,
    attach_selection: bool,
    selected: Option<WorkspaceFolder>,
    folders: Vec<WorkspaceFolder>,
    loading: bool,
    access: Access,
    running: bool,
    status: String,
    timeline: TimelineState,
    project_timeline: ProjectTimeline,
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
    approval: ApprovalSlot,
    selection_target: Option<SelectionTarget>,
    turn_cancelled: bool,
    elicitation: Option<PendingElicitation>,
    cancel_agent: Option<tokio::sync::mpsc::Sender<String>>,
    pending_new_session: bool,
    _subs: Vec<Subscription>,
}

impl AgentPanel {
    pub fn new(
        store: Entity<BoardStore>,
        surface: PersistedAgentSurface,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder("Ask anything about this canvas…")
        });
        let epoch = store.read(cx).project_epoch();
        let (app_data, project_id) = {
            let s = store.read(cx);
            (
                s.bridge().app_data_dir().to_owned(),
                s.active_project_id().clone(),
            )
        };
        let project_timeline = store::load_timeline(&app_data, &project_id);
        let mut timeline = TimelineState::default();
        if !project_timeline.active_items.is_empty() {
            timeline.load(project_timeline.active_items.clone());
        }
        let enter =
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter {
                        secondary: true, ..
                    } => {
                        this.send(window, cx);
                    }
                    InputEvent::Focus => {
                        if !this.input_focused {
                            this.input_focused = true;
                            cx.notify();
                        }
                    }
                    InputEvent::Blur => {
                        if this.input_focused {
                            this.input_focused = false;
                            cx.notify();
                        }
                    }
                    InputEvent::Change => {
                        cx.notify();
                    }
                    _ => {}
                },
            );
        let projects = cx.observe_in(&store, window, |this, store, window, cx| {
            let epoch = store.read(cx).project_epoch();
            if epoch != this.epoch {
                this.epoch = epoch;
                store
                    .read(cx)
                    .bridge()
                    .desktop_host()
                    .workspace_arc()
                    .task_service()
                    .revoke_command_scope();
                this.jobs = Default::default();
                this.load_project_timeline(cx);
                this.refresh_jobs(cx);
                this.input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                this.attachments.clear();
                this.attach_selection = false;
                this.status = "Ready".into();
                this.approval.clear();
                this.selection_target = None;
                this.turn_cancelled = false;
                this.cancel_agent = None;
                this.pending_new_session = false;
                if let Some(mut form) = this.elicitation.take() {
                    form.send(ElicitationResponse::Cancel);
                }
                this.running = false;
                this.selected = None;
                this.folders.clear();
                this.current = None;
                this.session = None;
                this.sessions.clear();
                this.snapshot = None;
                this.picker = false;
                this.folder_open = false;
                this.next_folder(false, cx);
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
        let (model, model_ready) = Self::model_status(&store, cx);
        let mut panel = Self {
            jobs: Default::default(),
            activity,
            model,
            model_ready,
            selected: None,
            folders: Vec::new(),
            loading: false,
            access: Access::Read,
            store,
            input,
            input_focused: false,
            epoch,
            surface,
            minibar_expanded: true,
            attachments: Vec::new(),
            attach_selection: false,
            running: false,
            status: "Ready".into(),
            timeline,
            project_timeline,
            active: surface != PersistedAgentSurface::Collapsed,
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
            approval: ApprovalSlot::default(),
            selection_target: None,
            turn_cancelled: false,
            elicitation: None,
            cancel_agent: None,
            pending_new_session: false,
            _subs: vec![enter, projects],
        };
        panel.watch_jobs(cx);
        panel.library_changed(cx);
        panel.next_folder(false, cx);
        panel
    }

    pub fn set_surface(&mut self, surface: PersistedAgentSurface, cx: &mut Context<Self>) {
        if self.surface != surface {
            self.surface = surface;
            self.active = surface != PersistedAgentSurface::Collapsed;
            cx.notify();
        }
    }

    pub fn phase(&self) -> Phase {
        self.activity.phase
    }

    fn load_project_timeline(&mut self, cx: &Context<Self>) {
        let s = self.store.read(cx);
        let app_data = s.bridge().app_data_dir();
        let project = s.active_project_id();
        self.project_timeline = store::load_timeline(app_data, project);
        if self.project_timeline.active_items.is_empty() {
            self.timeline.clear();
        } else {
            self.timeline
                .load(self.project_timeline.active_items.clone());
        }
    }

    fn persist_timeline(&mut self, cx: &Context<Self>) {
        self.project_timeline.active_items = self.timeline.items.clone();
        let s = self.store.read(cx);
        if !store::save_timeline(
            s.bridge().app_data_dir(),
            s.active_project_id(),
            &self.project_timeline,
        ) {
            self.status = "Timeline not saved. Task results remain in Tasks.".into();
        }
    }

    fn scope_label(&self) -> String {
        match &self.selected {
            Some(folder) => {
                let name = Path::new(folder.path())
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("folder");
                let access = match self.access {
                    Access::Read => "Read",
                    Access::Edit => "Edit",
                    Access::Commands => "Shell",
                };
                format!("{name} · {access}")
            }
            None => "Canvas only".into(),
        }
    }

    fn model_status(store: &Entity<BoardStore>, cx: &Context<Self>) -> (String, bool) {
        model_display(
            mera_agent_adapter::acp::Settings::desktop(
                store.read(cx).bridge().app_data_dir().to_owned(),
            )
            .and_then(|s| s.current()),
        )
    }

    pub fn check_connection(
        &self,
        cx: &gpui_kit::App,
    ) -> Result<mera_agent_adapter::acp::Turn, &'static str> {
        let store = self.store.read(cx);
        store.bridge().start_agent(
            store.active_project_id().clone(),
            Action::Inspect,
            None,
            self.selected.clone(),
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
            self.changed_scope(Some("Switched to Read (MCP disabled)".into()), cx);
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
        let (next_model, ready) = Self::model_status(&self.store, cx);
        let notice = (ready && next_model != self.model && !self.timeline.items.is_empty())
            .then(|| format!("Switched model to {next_model}"));
        self.model = next_model;
        self.model_ready = ready;
        self.changed_scope(notice, cx);
    }

    pub fn deactivate(&mut self, cx: &mut Context<Self>) {
        if !self.running {
            self.store.read(cx).bridge().disconnect_agent();
        }
        self.active = false;
    }

    pub fn activate(&mut self, cx: &mut Context<Self>) {
        self.active = true;
        cx.notify();
    }

    fn changed_scope(&mut self, notice: Option<String>, cx: &mut Context<Self>) {
        self.store
            .read(cx)
            .bridge()
            .desktop_host()
            .workspace_arc()
            .task_service()
            .revoke_command_scope();
        if !self.running {
            self.store.read(cx).bridge().disconnect_agent();
        }
        self.current = None;
        self.snapshot = None;
        self.session = None;
        self.sessions.clear();
        self.prompts = None;
        self.picker = false;
        self.folder_open = false;
        if let Some(text) = notice
            && !self.timeline.items.is_empty()
        {
            self.timeline.push_notice(NoticeSeverity::Info, text);
            self.persist_timeline(cx);
        }
        cx.notify();
    }

    fn new_topic(&mut self, cx: &mut Context<Self>) {
        if self.running || self.loading {
            return;
        }
        let previous_session = self.current.take();
        let now: String = jiff::Timestamp::now()
            .to_string()
            .chars()
            .take(16)
            .collect::<String>()
            .replace('T', " ");
        let archived_title = self
            .project_timeline
            .archive_current(previous_session.clone(), now);
        self.timeline.clear();
        self.persist_timeline(cx);
        self.session = None;
        self.snapshot = None;
        self.sessions.clear();
        self.picker = false;
        self.menu_open = false;
        self.store.read(cx).bridge().disconnect_agent();
        if self.selected.is_some() || self.mcp {
            if let (Some(session), Some(title)) = (previous_session, archived_title) {
                self.pending_new_session = true;
                self.request(
                    Action::Rename {
                        session,
                        title: format!("[Archived] {title}"),
                    },
                    cx,
                );
            } else {
                self.pending_new_session = false;
                self.request(Action::New, cx);
            }
        } else {
            self.pending_new_session = false;
            self.status = "Started new topic".into();
            cx.notify();
        }
    }

    fn next_folder(&mut self, announce: bool, cx: &mut Context<Self>) {
        let epoch = self.epoch;
        let store = self.store.read(cx);
        let bridge = store.bridge().clone();
        let project = store.active_project_id().clone();
        self.loading = true;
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
                panel.folders = Vec::new();
                panel.status = match result {
                    Ok(Ok(folders)) if !folders.is_empty() => {
                        panel.folders = folders.clone();
                        let next = folders
                            .iter()
                            .position(|f| Some(f) == previous.as_ref())
                            .map_or(0, |i| (i + 1) % folders.len());
                        panel.selected = Some(folders[next].clone());
                        panel.access = Access::Read;
                        "Ready".into()
                    }
                    Ok(Ok(_)) => {
                        panel.access = Access::Read;
                        "Ready".into()
                    }
                    _ => "Could not load folders".into(),
                };
                let notice = (announce && panel.selected != previous)
                    .then(|| format!("Switched to {}", panel.scope_label()));
                panel.changed_scope(notice, cx);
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
                        if !panel.folders.contains(&folder) {
                            panel.folders.push(folder.clone());
                        }
                        panel.selected = Some(folder);
                        panel.access = Access::Read;
                        let notice = format!("Switched to {}", panel.scope_label());
                        panel.changed_scope(Some(notice), cx);
                        return;
                    }
                    _ => "Folder unavailable or already authorized".into(),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn build_selection_target(&self, cx: &Context<Self>) -> Option<SelectionTarget> {
        let store = self.store.read(cx);
        build_selection_target(
            store.active_project_id().as_str(),
            store.version(),
            &store.selected_items(),
        )
    }

    fn attach_files(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach images or files to prompt".into()),
        });
        let epoch = self.epoch;
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            _ = this.update(cx, |panel, cx| {
                if panel.epoch != epoch {
                    return;
                }
                for path in paths {
                    if panel.attachments.len() >= MAX_ATTACHMENTS_PER_PROMPT {
                        panel.status = "Too many attachments (maximum 16)".into();
                        break;
                    }
                    let name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("file")
                        .to_owned();
                    let ext = path
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_ascii_lowercase())
                        .unwrap_or_default();
                    let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp");
                    if is_image {
                        match std::fs::metadata(&path) {
                            Ok(meta) if meta.len() <= MAX_IMAGE_BYTES as u64 => {
                                match std::fs::read(&path)
                                    .map_err(|_| "Could not read image file")
                                    .and_then(|bytes| encode_image_attachment(name, &bytes))
                                {
                                    Ok(att) => panel.attachments.push(att),
                                    Err(err) => panel.status = err.into(),
                                }
                            }
                            Ok(_) => panel.status = "Image exceeds 5 MiB limit".into(),
                            Err(_) => panel.status = "Could not access image file".into(),
                        }
                    } else {
                        let uri = path_to_file_uri(&path);
                        let mime_type = match ext.as_str() {
                            "md" | "markdown" => Some("text/markdown".into()),
                            "txt" | "log" => Some("text/plain".into()),
                            "json" => Some("application/json".into()),
                            "rs" | "ts" | "tsx" | "js" | "py" | "toml" => Some("text/plain".into()),
                            _ => None,
                        };
                        panel.attachments.push(PromptAttachment::ResourceLink {
                            uri,
                            name,
                            mime_type,
                            description: None,
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = self.input.read(cx).value().to_string();
        let mut attachments = self.attachments.clone();
        let target = if self.attach_selection {
            self.build_selection_target(cx)
        } else {
            None
        };
        let (frozen_target, selection_attachment) =
            match freeze_selection_attachment(self.attach_selection, target) {
                Ok(frozen) => frozen,
                Err(message) => {
                    self.status = message.into();
                    cx.notify();
                    return;
                }
            };
        if let Some(selection) = selection_attachment {
            attachments.push(selection);
        }
        if self.running || self.loading || (prompt.trim().is_empty() && attachments.is_empty()) {
            return;
        }
        let action = if attachments.is_empty() {
            Action::Prompt(prompt)
        } else {
            Action::PromptWithAttachments {
                text: prompt,
                attachments,
            }
        };
        if self.surface == PersistedAgentSurface::Collapsed {
            cx.emit(AgentSurfaceRequest(PersistedAgentSurface::Dock));
        }
        self.request_with_selection(action, frozen_target, cx);
        if self.running {
            self.input.update(cx, |i, cx| i.set_value("", window, cx));
            self.attachments.clear();
            self.attach_selection = false;
        }
    }

    fn request(&mut self, action: Action, cx: &mut Context<Self>) {
        self.request_with_selection(action, None, cx);
    }

    fn request_with_selection(
        &mut self,
        action: Action,
        selection_target: Option<SelectionTarget>,
        cx: &mut Context<Self>,
    ) {
        if self.running || self.loading {
            return;
        }
        self.selection_target = None;
        self.turn_cancelled = false;
        let configuring = matches!(action, Action::Configure { .. });
        let background_rename = matches!(action, Action::Rename { .. });
        let deleting = matches!(action, Action::Delete { .. });
        let user = match &action {
            Action::Prompt(text) => Some(text.clone()),
            Action::PromptWithAttachments { text, attachments } => {
                let labels: Vec<&str> = attachments.iter().map(PromptAttachment::label).collect();
                if text.trim().is_empty() {
                    Some(format!("[Attached: {}]", labels.join(", ")))
                } else {
                    Some(format!("{text}\n[Attached: {}]", labels.join(", ")))
                }
            }
            _ => None,
        };
        let store = self.store.read(cx);
        let bridge = store.bridge().clone();
        let project = store.active_project_id().clone();
        let topic = self.project_timeline.topic_id();
        let mut turn = match bridge.start_agent(
            project,
            action,
            Some(topic),
            self.selected.clone(),
            self.access,
        ) {
            Ok(s) => s,
            Err(e) => {
                self.status = e.into();
                cx.notify();
                return;
            }
        };
        let epoch = self.epoch;
        self.cancel_agent = turn.agent_cancel_sender();
        self.scroll.scroll_to_bottom();
        self.running = true;
        self.selection_target = selection_target;
        self.prompts = None;
        if !deleting {
            self.picker = false;
        }
        self.folder_open = false;
        if let Some(prompt) = user {
            self.status = "Working…".into();
            self.timeline.push_user(prompt);
            self.persist_timeline(cx);
            self.menu_open = false;
        } else if configuring {
            self.status = "Saving session settings…".into();
        } else if background_rename {
            self.status = "Archiving previous topic…".into();
        } else if deleting {
            self.status = "Deleting archived session…".into();
        } else {
            self.status = "Loading archive…".into();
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
                                if !background_rename {
                                    panel.current = current;
                                    panel.picker = true;
                                    panel.menu_open = true;
                                }
                            }
                            Event::History(history) => {
                                panel.sessions = history.sessions;
                                panel.current = history.current;
                                if panel.current.is_none() {
                                    panel.session = None;
                                }
                                if !panel.timeline.items.is_empty() {
                                    panel
                                        .project_timeline
                                        .archive_current(None, jiff::Timestamp::now().to_string());
                                }
                                panel.timeline.load(history.items);
                                panel.persist_timeline(cx);
                                panel.picker = false;
                            }
                            Event::Text(text) => panel.timeline.push_text(text),
                            Event::Thought(text) => panel.timeline.push_thought(text),
                            Event::ToolUpdate(ev) => panel.timeline.push_tool(ev),
                            Event::Delegation(ev) => panel.timeline.push_delegation(ev),
                            Event::Approval { preview, decision } => {
                                if panel.turn_cancelled || !panel.running {
                                    let _ = decision.send(false);
                                } else {
                                    panel.approval.offer(preview, decision);
                                    panel.status = "Approval required".into();
                                    if panel.surface == PersistedAgentSurface::Collapsed {
                                        cx.emit(AgentSurfaceRequest(PersistedAgentSurface::Dock));
                                    }
                                }
                            }
                            Event::Elicitation { form, decision } => {
                                if panel.turn_cancelled || !panel.running {
                                    let _ = decision.send(ElicitationResponse::Cancel);
                                } else {
                                    if let Some(mut old) = panel.elicitation.take() {
                                        old.send(ElicitationResponse::Cancel);
                                    }
                                    panel.status = "Input required".into();
                                    panel.elicitation =
                                        Some(PendingElicitation::new(form, decision));
                                    if panel.surface == PersistedAgentSurface::Collapsed {
                                        cx.emit(AgentSurfaceRequest(PersistedAgentSurface::Dock));
                                    }
                                }
                            }
                            Event::Finished(result) => {
                                panel.refresh_open_jobs(cx);
                                panel.timeline.end_streams();
                                match &result {
                                    Ok("Cancelled") => {
                                        panel.timeline.settle_active_delegations("cancelled");
                                    }
                                    Err(_) => {
                                        panel.timeline.settle_active_delegations("interrupted");
                                    }
                                    _ => {}
                                }
                                panel.persist_timeline(cx);
                                panel.status = result.unwrap_or_else(|e| e).into();
                                panel.running = false;
                                panel.cancel_agent = None;
                                panel.approval.clear();
                                panel.selection_target = None;
                                panel.turn_cancelled = false;
                                if let Some(mut form) = panel.elicitation.take() {
                                    form.send(ElicitationResponse::Cancel);
                                }
                                if background_rename && panel.pending_new_session {
                                    panel.pending_new_session = false;
                                    panel.request(Action::New, cx);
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

    fn decide(&mut self, approval: u64, allow: bool, cx: &mut Context<Self>) {
        if self.approval.decide(approval, allow) {
            self.status = "Working…".into();
            cx.notify();
        }
    }

    fn cancel_turn(&mut self, cx: &mut Context<Self>) {
        self.store.read(cx).bridge().stop_agent();
        self.turn_cancelled = true;
        self.approval.cancel();
        self.selection_target = None;
        if let Some(mut form) = self.elicitation.take() {
            form.send(ElicitationResponse::Cancel);
        }
        self.status = "Stopping…".into();
        cx.notify();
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

    fn render_brand_mark(p: &MeraPalette) -> impl IntoElement {
        const SIZE: f32 = 34.0;
        const CENTER: f32 = SIZE * 0.5;
        let mut mark = div().relative().w(px(SIZE)).h(px(SIZE)).flex_shrink_0();
        for i in 0..12 {
            let angle = (i as f32) * std::f32::consts::TAU / 12.0;
            let r = 13.0;
            let d = if i % 2 == 0 { 3.0 } else { 2.5 };
            let x = CENTER + angle.cos() * r - d * 0.5;
            let y = CENTER + angle.sin() * r - d * 0.5;
            mark = mark.child(
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(d))
                    .h(px(d))
                    .rounded(px(RADIUS_FULL))
                    .bg(p.fg2.opacity(0.35 + 0.55 * (i as f32 / 12.0))),
            );
        }
        for i in 0..8 {
            let angle = (i as f32) * std::f32::consts::TAU / 8.0 + 0.25;
            let r = 7.5;
            let d = 2.0;
            let x = CENTER + angle.cos() * r - d * 0.5;
            let y = CENTER + angle.sin() * r - d * 0.5;
            mark = mark.child(
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(d))
                    .h(px(d))
                    .rounded(px(RADIUS_FULL))
                    .bg(p.fg3.opacity(0.55)),
            );
        }
        mark
    }

    fn render_header(&self, p: &MeraPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let a = &self.activity;
        let (dot_color, phase_label) = match a.phase {
            Phase::Connecting => (p.fg2, "Connecting"),
            Phase::Running => (p.agent, "Running"),
            Phase::Idle => (p.ok, ""),
            Phase::Closing => (p.fg2, "Closing"),
            Phase::Disconnected => (p.fg3, ""),
        };
        let active_pill = if self.running && a.phase == Phase::Running {
            let mut parts = Vec::new();
            if !a.tools.is_empty() {
                let n = a.tools.len();
                parts.push(if n == 1 {
                    "1 tool".into()
                } else {
                    format!("{n} tools")
                });
            }
            if let Some(bg) = a.background.filter(|n| *n > 0) {
                parts.push(format!("{bg} bg"));
            }
            (!parts.is_empty()).then(|| parts.join(" · "))
        } else {
            (!phase_label.is_empty()).then(|| phase_label.to_owned())
        };

        let icon_btn = |id: &'static str,
                        icon: IconName,
                        tooltip: &'static str,
                        active: bool,
                        on_click: fn(&mut Self, &mut Context<Self>)| {
            Button::new(id)
                .xsmall()
                .ghost()
                .icon(Icon::new(icon).size(px(14.)))
                .tooltip(tooltip)
                .when(active, |b| b.text_color(p.fg))
                .on_click(cx.listener(move |panel, _, _, cx| on_click(panel, cx)))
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
                    .gap_1p5()
                    .min_w_0()
                    .child(
                        div()
                            .w(px(6.))
                            .h(px(6.))
                            .flex_shrink_0()
                            .rounded(px(RADIUS_FULL))
                            .bg(dot_color),
                    )
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_UI))
                            .font_semibold()
                            .text_color(p.fg)
                            .child("TARS"),
                    )
                    .child(icon_btn(
                        "tars-menu-toggle",
                        IconName::Ellipsis,
                        "Session, model & tools",
                        self.menu_open,
                        |panel, cx| {
                            panel.jobs.open = false;
                            panel.menu_open = !panel.menu_open;
                            cx.notify();
                        },
                    ))
                    .when(!self.mcp, |row| {
                        row.child(
                            div()
                                .px_1p5()
                                .py(px(1.))
                                .rounded(px(RADIUS_XS))
                                .bg(p.ground)
                                .text_size(px(FONT_SIZE_CAPTION))
                                .text_color(p.fg3)
                                .child("MCP off"),
                        )
                    })
                    .when_some(active_pill, |row, text| {
                        row.child(
                            div()
                                .px_1p5()
                                .py(px(2.))
                                .rounded(px(RADIUS_FULL))
                                .bg(if self.running { p.agent_soft } else { p.ground })
                                .text_size(px(FONT_SIZE_CAPTION))
                                .text_color(if self.running { p.agent } else { p.fg2 })
                                .child(text),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .flex_shrink_0()
                    .child(icon_btn(
                        "project-tasks",
                        IconName::ListTodo,
                        if self.jobs.open {
                            "Hide tasks"
                        } else {
                            "Tasks"
                        },
                        self.jobs.open,
                        |panel, cx| panel.toggle_jobs(cx),
                    ))
                    .child(icon_btn(
                        "tars-card-toggle",
                        IconName::PictureInPicture2,
                        if self.surface == PersistedAgentSurface::Card {
                            "Dock on right"
                        } else {
                            "Float as canvas card"
                        },
                        self.surface == PersistedAgentSurface::Card,
                        |panel, cx| {
                            let next = if panel.surface == PersistedAgentSurface::Card {
                                PersistedAgentSurface::Dock
                            } else {
                                PersistedAgentSurface::Card
                            };
                            cx.emit(AgentSurfaceRequest(next));
                        },
                    ))
                    .child(icon_btn(
                        "tars-surface-toggle",
                        if self.surface == PersistedAgentSurface::Focus {
                            IconName::Minimize2
                        } else {
                            IconName::Maximize2
                        },
                        if self.surface == PersistedAgentSurface::Focus {
                            "Dock on right"
                        } else {
                            "Focus mode"
                        },
                        self.surface == PersistedAgentSurface::Focus,
                        |panel, cx| {
                            let next = if panel.surface == PersistedAgentSurface::Focus {
                                PersistedAgentSurface::Dock
                            } else {
                                PersistedAgentSurface::Focus
                            };
                            cx.emit(AgentSurfaceRequest(next));
                        },
                    ))
                    .child(icon_btn(
                        "tars-collapse",
                        IconName::ChevronsRight,
                        "Hide TARS panel",
                        false,
                        |_, cx| {
                            cx.emit(AgentSurfaceRequest(PersistedAgentSurface::Collapsed));
                        },
                    )),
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
                    .when(idle, |row| {
                        row.child(
                            Button::new("tars-history-toggle")
                                .small()
                                .label(if self.picker { "Hide" } else { "Archive" })
                                .on_click(cx.listener(|panel, _, _, cx| {
                                    panel.picker = !panel.picker;
                                    if panel.picker && (panel.selected.is_some() || panel.mcp) {
                                        panel.request(Action::List, cx);
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("tars-new")
                                .small()
                                .label("New topic")
                                .tooltip("Archive current timeline and start a fresh context")
                                .on_click(cx.listener(|panel, _, _, cx| {
                                    panel.new_topic(cx);
                                })),
                        )
                    }),
            )
            .when(self.picker, |col| {
                let local_topics = self.project_timeline.archived.clone();
                col.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .when(!local_topics.is_empty(), |list| {
                            list.child(div().text_xs().text_color(p.fg3).child("Archived topics"))
                                .children(local_topics.into_iter().enumerate().map(
                                    |(idx, topic)| {
                                        let restore_id = topic.id.clone();
                                        let remove_id = topic.id.clone();
                                        let label: String = topic.title.chars().take(24).collect();
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Button::new(("tars-topic-restore", idx))
                                                    .small()
                                                    .label(format!(
                                                        "{label} · {}",
                                                        topic.archived_at
                                                    ))
                                                    .on_click(cx.listener(
                                                        move |panel, _, _, cx| {
                                                            if let Some(restored) = panel
                                                                .project_timeline
                                                                .restore_archived(&restore_id)
                                                            {
                                                                panel.timeline.load(restored.items);
                                                                panel.current = restored.session_id;
                                                                panel.persist_timeline(cx);
                                                                panel.picker = false;
                                                                panel.menu_open = false;
                                                                panel.status =
                                                                    "Restored topic".into();
                                                                cx.notify();
                                                            }
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new(("tars-topic-delete", idx))
                                                    .small()
                                                    .label("×")
                                                    .tooltip("Remove local archive entry")
                                                    .on_click(cx.listener(
                                                        move |panel, _, _, cx| {
                                                            panel
                                                                .project_timeline
                                                                .remove_archived(&remove_id);
                                                            panel.persist_timeline(cx);
                                                            cx.notify();
                                                        },
                                                    )),
                                            )
                                    },
                                ))
                        })
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.fg3)
                                .child("Saved TARS sessions"),
                        )
                        .when(self.sessions.is_empty(), |list| {
                            list.child("No saved sessions in current scope")
                        })
                        .children(self.sessions.iter().enumerate().map(|(idx, row)| {
                            let id = row.id.clone();
                            let delete_id = row.id.clone();
                            let mark = if Some(&id) == self.current.as_ref() {
                                "✓ "
                            } else {
                                ""
                            };
                            let title: String = row.title.chars().take(20).collect();
                            let date = row.updated.get(5..16).unwrap_or("").replace('T', " ");
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    Button::new(("tars-session", idx))
                                        .small()
                                        .label(format!("{mark}{title} · {date}"))
                                        .on_click(cx.listener(move |panel, _, _, cx| {
                                            panel.request(Action::History(Some(id.clone())), cx);
                                        })),
                                )
                                .when(idle, |el| {
                                    el.child(
                                        Button::new(("tars-session-delete", idx))
                                            .small()
                                            .label("Del")
                                            .tooltip("Delete saved TARS session")
                                            .on_click(cx.listener(move |panel, _, _, cx| {
                                                panel.request(
                                                    Action::Delete {
                                                        session: delete_id.clone(),
                                                    },
                                                    cx,
                                                );
                                            })),
                                    )
                                })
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
            TimelineItem::Assistant { text } => {
                let pin_text = text.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w_full()
                    .min_w_0()
                    .child(
                        TextView::markdown(("assistant-md", index), text.clone())
                            .selectable(true)
                            .text_sm()
                            .text_color(p.fg)
                            .image_source(|_| blocked_markdown_image())
                            .on_link_click(|url, _, _, cx| {
                                if is_safe_external_url(url.as_ref()) {
                                    cx.open_url(url.as_ref());
                                }
                            }),
                    )
                    .child(
                        div().flex().justify_start().child(
                            Button::new(("pin-reply", index))
                                .small()
                                .label("Pin to canvas")
                                .tooltip("Create a board note from this reply")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(PinReplyToCanvas(pin_text.clone()));
                                })),
                        ),
                    )
                    .into_any_element()
            }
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
                let undo_tool_id = id.clone();
                let was_undone = self.timeline.undone_tools.contains(id);
                let links = timeline::extract_tool_links(detail.as_deref());
                let matched_ids: Vec<BoardItemId> = {
                    let store = self.store.read(cx);
                    links
                        .item_ids
                        .iter()
                        .filter_map(|raw| {
                            store
                                .items()
                                .iter()
                                .find(|item| item.id().as_str() == raw)
                                .map(|item| item.id().clone())
                        })
                        .collect()
                };
                let can_undo = !was_undone
                    && status_text == "completed"
                    && (links.history_entry_id.is_some() || !matched_ids.is_empty())
                    && self.store.read(cx).can_undo();
                let undo_entry = links
                    .history_entry_id
                    .as_deref()
                    .and_then(|raw| HistoryEntryId::try_new(raw).ok());
                let locate_ids = matched_ids.clone();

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
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .flex_shrink_0()
                                    .when(!locate_ids.is_empty(), |row| {
                                        row.child(
                                            Button::new(("tool-locate", index))
                                                .small()
                                                .label("Locate")
                                                .tooltip("Select and focus affected canvas items")
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.emit(LocateBoardItems(locate_ids.clone()));
                                                    cx.stop_propagation();
                                                })),
                                        )
                                    })
                                    .when(was_undone, |row| {
                                        row.child(div().text_xs().text_color(p.fg3).child("Undone"))
                                    })
                                    .when(can_undo, |row| {
                                        row.child(
                                            Button::new(("tool-undo", index))
                                                .small()
                                                .label("Undo")
                                                .tooltip("Undo this board change")
                                                .on_click(cx.listener(move |panel, _, _, cx| {
                                                    let expected = undo_entry.clone();
                                                    let undone_id = undo_tool_id.clone();
                                                    let bridge = std::sync::Arc::clone(
                                                        panel.store.read(cx).bridge(),
                                                    );
                                                    cx.spawn(async move |this, cx| {
                                                        let result = cx
                                                            .background_executor()
                                                            .spawn(async move {
                                                                bridge.undo_entry(expected)
                                                            })
                                                            .await;
                                                        let _ = this.update(cx, |panel, cx| {
                                                            match result {
                                                                Ok(true) => {
                                                                    panel
                                                                        .timeline
                                                                        .undone_tools
                                                                        .insert(undone_id);
                                                                    panel.persist_timeline(cx);
                                                                }
                                                                Ok(false) => {}
                                                                Err(err) => {
                                                                    panel.status = err.to_string();
                                                                }
                                                            }
                                                            cx.notify();
                                                        });
                                                    })
                                                    .detach();
                                                    cx.stop_propagation();
                                                })),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(status_color)
                                            .child(status_text.to_owned()),
                                    ),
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
            TimelineItem::TaskCompletion { id, summary } => {
                let draft = format!("Continue from Mera task {id}. Result: {summary}");
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .bg(p.ground)
                    .rounded(px(RADIUS_SM))
                    .child(div().text_xs().text_color(p.fg).child(summary.clone()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_xs().text_color(p.fg3).child(id.clone()))
                            .child(
                                Button::new(("task-follow-up", index))
                                    .small()
                                    .label("Use result")
                                    .tooltip("Add this result to your draft without sending it")
                                    .on_click(cx.listener(move |panel, _, window, cx| {
                                        panel.input.update(cx, |input, cx| {
                                            let previous = input.value();
                                            let text = if previous.is_empty() {
                                                draft.clone()
                                            } else {
                                                format!("{previous} — {draft}")
                                            };
                                            input.set_value(text, window, cx);
                                        });
                                    })),
                            ),
                    )
                    .into_any_element()
            }
            TimelineItem::Delegation {
                name,
                preset,
                operation_id,
                status,
                summary,
                ..
            } => {
                let active = matches!(status.as_str(), "registered" | "creating" | "running");
                let status_color = match status.as_str() {
                    "completed" => p.ok,
                    "failed" | "faulted" | "deadline" | "interrupted" => p.err,
                    "cancelled" => p.fg3,
                    _ => p.agent,
                };
                let cancel_op = operation_id.clone();
                let can_cancel =
                    active && self.running && cancel_op.is_some() && self.cancel_agent.is_some();
                let label = match preset.as_deref() {
                    Some(preset) if preset != name => format!("Sub-agent · {name} ({preset})"),
                    _ => format!("Sub-agent · {name}"),
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_2p5()
                    .py_1p5()
                    .rounded(px(RADIUS_SM))
                    .bg(p.surface)
                    .border_1()
                    .border_color(if active { p.agent_line } else { p.hair })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .min_w_0()
                                    .child(div().text_xs().text_color(status_color).child("●"))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .font_medium()
                                            .text_color(p.fg)
                                            .child(label),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .flex_shrink_0()
                                    .when(can_cancel, |row| {
                                        let op = cancel_op.clone().unwrap_or_default();
                                        row.child(
                                            Button::new(("delegation-cancel", index))
                                                .small()
                                                .label("Cancel")
                                                .tooltip("Cancel this child agent operation")
                                                .on_click(cx.listener(move |panel, _, _, cx| {
                                                    if let Some(tx) = &panel.cancel_agent {
                                                        let _ = tx.try_send(op.clone());
                                                        panel.status =
                                                            "Cancelling sub-agent…".into();
                                                        cx.notify();
                                                    }
                                                })),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(status_color)
                                            .child(status.clone()),
                                    ),
                            ),
                    )
                    .when_some(summary.clone(), |card, text| {
                        card.child(div().text_xs().text_color(p.fg2).child(text))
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
                                    .on_click(cx.listener(move |panel, _, window, cx| {
                                        if let Some(form) = &mut panel.elicitation {
                                            form.set_single(&field_key, value.clone(), window, cx);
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
        let scope_label = self.scope_label();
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
                        .child(div().truncate().child(match self.selected.as_ref() {
                            Some(folder) => folder.path().to_owned(),
                            None => "Canvas only · Workspace file tools disabled".into(),
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_1()
                                .child(
                                    Button::new("tars-scope-canvas")
                                        .small()
                                        .when(self.selected.is_none(), |b| b.primary())
                                        .label("Canvas only")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if this.selected.is_some() {
                                                this.selected = None;
                                                this.access = Access::Read;
                                                this.changed_scope(
                                                    Some("Switched to Canvas only".into()),
                                                    cx,
                                                );
                                            }
                                        })),
                                )
                                .child(
                                    Button::new("tars-folder-add")
                                        .small()
                                        .label("Add folder")
                                        .on_click(cx.listener(|this, _, _, cx| this.folder(cx))),
                                )
                                .when(!self.folders.is_empty(), |row| {
                                    row.child(
                                        Button::new("tars-next")
                                            .small()
                                            .label(if self.selected.is_none() {
                                                "Use folder"
                                            } else {
                                                "Next folder"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.next_folder(true, cx)
                                            })),
                                    )
                                })
                                .when(self.selected.is_some(), |row| {
                                    row.child(
                                        Button::new("tars-access-read")
                                            .small()
                                            .when(self.access == Access::Read, |b| b.primary())
                                            .label("Read")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.access != Access::Read {
                                                    this.access = Access::Read;
                                                    let notice = format!(
                                                        "Switched to {}",
                                                        this.scope_label()
                                                    );
                                                    this.changed_scope(Some(notice), cx);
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
                                                    let notice = format!(
                                                        "Switched to {}",
                                                        this.scope_label()
                                                    );
                                                    this.changed_scope(Some(notice), cx);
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
                                                    let notice = format!(
                                                        "Switched to {}",
                                                        this.scope_label()
                                                    );
                                                    this.changed_scope(Some(notice), cx);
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
            .child({
                let selection_count = self.store.read(cx).selection_count();
                let has_folder = self.selected.is_some();
                let has_pills = selection_count > 0 || !self.attachments.is_empty() || has_folder;
                let has_content = !self.input.read(cx).value().trim().is_empty()
                    || !self.attachments.is_empty()
                    || (self.attach_selection && selection_count > 0);
                let model_unconfigured = !self.model_ready;

                let att_chips: Vec<_> = self
                    .attachments
                    .iter()
                    .enumerate()
                    .map(|(ix, att)| {
                        let icon = match att {
                            PromptAttachment::Image { .. } => IconName::FileImage,
                            PromptAttachment::ResourceLink { .. }
                            | PromptAttachment::TextResource { .. } => IconName::FileText,
                        };
                        let label: String = att.label().chars().take(22).collect();
                        div()
                            .id(("remove-att", ix))
                            .h(px(26.))
                            .px_2p5()
                            .rounded(px(RADIUS_FULL))
                            .border_1()
                            .border_color(p.hair)
                            .bg(p.ground)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_size(px(FONT_SIZE_CAPTION))
                            .text_color(p.fg2)
                            .child(Icon::new(icon).size(px(12.)).text_color(p.fg3))
                            .child(div().max_w(px(150.)).truncate().child(label))
                            .child(Icon::new(IconName::X).size(px(11.)).text_color(p.fg3))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if ix < this.attachments.len() {
                                    this.attachments.remove(ix);
                                    cx.notify();
                                }
                            }))
                    })
                    .collect();

                div()
                    .px_3p5()
                    .pt_2p5()
                    .pb_2p5()
                    .rounded(px(RADIUS_XL))
                    .bg(p.surface)
                    .border_1()
                    .border_color(if self.input_focused {
                        p.accent_line
                    } else {
                        p.hair_strong
                    })
                    .shadow_xs()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(has_pills, |col| {
                        col.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_1p5()
                                .when(selection_count > 0, |row| {
                                    let attached = self.attach_selection;
                                    row.child(
                                        div()
                                            .id("tars-selection-chip")
                                            .h(px(26.))
                                            .px_2p5()
                                            .rounded(px(RADIUS_FULL))
                                            .border_1()
                                            .border_color(if attached {
                                                p.accent_line
                                            } else {
                                                p.hair
                                            })
                                            .bg(if attached { p.accent_tint } else { p.ground })
                                            .cursor_pointer()
                                            .hover(|s| {
                                                if attached {
                                                    s.bg(p.accent_tint)
                                                } else {
                                                    s.bg(p.hover)
                                                }
                                            })
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .text_size(px(FONT_SIZE_CAPTION))
                                            .text_color(if attached { p.accent } else { p.fg2 })
                                            .when(attached, |el| el.font_medium())
                                            .child(Icon::new(IconName::LayoutGrid).size(px(12.)))
                                            .child(format!("Selection ({selection_count})"))
                                            .when(attached, |el| {
                                                el.child(
                                                    Icon::new(IconName::X)
                                                        .size(px(11.))
                                                        .text_color(p.accent),
                                                )
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.attach_selection = !this.attach_selection;
                                                cx.notify();
                                            })),
                                    )
                                })
                                .when(has_folder, |row| {
                                    row.child(
                                        div()
                                            .id("tars-scope-chip")
                                            .h(px(26.))
                                            .px_2p5()
                                            .rounded(px(RADIUS_FULL))
                                            .border_1()
                                            .border_color(p.hair)
                                            .bg(p.ground)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(p.hover))
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .text_size(px(FONT_SIZE_CAPTION))
                                            .text_color(p.fg2)
                                            .child(
                                                Icon::new(IconName::FolderOpen)
                                                    .size(px(12.))
                                                    .text_color(p.fg3),
                                            )
                                            .child(
                                                div()
                                                    .max_w(px(160.))
                                                    .truncate()
                                                    .child(scope_label.clone()),
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.folder_open = !this.folder_open;
                                                cx.notify();
                                            })),
                                    )
                                })
                                .children(att_chips),
                        )
                    })
                    .child(Textarea::new(&self.input).appearance(false).h(px(56.)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .flex_1()
                                    .when(idle, |row| {
                                        row.child(
                                            Button::new("tars-attach-file")
                                                .xsmall()
                                                .ghost()
                                                .icon(Icon::new(IconName::Plus).size(px(15.)))
                                                .tooltip("Attach image or file")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.attach_files(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("tars-scope-toggle")
                                                .xsmall()
                                                .ghost()
                                                .icon(
                                                    Icon::new(if has_folder {
                                                        IconName::FolderOpen
                                                    } else {
                                                        IconName::Folder
                                                    })
                                                    .size(px(14.)),
                                                )
                                                .tooltip(if has_folder {
                                                    "Change workspace folder or access"
                                                } else {
                                                    "Add workspace folder (optional)"
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.folder_open = !this.folder_open;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("tars-prompts")
                                                .xsmall()
                                                .ghost()
                                                .icon(Icon::new(IconName::Slash).size(px(13.)))
                                                .tooltip("Insert skill or command")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_prompts(cx);
                                                })),
                                        )
                                    })
                                    .when(model_unconfigured, |row| {
                                        row.child(
                                            div()
                                                .id("tars-model-link")
                                                .ml_1p5()
                                                .max_w(px(260.))
                                                .truncate()
                                                .cursor_pointer()
                                                .text_size(px(FONT_SIZE_CAPTION))
                                                .text_color(p.warn)
                                                .hover(|s| s.text_color(p.fg))
                                                .child(self.model.clone())
                                                .on_click(cx.listener(|_, _, _, cx| {
                                                    cx.emit(OpenAgentSettings);
                                                })),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .flex_shrink_0()
                                    .when(!model_unconfigured, |row| {
                                        row.child(
                                            div()
                                                .id("tars-model-link")
                                                .max_w(px(120.))
                                                .truncate()
                                                .cursor_pointer()
                                                .text_size(px(FONT_SIZE_CAPTION))
                                                .text_color(p.fg4)
                                                .hover(|s| s.text_color(p.fg2))
                                                .child(self.model.clone())
                                                .on_click(cx.listener(|_, _, _, cx| {
                                                    cx.emit(OpenAgentSettings);
                                                })),
                                        )
                                    })
                                    .when(idle, |row| {
                                        row.child(
                                            div()
                                                .id("tars-send")
                                                .w(px(30.))
                                                .h(px(30.))
                                                .flex_shrink_0()
                                                .rounded(px(RADIUS_FULL))
                                                .bg(if has_content { p.accent } else { p.tile })
                                                .text_color(if has_content {
                                                    p.on_accent
                                                } else {
                                                    p.fg3
                                                })
                                                .cursor_pointer()
                                                .hover(|s| {
                                                    if has_content {
                                                        s.bg(p.accent_hover)
                                                    } else {
                                                        s.bg(p.active).text_color(p.fg2)
                                                    }
                                                })
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.send(window, cx);
                                                }))
                                                .child(Icon::new(IconName::ArrowUp).size(px(15.))),
                                        )
                                    })
                                    .when(self.running, |row| {
                                        row.child(
                                            div()
                                                .id("tars-cancel")
                                                .w(px(30.))
                                                .h(px(30.))
                                                .flex_shrink_0()
                                                .rounded(px(RADIUS_FULL))
                                                .bg(p.fg)
                                                .text_color(p.surface)
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.cancel_turn(cx);
                                                }))
                                                .child(Icon::new(IconName::Square).size(px(11.))),
                                        )
                                    }),
                            ),
                    )
            })
    }
    fn render_minibar(&self, p: &MeraPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let dot_color = match self.activity.phase {
            Phase::Connecting => p.fg2,
            Phase::Running => p.agent,
            Phase::Idle => p.ok,
            Phase::Closing => p.fg2,
            Phase::Disconnected => p.fg3,
        };
        if !self.minibar_expanded {
            return div()
                .id("tars-minibar-pill")
                .px_3()
                .py_1p5()
                .rounded(px(999.))
                .bg(p.surface)
                .border_1()
                .border_color(p.hair)
                .shadow_md()
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .on_click(cx.listener(|panel, _, _, cx| {
                    panel.minibar_expanded = true;
                    cx.notify();
                }))
                .child(div().text_xs().text_color(dot_color).child("●"))
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(p.fg)
                        .child("TARS"),
                )
                .into_any_element();
        }
        let idle = !self.running && !self.loading;
        let has_content = !self.input.read(cx).value().trim().is_empty();
        div()
            .id("tars-minibar-bar")
            .w(px(520.))
            .max_w(px(640.))
            .pl_3p5()
            .pr_2()
            .py_2()
            .rounded(px(RADIUS_XL))
            .bg(p.surface)
            .border_1()
            .border_color(if self.input_focused {
                p.accent_line
            } else {
                p.hair_strong
            })
            .shadow_lg()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w(px(6.))
                    .h(px(6.))
                    .flex_shrink_0()
                    .rounded(px(RADIUS_FULL))
                    .bg(dot_color),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Textarea::new(&self.input).appearance(false).h(px(34.))),
            )
            .when(idle, |row| {
                row.child(
                    div()
                        .id("tars-minibar-send")
                        .w(px(28.))
                        .h(px(28.))
                        .flex_shrink_0()
                        .rounded(px(RADIUS_FULL))
                        .bg(if has_content { p.accent } else { p.tile })
                        .text_color(if has_content { p.on_accent } else { p.fg3 })
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|panel, _, window, cx| {
                            panel.send(window, cx);
                        }))
                        .child(Icon::new(IconName::ArrowUp).size(px(14.))),
                )
            })
            .when(self.running, |row| {
                row.child(
                    div()
                        .id("tars-minibar-stop")
                        .w(px(28.))
                        .h(px(28.))
                        .flex_shrink_0()
                        .rounded(px(RADIUS_FULL))
                        .bg(p.fg)
                        .text_color(p.surface)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|panel, _, _, cx| {
                            panel.cancel_turn(cx);
                        }))
                        .child(Icon::new(IconName::Square).size(px(10.))),
                )
            })
            .child(
                Button::new("tars-minibar-dock")
                    .xsmall()
                    .ghost()
                    .icon(Icon::new(IconName::Maximize2).size(px(13.)))
                    .tooltip("Open TARS dock")
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(AgentSurfaceRequest(PersistedAgentSurface::Dock));
                    })),
            )
            .child(
                Button::new("tars-minibar-hide")
                    .xsmall()
                    .ghost()
                    .icon(Icon::new(IconName::Minus).size(px(13.)))
                    .tooltip("Collapse MiniBar")
                    .on_click(cx.listener(|panel, _, _, cx| {
                        panel.minibar_expanded = false;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }
}

impl Render for AgentPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(pending) = &mut self.elicitation {
            pending.ensure_inputs(window, cx);
        }
        let p = MeraPalette::for_theme(cx.theme());
        if self.surface == PersistedAgentSurface::Collapsed {
            return self.render_minibar(&p, cx).into_any_element();
        }
        let empty = self.timeline.items.is_empty();
        let hero_empty = empty && !self.approval.is_pending() && self.elicitation.is_none();
        let show_status = !matches!(self.status.as_str(), "Ready" | "Working…");
        let mut timeline_elements = Vec::with_capacity(self.timeline.items.len());
        for (ix, item) in self.timeline.items.iter().enumerate() {
            timeline_elements.push(self.render_timeline_item(ix, item, &p, cx));
        }

        let body = if hero_empty {
            let is_card = self.surface == PersistedAgentSurface::Card;
            let folder_attached = self.selected.is_some();
            let starters: Vec<(&'static str, Option<&'static str>)> = if folder_attached {
                vec![
                    (
                        "Summarize what's on this board",
                        Some("Summarize what's currently on this board."),
                    ),
                    (
                        "Organize selected cards into a clear layout",
                        Some("Organize the selected cards into a neat, readable layout."),
                    ),
                    (
                        "Review files in the linked folder",
                        Some("Give me a brief overview of the linked workspace folder."),
                    ),
                    (
                        "Draft next steps as canvas notes",
                        Some("Draft concise next steps as new notes on the canvas."),
                    ),
                ]
            } else {
                vec![
                    (
                        "Summarize what's on this board",
                        Some("Summarize what's currently on this board."),
                    ),
                    (
                        "Organize selected cards into a clear layout",
                        Some("Organize the selected cards into a neat, readable layout."),
                    ),
                    (
                        "Draft next steps as canvas notes",
                        Some("Draft concise next steps as new notes on the canvas."),
                    ),
                    ("Add a workspace folder for code access", None),
                ]
            };

            let starter_rows: Vec<_> = starters
                .into_iter()
                .enumerate()
                .map(|(ix, (label, prompt))| {
                    let text = SharedString::from(label);
                    div()
                        .id(("tars-starter", ix))
                        .w_full()
                        .px_2()
                        .py_1p5()
                        .rounded(px(RADIUS_SM))
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover).text_color(p.fg))
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(px(FONT_SIZE_UI))
                        .text_color(p.fg2)
                        .child(
                            Icon::new(IconName::ArrowRight)
                                .size(px(13.))
                                .text_color(p.fg3),
                        )
                        .child(div().truncate().child(text))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(p_text) = prompt {
                                this.input
                                    .update(cx, |input, cx| input.set_value(p_text, window, cx));
                                let focus = this.input.read(cx).focus_handle(cx);
                                window.focus(&focus, cx);
                                cx.notify();
                            } else {
                                this.folder(cx);
                            }
                        }))
                })
                .collect();

            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .px_1()
                .pb(if is_card { px(8.) } else { px(16.) })
                .child(
                    div()
                        .w_full()
                        .max_w(px(500.))
                        .flex()
                        .flex_col()
                        .gap_5()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap_2p5()
                                .child(Self::render_brand_mark(&p))
                                .child(
                                    div()
                                        .text_size(px(if is_card { 16. } else { 19. }))
                                        .font_semibold()
                                        .text_color(p.fg)
                                        .child("What are you building?"),
                                ),
                        )
                        .when(!is_card, |el| {
                            el.child(div().flex().flex_col().gap(px(2.)).children(starter_rows))
                        }),
                )
                .into_any_element()
        } else {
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
                .children(timeline_elements)
                .into_any_element()
        };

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
            .when(self.jobs.open, |col| col.child(self.render_jobs(&p, cx)))
            .when(self.menu_open, |col| {
                col.child(self.render_menu_drawer(&p, cx))
            })
            .child(body)
            .when_some(self.approval.pending(), |el, pending| {
                let approval_id = pending.id;
                let preview = pending.preview.clone();
                let mono = cx.theme().mono_font_family.clone();
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_2p5()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .rounded(px(RADIUS_SM))
                        .bg(p.agent_soft)
                        .border_1()
                        .border_color(p.agent_line)
                        .when_some(self.selection_target.as_ref(), |card, target| {
                            card.child(
                                div()
                                    .id("tars-approval-target")
                                    .w_full()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.fg2)
                                    .child(target.label()),
                            )
                        })
                        .child(
                            div()
                                .id("tars-preview")
                                .w_full()
                                .min_w_0()
                                .max_h(px(210.))
                                .overflow_scrollbar()
                                .font_family(mono)
                                .text_xs()
                                .text_color(p.fg)
                                .child(div().flex().flex_col().px_0p5().children(
                                    preview.split('\n').map(|line| {
                                        div().whitespace_nowrap().child(if line.is_empty() {
                                            " ".to_owned()
                                        } else {
                                            line.to_owned()
                                        })
                                    }),
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_1p5()
                                .child(Button::new("tars-reject").small().label("Reject").on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.decide(approval_id, false, cx);
                                    }),
                                ))
                                .child(
                                    Button::new("tars-allow")
                                        .small()
                                        .primary()
                                        .label("Allow once")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.decide(approval_id, true, cx);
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
            .into_any_element()
    }
}

fn selection_item(item: &BoardItem) -> SelectionItem {
    let summary = match item.kind() {
        BoardItemKind::Note { content } => content
            .replace(['\r', '\n'], " ")
            .chars()
            .take(120)
            .collect(),
        BoardItemKind::AssetRef { artifact_id } => format!("asset {}", artifact_id.as_str()),
        BoardItemKind::WorkflowRef { workflow_id } => format!("workflow {}", workflow_id.as_str()),
        BoardItemKind::RunRef { run_id } => format!("run {}", run_id.as_str()),
        BoardItemKind::Collection { collection_id } => {
            format!("collection {}", collection_id.as_str())
        }
    };
    let asset_id = match item.kind() {
        BoardItemKind::AssetRef { artifact_id } => Some(artifact_id.as_str().to_owned()),
        _ => None,
    };
    let pos = item.position();
    let size = item.size();
    SelectionItem {
        id: item.id().as_str().to_owned(),
        kind: item.kind().label().to_owned(),
        asset_id,
        position: (pos.x, pos.y),
        size: (size.width, size.height),
        summary,
    }
}

fn build_selection_target(
    project: &str,
    version: u64,
    items: &[&BoardItem],
) -> Option<SelectionTarget> {
    if items.is_empty() {
        return None;
    }
    let selected = items
        .iter()
        .take(24)
        .map(|item| selection_item(item))
        .collect();
    Some(SelectionTarget::new(project, version, selected))
}

fn freeze_selection_attachment(
    attach_selection: bool,
    target: Option<SelectionTarget>,
) -> Result<(Option<SelectionTarget>, Option<PromptAttachment>), &'static str> {
    if !attach_selection {
        return Ok((None, None));
    }
    let target = target.ok_or("Selection disappeared. Select canvas items and send again.")?;
    let attachment = target.attachment();
    Ok((Some(target), Some(attachment)))
}

fn model_display(
    result: Result<(std::path::PathBuf, mera_agent_adapter::acp::ModelFields), &'static str>,
) -> (String, bool) {
    match result {
        Ok((_, model)) => (model.model, true),
        Err(reason) => (reason.to_owned(), false),
    }
}

fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::from("file://");
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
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
        let label = if server.tools == 1 { "tool" } else { "tools" };
        lines.push(format!(
            "MCP · {} · {status} · {} {label}",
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

/// Blocks implicit remote and local image fetches from untrusted model Markdown.
fn blocked_markdown_image() -> ImageSource {
    ImageSource::from(|_: &mut Window, _: &mut App| {
        Some(Err(ImageCacheError::Asset(
            "External images are disabled in agent replies".into(),
        )))
    })
}

/// Allows only explicit `http://` or `https://` links to open from model Markdown.
fn is_safe_external_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    !rest.is_empty()
        && (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_approval_button_cannot_approve_a_replacement_approval() {
        let mut slot = ApprovalSlot::default();
        let (first_tx, mut first_rx) = oneshot::channel();
        let first = slot.offer("first preview".into(), first_tx);
        assert_eq!(slot.pending().map(|p| p.id), Some(first));

        let (second_tx, mut second_rx) = oneshot::channel();
        let second = slot.offer("second preview".into(), second_tx);
        assert_ne!(first, second);
        assert!(matches!(first_rx.try_recv(), Ok(false)));

        assert!(
            !slot.decide(first, true),
            "old button callback must be ignored"
        );
        assert!(
            second_rx.try_recv().is_err(),
            "new approval must stay pending"
        );
        assert_eq!(slot.pending().map(|p| p.id), Some(second));
        assert!(
            slot.pending()
                .is_some_and(|p| p.preview == "second preview")
        );

        assert!(slot.decide(second, false));
        assert!(matches!(second_rx.try_recv(), Ok(false)));
        assert!(
            !slot.decide(second, true),
            "duplicate callback must be ignored"
        );
        assert!(slot.pending().is_none());
    }

    #[test]
    fn cancel_clear_and_approval_reply_fire_the_original_decision_once() {
        let mut slot = ApprovalSlot::default();
        let (tx, mut rx) = oneshot::channel();
        let id = slot.offer("approve me".into(), tx);
        assert!(slot.decide(id, true));
        assert!(matches!(rx.try_recv(), Ok(true)));
        assert!(!slot.decide(id, true));
        assert!(!slot.cancel());

        let (tx, mut rx) = oneshot::channel();
        let id = slot.offer("cancel me".into(), tx);
        assert!(slot.cancel());
        assert!(matches!(rx.try_recv(), Ok(false)));
        assert!(!slot.decide(id, true));

        let (tx, mut rx) = oneshot::channel();
        let id = slot.offer("clear me".into(), tx);
        assert!(slot.clear());
        assert!(matches!(rx.try_recv(), Ok(false)));
        assert!(!slot.decide(id, false));
        assert!(!slot.clear());
    }

    #[test]
    fn model_display_surfaces_configured_name_or_unavailable_reason() {
        use mera_agent_adapter::acp::ModelFields;
        let fields = ModelFields {
            provider: "openai-chat".into(),
            model: "fixture".into(),
            context_window: Some(32_000),
            auto_compact: true,
            endpoint: "http://127.0.0.1:1/model".into(),
        };
        let (label, ready) = model_display(Ok((std::path::PathBuf::from("/tmp/tars"), fields)));
        assert_eq!(label, "fixture");
        assert!(ready);
        for reason in [
            "Open Settings → TARS Model to configure TARS",
            "Missing TARS API key",
            "Home directory unavailable",
        ] {
            let (label, ready) = model_display(Err(reason));
            assert_eq!(label, reason);
            assert!(!ready);
        }
    }

    #[test]
    fn markdown_link_filter_allows_only_http_schemes() {
        assert!(is_safe_external_url("https://example.com/path"));
        assert!(is_safe_external_url("HTTP://example.com"));
        assert!(!is_safe_external_url("file:///etc/passwd"));
        assert!(!is_safe_external_url("javascript:alert(1)"));
        assert!(!is_safe_external_url("ssh://host"));
        assert!(!is_safe_external_url("https://"));
        assert!(!is_safe_external_url("/relative/path"));
    }

    #[test]
    fn reopened_project_timeline_shows_the_committed_result_once() {
        let temp = tempfile::tempdir().expect("tempdir");
        let project = mera_core::model::ProjectId::new("project-a");
        let mut timeline = TimelineState::default();
        timeline.push_user("Add a storyboard note".into());
        timeline.push_tool(mera_agent_adapter::acp::ToolEvent {
            id: "call-1".into(),
            title: Some("board__add_notes".into()),
            kind: Some("edit".into()),
            status: Some("completed".into()),
            path: None,
            detail: Some("1 note".into()),
            diff: None,
        });
        timeline.push_text("Committed one note.".into());
        let mut stored = ProjectTimeline::default();
        stored.topic_id();
        stored.active_items = timeline.items.clone();
        assert!(store::save_timeline(temp.path(), &project, &stored));

        for _ in 0..2 {
            let loaded = store::load_timeline(temp.path(), &project);
            let mut reopened = TimelineState::default();
            reopened.load(loaded.active_items.clone());
            reopened.load(loaded.active_items);
            assert_eq!(reopened.items.len(), timeline.items.len());
            assert_eq!(
                reopened
                    .items
                    .iter()
                    .filter(|item| matches!(item, TimelineItem::Tool { id, .. } if id == "call-1"))
                    .count(),
                1
            );
            assert_eq!(
                reopened
                    .items
                    .iter()
                    .filter(|item| matches!(
                        item,
                        TimelineItem::Assistant { text } if text == "Committed one note."
                    ))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn selection_target_freezes_committed_items_and_stops_when_selection_disappears() {
        let asset = BoardItem::new(
            BoardItemId::new("item-image"),
            BoardItemKind::AssetRef {
                artifact_id: mera_core::model::ArtifactId::new("art/img-1"),
            },
            mera_core::board::BoardItemPosition::new(10, 20),
            mera_core::board::BoardItemSize::new(320, 180),
        );
        let note = BoardItem::new(
            BoardItemId::new("item-note"),
            BoardItemKind::Note {
                content: "committed note text\nsecond line".into(),
            },
            mera_core::board::BoardItemPosition::new(0, 0),
            mera_core::board::BoardItemSize::new(240, 120),
        );
        let items = [&asset, &note];
        let target = build_selection_target("project-a", 4, &items).expect("selection");
        assert_eq!(target.project, "project-a");
        assert_eq!(target.board, "board-project-a");
        assert_eq!(target.version, 4);
        assert_eq!(target.items.len(), 2);
        assert_eq!(target.items[0].asset_id.as_deref(), Some("art/img-1"));
        assert_eq!(target.items[1].asset_id, None);
        let text = target.text();
        assert!(text.contains("project=project-a"));
        assert!(text.contains("board=board-project-a"));
        assert!(text.contains("version=4"));
        assert!(text.contains("pass base_version=4 explicitly"));
        assert!(text.contains("asset=art/img-1"));
        assert!(text.contains("unsaved drafts excluded"));
        assert_eq!(build_selection_target("project-a", 4, &[]), None);
        assert_eq!(
            freeze_selection_attachment(true, None).unwrap_err(),
            "Selection disappeared. Select canvas items and send again."
        );
        assert_eq!(
            freeze_selection_attachment(false, None).unwrap(),
            (None, None)
        );
        let (frozen, attachment) = freeze_selection_attachment(true, Some(target.clone())).unwrap();
        assert_eq!(frozen, Some(target.clone()));
        assert!(attachment.is_some());
        assert!(target.label().contains("board-project-a"));
        assert!(target.label().contains("asset art/img-1"));
    }
}
