use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use gpui_kit::{App, Context, Task};
use mera_core::board::{BoardItem, BoardItemKind};
use mera_core::event::Event;
use mera_core::model::BoardItemId;

use crate::bridge::{BoardSnapshotData, HostBridge};

const MAX_EVENT_LOG: usize = 30;

/// Reactive GPUI entity mirroring the active board snapshot from [`HostBridge`].
pub struct BoardStore {
    bridge: Arc<HostBridge>,
    items: Vec<BoardItem>,
    version: u64,
    collection_epoch: u64,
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

        let mut selected_ids = BTreeSet::new();
        let primary_selected = initial.items.first().map(|item| item.id().clone());
        if let Some(id) = &primary_selected {
            selected_ids.insert(id.clone());
        }

        let (tx, rx) = std::sync::mpsc::channel::<Event>();
        let mut bus_rx = bridge.subscribe_events();
        let lagged_project = bridge.active_project_id();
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

                let need_reload = batch.iter().any(|ev| matches!(ev, Event::Document { .. }));
                let collection_changed = batch.iter().any(|ev| {
                    matches!(ev, Event::Document { kind, .. } if kind.starts_with("collection."))
                });

                let snapshot = if need_reload {
                    let b = Arc::clone(&bridge_for_task);
                    Some(
                        cx.background_executor()
                            .spawn(async move { b.snapshot_blocking() })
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
                    if let Some(res) = snapshot {
                        match res {
                            Ok(data) => store.apply_snapshot(data),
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
            "bootstrapped v{} ({} items)",
            initial.version,
            initial.items.len()
        ));

        Self {
            bridge,
            items: initial.items,
            version: initial.version,
            collection_epoch: 0,
            can_undo: initial.can_undo,
            can_redo: initial.can_redo,
            selected_ids,
            primary_selected,
            event_log: log,
            last_error: None,
            _event_task: event_task,
        }
    }

    fn apply_snapshot(&mut self, data: BoardSnapshotData) {
        self.version = data.version;
        self.items = data.items;
        self.can_undo = data.can_undo;
        self.can_redo = data.can_redo;
        self.selected_ids
            .retain(|id| self.items.iter().any(|item| item.id() == id));
        if let Some(primary) = &self.primary_selected
            && !self.selected_ids.contains(primary)
        {
            self.primary_selected = self.selected_ids.iter().next().cloned();
        }
        self.last_error = None;
    }

    fn push_log(&mut self, line: String) {
        self.event_log.push_front(line);
        while self.event_log.len() > MAX_EVENT_LOG {
            self.event_log.pop_back();
        }
    }

    pub fn bridge(&self) -> &Arc<HostBridge> {
        &self.bridge
    }

    pub fn items(&self) -> &[BoardItem] {
        &self.items
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn collection_epoch(&self) -> u64 {
        self.collection_epoch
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

    pub fn event_log(&self) -> &VecDeque<String> {
        &self.event_log
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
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

    pub fn add_note(&mut self, x: i64, y: i64, content: String, cx: &mut Context<Self>) {
        self.dispatch_bg(cx, move |bridge| bridge.add_note(x, y, content));
    }

    pub fn move_items(&mut self, moves: Vec<(BoardItemId, i64, i64)>, cx: &mut Context<Self>) {
        if moves.is_empty() {
            return;
        }
        self.dispatch_bg(cx, move |bridge| bridge.move_items(moves));
    }

    pub fn update_note(&mut self, id: BoardItemId, content: String, cx: &mut Context<Self>) {
        self.dispatch_bg(cx, move |bridge| bridge.update_note(id, content));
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

pub fn format_item_summary(item: &BoardItem, _cx: &App) -> String {
    let first_line = match item.kind() {
        BoardItemKind::Note { content } => content.lines().next().unwrap_or("(empty)"),
        BoardItemKind::AssetRef { artifact_id } => artifact_id.as_str(),
        BoardItemKind::Collection { collection_id } => collection_id.as_str(),
        BoardItemKind::WorkflowRef { workflow_id } => workflow_id.as_str(),
        BoardItemKind::RunRef { run_id } => run_id.as_str(),
    };
    format!(
        "[{}] {} ({}, {})",
        item.kind().label(),
        first_line,
        item.position().x,
        item.position().y
    )
}
