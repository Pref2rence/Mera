use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use gpui_kit::component::{ActiveTheme as _, StyledExt as _, ThemeMode};
use gpui_kit::{
    Context, IntoElement, ParentElement as _, Render, Styled as _, Task, Window, div, px,
};
use mera_app_host::dto::{ProjectDto, ProjectMetadataInputDto};
use mera_core::board::{BoardItem, BoardItemKind};
use mera_core::event::Event;
use mera_core::model::{AssetId, BoardItemId, CollectionId, ProjectId};

use crate::bridge::{BoardSnapshotData, HostBridge, slugify_project_id};
use crate::prefs;
use crate::theme::{MeraPalette, RADIUS_SM};

const MAX_EVENT_LOG: usize = 30;

/// Kind of workbench item dragged from a dock panel onto the board canvas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraggedItemKind {
    ProjectAsset(AssetId),
    LibraryItem(String),
    Collection(CollectionId),
}

/// Drag payload carried between dock panels and [`crate::canvas::BoardCanvasPanel`].
#[derive(Debug, Clone)]
pub struct DraggedWorkbenchItem {
    pub kind: DraggedItemKind,
    pub label: String,
}

/// Floating pill rendered under the cursor while dragging a workbench item.
pub struct DragItemPreview {
    label: String,
}

impl DragItemPreview {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
        }
    }
}

impl Render for DragItemPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = MeraPalette::for_theme(cx.theme());
        div()
            .px_3()
            .py_1p5()
            .rounded(px(RADIUS_SM))
            .bg(palette.surface)
            .border_1()
            .border_color(palette.accent)
            .shadow_md()
            .text_xs()
            .font_medium()
            .text_color(palette.fg)
            .child(self.label.clone())
    }
}

pub struct AssetPlaced(pub BoardItemId, pub u64);
impl gpui_kit::EventEmitter<AssetPlaced> for BoardStore {}

/// Reactive GPUI entity mirroring the active project, project list, and board snapshot from [`HostBridge`].
pub struct BoardStore {
    bridge: Arc<HostBridge>,
    active_project_id: ProjectId,
    projects: Vec<ProjectDto>,
    items: Vec<BoardItem>,
    version: u64,
    project_epoch: u64,
    asset_epoch: u64,
    library_epoch: u64,
    collection_epoch: u64,
    storage_epoch: u64,
    mods_epoch: u64,
    scripts_epoch: u64,
    dispatch_error_seq: u64,
    can_undo: bool,
    can_redo: bool,
    selected_ids: BTreeSet<BoardItemId>,
    primary_selected: Option<BoardItemId>,
    event_log: VecDeque<String>,
    last_error: Option<String>,
    _event_task: Task<()>,
}

impl BoardStore {
    pub fn new(bridge: Arc<HostBridge>, cx: &mut Context<Self>) -> Self {
        let initial = bridge.snapshot_blocking().unwrap_or(BoardSnapshotData {
            version: 0,
            items: Vec::new(),
            can_undo: false,
            can_redo: false,
        });
        let active_project_id = bridge.active_project_id();
        let projects = bridge.list_projects().unwrap_or_default();

        let mut selected_ids = BTreeSet::new();
        let primary_selected = initial.items.first().map(|item| item.id().clone());
        if let Some(id) = &primary_selected {
            selected_ids.insert(id.clone());
        }

        let (tx, rx) = std::sync::mpsc::channel::<Event>();
        let mut bus_rx = bridge.subscribe_events();
        let lagged_project = active_project_id.clone();
        bridge.runtime().spawn(async move {
            loop {
                match bus_rx.recv().await {
                    Ok(ev) => {
                        if tx.send(ev).is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        let _ = tx.send(Event::document(
                            format!("board.lagged({skipped})"),
                            lagged_project.as_str(),
                            "board",
                            0,
                        ));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let rx = Arc::new(Mutex::new(rx));
        let bridge_for_task = Arc::clone(&bridge);
        let event_task = cx.spawn(async move |this, cx| {
            loop {
                let rx_bg = Arc::clone(&rx);
                let batch = cx
                    .background_executor()
                    .spawn(async move {
                        let Ok(guard) = rx_bg.lock() else {
                            return Vec::new();
                        };
                        let Ok(first) = guard.recv() else {
                            return Vec::new();
                        };
                        let mut events = vec![first];
                        while let Ok(next) = guard.try_recv() {
                            events.push(next);
                        }
                        events
                    })
                    .await;

                if batch.is_empty() {
                    break;
                }

                let active_id_str = bridge_for_task.active_project_id().as_str().to_owned();
                let need_reload = batch.iter().any(|ev| {
                    matches!(
                        ev,
                        Event::Document { kind, project_id, .. }
                        if kind == "board.changed" && project_id == &active_id_str
                            || kind.starts_with("board.lagged")
                    )
                });
                let collection_changed = batch.iter().any(|ev| {
                    matches!(
                        ev,
                        Event::Document { kind, project_id, .. }
                        if kind.starts_with("collection.") && project_id == &active_id_str
                    )
                });
                let library_changed = batch.iter().any(
                    |ev| matches!(ev, Event::Document { kind, .. } if kind.starts_with("library.")),
                );
                let mod_changed = batch
                    .iter()
                    .any(|ev| matches!(ev, Event::Mod { kind, .. } if kind.starts_with("mod.")));
                let mod_storage_changed = batch.iter().any(|ev| {
                    matches!(
                        ev,
                        Event::Mod { kind, .. }
                        if matches!(kind.as_str(), "mod.installed" | "mod.uninstalled")
                    )
                });
                let script_changed = batch.iter().any(|ev| {
                    matches!(
                        ev,
                        Event::Mod { kind, payload }
                        if kind.starts_with("script.")
                            && payload
                                .get("projectId")
                                .and_then(|v| v.as_str())
                                .is_none_or(|pid| pid == active_id_str)
                    )
                });

                let snapshot = if need_reload {
                    let b = Arc::clone(&bridge_for_task);
                    let project = ProjectId::new(active_id_str.clone());
                    Some(
                        cx.background_executor()
                            .spawn(async move { b.snapshot_for(project) })
                            .await,
                    )
                } else {
                    None
                };

                let updated = this.update(cx, |store, cx| {
                    for ev in batch {
                        let line = match ev {
                            Event::Document {
                                kind,
                                document_id,
                                version,
                                ..
                            } => format!("v{version} {kind} ({document_id})"),
                            Event::Run(run) => format!("run event: {run:?}"),
                            Event::Mod { kind, .. } => format!("mod event: {kind}"),
                        };
                        store.push_log(line);
                    }
                    if collection_changed {
                        store.collection_epoch = store.collection_epoch.saturating_add(1);
                    }
                    if library_changed {
                        store.library_epoch = store.library_epoch.saturating_add(1);
                    }
                    if mod_changed {
                        store.mods_epoch = store.mods_epoch.saturating_add(1);
                    }
                    if mod_storage_changed {
                        store.storage_epoch = store.storage_epoch.saturating_add(1);
                    }
                    if script_changed {
                        store.scripts_epoch = store.scripts_epoch.saturating_add(1);
                    }
                    if let Some(res) = snapshot
                        && store.active_project_id.as_str() == active_id_str
                    {
                        match res {
                            Ok(data) if data.version >= store.version => {
                                store.apply_snapshot(data, false)
                            }
                            Ok(_) => {}
                            Err(err) => store.last_error = Some(err.to_string()),
                        }
                    }
                    cx.notify();
                });

                if updated.is_err() {
                    break;
                }
            }
        });

        let mut log = VecDeque::new();
        log.push_front(format!(
            "bootstrapped `{}` v{} ({} items)",
            active_project_id.as_str(),
            initial.version,
            initial.items.len()
        ));

        Self {
            bridge,
            active_project_id,
            projects,
            items: initial.items,
            version: initial.version,
            project_epoch: 0,
            asset_epoch: 0,
            library_epoch: 0,
            collection_epoch: 0,
            storage_epoch: 0,
            mods_epoch: 0,
            scripts_epoch: 0,
            dispatch_error_seq: 0,
            can_undo: initial.can_undo,
            can_redo: initial.can_redo,
            selected_ids,
            primary_selected,
            event_log: log,
            last_error: None,
            _event_task: event_task,
        }
    }

    fn apply_snapshot(&mut self, data: BoardSnapshotData, clear_selection: bool) {
        self.version = data.version;
        self.items = data.items;
        self.can_undo = data.can_undo;
        self.can_redo = data.can_redo;
        if clear_selection {
            self.selected_ids.clear();
            self.primary_selected = None;
        } else {
            self.selected_ids
                .retain(|id| self.items.iter().any(|item| item.id() == id));
            if let Some(primary) = &self.primary_selected
                && !self.selected_ids.contains(primary)
            {
                self.primary_selected = self.selected_ids.iter().next().cloned();
            }
        }
        self.last_error = None;
    }

    pub(crate) fn push_log(&mut self, line: String) {
        self.event_log.push_front(line);
        while self.event_log.len() > MAX_EVENT_LOG {
            self.event_log.pop_back();
        }
    }

    pub fn bridge(&self) -> &Arc<HostBridge> {
        &self.bridge
    }

    pub fn active_project_id(&self) -> &ProjectId {
        &self.active_project_id
    }

    pub fn active_project(&self) -> Option<&ProjectDto> {
        let id = self.active_project_id.as_str();
        self.projects.iter().find(|p| p.id == id)
    }

    pub fn projects(&self) -> &[ProjectDto] {
        &self.projects
    }

    pub fn items(&self) -> &[BoardItem] {
        &self.items
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn project_epoch(&self) -> u64 {
        self.project_epoch
    }

    pub fn asset_epoch(&self) -> u64 {
        self.asset_epoch
    }

    pub fn library_epoch(&self) -> u64 {
        self.library_epoch
    }

    pub fn collection_epoch(&self) -> u64 {
        self.collection_epoch
    }

    pub fn storage_epoch(&self) -> u64 {
        self.storage_epoch
    }

    pub fn mods_epoch(&self) -> u64 {
        self.mods_epoch
    }

    pub fn scripts_epoch(&self) -> u64 {
        self.scripts_epoch
    }

    pub fn dispatch_error_seq(&self) -> u64 {
        self.dispatch_error_seq
    }

    pub fn can_undo(&self) -> bool {
        self.can_undo
    }

    pub fn can_redo(&self) -> bool {
        self.can_redo
    }

    pub fn selected_ids(&self) -> &BTreeSet<BoardItemId> {
        &self.selected_ids
    }

    pub fn selection_count(&self) -> usize {
        self.selected_ids.len()
    }

    pub fn is_selected(&self, id: &BoardItemId) -> bool {
        self.selected_ids.contains(id)
    }

    pub fn selected_item(&self) -> Option<&BoardItem> {
        let id = self.primary_selected.as_ref()?;
        self.items.iter().find(|item| item.id() == id)
    }

    pub fn selected_items(&self) -> Vec<&BoardItem> {
        self.items
            .iter()
            .filter(|item| self.selected_ids.contains(item.id()))
            .collect()
    }

    pub fn event_log(&self) -> &VecDeque<String> {
        &self.event_log
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn notify_assets_changed(&mut self, cx: &mut Context<Self>) {
        self.asset_epoch = self.asset_epoch.saturating_add(1);
        self.storage_epoch = self.storage_epoch.saturating_add(1);
        cx.notify();
    }

    pub fn notify_library_changed(&mut self, cx: &mut Context<Self>) {
        self.library_epoch = self.library_epoch.saturating_add(1);
        self.storage_epoch = self.storage_epoch.saturating_add(1);
        cx.notify();
    }

    pub fn notify_mods_changed(&mut self, cx: &mut Context<Self>) {
        self.mods_epoch = self.mods_epoch.saturating_add(1);
        self.storage_epoch = self.storage_epoch.saturating_add(1);
        cx.notify();
    }

    pub fn notify_scripts_changed(&mut self, cx: &mut Context<Self>) {
        self.scripts_epoch = self.scripts_epoch.saturating_add(1);
        cx.notify();
    }

    pub fn persist_theme_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        if let Err(err) = prefs::save_theme_preference(self.bridge.app_data_dir(), mode) {
            self.last_error = Some(format!("Failed to save theme preference: {err}"));
            self.push_log(format!("error: theme save failed: {err}"));
            cx.notify();
        }
    }

    pub fn select(&mut self, id: Option<BoardItemId>, cx: &mut Context<Self>) {
        self.selected_ids.clear();
        self.primary_selected = id.clone();
        if let Some(id) = id {
            self.selected_ids.insert(id);
        }
        cx.notify();
    }

    pub fn toggle_select(&mut self, id: BoardItemId, cx: &mut Context<Self>) {
        if self.selected_ids.contains(&id) {
            self.selected_ids.remove(&id);
            if self.primary_selected.as_ref() == Some(&id) {
                self.primary_selected = self.selected_ids.iter().next().cloned();
            }
        } else {
            self.selected_ids.insert(id.clone());
            self.primary_selected = Some(id);
        }
        cx.notify();
    }

    pub fn select_set(
        &mut self,
        ids: BTreeSet<BoardItemId>,
        primary: Option<BoardItemId>,
        cx: &mut Context<Self>,
    ) {
        self.selected_ids = ids;
        self.primary_selected = primary
            .filter(|id| self.selected_ids.contains(id))
            .or_else(|| self.selected_ids.iter().next().cloned());
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.selected_ids = self.items.iter().map(|item| item.id().clone()).collect();
        if self
            .primary_selected
            .as_ref()
            .is_none_or(|id| !self.selected_ids.contains(id))
        {
            self.primary_selected = self.items.first().map(|item| item.id().clone());
        }
        cx.notify();
    }

    pub fn switch_project(&mut self, project_id: String, cx: &mut Context<Self>) {
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    bridge.set_active_project(&project_id)?;
                    let projects = bridge.list_projects()?;
                    let snapshot = bridge.snapshot_blocking()?;
                    let active_id = bridge.active_project_id();
                    Ok::<_, mera_app_host::AppHostError>((active_id, projects, snapshot))
                })
                .await;

            _ = this.update(cx, |store, cx| {
                match result {
                    Ok((active_id, projects, snapshot)) => {
                        store.active_project_id = active_id.clone();
                        store.projects = projects;
                        store.project_epoch = store.project_epoch.saturating_add(1);
                        store.asset_epoch = store.asset_epoch.saturating_add(1);
                        store.collection_epoch = store.collection_epoch.saturating_add(1);
                        store.storage_epoch = store.storage_epoch.saturating_add(1);
                        store.scripts_epoch = store.scripts_epoch.saturating_add(1);
                        store.apply_snapshot(snapshot, true);
                        store.push_log(format!("switched to project `{}`", active_id.as_str()));
                    }
                    Err(err) => {
                        store.last_error = Some(err.to_string());
                        store.push_log(format!("error: switch project failed: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn create_and_switch_project(
        &mut self,
        name: String,
        description: String,
        cx: &mut Context<Self>,
    ) {
        let trimmed_name = name.trim().to_owned();
        if trimmed_name.is_empty() {
            self.last_error = Some("Project name cannot be empty.".to_owned());
            cx.notify();
            return;
        }
        let bridge = Arc::clone(&self.bridge);
        let desc = description.trim().to_owned();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let existing = bridge.list_projects()?;
                    let project_id = slugify_project_id(&trimmed_name, &existing);
                    bridge.create_project(
                        project_id.clone(),
                        ProjectMetadataInputDto {
                            name: trimmed_name,
                            description: desc,
                            created_at: None,
                            updated_at: None,
                        },
                    )?;
                    bridge.set_active_project(&project_id)?;
                    let projects = bridge.list_projects()?;
                    let snapshot = bridge.snapshot_blocking()?;
                    let active_id = bridge.active_project_id();
                    Ok::<_, mera_app_host::AppHostError>((active_id, projects, snapshot))
                })
                .await;

            _ = this.update(cx, |store, cx| {
                match result {
                    Ok((active_id, projects, snapshot)) => {
                        store.active_project_id = active_id.clone();
                        store.projects = projects;
                        store.project_epoch = store.project_epoch.saturating_add(1);
                        store.asset_epoch = store.asset_epoch.saturating_add(1);
                        store.collection_epoch = store.collection_epoch.saturating_add(1);
                        store.storage_epoch = store.storage_epoch.saturating_add(1);
                        store.scripts_epoch = store.scripts_epoch.saturating_add(1);
                        store.apply_snapshot(snapshot, true);
                        store.push_log(format!("created & switched to `{}`", active_id.as_str()));
                    }
                    Err(err) => {
                        store.last_error = Some(err.to_string());
                        store.push_log(format!("error: create project failed: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn rename_project(
        &mut self,
        project_id: String,
        name: String,
        description: String,
        cx: &mut Context<Self>,
    ) {
        let trimmed_name = name.trim().to_owned();
        if trimmed_name.is_empty() {
            self.last_error = Some("Project name cannot be empty.".to_owned());
            cx.notify();
            return;
        }
        let bridge = Arc::clone(&self.bridge);
        let desc = description.trim().to_owned();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    bridge.update_project(
                        &project_id,
                        ProjectMetadataInputDto {
                            name: trimmed_name,
                            description: desc,
                            created_at: None,
                            updated_at: None,
                        },
                    )?;
                    bridge.list_projects()
                })
                .await;

            _ = this.update(cx, |store, cx| {
                match result {
                    Ok(projects) => {
                        store.projects = projects;
                        store.last_error = None;
                        store.push_log("updated project metadata".to_owned());
                    }
                    Err(err) => {
                        store.last_error = Some(err.to_string());
                        store.push_log(format!("error: rename project failed: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn delete_project(&mut self, project_id: String, cx: &mut Context<Self>) {
        let bridge = Arc::clone(&self.bridge);
        let prev_active = self.active_project_id.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    bridge.delete_project(&project_id)?;
                    let projects = bridge.list_projects()?;
                    let active_id = bridge.active_project_id();
                    let snapshot = bridge.snapshot_blocking()?;
                    Ok::<_, mera_app_host::AppHostError>((
                        project_id, active_id, projects, snapshot,
                    ))
                })
                .await;

            _ = this.update(cx, |store, cx| {
                match result {
                    Ok((deleted_id, active_id, projects, snapshot)) => {
                        let switched = active_id != prev_active;
                        store.active_project_id = active_id.clone();
                        store.projects = projects;
                        store.storage_epoch = store.storage_epoch.saturating_add(1);
                        if switched {
                            store.project_epoch = store.project_epoch.saturating_add(1);
                            store.asset_epoch = store.asset_epoch.saturating_add(1);
                            store.collection_epoch = store.collection_epoch.saturating_add(1);
                            store.scripts_epoch = store.scripts_epoch.saturating_add(1);
                            store.apply_snapshot(snapshot, true);
                        }
                        store.push_log(format!("deleted project `{deleted_id}`"));
                    }
                    Err(err) => {
                        store.last_error = Some(err.to_string());
                        store.push_log(format!("error: delete project failed: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn add_note(&mut self, x: i64, y: i64, content: String, cx: &mut Context<Self>) {
        self.dispatch_bg(cx, move |bridge| bridge.add_note(x, y, content));
    }

    pub fn add_note_sized(
        &mut self,
        x: i64,
        y: i64,
        width: i64,
        height: i64,
        content: String,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_bg(cx, move |bridge| {
            bridge.add_note_sized(x, y, width, height, content)
        });
    }

    pub fn move_items(&mut self, moves: Vec<(BoardItemId, i64, i64)>, cx: &mut Context<Self>) {
        if moves.is_empty() {
            return;
        }
        self.dispatch_bg(cx, move |bridge| bridge.move_items(moves));
    }

    pub fn update_note(&mut self, id: BoardItemId, content: String, cx: &mut Context<Self>) {
        let project = self.active_project_id.clone();
        let version = self.version;
        self.dispatch_bg(cx, move |bridge| {
            bridge.update_note(&project, version, id, content)
        });
    }

    pub fn remove_selected(&mut self, cx: &mut Context<Self>) {
        if self.selected_ids.is_empty() {
            return;
        }
        let ids: Vec<BoardItemId> = self.selected_ids.iter().cloned().collect();
        self.dispatch_bg(cx, move |bridge| bridge.remove_items(ids));
    }

    pub fn spawn_stress_notes(&mut self, count: usize, cx: &mut Context<Self>) {
        self.dispatch_bg(cx, move |bridge| bridge.spawn_stress_notes(count));
    }

    pub fn undo(&mut self, cx: &mut Context<Self>) {
        self.dispatch_bg(cx, |bridge| bridge.undo().map(|_| ()));
    }

    pub fn redo(&mut self, cx: &mut Context<Self>) {
        self.dispatch_bg(cx, |bridge| bridge.redo().map(|_| ()));
    }

    pub fn place_asset(&mut self, asset_id: AssetId, x: i64, y: i64, cx: &mut Context<Self>) {
        self.place_media(cx, move |bridge, project| {
            bridge.place_asset_on_board(project, asset_id, x, y)
        });
    }

    pub fn place_library_items(
        &mut self,
        item_ids: Vec<String>,
        x: i64,
        y: i64,
        name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.place_media(cx, move |bridge, project| {
            bridge.place_library_items_on_board(project, item_ids, x, y, name)
        });
    }

    fn place_media(
        &self,
        cx: &mut Context<Self>,
        op: impl FnOnce(&HostBridge, &ProjectId) -> Result<BoardItemId, mera_app_host::AppHostError>
        + Send
        + 'static,
    ) {
        let bridge = Arc::clone(&self.bridge);
        let project = self.active_project_id.clone();
        let epoch = self.project_epoch;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let id = op(&bridge, &project)?;
                    bridge.snapshot_for(project).map(|snapshot| (id, snapshot))
                })
                .await;
            _ = this.update(cx, |store, cx| {
                if store.project_epoch != epoch {
                    return;
                }
                match result {
                    Ok((id, snapshot)) => {
                        if snapshot.version >= store.version {
                            store.apply_snapshot(snapshot, false);
                        }
                        store.collection_epoch = store.collection_epoch.saturating_add(1);
                        store.notify_assets_changed(cx);
                        if store.items.iter().any(|i| i.id() == &id) {
                            cx.emit(AssetPlaced(id, epoch));
                        }
                    }
                    Err(err) => {
                        store.last_error = Some(err.to_string());
                        store.push_log(format!("error: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn place_collection(
        &mut self,
        collection_id: CollectionId,
        x: i64,
        y: i64,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_bg(cx, move |bridge| {
            bridge.place_collection_on_board(collection_id, x, y)
        });
    }

    pub fn create_collection(
        &mut self,
        name: String,
        asset_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.create_collection(name, asset_ids) })
                .await;
            _ = this.update(cx, |store, cx| {
                match result {
                    Ok(_) => {
                        store.collection_epoch = store.collection_epoch.saturating_add(1);
                        store.last_error = None;
                        store.push_log("created collection on board".to_owned());
                    }
                    Err(err) => {
                        store.last_error = Some(err.to_string());
                        store.push_log(format!("error: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn invoke_operation(
        &mut self,
        name: String,
        input: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        let bridge = Arc::clone(&self.bridge);
        let op_name = name.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.invoke_operation(name, input) })
                .await;
            _ = this.update(cx, |store, cx| {
                match result {
                    Ok(res) => {
                        store.asset_epoch = store.asset_epoch.saturating_add(1);
                        store.library_epoch = store.library_epoch.saturating_add(1);
                        store.collection_epoch = store.collection_epoch.saturating_add(1);
                        store.storage_epoch = store.storage_epoch.saturating_add(1);
                        store.last_error = None;
                        let summary = serde_json::to_string(&res.output).unwrap_or_default();
                        let truncated: String = summary.chars().take(160).collect();
                        store.push_log(format!("op `{op_name}` ok: {truncated}"));
                    }
                    Err(err) => {
                        store.last_error = Some(err.to_string());
                        store.push_log(format!("op `{op_name}` error: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn dispatch_bg<F>(&self, cx: &mut Context<Self>, op: F)
    where
        F: FnOnce(&HostBridge) -> Result<(), mera_app_host::AppHostError> + Send + 'static,
    {
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { op(&bridge) })
                .await;
            if let Err(err) = result {
                let _ = this.update(cx, |store, cx| {
                    store.dispatch_error_seq = store.dispatch_error_seq.wrapping_add(1);
                    store.last_error = Some(err.to_string());
                    store.push_log(format!("error: {err}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

pub fn note_preview(item: &BoardItem) -> &str {
    match item.kind() {
        BoardItemKind::Note { content } => content.as_str(),
        kind => kind.label(),
    }
}
