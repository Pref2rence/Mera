use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel, PanelEvent};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _};
use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window, div, px,
};
use mera_core::model::BoardItemId;

use crate::canvas::BoardCanvasPanel;
use crate::panels::WhenBg as _;
use crate::state::{BoardStore, format_item_summary};
use crate::theme::{MeraPalette, RADIUS_XS, toggle_theme};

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
        "Items"
    }
}

impl Render for SidebarPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let palette = MeraPalette::for_theme(theme);
        let is_dark = theme.mode.is_dark();

        let store_ref = self.store.read(cx);
        let can_undo = store_ref.can_undo();
        let can_redo = store_ref.can_redo();
        let selection_count = store_ref.selection_count();
        let total = store_ref.items().len();
        let rows: Vec<(BoardItemId, String, bool)> = store_ref
            .items()
            .iter()
            .map(|item| {
                (
                    item.id().clone(),
                    format_item_summary(item, cx),
                    store_ref.is_selected(item.id()),
                )
            })
            .collect();

        let list_header = if selection_count > 0 {
            format!("Board Items ({total}) · {selection_count} selected")
        } else {
            format!("Board Items ({total})")
        };

        div()
            .size_full()
            .bg(palette.app)
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .text_color(palette.fg)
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
                            .disabled(!can_undo)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.store.update(cx, |store, cx| store.undo(cx));
                            })),
                    )
                    .child(
                        Button::new("btn-redo")
                            .small()
                            .secondary()
                            .label("Redo")
                            .disabled(!can_redo)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.store.update(cx, |store, cx| store.redo(cx));
                            })),
                    )
                    .child(
                        Button::new("btn-theme")
                            .small()
                            .ghost()
                            .icon(Icon::new(if is_dark {
                                IconName::Sun
                            } else {
                                IconName::Moon
                            }))
                            .label(if is_dark { "Light" } else { "Dark" })
                            .on_click(cx.listener(|this, _, window, cx| {
                                let next = toggle_theme(Some(window), cx);
                                this.store
                                    .update(cx, |store, cx| store.persist_theme_mode(next, cx));
                            })),
                    )
                    .child(
                        Button::new("btn-fit-view")
                            .small()
                            .ghost()
                            .label("Fit View")
                            .on_click(cx.listener(|this, _, _, cx| {
                                _ = this.canvas.update(cx, |canvas, cx| canvas.fit_to_view(cx));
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
                    .text_color(palette.fg2)
                    .border_b_1()
                    .border_color(palette.hair_strong)
                    .pb_1()
                    .child(list_header),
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
                    .children(rows.into_iter().map(|(id, summary, is_selected)| {
                        let id_click = id.clone();
                        div()
                            .id(SharedString::from(format!("sidebar-item-{}", id.as_str())))
                            .px_2()
                            .py_1p5()
                            .rounded(px(RADIUS_XS))
                            .text_xs()
                            .border_1()
                            .border_color(if is_selected {
                                palette.accent_line
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .when_bg(is_selected, palette.accent_tint)
                            .text_color(if is_selected { palette.fg } else { palette.fg2 })
                            .hover(|style| style.bg(palette.hover).text_color(palette.fg))
                            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                let additive =
                                    event.modifiers().shift || event.modifiers().secondary(cx);
                                this.store.update(cx, |store, cx| {
                                    if additive {
                                        store.toggle_select(id_click.clone(), cx);
                                    } else {
                                        store.select(Some(id_click.clone()), cx);
                                    }
                                });
                            }))
                            .child(summary)
                    })),
            )
    }
}
