use std::collections::BTreeSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel, PanelEvent};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _, VirtualListScrollHandle, v_virtual_list,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window,
    div, px, size,
};
use mera_app_host::LibraryItem;

use crate::canvas::BoardCanvasPanel;
use crate::panels::{WhenBg as _, canvas_place_coords, format_bytes, media_icon_for_type};
use crate::state::{BoardStore, DragItemPreview, DraggedItemKind, DraggedWorkbenchItem};
use crate::theme::{MeraPalette, RADIUS_SM, RADIUS_XS};

/// Left dock panel for browsing, adding to, and placing items from the global Asset Library.
pub struct LibraryPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    canvas: WeakEntity<BoardCanvasPanel>,
    search_input: Entity<InputState>,
    path_input: Entity<InputState>,
    scroll_handle: VirtualListScrollHandle,
    items: Vec<LibraryItem>,
    selected_ids: BTreeSet<String>,
    last_library_epoch: u64,
    loading: bool,
    status_msg: Option<String>,
    _subs: Vec<Subscription>,
}

impl LibraryPanel {
    pub fn new(
        store: Entity<BoardStore>,
        canvas: WeakEntity<BoardCanvasPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search global library..."));
        let path_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Or paste file path + Enter to add...")
        });

        let search_sub =
            cx.subscribe_in(&search_input, window, |_, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
        let path_sub = cx.subscribe_in(
            &path_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.add_from_path_input(window, cx);
                }
            },
        );
        let store_sub = cx.observe(&store, |this, store, cx| {
            let epoch = store.read(cx).library_epoch();
            if epoch != this.last_library_epoch {
                this.last_library_epoch = epoch;
                this.reload_library(cx);
            }
        });

        let mut panel = Self {
            focus_handle: cx.focus_handle(),
            store,
            canvas,
            search_input,
            path_input,
            scroll_handle: VirtualListScrollHandle::new(),
            items: Vec::new(),
            selected_ids: BTreeSet::new(),
            last_library_epoch: 0,
            loading: false,
            status_msg: None,
            _subs: vec![search_sub, path_sub, store_sub],
        };
        panel.reload_library(cx);
        panel
    }

    pub fn reload_library(&mut self, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        self.loading = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.list_library_items(None, None) })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.loading = false;
                match result {
                    Ok(list) => {
                        panel
                            .selected_ids
                            .retain(|id| list.iter().any(|it| it.id.as_str() == id));
                        panel.items = list;
                        panel.status_msg = None;
                    }
                    Err(err) => {
                        panel.status_msg = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add_via_picker(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Add Files to Global Library".into()),
        });
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move { bridge.add_library_files(paths) })
                .await;
            _ = this.update(cx, |panel, cx| {
                match result {
                    Ok(res) => {
                        panel.status_msg =
                            Some(format!("Added {} item(s) to library", res.items.len()));
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_library_changed(cx));
                        panel.reload_library(cx);
                    }
                    Err(err) => {
                        panel.status_msg = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add_from_path_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.path_input.read(cx).value().to_string();
        let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
        if trimmed.is_empty() {
            return;
        }
        let path = PathBuf::from(trimmed);
        let bridge = Arc::clone(self.store.read(cx).bridge());
        self.path_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.add_library_files(vec![path]) })
                .await;
            _ = this.update(cx, |panel, cx| {
                match result {
                    Ok(res) => {
                        panel.status_msg = Some(format!("Added {} item(s)", res.items.len()));
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_library_changed(cx));
                        panel.reload_library(cx);
                    }
                    Err(err) => {
                        panel.status_msg = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn filtered_items(&self, cx: &App) -> Vec<LibraryItem> {
        let query = self.search_input.read(cx).value().trim().to_lowercase();
        self.items
            .iter()
            .filter(|item| {
                query.is_empty()
                    || item.name.to_lowercase().contains(&query)
                    || item.id.as_str().to_lowercase().contains(&query)
                    || item.media_type.to_lowercase().contains(&query)
                    || item.tags.iter().any(|t| t.to_lowercase().contains(&query))
            })
            .cloned()
            .collect()
    }

    fn place_items(&mut self, item_ids: Vec<String>, cx: &mut Context<Self>) {
        if item_ids.is_empty() {
            return;
        }
        let (x, y) = canvas_place_coords(&self.canvas, cx);
        self.store.update(cx, |store, cx| {
            store.place_library_items(item_ids, x, y, None, cx);
        });
    }
}

impl EventEmitter<PanelEvent> for LibraryPanel {}

impl Focusable for LibraryPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for LibraryPanel {
    fn panel_name(&self) -> &'static str {
        "LibraryPanel"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }
}

impl Panel for LibraryPanel {
    fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        "Library"
    }
}

impl Render for LibraryPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = MeraPalette::for_theme(cx.theme());
        let filtered = self.filtered_items(cx);
        let item_sizes = Rc::new(vec![size(px(260.), px(64.)); filtered.len()]);
        let total = self.items.len();
        let shown = filtered.len();
        let selected_count = self.selected_ids.len();

        div()
            .size_full()
            .bg(palette.app)
            .flex()
            .flex_col()
            .gap_2p5()
            .p_3()
            .text_color(palette.fg)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        Button::new("lib-add-btn")
                            .small()
                            .primary()
                            .icon(Icon::new(IconName::Plus))
                            .label("Add to Library…")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.add_via_picker(cx);
                            })),
                    )
                    .child(
                        Button::new("lib-refresh-btn")
                            .small()
                            .ghost()
                            .icon(Icon::new(IconName::RefreshCw))
                            .tooltip("Refresh global library")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reload_library(cx);
                            })),
                    ),
            )
            .child(Input::new(&self.path_input))
            .child(Input::new(&self.search_input))
            .when(selected_count > 0, |el| {
                el.child(
                    div()
                        .p_2()
                        .rounded(px(RADIUS_XS))
                        .bg(palette.accent_tint)
                        .border_1()
                        .border_color(palette.accent_line)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_medium()
                                .child(format!("{selected_count} selected")),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    Button::new("lib-clear-sel")
                                        .xsmall()
                                        .ghost()
                                        .label("Clear")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.selected_ids.clear();
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("lib-place-sel")
                                        .xsmall()
                                        .primary()
                                        .label(if selected_count > 1 {
                                            "Place as Collection"
                                        } else {
                                            "Place"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let ids: Vec<String> =
                                                this.selected_ids.iter().cloned().collect();
                                            this.selected_ids.clear();
                                            this.place_items(ids, cx);
                                        })),
                                ),
                        ),
                )
            })
            .when_some(self.status_msg.clone(), |el, msg| {
                el.child(
                    div()
                        .px_2()
                        .py_1()
                        .rounded(px(RADIUS_XS))
                        .bg(palette.tile)
                        .text_xs()
                        .text_color(palette.fg2)
                        .child(msg),
                )
            })
            .child(
                div()
                    .text_xs()
                    .text_color(palette.fg2)
                    .border_b_1()
                    .border_color(palette.hair_strong)
                    .pb_1()
                    .child(if self.loading {
                        "Loading global library…".to_owned()
                    } else {
                        format!("Global Library ({shown}/{total}) · click row to select, or Place")
                    }),
            )
            .child(if filtered.is_empty() {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(palette.fg3)
                    .child(if total == 0 {
                        "Global library is empty. Add files above."
                    } else {
                        "No library items match your search."
                    })
                    .into_any_element()
            } else {
                let rows = Rc::new(filtered);
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_virtual_list(
                            cx.entity().clone(),
                            "global-library-vlist",
                            item_sizes,
                            move |this, range, _, cx| {
                                let palette = MeraPalette::for_theme(cx.theme());
                                range
                                    .filter_map(|ix| rows.get(ix).cloned())
                                    .map(|item| {
                                        let id_str = item.id.as_str().to_owned();
                                        let is_selected = this.selected_ids.contains(&id_str);
                                        let id_for_toggle = id_str.clone();
                                        let id_for_place = id_str.clone();
                                        let drag_payload = DraggedWorkbenchItem {
                                            kind: DraggedItemKind::LibraryItem(id_str.clone()),
                                            label: item.name.clone(),
                                        };
                                        let drag_label = item.name.clone();
                                        let subtitle = if item.tags.is_empty() {
                                            format!(
                                                "{} · {}",
                                                item.media_type,
                                                format_bytes(item.size)
                                            )
                                        } else {
                                            format!(
                                                "{} · #{}",
                                                format_bytes(item.size),
                                                item.tags.join(" #")
                                            )
                                        };

                                        div()
                                            .id(SharedString::from(format!("lib-row-{id_str}")))
                                            .w_full()
                                            .pb_1p5()
                                            .on_drag(drag_payload, move |_, _, _, cx| {
                                                cx.new(|_| DragItemPreview::new(drag_label.clone()))
                                            })
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "lib-card-{id_str}"
                                                    )))
                                                    .w_full()
                                                    .p_2()
                                                    .rounded(px(RADIUS_SM))
                                                    .border_1()
                                                    .border_color(if is_selected {
                                                        palette.accent_line
                                                    } else {
                                                        palette.hair_strong
                                                    })
                                                    .when_bg(is_selected, palette.accent_tint)
                                                    .when(!is_selected, |el| el.bg(palette.surface))
                                                    .hover(|s| s.border_color(palette.accent_line))
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if this
                                                            .selected_ids
                                                            .contains(&id_for_toggle)
                                                        {
                                                            this.selected_ids
                                                                .remove(&id_for_toggle);
                                                        } else {
                                                            this.selected_ids
                                                                .insert(id_for_toggle.clone());
                                                        }
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        div()
                                                            .w(px(30.))
                                                            .h(px(30.))
                                                            .flex_shrink_0()
                                                            .rounded(px(RADIUS_XS))
                                                            .bg(palette.tile)
                                                            .text_color(if is_selected {
                                                                palette.accent
                                                            } else {
                                                                palette.fg2
                                                            })
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .child(
                                                                Icon::new(media_icon_for_type(
                                                                    &item.media_type,
                                                                ))
                                                                .size(px(15.)),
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
                                                                    .font_semibold()
                                                                    .text_color(palette.fg)
                                                                    .child(item.name.clone()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .truncate()
                                                                    .text_xs()
                                                                    .text_color(palette.fg3)
                                                                    .child(subtitle),
                                                            ),
                                                    )
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "lib-place-{id_str}"
                                                        )))
                                                        .xsmall()
                                                        .secondary()
                                                        .label("Place")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.place_items(
                                                                    vec![id_for_place.clone()],
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    ),
                                            )
                                    })
                                    .collect()
                            },
                        )
                        .track_scroll(&self.scroll_handle)
                        .size_full(),
                    )
                    .child(Scrollbar::vertical(&self.scroll_handle))
                    .into_any_element()
            })
    }
}
