use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel, PanelEvent};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::{ActiveTheme as _, Sizable as _};
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Pixels, Point, Render,
    ScrollEvent, SharedString, Styled as _, Subscription, Window, canvas, div, fill, point, px,
    size,
};
use mera_core::board::{BoardItem, BoardItemKind};
use mera_core::model::BoardItemId;

use crate::state::{BoardStore, note_preview};

const MIN_ZOOM: f32 = 0.25;
const MAX_ZOOM: f32 = 2.0;
const CULL_MARGIN_WORLD: f32 = 120.0;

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
}

#[derive(Clone)]
enum DragState {
    Pan {
        last_window_pos: Point<Pixels>,
    },
    Item {
        item_id: BoardItemId,
        start_world: (f32, f32),
        item_start: (i64, i64),
        current: (i64, i64),
    },
}

struct InlineNoteEditor {
    item_id: BoardItemId,
    state: Entity<TextareaState>,
    _sub: Subscription,
}

/// Interactive 2D infinite canvas panel rendering visible board items.
pub struct BoardCanvasPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    viewport: Viewport,
    bounds_cell: Rc<Cell<Bounds<Pixels>>>,
    drag: Option<DragState>,
    editing: Option<InlineNoteEditor>,
    _store_sub: Subscription,
}

impl BoardCanvasPanel {
    pub fn new(store: Entity<BoardStore>, cx: &mut Context<Self>) -> Self {
        let store_sub = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            focus_handle: cx.focus_handle(),
            store,
            viewport: Viewport::default(),
            bounds_cell: Rc::new(Cell::new(Bounds::default())),
            drag: None,
            editing: None,
            _store_sub: store_sub,
        }
    }

    pub fn reset_view(&mut self, cx: &mut Context<Self>) {
        self.viewport.reset();
        cx.notify();
    }

    pub fn zoom_by_step(&mut self, factor: f32, cx: &mut Context<Self>) {
        let b = self.bounds_cell.get();
        let center_x = f32::from(b.size.width) * 0.5;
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

    fn is_item_visible(&self, item: &BoardItem, view_w: f32, view_h: f32) -> bool {
        if view_w <= 1.0 || view_h <= 1.0 {
            return true;
        }
        let (left, top) = self.viewport.screen_to_world(0.0, 0.0);
        let (right, bottom) = self.viewport.screen_to_world(view_w, view_h);

        let (ix, iy) = self.effective_position(item);
        let ix = ix as f32;
        let iy = iy as f32;
        let iw = item.size().width as f32;
        let ih = item.size().height as f32;

        ix + iw >= left - CULL_MARGIN_WORLD
            && ix <= right + CULL_MARGIN_WORLD
            && iy + ih >= top - CULL_MARGIN_WORLD
            && iy <= bottom + CULL_MARGIN_WORLD
    }

    fn effective_position(&self, item: &BoardItem) -> (i64, i64) {
        if let Some(DragState::Item {
            item_id, current, ..
        }) = &self.drag
            && item_id == item.id()
        {
            return *current;
        }
        (item.position().x, item.position().y)
    }

    fn on_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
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

    fn on_canvas_mouse_down(&mut self, event: &gpui_kit::MouseDownEvent, cx: &mut Context<Self>) {
        if self.editing.is_some() {
            self.commit_inline_edit(None, cx);
        }
        self.drag = Some(DragState::Pan {
            last_window_pos: event.position,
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
            DragState::Item {
                start_world,
                item_start,
                current,
                ..
            } => {
                let origin = self.bounds_cell.get().origin;
                let lx = f32::from(event.position.x - origin.x);
                let ly = f32::from(event.position.y - origin.y);
                let (wx, wy) = self.viewport.screen_to_world(lx, ly);
                let dx = (wx - start_world.0).round() as i64;
                let dy = (wy - start_world.1).round() as i64;
                *current = (item_start.0 + dx, item_start.1 + dy);
                cx.notify();
            }
        }
    }

    fn on_mouse_up(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        if let DragState::Item {
            item_id,
            item_start,
            current,
            ..
        } = drag
            && current != item_start
        {
            self.store.update(cx, |store, cx| {
                store.move_item(item_id, current.0, current.1, cx);
            });
        }
        cx.notify();
    }
}

impl EventEmitter<PanelEvent> for BoardCanvasPanel {}

impl Focusable for BoardCanvasPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for BoardCanvasPanel {
    fn panel_name(&self) -> &'static str {
        "BoardCanvasPanel"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }
}

impl Panel for BoardCanvasPanel {
    fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        "Board Canvas"
    }

    fn inner_padding(&self, _: &App) -> bool {
        false
    }
}

impl Render for BoardCanvasPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let card_bg = theme.popover;
        let card_fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let border = theme.border;
        let primary = theme.primary;
        let header_bg = theme.muted;
        let dot_color = theme.border.opacity(0.65);

        let store_snapshot = self.store.read(cx);
        let version = store_snapshot.version();
        let selected_id = store_snapshot.selected_id().cloned();
        let total_count = store_snapshot.items().len();

        let last_bounds = self.bounds_cell.get();
        let view_w = f32::from(last_bounds.size.width);
        let view_h = f32::from(last_bounds.size.height);

        let visible_items: Vec<BoardItem> = store_snapshot
            .items()
            .iter()
            .filter(|item| self.is_item_visible(item, view_w, view_h))
            .cloned()
            .collect();
        let visible_count = visible_items.len();

        let viewport = self.viewport;
        let bounds_cell = Rc::clone(&self.bounds_cell);
        let grid_canvas = canvas(
            move |bounds, _, _| {
                bounds_cell.set(bounds);
            },
            move |bounds, _, window, _| {
                let mut world_step = 32.0_f32;
                while world_step * viewport.zoom < 18.0 {
                    world_step *= 2.0;
                }
                let screen_step = world_step * viewport.zoom;
                let bw = f32::from(bounds.size.width);
                let bh = f32::from(bounds.size.height);

                let start_x = viewport.offset_x.rem_euclid(screen_step);
                let start_y = viewport.offset_y.rem_euclid(screen_step);
                let dot_sz = (2.0 * viewport.zoom).clamp(1.2, 3.0);

                let mut y = start_y;
                while y < bh {
                    let mut x = start_x;
                    while x < bw {
                        let dot_bounds = Bounds::new(
                            point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
                            size(px(dot_sz), px(dot_sz)),
                        );
                        window.paint_quad(fill(dot_bounds, dot_color));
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

        let zoom = self.viewport.zoom;
        let font_px = (13.0 * zoom).clamp(7.0, 26.0);
        let header_font_px = (11.0 * zoom).clamp(6.5, 18.0);
        let padding_px = (8.0 * zoom).clamp(3.0, 14.0);

        let mut cards = Vec::with_capacity(visible_count);
        for item in visible_items {
            let item_id = item.id().clone();
            let (wx, wy) = self.effective_position(&item);
            let (sx, sy) = self.viewport.world_to_screen(wx as f32, wy as f32);
            let sw = (item.size().width as f32) * zoom;
            let sh = (item.size().height as f32) * zoom;

            let is_selected = selected_id.as_ref() == Some(&item_id);
            let is_editing = self
                .editing
                .as_ref()
                .is_some_and(|editor| editor.item_id == item_id);

            let card_border = if is_selected { primary } else { border };
            let preview_text = note_preview(&item).to_owned();
            let kind_label = item.kind().label().to_owned();
            let is_note = matches!(item.kind(), BoardItemKind::Note { .. });

            let id_for_down = item_id.clone();
            let text_for_dbl = preview_text.clone();
            let start_pos = (wx, wy);

            let card =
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
                    .rounded(px((8.0 * zoom).clamp(3.0, 14.0)))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .shadow_sm()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.store.update(cx, |store, cx| {
                                store.select(Some(id_for_down.clone()), cx);
                            });
                            if event.click_count >= 2 && is_note {
                                this.drag = None;
                                this.start_inline_edit(
                                    id_for_down.clone(),
                                    text_for_dbl.clone(),
                                    window,
                                    cx,
                                );
                                return;
                            }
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
                            let (lx, ly) = this.window_to_local(event.position);
                            let start_world = this.viewport.screen_to_world(lx, ly);
                            this.drag = Some(DragState::Item {
                                item_id: id_for_down.clone(),
                                start_world,
                                item_start: start_pos,
                                current: start_pos,
                            });
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .w_full()
                            .px(px(padding_px))
                            .py(px((4.0 * zoom).clamp(2.0, 8.0)))
                            .bg(header_bg)
                            .border_b_1()
                            .border_color(border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(header_font_px))
                            .text_color(muted_fg)
                            .child(format!("{kind_label} · ({wx}, {wy})"))
                            .child(if is_editing {
                                "Editing (Cmd+Enter)"
                            } else {
                                ""
                            }),
                    )
                    .child(if is_editing {
                        let editor_state = self.editing.as_ref().expect("editing").state.clone();
                        div()
                            .flex_1()
                            .w_full()
                            .min_h_0()
                            .p(px(4.))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                div().flex_1().w_full().min_h_0().child(
                                    Textarea::new(&editor_state).h(px((sh - 56.0).max(40.0))),
                                ),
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
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.cancel_inline_edit(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("inline-save")
                                            .xsmall()
                                            .primary()
                                            .label("Save")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.commit_inline_edit(None, cx);
                                            })),
                                    ),
                            )
                            .into_any_element()
                    } else {
                        div()
                            .flex_1()
                            .w_full()
                            .overflow_hidden()
                            .p(px(padding_px))
                            .text_size(px(font_px))
                            .text_color(card_fg)
                            .child(preview_text)
                            .into_any_element()
                    });

            cards.push(card);
        }

        let hud = div()
            .absolute()
            .top(px(12.))
            .left(px(12.))
            .px(px(10.))
            .py(px(6.))
            .bg(card_bg.opacity(0.92))
            .border_1()
            .border_color(border)
            .rounded(px(8.))
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(card_fg)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(format!(
                "Visible: {visible_count}/{total_count}  |  Zoom: {:.0}%  |  Board v{version}",
                self.viewport.zoom * 100.0
            ))
            .child(
                Button::new("hud-zoom-out")
                    .xsmall()
                    .secondary()
                    .label("-")
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by_step(0.8, cx))),
            )
            .child(
                Button::new("hud-zoom-reset")
                    .xsmall()
                    .ghost()
                    .label("100%")
                    .on_click(cx.listener(|this, _, _, cx| this.reset_view(cx))),
            )
            .child(
                Button::new("hud-zoom-in")
                    .xsmall()
                    .secondary()
                    .label("+")
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by_step(1.25, cx))),
            );

        div()
            .id("board-canvas")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(bg)
            .on_scroll(cx.listener(Self::on_scroll))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event, _, cx| this.on_canvas_mouse_down(event, cx)),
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
            .child(grid_canvas)
            .children(cards)
            .child(hud)
            .child(gpui_fps::fps_monitor(window, cx))
    }
}
