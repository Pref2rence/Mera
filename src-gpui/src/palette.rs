use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use mera_app_host::OperationInfo;
use mera_app_host::dto::ProjectDto;

use crate::panels::WhenBg as _;
use crate::state::BoardStore;
use crate::theme::{MeraPalette, RADIUS_LG, RADIUS_XS, ShellRoute};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteCategory {
    Project,
    Route,
    Canvas,
    Operation,
}

impl PaletteCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::Project => "Workspaces",
            Self::Route => "Views & Panels",
            Self::Canvas => "Canvas & View",
            Self::Operation => "Host Operations",
        }
    }

    pub fn icon(self) -> IconName {
        match self {
            Self::Project => IconName::Folder,
            Self::Route => IconName::LayoutGrid,
            Self::Canvas => IconName::Sparkles,
            Self::Operation => IconName::Terminal,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    SwitchProject(String),
    CreateProjectPrompt,
    Navigate(ShellRoute),
    OpenSettings,
    ToggleSidebar,
    ToggleInspector,
    AddQuickNote,
    SpawnStressNotes,
    FitView,
    ZoomIn,
    ZoomOut,
    ResetZoom,
    Undo,
    Redo,
    ToggleTheme,
    ToggleFpsMonitor,
    InvokeOperation {
        name: String,
        has_required_args: bool,
        default_input_json: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteEntry {
    pub id: String,
    pub category: PaletteCategory,
    pub title: String,
    pub subtitle: String,
    pub keywords: String,
    pub shortcut: Option<String>,
    pub action: PaletteAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoredPaletteEntry {
    pub entry: PaletteEntry,
    pub score: i32,
}

/// Score a case-insensitive substring or ordered fuzzy subsequence match.
pub fn fuzzy_match_score(query: &str, candidate: &str) -> Option<i32> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Some(0);
    }
    let c = candidate.to_ascii_lowercase();
    if c == q {
        return Some(2000);
    }
    if c.starts_with(&q) {
        return Some(1500 - (c.len().saturating_sub(q.len()) as i32).min(400));
    }
    if let Some(pos) = c.find(&q) {
        return Some(1000 - (pos as i32).min(400));
    }

    let q_chars: Vec<char> = q.chars().collect();
    let c_chars: Vec<char> = c.chars().collect();
    let mut qi = 0usize;
    let mut score = 400i32;
    let mut prev_match: Option<usize> = None;

    for (ci, &ch) in c_chars.iter().enumerate() {
        if qi >= q_chars.len() {
            break;
        }
        if ch == q_chars[qi] {
            if let Some(prev) = prev_match {
                if ci == prev + 1 {
                    score += 30;
                } else {
                    score -= (ci - prev).min(20) as i32;
                }
            }
            if ci == 0 || matches!(c_chars[ci - 1], ' ' | '.' | '-' | '_' | ':') {
                score += 20;
            }
            prev_match = Some(ci);
            qi += 1;
        }
    }

    (qi == q_chars.len()).then_some(score.max(1))
}

pub fn filter_and_rank_entries(entries: &[PaletteEntry], query: &str) -> Vec<ScoredPaletteEntry> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return entries
            .iter()
            .cloned()
            .map(|entry| ScoredPaletteEntry { entry, score: 0 })
            .collect();
    }

    let mut matched: Vec<(usize, ScoredPaletteEntry)> = entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            let best = [
                fuzzy_match_score(trimmed, &entry.title).map(|s| s + 100),
                fuzzy_match_score(trimmed, &entry.subtitle),
                fuzzy_match_score(trimmed, &entry.keywords),
                fuzzy_match_score(trimmed, entry.category.label()).map(|s| s - 50),
            ]
            .into_iter()
            .flatten()
            .max()?;
            Some((
                idx,
                ScoredPaletteEntry {
                    entry: entry.clone(),
                    score: best,
                },
            ))
        })
        .collect();

    matched.sort_by(|(idx_a, a), (idx_b, b)| b.score.cmp(&a.score).then_with(|| idx_a.cmp(idx_b)));
    matched.into_iter().map(|(_, item)| item).collect()
}

pub fn build_palette_entries(
    projects: &[ProjectDto],
    active_project_id: &str,
    operations: &[OperationInfo],
) -> Vec<PaletteEntry> {
    let mut entries = Vec::new();

    for project in projects {
        let is_active = project.id == active_project_id;
        entries.push(PaletteEntry {
            id: format!("proj:{}", project.id),
            category: PaletteCategory::Project,
            title: format!("Switch Project: {}", project.name),
            subtitle: if is_active {
                format!("{} (active)", project.id)
            } else {
                project.id.clone()
            },
            keywords: format!("project open switch {} {}", project.id, project.description),
            shortcut: None,
            action: PaletteAction::SwitchProject(project.id.clone()),
        });
    }
    entries.push(PaletteEntry {
        id: "proj:create".to_owned(),
        category: PaletteCategory::Project,
        title: "Create New Project…".to_owned(),
        subtitle: "Create a project and switch to its board".to_owned(),
        keywords: "new project create workspace".to_owned(),
        shortcut: None,
        action: PaletteAction::CreateProjectPrompt,
    });

    let routes = [
        (
            ShellRoute::Canvas,
            "Go to Canvas",
            "Infinite project canvas",
            None,
        ),
        (
            ShellRoute::Library,
            "Go to Library",
            "Global reusable asset library",
            None,
        ),
        (
            ShellRoute::Assets,
            "Go to Assets",
            "Project assets & import",
            None,
        ),
        (
            ShellRoute::Collections,
            "Go to Collections",
            "Manage & place collections",
            None,
        ),
        (
            ShellRoute::Mods,
            "Go to Mods",
            "Manage installed mods, local packages, sources & runtime",
            None,
        ),
        (
            ShellRoute::Scripts,
            "Go to Scripts",
            "Review Python script approvals and sandbox status",
            None,
        ),
        (
            ShellRoute::Projects,
            "Manage Workspaces",
            "Create, rename, and delete projects",
            None,
        ),
    ];
    for (route, title, subtitle, shortcut) in routes {
        entries.push(PaletteEntry {
            id: format!("route:{route:?}"),
            category: PaletteCategory::Route,
            title: title.to_owned(),
            subtitle: subtitle.to_owned(),
            keywords: format!("view route navigate panel {title} {subtitle}"),
            shortcut,
            action: PaletteAction::Navigate(route),
        });
    }

    let shell_cmds = [
        (
            "shell:settings",
            "Open Settings",
            "Workspace paths, appearance, MCP & storage",
            Some("Cmd/Ctrl+,"),
            PaletteAction::OpenSettings,
        ),
        (
            "shell:toggle-sidebar",
            "Toggle Sidebar",
            "Show or hide the left navigation rail",
            None,
            PaletteAction::ToggleSidebar,
        ),
        (
            "shell:toggle-inspector",
            "Toggle Inspector Panel",
            "Show or hide the floating Inspector & Activity drawer",
            None,
            PaletteAction::ToggleInspector,
        ),
    ];
    for (id, title, subtitle, shortcut, action) in shell_cmds {
        entries.push(PaletteEntry {
            id: id.to_owned(),
            category: PaletteCategory::Route,
            title: title.to_owned(),
            subtitle: subtitle.to_owned(),
            keywords: format!("shell toggle drawer modal {title} {subtitle}"),
            shortcut: shortcut.map(ToOwned::to_owned),
            action,
        });
    }

    let canvas_cmds = [
        (
            "canvas:add-note",
            "Add Note",
            "Create a note at viewport center",
            None,
            PaletteAction::AddQuickNote,
        ),
        (
            "canvas:fit",
            "Fit View to Board",
            "Zoom & center all items",
            Some("Cmd/Ctrl+0"),
            PaletteAction::FitView,
        ),
        (
            "canvas:zoom-in",
            "Zoom In",
            "Zoom canvas in 25%",
            Some("Cmd/Ctrl+="),
            PaletteAction::ZoomIn,
        ),
        (
            "canvas:zoom-out",
            "Zoom Out",
            "Zoom canvas out 20%",
            Some("Cmd/Ctrl+-"),
            PaletteAction::ZoomOut,
        ),
        (
            "canvas:zoom-reset",
            "Reset Zoom (100%)",
            "Reset camera to origin 100%",
            None,
            PaletteAction::ResetZoom,
        ),
        (
            "canvas:undo",
            "Undo Board Action",
            "Undo latest board command",
            Some("Cmd/Ctrl+Z"),
            PaletteAction::Undo,
        ),
        (
            "canvas:redo",
            "Redo Board Action",
            "Redo latest undone command",
            Some("Cmd/Ctrl+Shift+Z"),
            PaletteAction::Redo,
        ),
        (
            "canvas:theme",
            "Toggle Light / Dark Theme",
            "Switch appearance and save preference",
            None,
            PaletteAction::ToggleTheme,
        ),
        (
            "canvas:fps",
            "Toggle FPS Monitor",
            "Show or hide the frame-rate overlay",
            None,
            PaletteAction::ToggleFpsMonitor,
        ),
        (
            "canvas:stress-100",
            "Spawn 100 Benchmark Notes",
            "Populate 100 notes on the board for stress testing",
            None,
            PaletteAction::SpawnStressNotes,
        ),
    ];
    for (id, title, subtitle, shortcut, action) in canvas_cmds {
        entries.push(PaletteEntry {
            id: id.to_owned(),
            category: PaletteCategory::Canvas,
            title: title.to_owned(),
            subtitle: subtitle.to_owned(),
            keywords: format!("canvas view {title} {subtitle}"),
            shortcut: shortcut.map(ToOwned::to_owned),
            action,
        });
    }

    for op in operations {
        let has_required = op
            .spec
            .input_schema
            .get("required")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| !arr.is_empty())
            || op.spec.input_schema.get("oneOf").is_some();
        let default_input = op
            .spec
            .input_schema
            .get("examples")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|ex| serde_json::to_string_pretty(ex).ok())
            .unwrap_or_else(|| "{}".to_owned());

        entries.push(PaletteEntry {
            id: format!("op:{}", op.spec.name),
            category: PaletteCategory::Operation,
            title: format!("Run op: {}", op.spec.name),
            subtitle: op.spec.description.clone(),
            keywords: format!("operation invoke {} {}", op.spec.name, op.spec.description),
            shortcut: None,
            action: PaletteAction::InvokeOperation {
                name: op.spec.name.clone(),
                has_required_args: has_required,
                default_input_json: default_input,
            },
        });
    }

    entries
}

/// Event emitted by [`CommandPaletteOverlay`] when the user executes an action or closes it.
#[derive(Debug, Clone)]
pub enum PaletteEvent {
    Execute(PaletteAction),
    Closed,
}

#[derive(Debug, Clone)]
enum PaletteMode {
    Search,
    CreateProject,
    OperationInput { op_name: String },
}

/// Keyboard-first Command Palette overlay (`Cmd/Ctrl+K`).
pub struct CommandPaletteOverlay {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    query_input: Entity<InputState>,
    arg_input: Entity<InputState>,
    open: bool,
    mode: PaletteMode,
    selected_ix: usize,
    entries: Vec<PaletteEntry>,
    filtered: Vec<ScoredPaletteEntry>,
    operations: Vec<OperationInfo>,
    status_error: Option<String>,
    _subs: Vec<Subscription>,
}

impl CommandPaletteOverlay {
    pub fn new(store: Entity<BoardStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Type a command, project, panel, or operation...")
        });
        let arg_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("JSON input or project name..."));

        let query_sub = cx.subscribe_in(
            &query_input,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refilter(cx);
                }
            },
        );
        let store_sub = cx.observe(&store, |this, _, cx| {
            if this.open {
                this.rebuild_entries(cx);
            }
        });

        Self {
            focus_handle: cx.focus_handle(),
            store,
            query_input,
            arg_input,
            open: false,
            mode: PaletteMode::Search,
            selected_ix: 0,
            entries: Vec::new(),
            filtered: Vec::new(),
            operations: Vec::new(),
            status_error: None,
            _subs: vec![query_sub, store_sub],
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open = true;
        self.mode = PaletteMode::Search;
        self.status_error = None;
        self.selected_ix = 0;
        self.query_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        let focus = self.query_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        self.refresh_operations_and_entries(cx);
        cx.notify();
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.open = false;
            self.mode = PaletteMode::Search;
            self.status_error = None;
            cx.emit(PaletteEvent::Closed);
            cx.notify();
        }
    }

    fn refresh_operations_and_entries(&mut self, cx: &mut Context<Self>) {
        self.rebuild_entries(cx);
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.spawn(async move |this, cx| {
            let ops = cx
                .background_executor()
                .spawn(async move { bridge.list_operations() })
                .await;
            _ = this.update(cx, |palette, cx| {
                if let Ok(ops) = ops {
                    palette.operations = ops;
                    palette.rebuild_entries(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn rebuild_entries(&mut self, cx: &App) {
        let store_ref = self.store.read(cx);
        self.entries = build_palette_entries(
            store_ref.projects(),
            store_ref.active_project_id().as_str(),
            &self.operations,
        );
        self.refilter_inner(cx);
    }

    fn refilter(&mut self, cx: &mut Context<Self>) {
        self.refilter_inner(cx);
        cx.notify();
    }

    fn refilter_inner(&mut self, cx: &App) {
        let query = self.query_input.read(cx).value().to_string();
        self.filtered = filter_and_rank_entries(&self.entries, &query);
        if self.filtered.is_empty() || self.selected_ix >= self.filtered.len() {
            self.selected_ix = 0;
        }
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.filtered.is_empty() {
            return;
        }
        let len = self.filtered.len() as isize;
        let next = (self.selected_ix as isize + delta).rem_euclid(len) as usize;
        self.selected_ix = next;
        cx.notify();
    }

    fn confirm_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.mode.clone() {
            PaletteMode::Search => {
                let Some(scored) = self.filtered.get(self.selected_ix).cloned() else {
                    return;
                };
                self.execute_entry(scored.entry.action, window, cx);
            }
            PaletteMode::CreateProject => {
                let name = self.arg_input.read(cx).value().trim().to_owned();
                if name.is_empty() {
                    self.status_error = Some("Project name cannot be empty.".to_owned());
                    cx.notify();
                    return;
                }
                self.store.update(cx, |store, cx| {
                    store.create_and_switch_project(name, String::new(), cx);
                });
                self.close(cx);
            }
            PaletteMode::OperationInput { op_name } => {
                let raw = self.arg_input.read(cx).value().trim().to_owned();
                let payload = if raw.is_empty() {
                    serde_json::json!({})
                } else {
                    match serde_json::from_str::<serde_json::Value>(&raw) {
                        Ok(val) => val,
                        Err(err) => {
                            self.status_error = Some(format!("Invalid JSON: {err}"));
                            cx.notify();
                            return;
                        }
                    }
                };
                self.store.update(cx, |store, cx| {
                    store.invoke_operation(op_name, payload, cx);
                });
                self.close(cx);
            }
        }
    }

    fn execute_entry(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            PaletteAction::CreateProjectPrompt => {
                self.mode = PaletteMode::CreateProject;
                self.status_error = None;
                self.arg_input.update(cx, |input, cx| {
                    input.set_value("", window, cx);
                });
                let focus = self.arg_input.read(cx).focus_handle(cx);
                window.focus(&focus, cx);
                cx.notify();
            }
            PaletteAction::InvokeOperation {
                name,
                has_required_args: true,
                default_input_json,
            } => {
                self.mode = PaletteMode::OperationInput { op_name: name };
                self.status_error = None;
                self.arg_input.update(cx, |input, cx| {
                    input.set_value(default_input_json, window, cx);
                });
                let focus = self.arg_input.read(cx).focus_handle(cx);
                window.focus(&focus, cx);
                cx.notify();
            }
            other => {
                cx.emit(PaletteEvent::Execute(other));
                self.close(cx);
            }
        }
    }

    fn on_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.open {
            return;
        }
        let key = event.keystroke.key.as_str();
        match key {
            "escape" => {
                if matches!(self.mode, PaletteMode::Search) {
                    self.close(cx);
                } else {
                    self.mode = PaletteMode::Search;
                    self.status_error = None;
                    let focus = self.query_input.read(cx).focus_handle(cx);
                    window.focus(&focus, cx);
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "up" if matches!(self.mode, PaletteMode::Search) => {
                self.move_selection(-1, cx);
                cx.stop_propagation();
            }
            "down" if matches!(self.mode, PaletteMode::Search) => {
                self.move_selection(1, cx);
                cx.stop_propagation();
            }
            "enter" => {
                self.confirm_selected(window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl EventEmitter<PaletteEvent> for CommandPaletteOverlay {}

impl Focusable for CommandPaletteOverlay {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for CommandPaletteOverlay {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            return div().into_any_element();
        }

        let palette = MeraPalette::for_theme(cx.theme());
        let rows = Rc::new(self.filtered.clone());
        let selected_ix = self.selected_ix;

        let modal_body = match &self.mode {
            PaletteMode::Search => div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .p_3()
                        .border_b_1()
                        .border_color(palette.hair_strong)
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_color(palette.fg3)
                                .child(Icon::new(IconName::Search).size(px(15.))),
                        )
                        .child(div().flex_1().child(Input::new(&self.query_input)))
                        .child(
                            Button::new("palette-close-btn")
                                .xsmall()
                                .ghost()
                                .label("Esc")
                                .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                        ),
                )
                .child(
                    div()
                        .id("palette-results-scroll")
                        .max_h(px(380.))
                        .overflow_y_scrollbar()
                        .p_2()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .when(rows.is_empty(), |el| {
                            el.child(
                                div()
                                    .py_6()
                                    .text_center()
                                    .text_xs()
                                    .text_color(palette.fg3)
                                    .child("No matching commands, projects, or operations."),
                            )
                        })
                        .children(rows.iter().take(60).enumerate().map(|(ix, scored)| {
                            let entry = &scored.entry;
                            let is_sel = ix == selected_ix;
                            let action = entry.action.clone();
                            div()
                                .id(SharedString::from(format!("pal-item-{ix}")))
                                .px_2p5()
                                .py_2()
                                .rounded(px(RADIUS_XS))
                                .border_1()
                                .border_color(if is_sel {
                                    palette.accent_line
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .when_bg(is_sel, palette.accent_tint)
                                .hover(|s| s.bg(palette.hover))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.selected_ix = ix;
                                    this.execute_entry(action.clone(), window, cx);
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_color(if is_sel {
                                                    palette.accent
                                                } else {
                                                    palette.fg3
                                                })
                                                .child(
                                                    Icon::new(entry.category.icon()).size(px(14.)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_xs()
                                                        .font_medium()
                                                        .text_color(palette.fg)
                                                        .child(entry.title.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_xs()
                                                        .text_color(palette.fg3)
                                                        .child(entry.subtitle.clone()),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .px_1p5()
                                                .py(px(1.))
                                                .rounded(px(4.))
                                                .bg(palette.tile)
                                                .text_xs()
                                                .text_color(palette.fg3)
                                                .child(entry.category.label()),
                                        )
                                        .when_some(entry.shortcut.clone(), |el, sc| {
                                            el.child(
                                                div()
                                                    .px_1p5()
                                                    .py(px(1.))
                                                    .rounded(px(4.))
                                                    .border_1()
                                                    .border_color(palette.hair_strong)
                                                    .text_xs()
                                                    .text_color(palette.fg2)
                                                    .child(sc),
                                            )
                                        }),
                                )
                        })),
                )
                .child(
                    div()
                        .px_3()
                        .py_1p5()
                        .border_t_1()
                        .border_color(palette.hair_strong)
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .text_color(palette.fg3)
                        .child("↑↓ navigate · Enter run · Esc close")
                        .child(format!("{} command(s)", rows.len())),
                )
                .into_any_element(),
            PaletteMode::CreateProject => div()
                .p_4()
                .flex()
                .flex_col()
                .gap_3()
                .child(div().text_sm().font_semibold().child("Create New Project"))
                .child(Input::new(&self.arg_input))
                .when_some(self.status_error.clone(), |el, err| {
                    el.child(div().text_xs().text_color(palette.err).child(err))
                })
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("pal-proj-back")
                                .small()
                                .ghost()
                                .label("Back (Esc)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.mode = PaletteMode::Search;
                                    let focus = this.query_input.read(cx).focus_handle(cx);
                                    window.focus(&focus, cx);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("pal-proj-go")
                                .small()
                                .primary()
                                .label("Create & Switch")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_selected(window, cx);
                                })),
                        ),
                )
                .into_any_element(),
            PaletteMode::OperationInput { op_name } => div()
                .p_4()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .child(format!("Invoke `{op_name}`")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(palette.fg2)
                        .child("Provide JSON input payload (Esc to go back):"),
                )
                .child(Input::new(&self.arg_input))
                .when_some(self.status_error.clone(), |el, err| {
                    el.child(div().text_xs().text_color(palette.err).child(err))
                })
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("pal-op-back")
                                .small()
                                .ghost()
                                .label("Back (Esc)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.mode = PaletteMode::Search;
                                    let focus = this.query_input.read(cx).focus_handle(cx);
                                    window.focus(&focus, cx);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("pal-op-run")
                                .small()
                                .primary()
                                .label("Execute")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_selected(window, cx);
                                })),
                        ),
                )
                .into_any_element(),
        };

        div()
            .id("command-palette-backdrop")
            .absolute()
            .inset_0()
            .bg(palette.scrim)
            .flex()
            .justify_center()
            .items_start()
            .pt(px(72.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close(cx);
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .id("command-palette-dialog")
                    .track_focus(&self.focus_handle)
                    .capture_key_down(cx.listener(Self::on_capture_key_down))
                    .w(px(580.))
                    .max_w_full()
                    .mx_4()
                    .rounded(px(RADIUS_LG))
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.hair_strong)
                    .shadow_lg()
                    .overflow_hidden()
                    .text_color(palette.fg)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(modal_body),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::HostBridge;

    #[test]
    fn palette_fuzzy_and_substring_matching_ranks_exact_and_prefix_first() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");
        let ops = bridge.list_operations().expect("list operations");

        let projects = vec![
            ProjectDto {
                id: "default".to_owned(),
                name: "Default Project".to_owned(),
                description: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            },
            ProjectDto {
                id: "brand-kit".to_owned(),
                name: "Brand Kit Studio".to_owned(),
                description: "Identity work".to_owned(),
                created_at: String::new(),
                updated_at: String::new(),
            },
        ];

        let entries = build_palette_entries(&projects, "default", &ops);

        // Empty query returns all entries.
        let all = filter_and_rank_entries(&entries, "");
        assert_eq!(all.len(), entries.len());

        // Fuzzy query matches "Switch Project: Brand Kit Studio".
        let brand_matches = filter_and_rank_entries(&entries, "brnd kt");
        assert!(!brand_matches.is_empty());
        assert_eq!(
            brand_matches[0].entry.action,
            PaletteAction::SwitchProject("brand-kit".to_owned())
        );

        // Substring query matches "Run op: asset.list".
        let op_matches = filter_and_rank_entries(&entries, "asset.list");
        assert!(!op_matches.is_empty());
        assert!(matches!(
            &op_matches[0].entry.action,
            PaletteAction::InvokeOperation { name, has_required_args: false, .. } if name == "asset.list"
        ));

        // Non-matching query yields empty result.
        assert!(filter_and_rank_entries(&entries, "zzzz-nonexistent").is_empty());

        // FPS monitor toggle command is registered and discoverable.
        let fps_matches = filter_and_rank_entries(&entries, "fps monitor");
        assert!(!fps_matches.is_empty());
        assert_eq!(fps_matches[0].entry.action, PaletteAction::ToggleFpsMonitor);
        assert_eq!(fps_matches[0].entry.title, "Toggle FPS Monitor");

        // Mods, Scripts, Settings, Sidebar, and Inspector commands are registered and discoverable.
        let mods_matches = filter_and_rank_entries(&entries, "mods");
        assert!(!mods_matches.is_empty());
        assert_eq!(
            mods_matches[0].entry.action,
            PaletteAction::Navigate(ShellRoute::Mods)
        );
        let scripts_matches = filter_and_rank_entries(&entries, "scripts");
        assert!(!scripts_matches.is_empty());
        assert_eq!(
            scripts_matches[0].entry.action,
            PaletteAction::Navigate(ShellRoute::Scripts)
        );
        let settings_matches = filter_and_rank_entries(&entries, "open settings");
        assert!(!settings_matches.is_empty());
        assert_eq!(
            settings_matches[0].entry.action,
            PaletteAction::OpenSettings
        );
        let sidebar_matches = filter_and_rank_entries(&entries, "toggle sidebar");
        assert!(!sidebar_matches.is_empty());
        assert_eq!(
            sidebar_matches[0].entry.action,
            PaletteAction::ToggleSidebar
        );
        let inspector_matches = filter_and_rank_entries(&entries, "toggle inspector panel");
        assert!(!inspector_matches.is_empty());
        assert_eq!(
            inspector_matches[0].entry.action,
            PaletteAction::ToggleInspector
        );

        bridge.shutdown();
    }
}
