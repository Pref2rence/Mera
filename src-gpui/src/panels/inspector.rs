use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use mera_core::board::BoardItemKind;
use mera_core::model::BoardItemId;

use crate::panels::WhenBg as _;
use crate::state::{BoardStore, note_preview};
use crate::theme::{MeraPalette, RADIUS_LG, RADIUS_MD, RADIUS_SHELL_INNER, RADIUS_SM, RADIUS_XS};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InspectorTab {
    #[default]
    Inspector,
    Activity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorEvent {
    Close,
}

type Key = (String, BoardItemId);
#[derive(Debug, PartialEq)]
struct Draft {
    base: String,
    text: String,
    submitted: Option<String>,
}
impl Draft {
    /// Only the matching snapshot confirms an asynchronous save.
    fn reconcile(&mut self, current: &str) -> bool {
        if self.submitted.as_deref() == Some(current) {
            self.base = current.to_owned();
            self.submitted = None;
        }
        self.text != current
    }
}

/// Floating right drawer displaying selection properties (`Inspector`) and the live `Activity` feed.
pub struct InspectorPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    note_editor: Entity<TextareaState>,
    active_tab: InspectorTab,
    synced_key: Option<(Key, String)>,
    drafts: std::collections::BTreeMap<Key, Draft>,
    _subs: Vec<Subscription>,
}

impl InspectorPanel {
    pub fn new(store: Entity<BoardStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let note_editor = cx.new(|cx| TextareaState::new(window, cx).placeholder("Edit note..."));
        let editor_sub = cx.observe(&note_editor, |_, _, cx| cx.notify());
        let store_sub = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            focus_handle: cx.focus_handle(),
            store,
            note_editor,
            active_tab: InspectorTab::Inspector,
            synced_key: None,
            drafts: Default::default(),
            _subs: vec![store_sub, editor_sub],
        }
    }

    fn sync_editor_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((key, base)) = &self.synced_key {
            let text = self.note_editor.read(cx).value().to_string();
            if text != *base || self.drafts.contains_key(key) {
                self.drafts
                    .entry(key.clone())
                    .or_insert_with(|| Draft {
                        base: base.clone(),
                        text: String::new(),
                        submitted: None,
                    })
                    .text = text;
            }
        }
        let store = self.store.read(cx);
        let project = store.active_project_id().as_str();
        self.drafts.retain(|(pid, id), draft| {
            if pid != project {
                return true;
            }
            if let Some(item) = store
                .items()
                .iter()
                .find(|i| i.id() == id && matches!(i.kind(), BoardItemKind::Note { .. }))
            {
                return draft.reconcile(note_preview(item));
            }
            true
        });
        let next = store
            .selected_item()
            .filter(|i| {
                store.selection_count() == 1 && matches!(i.kind(), BoardItemKind::Note { .. })
            })
            .map(|i| {
                (
                    (project.to_owned(), i.id().clone()),
                    note_preview(i).to_owned(),
                )
            });
        if next != self.synced_key {
            self.synced_key = next;
            let value = self
                .synced_key
                .as_ref()
                .map(|(key, base)| self.drafts.get(key).map_or(base, |d| &d.text).clone())
                .unwrap_or_default();
            if self.note_editor.read(cx).value() != value {
                self.note_editor
                    .update(cx, |editor, cx| editor.set_value(value, window, cx));
            }
        }
    }

    fn save_draft(&mut self, key: &Key, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_editor_if_needed(window, cx);
        let Some((current, base)) = &self.synced_key else {
            return;
        };
        let Some(d) = self.drafts.get_mut(key) else {
            return;
        };
        if current != key || base != &d.base {
            return;
        }
        let text = d.text.clone();
        d.submitted = Some(text.clone());
        self.store
            .update(cx, |store, cx| store.update_note(key.1.clone(), text, cx));
    }

    pub fn allow_close(
        &mut self,
        quitting: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_editor_if_needed(window, cx);
        if self.drafts.is_empty() {
            return true;
        }
        let panel = cx.weak_entity();
        let savable = self.synced_key.as_ref().and_then(|(key, base)| {
            self.drafts
                .get(key)
                .filter(|d| d.base == *base)
                .map(|_| key.clone())
        });
        let mut options = vec!["Cancel", "Discard and close"];
        if savable.is_some() {
            options.push("Save current note");
        }
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            "Unsaved notes",
            Some("Return to Inspector to save your notes, or discard all drafts."),
            &options,
            cx,
        );
        window
            .spawn(cx, async move |cx| match answer.await {
                Ok(1) => {
                    let _ = cx.update(|window, cx| {
                        if quitting {
                            cx.quit()
                        } else {
                            window.remove_window()
                        }
                    });
                }
                Ok(2) => {
                    if let Some(key) = savable {
                        let _ = cx.update(|window, cx| {
                            panel.update(cx, |panel, cx| panel.save_draft(&key, window, cx))
                        });
                    }
                }
                _ => {}
            })
            .detach();
        false
    }

    fn render_segmented_tabs(
        &self,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tab_button =
            |id: &'static str, tab: InspectorTab, icon: IconName, label: &'static str| {
                let active = self.active_tab == tab;
                div()
                    .id(id)
                    .flex_1()
                    .h(px(28.))
                    .rounded(px(RADIUS_XS + 1.0))
                    .border_1()
                    .border_color(if active {
                        palette.hair
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .when_bg(active, palette.surface)
                    .when(active, |el| el.shadow_xs())
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_1p5()
                    .text_xs()
                    .font_medium()
                    .text_color(if active { palette.fg } else { palette.fg2 })
                    .when(!active, |el| el.hover(|s| s.text_color(palette.fg)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.active_tab = tab;
                        cx.notify();
                    }))
                    .child(Icon::new(icon).size(px(13.)).text_color(if active {
                        palette.fg2
                    } else {
                        palette.fg3
                    }))
                    .child(label)
            };

        div()
            .mx_4()
            .mb_3()
            .p(px(3.))
            .rounded(px(RADIUS_MD))
            .bg(palette.app)
            .border_1()
            .border_color(palette.hair_soft)
            .flex()
            .items_center()
            .gap_1()
            .child(tab_button(
                "inspector-tab-props",
                InspectorTab::Inspector,
                IconName::SlidersHorizontal,
                "Inspector",
            ))
            .child(tab_button(
                "inspector-tab-activity",
                InspectorTab::Activity,
                IconName::Activity,
                "Activity",
            ))
    }

    fn render_inspector_body(
        &self,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let store_ref = self.store.read(cx);
        let selection_count = store_ref.selection_count();
        let selected = store_ref.selected_item().cloned();
        let last_error = store_ref.last_error().map(ToOwned::to_owned);

        let selection_section = if selection_count > 1 {
            div()
                .flex()
                .flex_col()
                .gap_2p5()
                .p_3p5()
                .rounded(px(RADIUS_LG))
                .border_1()
                .border_color(palette.hair)
                .bg(palette.ground)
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
                        .child("Drag any selected card to move together, or remove the selection."),
                )
                .child(
                    div().flex().justify_end().pt_1().child(
                        Button::new("btn-batch-delete")
                            .small()
                            .ghost()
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
                            Some(("Asset", artifact_id.as_str().to_owned()))
                        }
                        BoardItemKind::Collection { collection_id } => {
                            Some(("Collection", collection_id.as_str().to_owned()))
                        }
                        BoardItemKind::WorkflowRef { workflow_id } => {
                            Some(("Workflow", workflow_id.as_str().to_owned()))
                        }
                        BoardItemKind::RunRef { run_id } => {
                            Some(("Run", run_id.as_str().to_owned()))
                        }
                        BoardItemKind::Note { .. } => None,
                    };
                    let key = (
                        store_ref.active_project_id().as_str().to_owned(),
                        item.id().clone(),
                    );
                    let draft = self.drafts.get(&key);
                    let conflict = draft.is_some_and(|d| d.base != note_preview(&item));
                    div()
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .p_3p5()
                        .rounded(px(RADIUS_LG))
                        .border_1()
                        .border_color(palette.hair)
                        .bg(palette.ground)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(palette.fg)
                                        .child(item.kind().label().to_owned()),
                                )
                                .child(
                                    div()
                                        .px_1p5()
                                        .py(px(2.))
                                        .rounded(px(RADIUS_XS))
                                        .bg(palette.tile)
                                        .text_xs()
                                        .text_color(palette.fg3)
                                        .truncate()
                                        .child(item.id().as_str().to_owned()),
                                ),
                        )
                        .child(div().text_xs().text_color(palette.fg2).child(format!(
                            "x: {}  ·  y: {}  ·  {}×{}  ·  z: {}{}",
                            item.position().x,
                            item.position().y,
                            item.size().width,
                            item.size().height,
                            item.z(),
                            if item.is_locked() { "  ·  locked" } else { "" }
                        )))
                        .when_some(kind_detail, |el, (label, detail)| {
                            el.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .text_xs()
                                    .text_color(palette.fg2)
                                    .child(div().text_color(palette.fg3).child(format!("{label}:")))
                                    .child(div().truncate().child(detail)),
                            )
                        })
                        .child(if is_note {
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .pt_1()
                                .when(draft.is_some(), |el| {
                                    el.child(
                                        div()
                                            .flex()
                                            .justify_between()
                                            .child(if conflict {
                                                "Changed elsewhere"
                                            } else {
                                                "Unsaved"
                                            })
                                            .child(
                                                Button::new("discard")
                                                    .small()
                                                    .label("Discard")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let Some((key, _)) =
                                                            this.synced_key.take()
                                                        {
                                                            this.drafts.remove(&key);
                                                        }
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                                })
                                .child(Textarea::new(&self.note_editor).h(px(140.)))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            Button::new("btn-delete-item")
                                                .small()
                                                .ghost()
                                                .icon(Icon::new(IconName::Trash))
                                                .label("Delete")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.store.update(cx, |store, cx| {
                                                        store.remove_selected(cx);
                                                    });
                                                })),
                                        )
                                        .when(!conflict, |el| {
                                            el.child(
                                                Button::new("btn-save-note")
                                                    .small()
                                                    .secondary()
                                                    .label("Save Note")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.save_draft(&key, window, cx);
                                                        },
                                                    )),
                                            )
                                        }),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .flex()
                                .justify_end()
                                .pt_1()
                                .child(
                                    Button::new("btn-delete-nonnote")
                                        .small()
                                        .ghost()
                                        .icon(Icon::new(IconName::Trash))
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
                    .p_6()
                    .rounded(px(RADIUS_LG))
                    .border_1()
                    .border_color(palette.hair)
                    .bg(palette.ground)
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_center()
                    .child(
                        div()
                            .w(px(34.))
                            .h(px(34.))
                            .rounded(px(RADIUS_SM))
                            .bg(palette.tile)
                            .text_color(palette.fg3)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(IconName::SlidersHorizontal).size(px(15.))),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(palette.fg)
                            .child("No item selected"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.fg3)
                            .child("Select any card on the canvas to inspect or edit it."),
                    )
                    .into_any_element(),
            }
        };

        div()
            .id("inspector-props-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(selection_section)
            .when_some(last_error, |el, err| {
                el.child(
                    div()
                        .p_2p5()
                        .rounded(px(RADIUS_SM))
                        .border_1()
                        .border_color(palette.err.opacity(0.45))
                        .bg(palette.err.opacity(0.08))
                        .text_xs()
                        .text_color(palette.err)
                        .child(err),
                )
            })
    }

    fn render_activity_body(
        &self,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let store_ref = self.store.read(cx);
        let logs: Vec<String> = store_ref.event_log().iter().cloned().collect();
        let can_undo = store_ref.can_undo();
        let can_redo = store_ref.can_redo();

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .px_4()
                    .py_2p5()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.fg3)
                            .child(format!("{} event(s)", logs.len())),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .when(can_undo, |el| {
                                el.child(
                                    Button::new("activity-undo-btn")
                                        .xsmall()
                                        .ghost()
                                        .icon(Icon::new(IconName::Undo2))
                                        .label("Undo")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.store.update(cx, |store, cx| store.undo(cx));
                                        })),
                                )
                            })
                            .when(can_redo, |el| {
                                el.child(
                                    Button::new("activity-redo-btn")
                                        .xsmall()
                                        .ghost()
                                        .icon(Icon::new(IconName::Redo2))
                                        .label("Redo")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.store.update(cx, |store, cx| store.redo(cx));
                                        })),
                                )
                            }),
                    ),
            )
            .child(if logs.is_empty() {
                div()
                    .flex_1()
                    .px_6()
                    .pb_10()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_center()
                    .child(
                        div()
                            .w(px(34.))
                            .h(px(34.))
                            .rounded(px(RADIUS_SM))
                            .bg(palette.tile)
                            .text_color(palette.fg3)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(IconName::Activity).size(px(15.))),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(palette.fg)
                            .child("No activity yet"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.fg3)
                            .child("Board changes and agent operations appear here."),
                    )
                    .into_any_element()
            } else {
                div()
                    .id("inspector-event-log")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px_3()
                    .pb_3()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(logs.into_iter().map(|line| {
                        div()
                            .px_2()
                            .py_1p5()
                            .rounded(px(RADIUS_SM))
                            .hover(|s| s.bg(palette.hover))
                            .flex()
                            .items_start()
                            .gap_2()
                            .child(
                                div()
                                    .mt(px(2.))
                                    .w(px(22.))
                                    .h(px(22.))
                                    .flex_shrink_0()
                                    .rounded(px(RADIUS_XS))
                                    .bg(palette.tile)
                                    .text_color(palette.fg2)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(Icon::new(IconName::Activity).size(px(12.))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(palette.fg2)
                                    .child(line),
                            )
                    }))
                    .into_any_element()
            })
    }
}

impl EventEmitter<InspectorEvent> for InspectorPanel {}

impl Focusable for InspectorPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for InspectorPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_editor_if_needed(window, cx);

        let palette = MeraPalette::for_theme(cx.theme());
        let store = self.store.read(cx);
        let missing = self.drafts.keys().any(|(pid, id)| {
            pid == store.active_project_id().as_str()
                && !store
                    .items()
                    .iter()
                    .any(|i| i.id() == id && matches!(i.kind(), BoardItemKind::Note { .. }))
        });
        let project_name = self
            .store
            .read(cx)
            .active_project()
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Workspace".to_owned());

        div()
            .id("inspector-drawer-inner")
            .track_focus(&self.focus_handle)
            .size_full()
            .rounded(px(RADIUS_SHELL_INNER))
            .bg(palette.surface)
            .flex()
            .flex_col()
            .text_color(palette.fg)
            .child(
                div()
                    .px_4()
                    .pt_3()
                    .pb_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_semibold()
                            .text_color(palette.fg)
                            .child(project_name),
                    )
                    .child(
                        div()
                            .id("inspector-close-btn")
                            .w(px(28.))
                            .h(px(28.))
                            .rounded(px(RADIUS_SM))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(palette.fg2)
                            .hover(|s| s.bg(palette.hover).text_color(palette.fg))
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(InspectorEvent::Close);
                            }))
                            .child(Icon::new(IconName::X).size(px(15.))),
                    ),
            )
            .when(missing, |el| {
                el.child(
                    div()
                        .mx_4()
                        .text_xs()
                        .child("Note removed. Undo deletion or copy your drafts."),
                )
            })
            .when(!self.drafts.is_empty(), |el| {
                el.child(
                    Button::new("copy-drafts")
                        .small()
                        .label(format!("Copy unsaved notes ({})", self.drafts.len()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let text = this
                                .drafts
                                .iter()
                                .map(|((p, id), d)| format!("{p} / {}\n{}", id.as_str(), d.text))
                                .collect::<Vec<_>>()
                                .join("\n\n");
                            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                        })),
                )
            })
            .child(self.render_segmented_tabs(&palette, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .border_t_1()
                    .border_color(palette.hair_soft)
                    .flex()
                    .flex_col()
                    .child(match self.active_tab {
                        InspectorTab::Inspector => {
                            self.render_inspector_body(&palette, cx).into_any_element()
                        }
                        InspectorTab::Activity => {
                            self.render_activity_body(&palette, cx).into_any_element()
                        }
                    }),
            )
    }
}

#[test]
fn draft_survives_external_change_and_inflight_edits() {
    let mut d = Draft {
        base: "A".into(),
        text: "B".into(),
        submitted: None,
    };
    assert!(d.reconcile("A"));
    assert!(d.reconcile("C"));
    assert_eq!(d.base, "A");
    d.submitted = Some("B".into());
    d.text = "D".into();
    assert!(d.reconcile("B"));
    assert_eq!(d.base, "B");
    assert!(!d.reconcile("D"));
}

#[test]
fn failed_save_after_unrelated_move_keeps_retryable_draft() {
    let temp = tempfile::tempdir().unwrap();
    let bridge = crate::bridge::HostBridge::bootstrap(temp.path().to_owned()).unwrap();
    let project = bridge.active_project_id();
    let before = bridge.snapshot_blocking().unwrap();
    let id = before.items[0].id().clone();
    let mut draft = Draft {
        base: note_preview(&before.items[0]).to_owned(),
        text: "重试后保存".into(),
        submitted: Some("重试后保存".into()),
    };
    bridge
        .move_items(vec![(before.items[1].id().clone(), 900, 800)])
        .unwrap();
    assert!(
        bridge
            .update_note(&project, before.version, id.clone(), draft.text.clone())
            .is_err()
    );
    let after = bridge.snapshot_blocking().unwrap();
    let current = note_preview(after.items.iter().find(|i| i.id() == &id).unwrap());
    assert!(draft.reconcile(current));
    assert_eq!(draft.base, current);
    assert_eq!(draft.text, "重试后保存");
    bridge
        .update_note(&project, after.version, id.clone(), draft.text.clone())
        .unwrap();
    let saved = bridge.snapshot_blocking().unwrap();
    assert!(!draft.reconcile(note_preview(
        saved.items.iter().find(|i| i.id() == &id).unwrap()
    )));
    bridge.shutdown();
}
