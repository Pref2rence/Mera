use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel, PanelEvent};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Styled as _, Subscription,
    Window, div, px,
};
use mera_core::board::BoardItemKind;
use mera_core::model::BoardItemId;

use crate::state::{BoardStore, note_preview};
use crate::theme::{MeraPalette, RADIUS_SM, RADIUS_XS};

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
        let next_key = if store_ref.selection_count() == 1 {
            store_ref
                .selected_item()
                .map(|item| (item.id().clone(), version, note_preview(item).to_owned()))
        } else {
            None
        };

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
        "Inspector"
    }
}

impl Render for InspectorPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_editor_if_needed(window, cx);

        let palette = MeraPalette::for_theme(cx.theme());
        let store_ref = self.store.read(cx);
        let selection_count = store_ref.selection_count();
        let selected = store_ref.selected_item().cloned();
        let last_error = store_ref.last_error().map(ToOwned::to_owned);
        let logs: Vec<String> = store_ref.event_log().iter().cloned().collect();

        let selection_section = if selection_count > 1 {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded(px(RADIUS_SM))
                .border_1()
                .border_color(palette.hair_strong)
                .bg(palette.surface)
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(palette.fg)
                        .child(format!("{selection_count} items selected")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(palette.fg2)
                        .child("Drag any selected card to move together, or delete the batch."),
                )
                .child(
                    div().flex().justify_end().child(
                        Button::new("btn-batch-delete")
                            .small()
                            .danger()
                            .icon(Icon::new(IconName::Trash))
                            .label(format!("Delete {selection_count}"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.store.update(cx, |store, cx| {
                                    store.remove_selected(cx);
                                });
                            })),
                    ),
                )
                .into_any_element()
        } else {
            match selected {
                Some(item) => {
                    let is_note = matches!(item.kind(), BoardItemKind::Note { .. });
                    let kind_detail = match item.kind() {
                        BoardItemKind::AssetRef { artifact_id } => {
                            Some(format!("asset: {}", artifact_id.as_str()))
                        }
                        BoardItemKind::Collection { collection_id } => {
                            Some(format!("collection: {}", collection_id.as_str()))
                        }
                        BoardItemKind::WorkflowRef { workflow_id } => {
                            Some(format!("workflow: {}", workflow_id.as_str()))
                        }
                        BoardItemKind::RunRef { run_id } => {
                            Some(format!("run: {}", run_id.as_str()))
                        }
                        BoardItemKind::Note { .. } => None,
                    };
                    let id_for_save = item.id().clone();
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_2()
                        .rounded(px(RADIUS_SM))
                        .border_1()
                        .border_color(palette.hair_strong)
                        .bg(palette.surface)
                        .child(div().text_xs().font_semibold().child(format!(
                            "{} ({})",
                            item.kind().label(),
                            item.id().as_str()
                        )))
                        .child(div().text_xs().text_color(palette.fg2).child(format!(
                            "pos: ({}, {})  |  size: {}x{}  |  z: {}{}",
                            item.position().x,
                            item.position().y,
                            item.size().width,
                            item.size().height,
                            item.z(),
                            if item.is_locked() { "  |  locked" } else { "" }
                        )))
                        .when_some(kind_detail, |el, detail| {
                            el.child(div().text_xs().text_color(palette.fg2).child(detail))
                        })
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
                                .flex()
                                .justify_end()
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
                    .rounded(px(RADIUS_SM))
                    .border_1()
                    .border_color(palette.hair_strong)
                    .bg(palette.surface)
                    .text_xs()
                    .text_color(palette.fg2)
                    .child("No item selected")
                    .into_any_element(),
            }
        };

        div()
            .size_full()
            .bg(palette.app)
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .text_color(palette.fg)
            .child(selection_section)
            .child(match last_error {
                Some(err) => div()
                    .p_2()
                    .rounded(px(RADIUS_XS))
                    .border_1()
                    .border_color(palette.err)
                    .text_xs()
                    .text_color(palette.err)
                    .child(err)
                    .into_any_element(),
                None => div().into_any_element(),
            })
            .child(
                div()
                    .text_xs()
                    .text_color(palette.fg2)
                    .border_b_1()
                    .border_color(palette.hair_strong)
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
                            .bg(palette.tile)
                            .text_xs()
                            .text_color(palette.fg2)
                            .child(line)
                    })),
            )
    }
}
