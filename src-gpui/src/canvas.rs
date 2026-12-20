use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, EventEmitter, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, KeyDownEvent, KeyUpEvent, MouseButton,
    ObjectFit, ParentElement as _, Pixels, Point, Render, ScrollEvent, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Subscription, Window, canvas,
    div, fill, img, point, px, size,
};
use mera_core::board::{BoardItem, BoardItemKind};
use mera_core::model::BoardItemId;

use crate::bridge::AssetResolution;
use crate::panels::WhenBg as _;
use crate::state::{BoardStore, DraggedItemKind, DraggedWorkbenchItem};
use crate::theme::{
    CANVAS_GRID_SPACING, FONT_SIZE_CAPTION, FONT_SIZE_UI, INSPECTOR_WIDTH, MeraPalette, RADIUS_LG,
    RADIUS_MD, RADIUS_SHELL_INNER, RADIUS_SM, RADIUS_XS, ShellRoute,
};
use crate::thumbnails::{
    AssetLookupState, AssetRegistry, BoundedImageCache, CollectionLookupState,
};

const MIN_ZOOM: f32 = 0.25;
const MAX_ZOOM: f32 = 2.0;
const CULL_MARGIN_WORLD: f32 = 120.0;
const FIT_PADDING_SCREEN: f32 = 48.0;
const COMPACT_LOD_ZOOM: f32 = 0.45;
const MARQUEE_MIN_DRAG_WORLD: f32 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CanvasTool {
    #[default]
    Select,
    Pan,
}

#[derive(Debug, Clone, Copy)]
pub struct Viewport {
    pub offset_x: f32,
    pub offset_y: f32,
    pub zoom: f32,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            offset_x: 40.0,
            offset_y: 60.0,
            zoom: 1.0,
        }
    }
}

impl Viewport {
    pub fn world_to_screen(&self, wx: f32, wy: f32) -> (f32, f32) {
        (
            wx * self.zoom + self.offset_x,
            wy * self.zoom + self.offset_y,
        )
    }

    pub fn screen_to_world(&self, sx: f32, sy: f32) -> (f32, f32) {
        (
            (sx - self.offset_x) / self.zoom,
            (sy - self.offset_y) / self.zoom,
        )
    }

    pub fn zoom_at(&mut self, local_x: f32, local_y: f32, factor: f32) {
        let new_zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        if (new_zoom - self.zoom).abs() < f32::EPSILON {
            return;
        }
        let (wx, wy) = self.screen_to_world(local_x, local_y);
        self.zoom = new_zoom;
        self.offset_x = local_x - wx * self.zoom;
        self.offset_y = local_y - wy * self.zoom;
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Check whether a world-space rectangle overlaps the visible viewport plus `CULL_MARGIN_WORLD`.
    pub fn is_rect_visible(
        &self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        view_w: f32,
        view_h: f32,
    ) -> bool {
        if view_w <= 1.0 || view_h <= 1.0 {
            return true;
        }
        let (left, top) = self.screen_to_world(0.0, 0.0);
        let (right, bottom) = self.screen_to_world(view_w, view_h);

        x + w >= left - CULL_MARGIN_WORLD
            && x <= right + CULL_MARGIN_WORLD
            && y + h >= top - CULL_MARGIN_WORLD
            && y <= bottom + CULL_MARGIN_WORLD
    }

    /// Fit all provided items comfortably inside `(view_w, view_h)`, or reset if empty.
    pub fn fit_items(&mut self, items: &[BoardItem], view_w: f32, view_h: f32) {
        if items.is_empty() || view_w <= 1.0 || view_h <= 1.0 {
            self.reset();
            return;
        }

        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;

        for item in items {
            let x = item.position().x as f32;
            let y = item.position().y as f32;
            let w = item.size().width as f32;
            let h = item.size().height as f32;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x + w);
            max_y = max_y.max(y + h);
        }

        let world_w = (max_x - min_x).max(1.0);
        let world_h = (max_y - min_y).max(1.0);
        let avail_w = (view_w - FIT_PADDING_SCREEN * 2.0).max(64.0);
        let avail_h = (view_h - FIT_PADDING_SCREEN * 2.0).max(64.0);
        let zoom = (avail_w / world_w)
            .min(avail_h / world_h)
            .clamp(MIN_ZOOM, 1.0);

        let center_wx = (min_x + max_x) * 0.5;
        let center_wy = (min_y + max_y) * 0.5;

        self.zoom = zoom;
        self.offset_x = view_w * 0.5 - center_wx * zoom;
        self.offset_y = view_h * 0.5 - center_wy * zoom;
    }
}

fn usable_width(width: f32, open: bool) -> f32 {
    if open {
        (width - INSPECTOR_WIDTH - 24.).max(0.)
    } else {
        width
    }
}

fn free_position(
    size: (i64, i64),
    items: &[BoardItem],
    center: (i64, i64),
    span: (f32, f32),
) -> (i64, i64) {
    let (w, h) = size;
    let (x, y) = (center.0 - w / 2, center.1 - h / 2);
    let mut fallback = (x, y);
    let mut least = usize::MAX;
    for radius in 0i64..=6 {
        for row in -radius..=radius {
            for col in -radius..=radius {
                if row.abs().max(col.abs()) != radius {
                    continue;
                }
                let dx = col * (w + 16);
                let dy = row * (h + 16);
                if dx.abs() as f32 > ((span.0 - w as f32) / 2.).max(0.)
                    || dy.abs() as f32 > ((span.1 - h as f32) / 2.).max(0.)
                {
                    continue;
                }
                let (a, b) = (x + dx, y + dy);
                let overlaps = items
                    .iter()
                    .filter(|item| {
                        let p = item.position();
                        let size = item.size();
                        a < p.x.saturating_add(size.width as i64)
                            && a + w > p.x
                            && b < p.y.saturating_add(size.height as i64)
                            && b + h > p.y
                    })
                    .count();
                if overlaps == 0 {
                    return (a, b);
                }
                if overlaps < least {
                    least = overlaps;
                    fallback = (a, b);
                }
            }
        }
    }
    for step in 1..=32 {
        let pos = (fallback.0 + step * 24, fallback.1 + step * 24);
        if !items
            .iter()
            .any(|i| (i.position().x, i.position().y) == pos)
        {
            return pos;
        }
    }
    fallback
}

fn try_apply_initial_fit(
    pending_initial_fit: &mut bool,
    viewport: &mut Viewport,
    items: &[BoardItem],
    view_w: f32,
    view_h: f32,
) -> bool {
    if !*pending_initial_fit || view_w <= 1.0 || view_h <= 1.0 || items.is_empty() {
        return false;
    }
    viewport.fit_items(items, view_w, view_h);
    *pending_initial_fit = false;
    true
}

fn parse_show_fps_env(value: Option<&str>) -> bool {
    value.is_some_and(|raw| {
        let trimmed = raw.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
}

fn initial_show_fps() -> bool {
    parse_show_fps_env(std::env::var("MERA_GPUI_SHOW_FPS").ok().as_deref())
}

/// Normalize two corner points into `(min_x, min_y, max_x, max_y)`.
pub fn normalize_rect(a: (f32, f32), b: (f32, f32)) -> (f32, f32, f32, f32) {
    (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1))
}

/// Return the set of board item ids intersecting `rect_world = (min_x, min_y, max_x, max_y)`.
pub fn marquee_hit_test(
    items: &[BoardItem],
    rect_world: (f32, f32, f32, f32),
) -> BTreeSet<BoardItemId> {
    let (rx0, ry0, rx1, ry1) = rect_world;
    items
        .iter()
        .filter(|item| {
            let ix0 = item.position().x as f32;
            let iy0 = item.position().y as f32;
            let ix1 = ix0 + item.size().width as f32;
            let iy1 = iy0 + item.size().height as f32;
            ix1 >= rx0 && ix0 <= rx1 && iy1 >= ry0 && iy0 <= ry1
        })
        .map(|item| item.id().clone())
        .collect()
}

#[derive(Clone, Copy)]
struct CardLayout {
    is_locked: bool,
    is_compact: bool,
    font_px: f32,
    caption_px: f32,
    pad_px: f32,
}

#[derive(Clone, Copy)]
struct HudSnapshot {
    selection_count: usize,
    can_undo: bool,
    can_redo: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasShellEvent {
    Navigate(ShellRoute),
}

#[derive(Clone)]
enum DragState {
    Pan {
        last_window_pos: Point<Pixels>,
    },
    Marquee {
        start_world: (f32, f32),
        current_world: (f32, f32),
        additive: bool,
    },
    BatchMove {
        start_world: (f32, f32),
        items: Vec<(BoardItemId, (i64, i64))>,
        delta: (i64, i64),
        pending_narrow_id: Option<BoardItemId>,
    },
}

struct InlineNoteEditor {
    item_id: BoardItemId,
    state: Entity<TextareaState>,
    _sub: Subscription,
}

struct PendingMoveOverlay {
    base_version: u64,
    base_error_seq: u64,
    positions: HashMap<BoardItemId, (i64, i64)>,
}

impl PendingMoveOverlay {
    fn should_clear(&self, current_version: u64, current_error_seq: u64) -> bool {
        current_version != self.base_version || current_error_seq != self.base_error_seq
    }
}

/// Interactive 2D infinite canvas panel rendering visible board items.
pub struct BoardCanvasPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    assets: Entity<AssetRegistry>,
    viewport: Viewport,
    tool: CanvasTool,
    space_held: bool,
    last_project_epoch: u64,
    last_collection_epoch: u64,
    bounds_cell: Rc<Cell<Bounds<Pixels>>>,
    pending_initial_fit: bool,
    inspector_open: bool,
    show_fps: bool,
    drag: Option<DragState>,
    pending_moves: Option<PendingMoveOverlay>,
    pending_select_from_ids: Option<BTreeSet<BoardItemId>>,
    editing: Option<InlineNoteEditor>,
    _subs: Vec<Subscription>,
}

impl BoardCanvasPanel {
    pub fn new(store: Entity<BoardStore>, cx: &mut Context<Self>) -> Self {
        let bridge = Arc::clone(store.read(cx).bridge());
        let assets = cx.new(|cx| AssetRegistry::new(bridge, cx));
        let store_sub =
            cx.observe(&store, |this, store, cx| {
                let (
                    project_epoch,
                    collection_epoch,
                    board_version,
                    error_seq,
                    has_items,
                    new_item_id,
                ) = {
                    let s = store.read(cx);
                    let new_id = this.pending_select_from_ids.as_ref().and_then(|prev_ids| {
                        s.items()
                            .iter()
                            .rev()
                            .find(|item| !prev_ids.contains(item.id()))
                            .map(|item| item.id().clone())
                    });
                    (
                        s.project_epoch(),
                        s.collection_epoch(),
                        s.version(),
                        s.dispatch_error_seq(),
                        !s.items().is_empty(),
                        new_id,
                    )
                };
                if let Some(new_id) = new_item_id {
                    this.pending_select_from_ids = None;
                    let store_entity = store.clone();
                    cx.defer(move |cx| {
                        store_entity.update(cx, |s, cx| s.select(Some(new_id), cx));
                    });
                }
                if project_epoch != this.last_project_epoch {
                    this.last_project_epoch = project_epoch;
                    this.last_collection_epoch = collection_epoch;
                    this.drag = None;
                    this.pending_moves = None;
                    this.pending_select_from_ids = None;
                    this.editing = None;
                    this.assets
                        .update(cx, |registry, cx| registry.invalidate_all(cx));
                    if has_items {
                        this.fit_to_view(cx);
                    } else {
                        this.reset_view(cx);
                    }
                } else {
                    if this
                        .pending_moves
                        .as_ref()
                        .is_some_and(|pending| pending.should_clear(board_version, error_seq))
                    {
                        this.pending_moves = None;
                    }
                    if collection_epoch != this.last_collection_epoch {
                        this.last_collection_epoch = collection_epoch;
                        this.assets
                            .update(cx, |registry, cx| registry.invalidate_collections(cx));
                    }
                }
                cx.notify();
            });
        let assets_sub = cx.observe(&assets, |_, _, cx| cx.notify());
        Self {
            focus_handle: cx.focus_handle(),
            store,
            assets,
            viewport: Viewport::default(),
            tool: CanvasTool::Select,
            space_held: false,
            last_project_epoch: 0,
            last_collection_epoch: 0,
            bounds_cell: Rc::new(Cell::new(Bounds::default())),
            pending_initial_fit: true,
            inspector_open: true,
            show_fps: initial_show_fps(),
            drag: None,
            pending_moves: None,
            pending_select_from_ids: None,
            editing: None,
            _subs: vec![store_sub, assets_sub],
        }
    }

    pub fn set_inspector_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.inspector_open != open {
            self.inspector_open = open;
            cx.notify();
        }
    }

    pub fn add_note_at_center(&mut self, cx: &mut Context<Self>) {
        let bounds = self.bounds_cell.get();
        let w = usable_width(bounds.size.width.into(), self.inspector_open);
        let h = f32::from(bounds.size.height);
        let (x, y) = free_position(
            (280, 140),
            self.store.read(cx).items(),
            self.viewport_center_world(),
            (w / self.viewport.zoom, h / self.viewport.zoom),
        );
        if w > 1. && h > 1. {
            let (sx, sy) = self
                .viewport
                .world_to_screen(x as f32 + 140., y as f32 + 70.);
            if sx < 0. || sy < 0. || sx > w || sy > h {
                self.viewport.offset_x += w / 2. - sx;
                self.viewport.offset_y += h / 2. - sy;
            }
        }
        let (prev_ids, count) = {
            let s = self.store.read(cx);
            let ids: BTreeSet<BoardItemId> =
                s.items().iter().map(|item| item.id().clone()).collect();
            (ids, s.items().len() + 1)
        };
        self.pending_select_from_ids = Some(prev_ids);
        self.store.update(cx, |store, cx| {
            store.add_note(x, y, format!("Note #{count}"), cx);
        });
    }

    pub fn media_center(&self, size: (i64, i64), cx: &gpui_kit::App) -> (i64, i64) {
        let (w, h) = self.bounds_size();
        let (x, y) = free_position(
            size,
            self.store.read(cx).items(),
            self.viewport_center_world(),
            (
                usable_width(w, self.inspector_open) / self.viewport.zoom,
                h / self.viewport.zoom,
            ),
        );
        (x + size.0 / 2, y + size.1 / 2)
    }

    pub fn viewport_center_world(&self) -> (i64, i64) {
        let b = self.bounds_cell.get();
        let center_x = usable_width(b.size.width.into(), self.inspector_open) * 0.5;
        let center_y = f32::from(b.size.height) * 0.5;
        if center_x <= 1.0 || center_y <= 1.0 {
            return (240, 180);
        }
        let (wx, wy) = self.viewport.screen_to_world(center_x, center_y);
        (wx.round() as i64, wy.round() as i64)
    }

    fn handle_canvas_drop(
        &mut self,
        dragged: &DraggedWorkbenchItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (lx, ly) = self.window_to_local(window.mouse_position());
        let (wx, wy) = self.viewport.screen_to_world(lx, ly);
        let x = wx.round() as i64;
        let y = wy.round() as i64;
        match &dragged.kind {
            DraggedItemKind::ProjectAsset(asset_id) => {
                let id = asset_id.clone();
                self.store
                    .update(cx, |store, cx| store.place_asset(id, x, y, cx));
            }
            DraggedItemKind::LibraryItem(item_id) => {
                let id = item_id.clone();
                self.store.update(cx, |store, cx| {
                    store.place_library_items(vec![id], x, y, None, cx)
                });
            }
            DraggedItemKind::Collection(col_id) => {
                let id = col_id.clone();
                self.store
                    .update(cx, |store, cx| store.place_collection(id, x, y, cx));
            }
        }
    }

    pub fn toggle_fps(&mut self, cx: &mut Context<Self>) {
        self.show_fps = !self.show_fps;
        cx.notify();
    }

    pub fn reset_view(&mut self, cx: &mut Context<Self>) {
        self.pending_initial_fit = false;
        self.viewport.reset();
        cx.notify();
    }

    pub fn fit_to_view(&mut self, cx: &mut Context<Self>) {
        self.pending_initial_fit = false;
        let b = self.bounds_cell.get();
        let view_w = usable_width(b.size.width.into(), self.inspector_open);
        let view_h = f32::from(b.size.height);
        let items = self.store.read(cx).items().to_vec();
        self.viewport.fit_items(&items, view_w, view_h);
        cx.notify();
    }

    pub fn focus_items(&mut self, ids: &[BoardItemId], cx: &mut Context<Self>) {
        if ids.is_empty() {
            return;
        }
        let target_set: BTreeSet<BoardItemId> = ids.iter().cloned().collect();
        let matched: Vec<BoardItem> = self
            .store
            .read(cx)
            .items()
            .iter()
            .filter(|item| target_set.contains(item.id()))
            .cloned()
            .collect();
        if matched.is_empty() {
            return;
        }
        self.pending_initial_fit = false;
        let b = self.bounds_cell.get();
        let view_w = usable_width(b.size.width.into(), self.inspector_open);
        let view_h = f32::from(b.size.height);
        self.viewport.fit_items(&matched, view_w, view_h);
        let primary = matched.first().map(|item| item.id().clone());
        let selected: BTreeSet<BoardItemId> =
            matched.iter().map(|item| item.id().clone()).collect();
        self.store.update(cx, |store, cx| {
            store.select_set(selected, primary, cx);
        });
        cx.notify();
    }

    pub fn viewport_world_to_screen(&self, wx: f32, wy: f32) -> (f32, f32) {
        self.viewport.world_to_screen(wx, wy)
    }

    pub fn viewport_screen_to_world(&self, sx: f32, sy: f32) -> (f32, f32) {
        self.viewport.screen_to_world(sx, sy)
    }

    pub fn bounds_size(&self) -> (f32, f32) {
        let b = self.bounds_cell.get();
        (f32::from(b.size.width), f32::from(b.size.height))
    }

    pub fn zoom_by_step(&mut self, factor: f32, cx: &mut Context<Self>) {
        self.pending_initial_fit = false;
        let b = self.bounds_cell.get();
        let center_x = usable_width(b.size.width.into(), self.inspector_open) * 0.5;
        let center_y = f32::from(b.size.height) * 0.5;
        self.viewport.zoom_at(center_x, center_y, factor);
        cx.notify();
    }

    fn window_to_local(&self, pos: Point<Pixels>) -> (f32, f32) {
        let origin = self.bounds_cell.get().origin;
        (f32::from(pos.x - origin.x), f32::from(pos.y - origin.y))
    }

    fn start_inline_edit(
        &mut self,
        item_id: BoardItemId,
        initial: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx).placeholder("Edit note...");
            s.set_value(initial, window, cx);
            s
        });
        let focus = state.read(cx).focus_handle(cx);
        window.focus(&focus, cx);

        let sub = cx.subscribe(&state, |this, state, event: &InputEvent, cx| match event {
            InputEvent::Blur
            | InputEvent::PressEnter {
                secondary: true, ..
            } => {
                this.commit_inline_edit(Some(&state), cx);
            }
            _ => {}
        });

        self.editing = Some(InlineNoteEditor {
            item_id,
            state,
            _sub: sub,
        });
        cx.notify();
    }

    fn commit_inline_edit(
        &mut self,
        expected_state: Option<&Entity<TextareaState>>,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.editing.as_ref() else {
            return;
        };
        if let Some(expected) = expected_state
            && expected.entity_id() != editor.state.entity_id()
        {
            return;
        }
        let editor = self.editing.take().expect("checked");
        let content = editor.state.read(cx).value().to_string();
        let item_id = editor.item_id;
        self.store.update(cx, |store, cx| {
            store.update_note(item_id, content, cx);
        });
        cx.notify();
    }

    fn cancel_inline_edit(&mut self, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            cx.notify();
        }
    }

    fn effective_position(&self, item: &BoardItem) -> (i64, i64) {
        if let Some(DragState::BatchMove { items, delta, .. }) = &self.drag
            && let Some((_, start_pos)) = items.iter().find(|(id, _)| id == item.id())
        {
            return (start_pos.0 + delta.0, start_pos.1 + delta.1);
        }
        if let Some(pending) = &self.pending_moves
            && let Some(&pos) = pending.positions.get(item.id())
        {
            return pos;
        }
        (item.position().x, item.position().y)
    }

    fn is_item_visible(&self, item: &BoardItem, view_w: f32, view_h: f32) -> bool {
        let (ix, iy) = self.effective_position(item);
        self.viewport.is_rect_visible(
            ix as f32,
            iy as f32,
            item.size().width as f32,
            item.size().height as f32,
            view_w,
            view_h,
        )
    }

    fn on_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_initial_fit = false;
        let delta = event.delta.pixel_delta(window.line_height());
        let dx = f32::from(delta.x);
        let dy = f32::from(delta.y);

        if event.modifiers.shift {
            self.viewport.offset_x += dx;
            self.viewport.offset_y += dy;
        } else {
            let (lx, ly) = self.window_to_local(event.position);
            let factor = (dy * 0.0028).exp();
            self.viewport.zoom_at(lx, ly, factor);
        }
        cx.notify();
    }

    fn on_canvas_mouse_down(
        &mut self,
        button: MouseButton,
        event: &gpui_kit::MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if self.editing.is_some() {
            self.commit_inline_edit(None, cx);
        }

        let pan_requested = button == MouseButton::Middle
            || self.tool == CanvasTool::Pan
            || self.space_held
            || event.modifiers.alt;

        if pan_requested {
            self.pending_initial_fit = false;
            self.drag = Some(DragState::Pan {
                last_window_pos: event.position,
            });
            cx.notify();
            return;
        }

        let additive = event.modifiers.shift || event.modifiers.secondary(cx);
        if !additive {
            self.store.update(cx, |store, cx| store.select(None, cx));
        }

        let (lx, ly) = self.window_to_local(event.position);
        let start_world = self.viewport.screen_to_world(lx, ly);
        self.drag = Some(DragState::Marquee {
            start_world,
            current_world: start_world,
            additive,
        });
        cx.notify();
    }

    fn on_mouse_move(&mut self, event: &gpui_kit::MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = &mut self.drag else {
            return;
        };
        match drag {
            DragState::Pan { last_window_pos } => {
                let dx = f32::from(event.position.x - last_window_pos.x);
                let dy = f32::from(event.position.y - last_window_pos.y);
                *last_window_pos = event.position;
                self.viewport.offset_x += dx;
                self.viewport.offset_y += dy;
                cx.notify();
            }
            DragState::Marquee { current_world, .. } => {
                let origin = self.bounds_cell.get().origin;
                let lx = f32::from(event.position.x - origin.x);
                let ly = f32::from(event.position.y - origin.y);
                *current_world = self.viewport.screen_to_world(lx, ly);
                cx.notify();
            }
            DragState::BatchMove {
                start_world, delta, ..
            } => {
                let origin = self.bounds_cell.get().origin;
                let lx = f32::from(event.position.x - origin.x);
                let ly = f32::from(event.position.y - origin.y);
                let (wx, wy) = self.viewport.screen_to_world(lx, ly);
                let dx = (wx - start_world.0).round() as i64;
                let dy = (wy - start_world.1).round() as i64;
                if *delta != (dx, dy) {
                    *delta = (dx, dy);
                    cx.notify();
                }
            }
        }
    }

    fn on_mouse_up(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        match drag {
            DragState::Pan { .. } => {}
            DragState::Marquee {
                start_world,
                current_world,
                additive,
            } => {
                let rect = normalize_rect(start_world, current_world);
                let rw = rect.2 - rect.0;
                let rh = rect.3 - rect.1;
                if rw >= MARQUEE_MIN_DRAG_WORLD || rh >= MARQUEE_MIN_DRAG_WORLD {
                    self.store.update(cx, |store, cx| {
                        let hits = marquee_hit_test(store.items(), rect);
                        let mut next = if additive {
                            store.selected_ids().clone()
                        } else {
                            BTreeSet::new()
                        };
                        let primary = hits.iter().next().cloned();
                        next.extend(hits);
                        store.select_set(next, primary, cx);
                    });
                }
            }
            DragState::BatchMove {
                items,
                delta,
                pending_narrow_id,
                ..
            } => {
                if delta != (0, 0) && !items.is_empty() {
                    let moves: Vec<(BoardItemId, i64, i64)> = items
                        .into_iter()
                        .map(|(id, (sx, sy))| (id, sx + delta.0, sy + delta.1))
                        .collect();
                    let (base_version, base_error_seq) = {
                        let s = self.store.read(cx);
                        (s.version(), s.dispatch_error_seq())
                    };
                    let positions: HashMap<BoardItemId, (i64, i64)> = moves
                        .iter()
                        .map(|(id, x, y)| (id.clone(), (*x, *y)))
                        .collect();
                    self.pending_moves = Some(PendingMoveOverlay {
                        base_version,
                        base_error_seq,
                        positions,
                    });
                    self.store.update(cx, |store, cx| {
                        store.move_items(moves, cx);
                    });
                } else if let Some(id) = pending_narrow_id {
                    self.store.update(cx, |store, cx| {
                        store.select(Some(id), cx);
                    });
                }
            }
        }
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;

        if self.editing.is_some() {
            if key == "escape" {
                self.cancel_inline_edit(cx);
                window.focus(&self.focus_handle, cx);
                cx.stop_propagation();
            }
            return;
        }

        if key == "space" && !mods.control && !mods.platform && !mods.alt {
            if !self.space_held {
                self.space_held = true;
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }

        let secondary = mods.secondary(cx);
        if secondary {
            match key {
                "z" if mods.shift => {
                    self.store.update(cx, |store, cx| store.redo(cx));
                    cx.stop_propagation();
                }
                "z" => {
                    self.store.update(cx, |store, cx| store.undo(cx));
                    cx.stop_propagation();
                }
                "y" => {
                    self.store.update(cx, |store, cx| store.redo(cx));
                    cx.stop_propagation();
                }
                "=" | "+" => {
                    self.zoom_by_step(1.25, cx);
                    cx.stop_propagation();
                }
                "-" => {
                    self.zoom_by_step(0.8, cx);
                    cx.stop_propagation();
                }
                "0" => {
                    self.fit_to_view(cx);
                    cx.stop_propagation();
                }
                "a" => {
                    self.store.update(cx, |store, cx| store.select_all(cx));
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }

        match key {
            "delete" | "backspace" => {
                self.store.update(cx, |store, cx| store.remove_selected(cx));
                cx.stop_propagation();
            }
            "escape" => {
                if self.drag.take().is_some() {
                    cx.notify();
                } else {
                    self.store.update(cx, |store, cx| store.select(None, cx));
                }
                cx.stop_propagation();
            }
            "v" => {
                self.tool = CanvasTool::Select;
                cx.notify();
                cx.stop_propagation();
            }
            "h" => {
                self.tool = CanvasTool::Pan;
                cx.notify();
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn on_key_up(&mut self, event: &KeyUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "space" && self.space_held {
            self.space_held = false;
            cx.notify();
        }
    }

    fn render_card(
        &self,
        item: &BoardItem,
        palette: &MeraPalette,
        is_selected: bool,
        is_editing: bool,
        image_cache: &Entity<BoundedImageCache>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let zoom = self.viewport.zoom;
        let item_id = item.id().clone();
        let (wx, wy) = self.effective_position(item);
        let (sx, sy) = self.viewport.world_to_screen(wx as f32, wy as f32);
        let sw = (item.size().width as f32) * zoom;
        let sh = (item.size().height as f32) * zoom;

        let font_px = (FONT_SIZE_UI * zoom).clamp(7.5, 24.0);
        let caption_px = (FONT_SIZE_CAPTION * zoom).clamp(7.0, 18.0);
        let is_compact = zoom < COMPACT_LOD_ZOOM;
        let is_locked = item.is_locked();
        let is_note = matches!(item.kind(), BoardItemKind::Note { .. });
        let pad_px = if is_note {
            (15.0 * zoom).clamp(4.0, 20.0)
        } else {
            (12.0 * zoom).clamp(3.0, 16.0)
        };
        let radius_px = (RADIUS_LG * zoom).clamp(4.0, 18.0);

        let card_bg = if is_note {
            palette.note
        } else {
            palette.surface
        };
        let card_border = if is_selected {
            palette.accent
        } else {
            palette.hair
        };

        let id_for_down = item_id.clone();
        let note_text_for_dbl = match item.kind() {
            BoardItemKind::Note { content } => content.clone(),
            _ => String::new(),
        };

        let layout = CardLayout {
            is_locked,
            is_compact,
            font_px,
            caption_px,
            pad_px,
        };
        let body = if is_editing {
            self.render_inline_note_editor(sh, cx)
        } else {
            match item.kind() {
                BoardItemKind::Note { content } => render_note_body(content, layout, palette),
                BoardItemKind::AssetRef { artifact_id } => {
                    let state = self
                        .assets
                        .update(cx, |reg, cx| reg.asset_state(artifact_id.as_str(), cx));
                    render_asset_body(artifact_id.as_str(), state, image_cache, layout, palette)
                }
                BoardItemKind::Collection { collection_id } => {
                    let col_state = self.assets.update(cx, |reg, cx| {
                        reg.collection_state(collection_id.as_str(), cx)
                    });
                    let preview_assets = match &col_state {
                        CollectionLookupState::Ready(Some(info)) => info
                            .preview_asset_ids
                            .iter()
                            .map(|aid| self.assets.update(cx, |reg, cx| reg.asset_state(aid, cx)))
                            .collect(),
                        _ => Vec::new(),
                    };
                    render_collection_body(
                        collection_id.as_str(),
                        col_state,
                        preview_assets,
                        image_cache,
                        is_locked,
                        is_compact,
                        font_px,
                        caption_px,
                        pad_px,
                        palette,
                    )
                }
                BoardItemKind::WorkflowRef { workflow_id } => render_reference_body(
                    "Workflow",
                    workflow_id.as_str(),
                    IconName::Boxes,
                    palette.tile,
                    palette.fg2,
                    is_locked,
                    is_compact,
                    font_px,
                    caption_px,
                    pad_px,
                    palette,
                ),
                BoardItemKind::RunRef { run_id } => render_reference_body(
                    "Run",
                    run_id.as_str(),
                    IconName::Play,
                    palette.ok.opacity(0.14),
                    palette.ok,
                    is_locked,
                    is_compact,
                    font_px,
                    caption_px,
                    pad_px,
                    palette,
                ),
            }
        };

        div()
            .id(SharedString::from(format!("card-{}", item_id.as_str())))
            .absolute()
            .left(px(sx))
            .top(px(sy))
            .w(px(sw))
            .h(px(sh))
            .bg(card_bg)
            .border(if is_selected { px(2.) } else { px(1.) })
            .border_color(card_border)
            .rounded(px(radius_px))
            .overflow_hidden()
            .flex()
            .flex_col()
            .shadow_sm()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    window.focus(&this.focus_handle, cx);

                    if this
                        .editing
                        .as_ref()
                        .is_some_and(|ed| ed.item_id == id_for_down)
                    {
                        return;
                    }
                    if this.editing.is_some() {
                        this.commit_inline_edit(None, cx);
                    }

                    if event.modifiers.shift || event.modifiers.secondary(cx) {
                        this.drag = None;
                        this.store.update(cx, |store, cx| {
                            store.toggle_select(id_for_down.clone(), cx);
                        });
                        return;
                    }

                    if event.click_count >= 2 && is_note && !is_locked {
                        this.drag = None;
                        this.store.update(cx, |store, cx| {
                            store.select(Some(id_for_down.clone()), cx);
                        });
                        this.start_inline_edit(
                            id_for_down.clone(),
                            note_text_for_dbl.clone(),
                            window,
                            cx,
                        );
                        return;
                    }

                    let was_multi_selected = this.store.update(cx, |store, cx| {
                        let already_selected = store.is_selected(&id_for_down);
                        let multi = already_selected && store.selection_count() > 1;
                        if !already_selected {
                            store.select(Some(id_for_down.clone()), cx);
                        }
                        multi
                    });

                    let draggable_items: Vec<(BoardItemId, (i64, i64))> = {
                        let store_ref = this.store.read(cx);
                        store_ref
                            .items()
                            .iter()
                            .filter(|candidate| {
                                store_ref.is_selected(candidate.id()) && !candidate.is_locked()
                            })
                            .map(|candidate| {
                                (candidate.id().clone(), this.effective_position(candidate))
                            })
                            .collect()
                    };

                    let (lx, ly) = this.window_to_local(event.position);
                    let start_world = this.viewport.screen_to_world(lx, ly);
                    this.drag = Some(DragState::BatchMove {
                        start_world,
                        items: draggable_items,
                        delta: (0, 0),
                        pending_narrow_id: was_multi_selected.then(|| id_for_down.clone()),
                    });
                    cx.notify();
                }),
            )
            .child(body)
            .into_any_element()
    }

    fn render_inline_note_editor(&self, card_screen_h: f32, cx: &mut Context<Self>) -> AnyElement {
        let editor_state = self.editing.as_ref().expect("editing").state.clone();
        div()
            .flex_1()
            .w_full()
            .min_h_0()
            .p(px(6.))
            .flex()
            .flex_col()
            .gap_1p5()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .child(Textarea::new(&editor_state).h(px((card_screen_h - 48.0).max(40.0)))),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_1()
                    .child(
                        Button::new("inline-cancel")
                            .xsmall()
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_inline_edit(cx);
                                window.focus(&this.focus_handle, cx);
                            })),
                    )
                    .child(
                        Button::new("inline-save")
                            .xsmall()
                            .primary()
                            .label("Save")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.commit_inline_edit(None, cx);
                                window.focus(&this.focus_handle, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_marquee_overlay(&self, palette: &MeraPalette) -> Option<AnyElement> {
        let Some(DragState::Marquee {
            start_world,
            current_world,
            ..
        }) = &self.drag
        else {
            return None;
        };
        let (wx0, wy0, wx1, wy1) = normalize_rect(*start_world, *current_world);
        if (wx1 - wx0) < MARQUEE_MIN_DRAG_WORLD && (wy1 - wy0) < MARQUEE_MIN_DRAG_WORLD {
            return None;
        }
        let (sx0, sy0) = self.viewport.world_to_screen(wx0, wy0);
        let (sx1, sy1) = self.viewport.world_to_screen(wx1, wy1);
        Some(
            div()
                .absolute()
                .left(px(sx0))
                .top(px(sy0))
                .w(px((sx1 - sx0).max(1.0)))
                .h(px((sy1 - sy0).max(1.0)))
                .bg(palette.accent.opacity(0.12))
                .border_1()
                .border_color(palette.accent)
                .rounded(px(3.))
                .into_any_element(),
        )
    }

    fn render_hud_icon_btn(
        id: &'static str,
        icon: IconName,
        active: bool,
        enabled: bool,
        palette: &MeraPalette,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id(id)
            .w(px(32.))
            .h(px(30.))
            .rounded(px(RADIUS_SM))
            .border_1()
            .border_color(if active {
                palette.accent_line
            } else {
                gpui_kit::transparent_black()
            })
            .when_bg(active, palette.accent_tint)
            .text_color(if !enabled {
                palette.fg4.opacity(0.6)
            } else if active {
                palette.accent
            } else {
                palette.fg2
            })
            .when(enabled, |el| {
                el.cursor_pointer()
                    .when(!active, |s| {
                        s.hover(|h| h.bg(palette.hover).text_color(palette.fg))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
            })
            .flex()
            .items_center()
            .justify_center()
            .child(Icon::new(icon).size(px(15.)))
            .into_any_element()
    }

    fn render_hud(
        &self,
        palette: &MeraPalette,
        hud: HudSnapshot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let plate_bg = palette.surface.opacity(0.96);
        let plate_border = palette.hair;
        let active_tool = if self.space_held {
            CanvasTool::Pan
        } else {
            self.tool
        };
        let HudSnapshot {
            selection_count,
            can_undo,
            can_redo,
        } = hud;

        let view_w = f32::from(self.bounds_cell.get().size.width);
        let (stack_hud, compact_hud) = hud_layout(view_w, self.inspector_open);

        let divider = || div().w(px(1.)).h(px(16.)).mx_0p5().bg(palette.hair);

        let left_pill = div()
            .id("canvas-hud-tools")
            .px_1p5()
            .py_1()
            .bg(plate_bg)
            .border_1()
            .border_color(plate_border)
            .rounded(px(RADIUS_LG))
            .shadow_md()
            .flex()
            .items_center()
            .gap_0p5()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(Self::render_hud_icon_btn(
                "hud-tool-select",
                IconName::MousePointer2,
                active_tool == CanvasTool::Select,
                true,
                palette,
                |this, window, cx| {
                    this.tool = CanvasTool::Select;
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                },
                cx,
            ))
            .child(Self::render_hud_icon_btn(
                "hud-tool-pan",
                IconName::Hand,
                active_tool == CanvasTool::Pan,
                true,
                palette,
                |this, window, cx| {
                    this.tool = CanvasTool::Pan;
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                },
                cx,
            ))
            .child(divider())
            .child(Self::render_hud_icon_btn(
                "hud-add-note",
                IconName::StickyNotePlus,
                false,
                true,
                palette,
                |this, window, cx| {
                    this.add_note_at_center(cx);
                    window.focus(&this.focus_handle, cx);
                },
                cx,
            ))
            .child(Self::render_hud_icon_btn(
                "hud-open-collections",
                IconName::Layers,
                false,
                true,
                palette,
                |_, _, cx| {
                    cx.emit(CanvasShellEvent::Navigate(ShellRoute::Collections));
                },
                cx,
            ))
            .child(Self::render_hud_icon_btn(
                "hud-open-assets",
                IconName::Images,
                false,
                true,
                palette,
                |_, _, cx| {
                    cx.emit(CanvasShellEvent::Navigate(ShellRoute::Assets));
                },
                cx,
            ))
            .child(divider())
            .child(Self::render_hud_icon_btn(
                "hud-undo",
                IconName::Undo2,
                false,
                can_undo,
                palette,
                |this, window, cx| {
                    this.store.update(cx, |store, cx| store.undo(cx));
                    window.focus(&this.focus_handle, cx);
                },
                cx,
            ))
            .child(Self::render_hud_icon_btn(
                "hud-redo",
                IconName::Redo2,
                false,
                can_redo,
                palette,
                |this, window, cx| {
                    this.store.update(cx, |store, cx| store.redo(cx));
                    window.focus(&this.focus_handle, cx);
                },
                cx,
            ))
            .when(selection_count > 0, |bar| {
                bar.child(divider())
                    .child(
                        div()
                            .px_2()
                            .py(px(3.))
                            .rounded(px(RADIUS_XS))
                            .bg(palette.accent_tint)
                            .text_xs()
                            .font_medium()
                            .text_color(palette.accent)
                            .child(if compact_hud {
                                format!("{selection_count} sel")
                            } else {
                                format!("{selection_count} selected")
                            }),
                    )
                    .child(
                        div()
                            .id("hud-delete-selected")
                            .w(px(28.))
                            .h(px(28.))
                            .rounded(px(RADIUS_SM))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(palette.fg2)
                            .hover(|s| s.bg(palette.err.opacity(0.12)).text_color(palette.err))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.store.update(cx, |store, cx| store.remove_selected(cx));
                                window.focus(&this.focus_handle, cx);
                            }))
                            .child(Icon::new(IconName::Trash).size(px(14.))),
                    )
            });

        let right_pill = div()
            .id("canvas-hud-zoom")
            .px_1p5()
            .py_1()
            .bg(plate_bg)
            .border_1()
            .border_color(plate_border)
            .rounded(px(RADIUS_LG))
            .shadow_md()
            .flex()
            .items_center()
            .gap_0p5()
            .text_xs()
            .text_color(palette.fg2)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id("hud-zoom-out")
                    .w(px(28.))
                    .h(px(28.))
                    .rounded(px(RADIUS_SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(palette.hover).text_color(palette.fg))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.zoom_by_step(0.8, cx);
                        window.focus(&this.focus_handle, cx);
                    }))
                    .child(Icon::new(IconName::Minus).size(px(14.))),
            )
            .child(
                div()
                    .id("hud-zoom-reset")
                    .h(px(28.))
                    .min_w(px(46.))
                    .px_1p5()
                    .rounded(px(RADIUS_SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(palette.hover).text_color(palette.fg))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .font_medium()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.reset_view(cx);
                        window.focus(&this.focus_handle, cx);
                    }))
                    .child(format!("{:.0}%", self.viewport.zoom * 100.0)),
            )
            .child(
                div()
                    .id("hud-zoom-in")
                    .w(px(28.))
                    .h(px(28.))
                    .rounded(px(RADIUS_SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(palette.hover).text_color(palette.fg))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.zoom_by_step(1.25, cx);
                        window.focus(&this.focus_handle, cx);
                    }))
                    .child(Icon::new(IconName::Plus).size(px(14.))),
            )
            .child(
                div()
                    .id("hud-zoom-fit")
                    .h(px(28.))
                    .px_2()
                    .rounded(px(RADIUS_SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(palette.hover).text_color(palette.fg))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .text_xs()
                    .font_medium()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.fit_to_view(cx);
                        window.focus(&this.focus_handle, cx);
                    }))
                    .child(Icon::new(IconName::Scan).size(px(13.)))
                    .child("Fit"),
            );

        let (first_pill, second_pill) = if stack_hud {
            (right_pill.into_any_element(), left_pill.into_any_element())
        } else {
            (left_pill.into_any_element(), right_pill.into_any_element())
        };
        div()
            .absolute()
            .bottom(px(16.))
            .left_0()
            .right_0()
            .px_2()
            .when(self.inspector_open, |el| el.pr(px(INSPECTOR_WIDTH + 24.0)))
            .flex()
            .when(stack_hud, |el| el.flex_col().items_center().gap_1p5())
            .when(!stack_hud, |el| el.justify_center().items_center().gap_3())
            .child(first_pill)
            .child(second_pill)
            .into_any_element()
    }
}

fn hud_layout(view_w: f32, inspector_open: bool) -> (bool, bool) {
    if view_w <= 1.0 {
        return (false, false);
    }
    let avail = view_w
        - if inspector_open {
            INSPECTOR_WIDTH + 24.0
        } else {
            16.0
        };
    (avail < 580.0, avail < 430.0)
}

fn lock_badge(palette: &MeraPalette, icon_px: f32) -> AnyElement {
    div()
        .flex_shrink_0()
        .text_color(palette.fg3)
        .child(Icon::new(IconName::Lock).size(px(icon_px)))
        .into_any_element()
}

fn render_note_body(content: &str, layout: CardLayout, palette: &MeraPalette) -> AnyElement {
    let CardLayout {
        is_locked,
        is_compact,
        font_px,
        caption_px,
        pad_px,
    } = layout;
    let icon_px = (caption_px * 1.05).clamp(8.0, 14.0);
    let body_px = (font_px * 0.94).clamp(7.0, 22.0);
    let trimmed = content.trim();

    if trimmed.is_empty() {
        return div()
            .flex_1()
            .w_full()
            .h_full()
            .p(px(pad_px))
            .flex()
            .flex_col()
            .gap(px((pad_px * 0.35).max(2.0)))
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(font_px))
                            .text_color(palette.fg3)
                            .child("Double-click to edit"),
                    )
                    .when(is_locked, |el| el.child(lock_badge(palette, icon_px))),
            )
            .into_any_element();
    }

    let (first_line, rest) = match content.split_once('\n') {
        Some((head, tail)) => (head.trim_end(), tail.trim_start_matches('\n')),
        None => (content, ""),
    };

    div()
        .flex_1()
        .w_full()
        .h_full()
        .p(px(pad_px))
        .flex()
        .flex_col()
        .gap(px((pad_px * 0.4).max(2.0)))
        .overflow_hidden()
        .child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(font_px))
                        .font_medium()
                        .text_color(palette.fg)
                        .child(first_line.to_owned()),
                )
                .when(is_locked, |el| el.child(lock_badge(palette, icon_px))),
        )
        .when(!is_compact && !rest.trim().is_empty(), |el| {
            el.child(
                div()
                    .flex_1()
                    .w_full()
                    .overflow_hidden()
                    .text_size(px(body_px))
                    .text_color(palette.fg2)
                    .child(rest.to_owned()),
            )
        })
        .into_any_element()
}

fn render_asset_body(
    artifact_id: &str,
    state: AssetLookupState,
    image_cache: &Entity<BoundedImageCache>,
    layout: CardLayout,
    palette: &MeraPalette,
) -> AnyElement {
    let CardLayout {
        is_locked,
        is_compact,
        caption_px,
        pad_px,
        ..
    } = layout;
    let icon_px = (caption_px * 1.15).clamp(8.0, 16.0);
    let inner_radius = (RADIUS_SM * (pad_px / 12.0)).clamp(2.0, 10.0);
    let badge_px = (caption_px * 0.85).clamp(6.0, 11.0);
    let (media_icon, media_badge, media_el) = match state {
        AssetLookupState::Pending => (
            IconName::FileImage,
            None,
            render_media_fallback(
                IconName::FileImage,
                "Loading…",
                is_compact,
                caption_px,
                palette,
            ),
        ),
        AssetLookupState::Ready(AssetResolution::Image { path, .. }) => {
            let fallback_id = artifact_id.to_owned();
            let fallback_fg = palette.fg3;
            let fallback_tile = palette.tile;
            let image = render_cached_image(
                path,
                image_cache,
                ObjectFit::Contain,
                fallback_id,
                fallback_tile,
                fallback_fg,
                is_compact,
                caption_px,
            );
            (IconName::FileImage, Some("Image".to_owned()), image)
        }
        AssetLookupState::Ready(AssetResolution::Text {
            snippet,
            media_type,
            ..
        }) => {
            let el = if is_compact {
                render_media_fallback(IconName::FileText, "Text", true, caption_px, palette)
            } else {
                div()
                    .size_full()
                    .overflow_hidden()
                    .p(px((pad_px * 0.75).max(3.0)))
                    .text_size(px((caption_px * 0.9).clamp(6.5, 13.0)))
                    .text_color(palette.fg2)
                    .child(if snippet.trim().is_empty() {
                        media_type.clone()
                    } else {
                        snippet
                    })
                    .into_any_element()
            };
            (IconName::FileText, Some("Text".to_owned()), el)
        }
        AssetLookupState::Ready(AssetResolution::Other { media_type, .. }) => {
            let kind = friendly_media_label(&media_type).to_owned();
            (
                IconName::FileBox,
                Some(kind.clone()),
                render_media_fallback(IconName::FileBox, &kind, is_compact, caption_px, palette),
            )
        }
        AssetLookupState::Ready(AssetResolution::Missing) => (
            IconName::ImageOff,
            Some("Missing".to_owned()),
            render_media_fallback(
                IconName::ImageOff,
                "Missing asset",
                is_compact,
                caption_px,
                palette,
            ),
        ),
    };

    div()
        .flex_1()
        .w_full()
        .h_full()
        .p(px(pad_px))
        .flex()
        .flex_col()
        .gap(px((pad_px * 0.65).max(2.0)))
        .overflow_hidden()
        .child(
            div()
                .relative()
                .flex_1()
                .w_full()
                .min_h_0()
                .rounded(px(inner_radius))
                .bg(palette.tile)
                .overflow_hidden()
                .flex()
                .items_center()
                .justify_center()
                .child(media_el)
                .when(is_locked, |el| {
                    el.child(
                        div()
                            .absolute()
                            .top(px(4.))
                            .right(px(4.))
                            .p(px(3.))
                            .rounded(px(4.))
                            .bg(palette.surface.opacity(0.9))
                            .child(lock_badge(palette, icon_px)),
                    )
                }),
        )
        .when(!is_compact, |el| {
            el.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .min_w_0()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(palette.fg3)
                            .child(Icon::new(media_icon).size(px(icon_px))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(caption_px))
                            .font_medium()
                            .text_color(palette.fg)
                            .child(artifact_id.to_owned()),
                    )
                    .when_some(media_badge, |row, label| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .px(px((pad_px * 0.45).max(3.0)))
                                .py(px(1.5))
                                .rounded(px((RADIUS_XS * (pad_px / 12.0)).max(2.0)))
                                .bg(palette.tile)
                                .text_size(px(badge_px))
                                .text_color(palette.fg2)
                                .child(label),
                        )
                    }),
            )
        })
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_cached_image(
    path: PathBuf,
    image_cache: &Entity<BoundedImageCache>,
    fit: ObjectFit,
    fallback_label: String,
    tile_bg: gpui_kit::Hsla,
    muted_fg: gpui_kit::Hsla,
    is_compact: bool,
    caption_px: f32,
) -> AnyElement {
    let icon_sz = (caption_px * 1.8).clamp(10.0, 26.0);
    let label_for_fallback = fallback_label.clone();
    img(path)
        .image_cache(image_cache)
        .size_full()
        .object_fit(fit)
        .with_loading(move || {
            div()
                .size_full()
                .bg(tile_bg)
                .flex()
                .items_center()
                .justify_center()
                .text_color(muted_fg)
                .child(Icon::new(IconName::FileImage).size(px(icon_sz)))
                .into_any_element()
        })
        .with_fallback(move || {
            div()
                .size_full()
                .bg(tile_bg)
                .p(px(4.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(2.))
                .text_color(muted_fg)
                .child(Icon::new(IconName::ImageOff).size(px(icon_sz)))
                .when(!is_compact, |el| {
                    el.child(
                        div()
                            .max_w_full()
                            .truncate()
                            .text_size(px(caption_px))
                            .child(label_for_fallback.clone()),
                    )
                })
                .into_any_element()
        })
        .into_any_element()
}

fn render_media_fallback(
    icon: IconName,
    label: &str,
    is_compact: bool,
    caption_px: f32,
    palette: &MeraPalette,
) -> AnyElement {
    let icon_sz = (caption_px * 1.8).clamp(10.0, 24.0);
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(3.))
        .p(px(4.))
        .text_color(palette.fg3)
        .child(Icon::new(icon).size(px(icon_sz)))
        .when(!is_compact, |el| {
            el.child(
                div()
                    .text_size(px(caption_px))
                    .max_w_full()
                    .truncate()
                    .child(label.to_owned()),
            )
        })
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_collection_body(
    collection_id: &str,
    state: CollectionLookupState,
    preview_assets: Vec<AssetLookupState>,
    image_cache: &Entity<BoundedImageCache>,
    is_locked: bool,
    is_compact: bool,
    font_px: f32,
    caption_px: f32,
    pad_px: f32,
    palette: &MeraPalette,
) -> AnyElement {
    let icon_px = (caption_px * 1.1).clamp(8.0, 15.0);
    let badge_sz = (pad_px * 2.2).clamp(12.0, 26.0);
    let inner_radius = (RADIUS_XS * (pad_px / 10.0)).clamp(2.0, 8.0);

    let (title, count_label) = match &state {
        CollectionLookupState::Pending => (collection_id.to_owned(), "Loading…".to_owned()),
        CollectionLookupState::Ready(Some(info)) => {
            let count = if info.slot_count == 1 {
                "1 asset".to_owned()
            } else {
                format!("{} assets", info.slot_count)
            };
            (info.name.clone(), count)
        }
        CollectionLookupState::Ready(None) => (collection_id.to_owned(), "0 assets".to_owned()),
    };

    let preview_grid = if preview_assets.is_empty() {
        div()
            .flex_1()
            .w_full()
            .min_h_0()
            .rounded(px(inner_radius))
            .bg(palette.tile)
            .flex()
            .items_center()
            .justify_center()
            .text_color(palette.fg3)
            .child(Icon::new(IconName::Layers).size(px((caption_px * 1.8).clamp(10.0, 22.0))))
            .into_any_element()
    } else if preview_assets.len() == 1 {
        div()
            .flex_1()
            .w_full()
            .min_h_0()
            .rounded(px(inner_radius))
            .bg(palette.tile)
            .overflow_hidden()
            .child(render_slot_tile(
                &preview_assets[0],
                image_cache,
                palette,
                caption_px,
            ))
            .into_any_element()
    } else {
        let mut tiles = Vec::with_capacity(4);
        for slot_state in preview_assets.iter().take(4) {
            tiles.push(
                div().w_1_2().h_1_2().p(px(1.)).child(
                    div()
                        .size_full()
                        .rounded(px((inner_radius * 0.6).max(2.0)))
                        .bg(palette.tile)
                        .overflow_hidden()
                        .child(render_slot_tile(
                            slot_state,
                            image_cache,
                            palette,
                            caption_px,
                        )),
                ),
            );
        }
        div()
            .flex_1()
            .w_full()
            .min_h_0()
            .flex()
            .flex_wrap()
            .overflow_hidden()
            .children(tiles)
            .into_any_element()
    };

    div()
        .flex_1()
        .w_full()
        .h_full()
        .p(px(pad_px))
        .flex()
        .flex_col()
        .gap(px((pad_px * 0.6).max(2.0)))
        .overflow_hidden()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(4.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .w(px(badge_sz))
                                .h(px(badge_sz))
                                .flex_shrink_0()
                                .rounded(px((RADIUS_XS * 0.8).max(3.0)))
                                .bg(palette.accent_tint)
                                .text_color(palette.accent)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(IconName::Layers).size(px(icon_px))),
                        )
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_size(px(font_px))
                                .font_semibold()
                                .text_color(palette.fg)
                                .child(title),
                        ),
                )
                .when(is_locked, |el| el.child(lock_badge(palette, icon_px))),
        )
        .child(preview_grid)
        .when(!is_compact, |el| {
            el.child(
                div().flex().items_center().child(
                    div()
                        .px(px((pad_px * 0.5).max(3.0)))
                        .py(px(1.5))
                        .rounded(px((RADIUS_XS * (pad_px / 12.0)).max(2.0)))
                        .bg(palette.tile)
                        .text_size(px((caption_px * 0.9).clamp(6.5, 13.0)))
                        .text_color(palette.fg2)
                        .child(count_label),
                ),
            )
        })
        .into_any_element()
}

fn render_slot_tile(
    state: &AssetLookupState,
    image_cache: &Entity<BoundedImageCache>,
    palette: &MeraPalette,
    caption_px: f32,
) -> AnyElement {
    match state {
        AssetLookupState::Ready(AssetResolution::Image { path, .. }) => render_cached_image(
            path.clone(),
            image_cache,
            ObjectFit::Cover,
            String::new(),
            palette.tile,
            palette.fg3,
            true,
            caption_px,
        ),
        AssetLookupState::Ready(AssetResolution::Text { snippet, .. }) => div()
            .size_full()
            .p(px(2.))
            .overflow_hidden()
            .text_size(px((caption_px * 0.75).clamp(6.0, 10.0)))
            .text_color(palette.fg3)
            .child(snippet.clone())
            .into_any_element(),
        AssetLookupState::Ready(AssetResolution::Missing) => div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(palette.fg3)
            .child(Icon::new(IconName::ImageOff).size(px((caption_px * 1.2).clamp(8.0, 16.0))))
            .into_any_element(),
        _ => div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(palette.fg3)
            .child(Icon::new(IconName::FileBox).size(px((caption_px * 1.2).clamp(8.0, 16.0))))
            .into_any_element(),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_reference_body(
    kind_label: &str,
    id_text: &str,
    icon: IconName,
    badge_bg: gpui_kit::Hsla,
    badge_fg: gpui_kit::Hsla,
    is_locked: bool,
    is_compact: bool,
    font_px: f32,
    caption_px: f32,
    pad_px: f32,
    palette: &MeraPalette,
) -> AnyElement {
    let icon_px = (caption_px * 1.15).clamp(8.0, 16.0);
    let badge_sz = (pad_px * 2.8).clamp(14.0, 32.0);
    div()
        .flex_1()
        .w_full()
        .h_full()
        .p(px(pad_px))
        .flex()
        .flex_col()
        .justify_between()
        .overflow_hidden()
        .child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .w(px(badge_sz))
                                .h(px(badge_sz))
                                .flex_shrink_0()
                                .rounded(px((RADIUS_MD * (pad_px / 10.0)).clamp(3.0, 10.0)))
                                .bg(badge_bg)
                                .text_color(badge_fg)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(icon).size(px(icon_px))),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(caption_px))
                                        .font_medium()
                                        .text_color(palette.fg2)
                                        .child(kind_label.to_owned()),
                                )
                                .when(!is_compact, |el| {
                                    el.child(
                                        div()
                                            .truncate()
                                            .text_size(px(font_px))
                                            .font_medium()
                                            .text_color(palette.fg)
                                            .child(id_text.to_owned()),
                                    )
                                }),
                        ),
                )
                .when(is_locked, |el| el.child(lock_badge(palette, icon_px))),
        )
        .into_any_element()
}

fn friendly_media_label(media_type: &str) -> &str {
    if media_type.starts_with("video/") {
        "Video"
    } else if media_type.starts_with("audio/") {
        "Audio"
    } else if media_type == "application/pdf" {
        "PDF"
    } else if media_type == "application/json" {
        "JSON"
    } else {
        "File"
    }
}

impl EventEmitter<CanvasShellEvent> for BoardCanvasPanel {}

impl Focusable for BoardCanvasPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for BoardCanvasPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = MeraPalette::for_theme(cx.theme());
        let dot_color = palette.grid;
        let image_cache = self.assets.read(cx).image_cache().clone();

        let (selection_count, can_undo, can_redo, selected_ids, items_snap) = {
            let store_snapshot = self.store.read(cx);
            (
                store_snapshot.selection_count(),
                store_snapshot.can_undo(),
                store_snapshot.can_redo(),
                store_snapshot.selected_ids().clone(),
                store_snapshot.items().to_vec(),
            )
        };

        let last_bounds = self.bounds_cell.get();
        let view_w = f32::from(last_bounds.size.width);
        let view_h = f32::from(last_bounds.size.height);

        try_apply_initial_fit(
            &mut self.pending_initial_fit,
            &mut self.viewport,
            &items_snap,
            usable_width(view_w, self.inspector_open),
            view_h,
        );

        let visible_items: Vec<BoardItem> = items_snap
            .iter()
            .filter(|item| self.is_item_visible(item, view_w, view_h))
            .cloned()
            .collect();
        let visible_count = visible_items.len();

        let viewport = self.viewport;
        let bounds_cell = Rc::clone(&self.bounds_cell);
        let pending_fit_retrigger = self.pending_initial_fit && !items_snap.is_empty();
        let view_id = cx.entity_id();
        let grid_canvas = canvas(
            move |bounds, window, _| {
                let prev = bounds_cell.get();
                bounds_cell.set(bounds);
                if pending_fit_retrigger
                    && f32::from(bounds.size.width) > 1.0
                    && f32::from(bounds.size.height) > 1.0
                    && (f32::from(prev.size.width) <= 1.0 || f32::from(prev.size.height) <= 1.0)
                {
                    window.on_next_frame(move |_, cx| cx.notify(view_id));
                }
            },
            move |bounds, _, window, _| {
                let mut world_step = CANVAS_GRID_SPACING;
                while world_step * viewport.zoom < 14.0 {
                    world_step *= 2.0;
                }
                let screen_step = world_step * viewport.zoom;
                let bw = f32::from(bounds.size.width);
                let bh = f32::from(bounds.size.height);

                let start_x = viewport.offset_x.rem_euclid(screen_step);
                let start_y = viewport.offset_y.rem_euclid(screen_step);
                let dot_sz = (1.8 * viewport.zoom).clamp(1.2, 2.6);

                let mut y = start_y;
                let corner = RADIUS_SHELL_INNER;
                while y < bh {
                    let mut x = start_x;
                    while x < bw {
                        let in_bottom_left = x < corner && y > bh - corner && {
                            let dx = corner - x;
                            let dy = y - (bh - corner);
                            dx * dx + dy * dy > corner * corner
                        };
                        let in_bottom_right = x > bw - corner && y > bh - corner && {
                            let dx = x - (bw - corner);
                            let dy = y - (bh - corner);
                            dx * dx + dy * dy > corner * corner
                        };
                        if !in_bottom_left && !in_bottom_right {
                            let dot_bounds = Bounds::new(
                                point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
                                size(px(dot_sz), px(dot_sz)),
                            );
                            window.paint_quad(fill(dot_bounds, dot_color));
                        }
                        x += screen_step;
                    }
                    y += screen_step;
                }
            },
        )
        .size_full()
        .absolute()
        .top_0()
        .left_0();

        let mut cards = Vec::with_capacity(visible_count);
        for item in &visible_items {
            let is_selected = selected_ids.contains(item.id());
            let is_editing = self
                .editing
                .as_ref()
                .is_some_and(|editor| editor.item_id == *item.id());
            cards.push(self.render_card(item, &palette, is_selected, is_editing, &image_cache, cx));
        }

        let marquee = self.render_marquee_overlay(&palette);
        let hud = self.render_hud(
            &palette,
            HudSnapshot {
                selection_count,
                can_undo,
                can_redo,
            },
            cx,
        );

        div()
            .id("board-canvas")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .overflow_hidden()
            .rounded_b(px(RADIUS_SHELL_INNER))
            .bg(palette.ground)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_key_up(cx.listener(Self::on_key_up))
            .on_scroll(cx.listener(Self::on_scroll))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event, window, cx| {
                    this.on_canvas_mouse_down(MouseButton::Left, event, window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, event, window, cx| {
                    this.on_canvas_mouse_down(MouseButton::Middle, event, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event, _, cx| this.on_mouse_move(event, cx)))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.on_mouse_up(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.on_mouse_up(cx)),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, _, _, cx| this.on_mouse_up(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Middle,
                cx.listener(|this, _, _, cx| this.on_mouse_up(cx)),
            )
            .on_drop(
                cx.listener(|this, dragged: &DraggedWorkbenchItem, window, cx| {
                    this.handle_canvas_drop(dragged, window, cx);
                }),
            )
            .child(grid_canvas)
            .children(cards)
            .when_some(marquee, |el, rect| el.child(rect))
            .child(hud)
            .when(self.show_fps, |el| {
                el.child(gpui_fps::fps_monitor(window, cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use mera_app_host::AssetStore;
    use mera_core::board::{BoardCommand, BoardItemPosition, BoardItemSize};
    use mera_core::collection::Slot;
    use mera_core::model::{ArtifactId, CollectionId, SlotId, StepId};

    use crate::bridge::{AssetResolution, HostBridge};
    use crate::thumbnails::LruBudgetCache;

    #[test]
    fn inspector_fit_and_note_placement() {
        let mut items = vec![];
        for n in 0..3 {
            let (x, y) = free_position((280, 140), &items, (0, 0), (340., 600.));
            assert_eq!(x, -140);
            assert_eq!(y.abs_diff(-70), if n == 0 { 0 } else { 156 });
            assert!(items.iter().all(|i| i.position().y != y));
            items.push(BoardItem::new(
                BoardItemId::new(format!("note-{n}")),
                BoardItemKind::Note {
                    content: String::new(),
                },
                BoardItemPosition::new(x, y),
                BoardItemSize::new(280, 140),
            ));
        }
        assert_ne!(
            free_position((280, 140), &items, (0, 0), (280., 140.)),
            (-140, -70)
        );
        assert_eq!(usable_width(728., true), 340.);
        assert_eq!(usable_width(728., false), 728.);
        let mut vp = Viewport::default();
        vp.fit_items(&items, 340., 600.);
        assert_eq!(vp.world_to_screen(0., 0.), (170., 300.));
    }

    #[test]
    fn seeded_fit_then_add_undo_redo() {
        let temp = tempfile::tempdir().unwrap();
        let host = HostBridge::bootstrap(temp.path().to_owned()).unwrap();
        let mut board = host.snapshot_blocking().unwrap();
        let mut vp = Viewport::default();
        for (width, open) in [(486., false), (726., true), (1126., true), (1126., false)] {
            let w = usable_width(width, open);
            vp.fit_items(&board.items, w, 792.);
            for i in &board.items {
                let (x, y) = vp.world_to_screen(i.position().x as f32, i.position().y as f32);
                assert!(
                    x >= 0.
                        && y >= 0.
                        && x + i.size().width as f32 * vp.zoom <= w
                        && y + i.size().height as f32 * vp.zoom <= 792.
                );
            }
        }
        let w = usable_width(726., true);
        vp.fit_items(&board.items, w, 792.);
        let (x, y) = vp.screen_to_world(w / 2., 396.);
        for n in 0..3 {
            let (a, b) = free_position(
                (280, 140),
                &board.items,
                (x.round() as i64, y.round() as i64),
                (w / vp.zoom, 792. / vp.zoom),
            );
            for i in &board.items {
                let p = i.position();
                assert!(
                    a + 280 <= p.x
                        || b + 140 <= p.y
                        || a >= p.x + i.size().width as i64
                        || b >= p.y + i.size().height as i64
                );
            }
            host.add_note(a, b, format!("test-{n}")).unwrap();
            board = host.snapshot_blocking().unwrap();
        }
        assert_eq!(board.items.len(), 5);
        assert!(host.undo().unwrap());
        let undo = host.snapshot_blocking().unwrap();
        assert_eq!(undo.items, board.items[..4]);
        assert!(host.redo().unwrap());
        assert_eq!(host.snapshot_blocking().unwrap().items, board.items);
        host.shutdown();
    }

    fn make_test_png_bytes() -> &'static [u8] {
        &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]
    }

    #[test]
    fn project_image_collect_place_reopen_and_retry() {
        let dir = tempfile::tempdir().unwrap();
        let open = || HostBridge::bootstrap(dir.path().to_owned()).unwrap();
        let host = open();
        let a = host.active_project_id();
        let image = dir.path().join("scene.png");
        let private = dir.path().join("private.txt");
        std::fs::write(&image, make_test_png_bytes()).unwrap();
        std::fs::write(&private, "private").unwrap();
        let mixed =
            host.import_project_assets(&a, vec![image.clone(), dir.path().join("missing.png")]);
        assert!(mixed.is_err(), "{mixed:?}");
        let actual = host.list_project_assets(&a).unwrap();
        assert!(actual.iter().all(|i| i.name == "scene.png"));
        if actual.is_empty() {
            host.import_project_assets(&a, vec![image]).unwrap();
        }
        host.import_project_assets(&a, vec![private]).unwrap();
        let assets = host.list_project_assets(&a).unwrap();
        assert_eq!(assets.len(), 2);
        let item = assets.iter().find(|i| i.name == "scene.png").unwrap();
        assert!(item.preview.as_ref().unwrap().is_file());
        let id = host
            .place_asset_on_board(&a, mera_core::model::AssetId::new(&item.id), 30, 40)
            .unwrap();
        assert!(host.undo().unwrap());
        assert_eq!(host.list_project_assets(&a).unwrap().len(), 2);
        assert!(host.redo().unwrap());
        host.collect_asset(&a, &item.id, &item.name).unwrap();
        let lib = host
            .list_library_items(Some("scene.png".into()), None)
            .unwrap();
        assert_eq!(lib.len(), 1);
        host.create_project(
            "second".into(),
            mera_app_host::dto::ProjectMetadataInputDto {
                name: "Second".into(),
                description: String::new(),
                created_at: None,
                updated_at: None,
            },
        )
        .unwrap();
        host.set_active_project("second").unwrap();
        let b = host.active_project_id();
        assert!(host.list_project_assets(&b).unwrap().is_empty());
        let placed = host
            .place_library_items_on_board(&b, vec![lib[0].id.as_str().to_owned()], 0, 0, None)
            .unwrap();
        assert!(host.undo().unwrap());
        assert!(host.redo().unwrap());
        host.shutdown();
        drop(host);
        let host = open();
        for (project, board_id, n) in [(&a, id, 2), (&b, placed, 1)] {
            host.set_active_project(project.as_str()).unwrap();
            let assets = host.list_project_assets(project).unwrap();
            assert_eq!(assets.len(), n);
            let board = host.snapshot_blocking().unwrap();
            let card = board.items.iter().find(|i| i.id() == &board_id).unwrap();
            let BoardItemKind::AssetRef { artifact_id } = card.kind() else {
                panic!("expected image")
            };
            assert!(matches!(
                host.resolve_asset_blocking(artifact_id.as_str()),
                AssetResolution::Image { .. }
            ));
            assert!(
                assets
                    .iter()
                    .any(|i| i.id == artifact_id.as_str() && i.name == "scene.png")
            );
        }
        host.shutdown();
    }

    #[test]
    fn viewport_projection_fit_and_marquee_hit_test() {
        let items = vec![
            BoardItem::new(
                BoardItemId::new("a"),
                BoardItemKind::Note {
                    content: "A".to_string(),
                },
                BoardItemPosition::new(0, 0),
                BoardItemSize::new(200, 100),
            ),
            BoardItem::new(
                BoardItemId::new("b"),
                BoardItemKind::Note {
                    content: "B".to_string(),
                },
                BoardItemPosition::new(400, 300),
                BoardItemSize::new(200, 100),
            ),
            BoardItem::new(
                BoardItemId::new("c"),
                BoardItemKind::Note {
                    content: "C".to_string(),
                },
                BoardItemPosition::new(2000, 2000),
                BoardItemSize::new(200, 100),
            ),
        ];

        let hits = marquee_hit_test(&items, (-10.0, -10.0, 450.0, 350.0));
        assert_eq!(hits.len(), 2);
        assert!(hits.contains(&BoardItemId::new("a")));
        assert!(hits.contains(&BoardItemId::new("b")));
        assert!(!hits.contains(&BoardItemId::new("c")));

        let mut vp = Viewport::default();
        vp.fit_items(&items, 1200.0, 800.0);
        assert!((MIN_ZOOM..=1.0).contains(&vp.zoom));
        assert!(vp.is_rect_visible(0.0, 0.0, 200.0, 100.0, 1200.0, 800.0));
        assert!(vp.is_rect_visible(2000.0, 2000.0, 200.0, 100.0, 1200.0, 800.0));
    }

    #[test]
    fn show_fps_env_defaults_false_and_parses_truthy_values() {
        assert!(!parse_show_fps_env(None));
        assert!(!parse_show_fps_env(Some("")));
        assert!(!parse_show_fps_env(Some("0")));
        assert!(!parse_show_fps_env(Some("false")));
        assert!(parse_show_fps_env(Some("1")));
        assert!(parse_show_fps_env(Some("true")));
        assert!(parse_show_fps_env(Some(" TRUE ")));
    }

    #[test]
    fn initial_fit_defers_until_bounds_and_items_ready_and_respects_manual_cancel() {
        let seed_items = vec![
            BoardItem::new(
                BoardItemId::new("n1"),
                BoardItemKind::Note {
                    content: "Note 1".to_string(),
                },
                BoardItemPosition::new(80, 80),
                BoardItemSize::new(300, 150),
            ),
            BoardItem::new(
                BoardItemId::new("n2"),
                BoardItemKind::Note {
                    content: "Note 2".to_string(),
                },
                BoardItemPosition::new(430, 110),
                BoardItemSize::new(300, 150),
            ),
        ];

        // Unknown bounds keep pending_initial_fit armed.
        let mut pending = true;
        let mut vp = Viewport::default();
        assert!(!try_apply_initial_fit(
            &mut pending,
            &mut vp,
            &seed_items,
            0.0,
            0.0
        ));
        assert!(pending);

        // Empty board keeps pending_initial_fit armed.
        assert!(!try_apply_initial_fit(
            &mut pending,
            &mut vp,
            &[],
            704.0,
            820.0
        ));
        assert!(pending);

        // Manual pan/zoom clears pending_initial_fit so auto-fit does not override user intent.
        let mut canceled = false;
        let mut vp_manual = Viewport {
            offset_x: 120.0,
            offset_y: 90.0,
            zoom: 1.5,
        };
        assert!(!try_apply_initial_fit(
            &mut canceled,
            &mut vp_manual,
            &seed_items,
            704.0,
            820.0
        ));
        assert!((vp_manual.zoom - 1.5).abs() < f32::EPSILON);

        // First layout pass with known bounds and items fits both seed notes inside 704x820 and clears flag.
        assert!(try_apply_initial_fit(
            &mut pending,
            &mut vp,
            &seed_items,
            704.0,
            820.0
        ));
        assert!(!pending);
        let (x1, y1) = vp.world_to_screen(80.0, 80.0);
        let (x2, y2) = vp.world_to_screen(730.0, 260.0);
        assert!(x1 >= 0.0 && y1 >= 0.0);
        assert!(x2 <= 704.0 && y2 <= 820.0);
    }

    #[test]
    fn stress_benchmark_500_mixed_board_items() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");
        let project_id = bridge.active_project_id();
        let workspace = bridge.desktop_host().workspace_arc();
        let project_dir = workspace.config().paths().project_dir(project_id.as_str());
        let asset_store = AssetStore::new(&project_dir);

        // Ingest real PNG + text assets for AssetRef and Collection cards.
        let png_path = temp.path().join("thumb.png");
        std::fs::write(&png_path, make_test_png_bytes()).expect("write png");
        let txt_path = temp.path().join("meta.txt");
        std::fs::write(&txt_path, b"bench asset text").expect("write txt");

        let mut image_ids = Vec::new();
        for idx in 0..8 {
            let rec = bridge
                .runtime()
                .block_on(asset_store.ingest_file(
                    StepId::new(format!("bench-step-{idx}")),
                    &png_path,
                    Some("image/png"),
                ))
                .expect("ingest png");
            image_ids.push(rec.id);
        }
        let txt_rec = bridge
            .runtime()
            .block_on(asset_store.ingest_file(
                StepId::new("bench-step-txt"),
                &txt_path,
                Some("text/plain"),
            ))
            .expect("ingest txt");

        let mut collection_ids = Vec::new();
        for cidx in 0..20 {
            let cid = CollectionId::new(format!("bench-col-{cidx}"));
            let slots = vec![
                Slot::new(SlotId::new("s1"), image_ids[cidx % image_ids.len()].clone()),
                Slot::new(SlotId::new("s2"), txt_rec.id.clone()),
            ];
            bridge
                .runtime()
                .block_on(workspace.collection_service().create(
                    &project_id,
                    &cid,
                    format!("Collection #{cidx}"),
                    slots,
                ))
                .expect("create collection");
            collection_ids.push(cid);
        }

        // Populate 540 mixed items in a 24-column grid.
        let total_spawn = 540usize;
        let cols = 24_i64;
        let commands: Vec<BoardCommand> = (0..total_spawn)
            .map(|idx| {
                let col = (idx as i64) % cols;
                let row = (idx as i64) / cols;
                let x = col * 300;
                let y = 320 + row * 220;
                let kind = match idx % 3 {
                    0 => BoardItemKind::Note {
                        content: format!("Mixed Note #{idx}\nGrid ({col}, {row})"),
                    },
                    1 => {
                        let aid = if idx % 15 == 1 {
                            // Exercise graceful missing fallback on a subset.
                            ArtifactId::new("asset-missing-fallback")
                        } else if idx % 6 == 1 {
                            ArtifactId::new(txt_rec.id.as_str())
                        } else {
                            ArtifactId::new(image_ids[idx % image_ids.len()].as_str())
                        };
                        BoardItemKind::AssetRef { artifact_id: aid }
                    }
                    _ => BoardItemKind::Collection {
                        collection_id: collection_ids[idx % collection_ids.len()].clone(),
                    },
                };
                BoardCommand::AddItem {
                    item_id: BoardItemId::new(format!("bench-item-{idx:04}")),
                    kind,
                    position: BoardItemPosition::new(x, y),
                    size: BoardItemSize::new(260, 180),
                }
            })
            .collect();

        let t_spawn = Instant::now();
        bridge
            .apply_commands_blocking(commands)
            .expect("spawn 540 mixed items");
        let spawn_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;

        let t_snap = Instant::now();
        let snapshot = bridge.snapshot_blocking().expect("snapshot 540+ items");
        let snap_ms = t_snap.elapsed().as_secs_f64() * 1000.0;
        assert!(snapshot.items.len() >= 542);
        assert!(snapshot.can_undo);

        // Exercise 1,000 pan/zoom frames over a 1400x900 viewport.
        let view_w = 1400.0_f32;
        let view_h = 900.0_f32;
        let mut vp = Viewport::default();
        let mut frame_us = Vec::with_capacity(1000);
        let mut total_visible = 0usize;

        for frame in 0..1000usize {
            let zoom_phase = (frame % 80) as f32 / 80.0;
            vp.zoom = 0.25 + zoom_phase * 1.75;
            vp.offset_x = -((frame % 40) as f32) * 140.0;
            vp.offset_y = -((frame / 40) as f32) * 90.0;

            let t_frame = Instant::now();
            let mut projected_count = 0usize;
            for item in &snapshot.items {
                let ix = item.position().x as f32;
                let iy = item.position().y as f32;
                let iw = item.size().width as f32;
                let ih = item.size().height as f32;
                if vp.is_rect_visible(ix, iy, iw, ih, view_w, view_h) {
                    let _ = vp.world_to_screen(ix, iy);
                    projected_count += 1;
                }
            }
            frame_us.push(t_frame.elapsed().as_secs_f64() * 1_000_000.0);
            total_visible += projected_count;
        }
        frame_us.sort_by(f64::total_cmp);
        let mean_frame_us = frame_us.iter().sum::<f64>() / frame_us.len() as f64;
        let p95_frame_us = frame_us[(frame_us.len() * 95) / 100];
        let avg_visible = total_visible as f64 / frame_us.len() as f64;

        // Exercise marquee hit-test + atomic batch move + undo/redo roundtrip.
        let t_marquee = Instant::now();
        let selected = marquee_hit_test(&snapshot.items, (0.0, 320.0, 3600.0, 2200.0));
        let marquee_us = t_marquee.elapsed().as_secs_f64() * 1_000_000.0;
        assert!(selected.len() >= 100);

        let batch_moves: Vec<(BoardItemId, i64, i64)> = snapshot
            .items
            .iter()
            .filter(|item| selected.contains(item.id()))
            .take(120)
            .map(|item| {
                (
                    item.id().clone(),
                    item.position().x + 40,
                    item.position().y + 25,
                )
            })
            .collect();
        let first_moved_id = batch_moves[0].0.clone();
        let expected_moved_pos = (batch_moves[0].1, batch_moves[0].2);
        let t_batch_move = Instant::now();
        bridge.move_items(batch_moves).expect("atomic batch move");
        let batch_move_ms = t_batch_move.elapsed().as_secs_f64() * 1000.0;

        let after_move = bridge.snapshot_blocking().expect("after move");
        let moved_item = after_move
            .items
            .iter()
            .find(|i| i.id() == &first_moved_id)
            .expect("moved item exists");
        assert_eq!(
            (moved_item.position().x, moved_item.position().y),
            expected_moved_pos
        );
        assert!(bridge.undo().expect("undo batch move"));
        assert!(bridge.redo().expect("redo batch move"));

        // Verify asset resolution handles valid PNG, text, and missing fallback.
        assert!(matches!(
            bridge.resolve_asset_blocking(image_ids[0].as_str()),
            AssetResolution::Image { .. }
        ));
        assert!(matches!(
            bridge.resolve_asset_blocking("asset-missing-fallback"),
            AssetResolution::Missing
        ));

        // Exercise bounded LRU thumbnail cache eviction (200 x 256 KiB = 50 MiB under 16 MiB / 64 cap).
        let max_entries = 64usize;
        let max_bytes = 16 * 1024 * 1024usize;
        let mut thumb_cache = LruBudgetCache::<usize, Vec<u8>>::new(max_entries, max_bytes);
        let t_cache = Instant::now();
        for idx in 0..200usize {
            let payload_bytes = 256 * 1024;
            let _ = thumb_cache.insert(idx, vec![0u8; 64], payload_bytes);
            if idx >= 10 {
                let _ = thumb_cache.get(&(idx - 5));
            }
        }
        let cache_ms = t_cache.elapsed().as_secs_f64() * 1000.0;
        let stats = thumb_cache.stats();
        assert!(stats.entries <= max_entries);
        assert!(stats.total_bytes <= max_bytes);
        assert!(stats.evictions >= 136);

        println!(
            "[mera-gpui 500+ benchmark] items={} spawn_ms={:.2} snapshot_ms={:.2} avg_visible={:.1} cull_project_mean_us={:.2} cull_project_p95_us={:.2} marquee_us={:.2} batch_move_120_ms={:.2} cache_200_ms={:.2} cache_entries={} cache_bytes={} cache_evictions={}",
            snapshot.items.len(),
            spawn_ms,
            snap_ms,
            avg_visible,
            mean_frame_us,
            p95_frame_us,
            marquee_us,
            batch_move_ms,
            cache_ms,
            stats.entries,
            stats.total_bytes,
            stats.evictions
        );

        bridge.shutdown();
    }

    #[test]
    fn pending_move_overlay_holds_until_version_or_error_advances() {
        let mut positions = HashMap::new();
        let id = BoardItemId::new("note-1");
        positions.insert(id.clone(), (320, 180));
        let overlay = PendingMoveOverlay {
            base_version: 4,
            base_error_seq: 0,
            positions,
        };

        assert!(!overlay.should_clear(4, 0));
        assert_eq!(overlay.positions.get(&id), Some(&(320, 180)));
        assert!(overlay.should_clear(5, 0));
        assert!(overlay.should_clear(4, 1));
    }
}
