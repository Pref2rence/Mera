use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel, PanelEvent};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, Theme, ThemeMode};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window, div, px,
};
use mera_core::board::BoardItemKind;
use mera_core::model::BoardItemId;

use crate::canvas::BoardCanvasPanel;
use crate::state::{BoardStore, format_item_summary, note_preview};

/// Left dock panel containing board controls, quick note entry, and the item list.
pub struct SidebarPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    canvas: WeakEntity<BoardCanvasPanel>,
    quick_input: Entity<InputState>,
    _subs: Vec<Subscription>,
}

impl SidebarPanel {
    pub fn new(
        store: Entity<BoardStore>,
        canvas: WeakEntity<BoardCanvasPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let quick_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New note (Enter to add)..."));

        let input_sub = cx.subscribe_in(
            &quick_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_quick_note(window, cx);
                }
            },
        );
        let store_sub = cx.observe(&store, |_, _, cx| cx.notify());

        Self {
            focus_handle: cx.focus_handle(),
            store,
            canvas,
            quick_input,
            _subs: vec![input_sub, store_sub],
        }
    }

    fn submit_quick_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.quick_input.read(cx).value().to_string();
        let content = if text.trim().is_empty() {
            let count = self.store.read(cx).items().len() + 1;
            format!("Note #{count}")
        } else {
            text
        };
        let count = self.store.read(cx).items().len() as i64;
        let x = 120 + (count % 4) * 290;
        let y = 120 + (count / 4) * 165;
        self.store.update(cx, |store, cx| {
            store.add_note(x, y, content, cx);
        });
        self.quick_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
    }
}

impl EventEmitter<PanelEvent> for SidebarPanel {}

impl Focusable for SidebarPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for SidebarPanel {
    fn panel_name(&self) -> &'static str {
        "SidebarPanel"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }
}

impl Panel for SidebarPanel {
    fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        "Items & Controls"
    }
}

impl Render for SidebarPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let border = theme.border;
        let row_active = theme.list_active;
        let row_hover = theme.list_hover;
        let is_dark = theme.mode.is_dark();

        let store_ref = self.store.read(cx);
        let selected_id = store_ref.selected_id().cloned();
        let total = store_ref.items().len();
        let rows: Vec<(BoardItemId, String)> = store_ref
            .items()
            .iter()
            .map(|item| (item.id().clone(), format_item_summary(item, cx)))
            .collect();

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .text_color(fg)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1p5()
                    .child(
                        Button::new("btn-add-note")
                            .small()
                            .primary()
                            .label("+ Note")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_quick_note(window, cx);
                            })),
                    )
                    .child(
                        Button::new("btn-stress-100")
                            .small()
                            .secondary()
                            .label("+100 Notes")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.store
                                    .update(cx, |store, cx| store.spawn_stress_notes(100, cx));
                            })),
                    )
                    .child(
                        Button::new("btn-undo")
                            .small()
                            .secondary()
                            .label("Undo")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.store.update(cx, |store, cx| store.undo(cx));
                            })),
                    )
                    .child(
                        Button::new("btn-redo")
                            .small()
                            .secondary()
                            .label("Redo")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.store.update(cx, |store, cx| store.redo(cx));
                            })),
                    )
                    .child(
                        Button::new("btn-theme")
                            .small()
                            .ghost()
                            .label(if is_dark { "Light" } else { "Dark" })
                            .on_click(move |_, window, cx| {
                                let next = if cx.theme().mode.is_dark() {
                                    ThemeMode::Light
                                } else {
                                    ThemeMode::Dark
                                };
                                Theme::change(next, Some(window), cx);
                            }),
                    )
                    .child(
                        Button::new("btn-reset-view")
                            .small()
                            .ghost()
                            .label("Reset View")
                            .on_click(cx.listener(|this, _, _, cx| {
                                _ = this.canvas.update(cx, |canvas, cx| canvas.reset_view(cx));
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_1p5()
                    .child(div().flex_1().child(Input::new(&self.quick_input)))
                    .child(
                        Button::new("btn-quick-add")
                            .small()
                            .primary()
                            .label("Add")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_quick_note(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted_fg)
                    .border_b_1()
                    .border_color(border)
                    .pb_1()
                    .child(format!("Board Items ({total})")),
            )
            .child(
                div()
                    .id("sidebar-item-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(rows.into_iter().map(|(id, summary)| {
                        let is_selected = selected_id.as_ref() == Some(&id);
                        let id_click = id.clone();
                        div()
                            .id(SharedString::from(format!("sidebar-item-{}", id.as_str())))
                            .px_2()
                            .py_1p5()
                            .rounded(px(6.))
                            .text_xs()
                            .when_bg(is_selected, row_active)
                            .hover(|style| style.bg(row_hover))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |store, cx| {
                                    store.select(Some(id_click.clone()), cx);
                                });
                            }))
                            .child(summary)
                    })),
            )
    }
}

trait WhenBg: Sized {
    fn when_bg(self, cond: bool, color: gpui_kit::Hsla) -> Self;
}

impl WhenBg for gpui_kit::Stateful<gpui_kit::Div> {
    fn when_bg(self, cond: bool, color: gpui_kit::Hsla) -> Self {
        if cond { self.bg(color) } else { self }
    }
}

/// Right dock panel displaying selected item properties and the live `EventBus` feed.
pub struct InspectorPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    note_editor: Entity<TextareaState>,
    synced_key: Option<(BoardItemId, u64)>,
    _subs: Vec<Subscription>,
}

impl InspectorPanel {
    pub fn new(store: Entity<BoardStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let note_editor = cx.new(|cx| TextareaState::new(window, cx).placeholder("Edit note..."));
        let store_sub = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            focus_handle: cx.focus_handle(),
            store,
            note_editor,
            synced_key: None,
            _subs: vec![store_sub],
        }
    }

    fn sync_editor_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store_ref = self.store.read(cx);
        let version = store_ref.version();
        let next_key = store_ref
            .selected_item()
            .map(|item| (item.id().clone(), version, note_preview(item).to_owned()));

        match next_key {
            Some((id, ver, text)) => {
                let key = (id, ver);
                if self.synced_key.as_ref() != Some(&key) {
                    self.synced_key = Some(key);
                    self.note_editor.update(cx, |editor, cx| {
                        editor.set_value(text, window, cx);
                    });
                }
            }
            None => {
                if self.synced_key.take().is_some() {
                    self.note_editor.update(cx, |editor, cx| {
                        editor.set_value("", window, cx);
                    });
                }
            }
        }
    }
}

impl EventEmitter<PanelEvent> for InspectorPanel {}

impl Focusable for InspectorPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for InspectorPanel {
    fn panel_name(&self) -> &'static str {
        "InspectorPanel"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }
}

impl Panel for InspectorPanel {
    fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        "Inspector & EventBus"
    }
}

impl Render for InspectorPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_editor_if_needed(window, cx);

        let theme = cx.theme();
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let border = theme.border;
        let card_bg = theme.muted;
        let danger = theme.danger;

        let store_ref = self.store.read(cx);
        let selected = store_ref.selected_item().cloned();
        let last_error = store_ref.last_error().map(ToOwned::to_owned);
        let logs: Vec<String> = store_ref.event_log().iter().cloned().collect();

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .text_color(fg)
            .child(match selected {
                Some(item) => {
                    let is_note = matches!(item.kind(), BoardItemKind::Note { .. });
                    let id_for_save = item.id().clone();
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_2()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(border)
                        .bg(card_bg.opacity(0.45))
                        .child(div().text_xs().font_semibold().child(format!(
                            "{} ({})",
                            item.kind().label(),
                            item.id().as_str()
                        )))
                        .child(div().text_xs().text_color(muted_fg).child(format!(
                            "pos: ({}, {})  |  size: {}x{}  |  z: {}",
                            item.position().x,
                            item.position().y,
                            item.size().width,
                            item.size().height,
                            item.z()
                        )))
                        .child(if is_note {
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(Textarea::new(&self.note_editor).h(px(120.)))
                                .child(
                                    div()
                                        .flex()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            Button::new("btn-delete-item")
                                                .small()
                                                .danger()
                                                .label("Delete")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.store.update(cx, |store, cx| {
                                                        store.remove_selected(cx);
                                                    });
                                                })),
                                        )
                                        .child(
                                            Button::new("btn-save-note")
                                                .small()
                                                .primary()
                                                .label("Save Note")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let text = this
                                                        .note_editor
                                                        .read(cx)
                                                        .value()
                                                        .to_string();
                                                    let id = id_for_save.clone();
                                                    this.store.update(cx, |store, cx| {
                                                        store.update_note(id, text, cx);
                                                    });
                                                })),
                                        ),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .child(
                                    Button::new("btn-delete-nonnote")
                                        .small()
                                        .danger()
                                        .label("Delete")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.store
                                                .update(cx, |store, cx| store.remove_selected(cx));
                                        })),
                                )
                                .into_any_element()
                        })
                        .into_any_element()
                }
                None => div()
                    .p_3()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(border)
                    .text_xs()
                    .text_color(muted_fg)
                    .child("No item selected")
                    .into_any_element(),
            })
            .child(match last_error {
                Some(err) => div()
                    .p_2()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(danger)
                    .text_xs()
                    .text_color(danger)
                    .child(err)
                    .into_any_element(),
                None => div().into_any_element(),
            })
            .child(
                div()
                    .text_xs()
                    .text_color(muted_fg)
                    .border_b_1()
                    .border_color(border)
                    .pb_1()
                    .child("EventBus Feed"),
            )
            .child(
                div()
                    .id("inspector-event-log")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(logs.into_iter().map(|line| {
                        div()
                            .px_1p5()
                            .py_1()
                            .rounded(px(4.))
                            .bg(card_bg.opacity(0.4))
                            .text_xs()
                            .text_color(muted_fg)
                            .child(line)
                    })),
            )
    }
}
