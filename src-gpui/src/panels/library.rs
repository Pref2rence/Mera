use std::collections::BTreeSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _,
    VirtualListScrollHandle, v_virtual_list,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, PathPromptOptions, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window, div, px, size,
};
use mera_app_host::LibraryItem;
use mera_core::model::AssetId;

use crate::bridge::{PreflightGate, StorageConfirmRequest, StorageConfirmSlot};
use crate::canvas::BoardCanvasPanel;
use crate::panels::{
    MediaFilter, WhenBg as _, canvas_place_coords, format_bytes, friendly_media_label,
    media_icon_for_type, render_filter_pill, render_status_banner, render_storage_confirm_banner,
};
use crate::state::{BoardStore, DragItemPreview, DraggedItemKind, DraggedWorkbenchItem};
use crate::theme::{MeraPalette, RADIUS_SM};

/// Full-page panel for browsing, adding to, removing from, and placing items from the global Asset Library.
pub struct LibraryPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    canvas: WeakEntity<BoardCanvasPanel>,
    search_input: Entity<InputState>,
    path_input: Entity<InputState>,
    scroll_handle: VirtualListScrollHandle,
    filter: MediaFilter,
    show_path_bar: bool,
    items: Vec<LibraryItem>,
    selected_ids: BTreeSet<String>,
    last_library_epoch: u64,
    loading: bool,
    busy: bool,
    /// Monotonic guard so a superseded add/picker result cannot write or report.
    request: u64,
    /// Pending storage-budget confirmation for an add that is over budget.
    confirm: StorageConfirmSlot,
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
                // A library change makes any pending storage prompt stale.
                this.confirm.cancel();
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
            filter: MediaFilter::All,
            show_path_bar: false,
            items: Vec::new(),
            selected_ids: BTreeSet::new(),
            last_library_epoch: 0,
            loading: false,
            busy: false,
            request: 0,
            confirm: StorageConfirmSlot::default(),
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
        if self.busy || self.confirm.is_pending() {
            return;
        }
        self.request = self.request.saturating_add(1);
        let request = self.request;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Add Files to Global Library".into()),
        });
        cx.spawn(async move |this, cx| {
            let outcome = rx.await;
            _ = this.update(cx, |panel, cx| {
                if panel.request != request {
                    return;
                }
                match outcome {
                    Ok(Ok(Some(paths))) if !paths.is_empty() => panel.start_add(paths, false, cx),
                    Ok(Err(err)) => panel.status_msg = Some(err.to_string()),
                    _ => {}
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
        self.path_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.start_add(vec![path], false, cx);
    }

    /// Cancel an add awaiting explicit storage-budget confirmation.
    fn cancel_pending_add(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.confirm.decide(id, false).is_some() {
            self.status_msg = Some("Add cancelled · nothing was written".to_owned());
            cx.notify();
        }
    }

    /// Continue an add the user explicitly confirmed in the storage warning.
    fn continue_pending_add(&mut self, id: u64, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if self.confirm.decide(id, true) == Some(true) {
            self.start_add(paths, true, cx);
        }
    }

    fn start_add(&mut self, paths: Vec<PathBuf>, confirmed: bool, cx: &mut Context<Self>) {
        if self.busy || paths.is_empty() {
            return;
        }
        self.request = self.request.saturating_add(1);
        let request = self.request;
        self.busy = true;
        let bridge = Arc::clone(self.store.read(cx).bridge());
        let retry_paths = paths.clone();
        self.status_msg = Some(if confirmed {
            "Adding to global library…".to_owned()
        } else {
            "Checking storage budget…".to_owned()
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.add_library_files_preflighted(paths, confirmed) })
                .await;
            _ = this.update(cx, |panel, cx| {
                if panel.request != request {
                    return;
                }
                panel.busy = false;
                match result {
                    Ok(PreflightGate::NeedsConfirm(result)) => {
                        panel
                            .confirm
                            .offer(StorageConfirmRequest::new(retry_paths, result));
                        panel.status_msg = None;
                    }
                    Ok(PreflightGate::Completed(res)) => {
                        panel.confirm.cancel();
                        panel.status_msg =
                            Some(format!("Added {} item(s) to library", res.items.len()));
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_library_changed(cx));
                        panel.reload_library(cx);
                    }
                    Err(err) => {
                        panel.confirm.cancel();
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
            .filter(|item| self.filter.matches(&item.media_type))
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

    fn count_for_filter(&self, filter: MediaFilter) -> usize {
        self.items
            .iter()
            .filter(|item| filter.matches(&item.media_type))
            .count()
    }

    fn place_items(&mut self, item_ids: Vec<String>, cx: &mut Context<Self>) {
        if item_ids.is_empty() {
            return;
        }
        let (x, y) = canvas_place_coords(
            &self.canvas,
            if item_ids.len() == 1 {
                (240, 160)
            } else {
                (300, 200)
            },
            cx,
        );
        self.store.update(cx, |store, cx| {
            store.place_library_items(item_ids, x, y, None, cx);
        });
    }

    fn remove_item(&mut self, asset_id: AssetId, cx: &mut Context<Self>) {
        let id_str = asset_id.as_str().to_owned();
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.remove_library_item(asset_id) })
                .await;
            _ = this.update(cx, |panel, cx| {
                match result {
                    Ok(()) => {
                        panel.selected_ids.remove(&id_str);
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
}

impl Focusable for LibraryPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for LibraryPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = MeraPalette::for_theme(cx.theme());
        let filtered = self.filtered_items(cx);
        let item_sizes = Rc::new(vec![size(px(800.), px(46.)); filtered.len()]);
        let total = self.items.len();
        let selected_count = self.selected_ids.len();

        let filter_pills: Vec<_> = MediaFilter::ALL
            .into_iter()
            .map(|f| {
                let count = self.count_for_filter(f);
                let selected = self.filter == f;
                render_filter_pill(
                    SharedString::from(format!("lib-chip-{}", f.label())),
                    f.label(),
                    count,
                    selected,
                    &palette,
                    cx.listener(move |this, _, _, cx| {
                        this.filter = f;
                        cx.notify();
                    }),
                )
            })
            .collect();

        div()
            .size_full()
            .rounded_b(px(crate::theme::RADIUS_SHELL_INNER))
            .bg(palette.surface)
            .px(px(24.))
            .pt(px(20.))
            .pb(px(28.))
            .flex()
            .flex_col()
            .gap_4()
            .text_color(palette.fg)
            .child(
                div()
                    .text_xs()
                    .text_color(palette.fg2)
                    .child("Shared across projects · Placing an item adds a copy to this project"),
            )
            // Top horizontal toolbar row
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    // Search pill
                    .child(
                        div()
                            .w(px(240.))
                            .h(px(32.))
                            .px_3()
                            .rounded_full()
                            .border_1()
                            .border_color(palette.hair_strong)
                            .bg(palette.surface)
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::Search)
                                    .size(px(14.))
                                    .text_color(palette.fg3),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.search_input)
                                        .appearance(false)
                                        .bordered(false)
                                        .focus_bordered(false)
                                        .cleanable(true)
                                        .small(),
                                ),
                            ),
                    )
                    // Media filter pills
                    .child(div().flex().items_center().gap_1p5().children(filter_pills))
                    // Right-aligned action pills
                    .child(
                        div()
                            .ml_auto()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(selected_count > 0, |el| {
                                el.child(
                                    Button::new("lib-clear-sel")
                                        .small()
                                        .ghost()
                                        .rounded(px(9999.))
                                        .label("Clear")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.selected_ids.clear();
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                Button::new("lib-place-sel")
                                    .small()
                                    .rounded(px(9999.))
                                    .when_else(
                                        selected_count > 0,
                                        |b| b.primary(),
                                        |b| b.secondary(),
                                    )
                                    .icon(Icon::new(IconName::Layers))
                                    .label(if selected_count > 0 {
                                        format!("Place Selected ({selected_count})")
                                    } else {
                                        "Place Selected".to_owned()
                                    })
                                    .disabled(selected_count == 0)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let ids: Vec<String> =
                                            this.selected_ids.iter().cloned().collect();
                                        this.selected_ids.clear();
                                        this.place_items(ids, cx);
                                    })),
                            )
                            .child(
                                Button::new("lib-add-btn")
                                    .small()
                                    .secondary()
                                    .rounded(px(9999.))
                                    .icon(Icon::new(IconName::Plus))
                                    .label("Add Files")
                                    .disabled(self.busy || self.confirm.is_pending())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.add_via_picker(cx);
                                    })),
                            )
                            .child(
                                Button::new("lib-toggle-path-btn")
                                    .small()
                                    .when_else(self.show_path_bar, |b| b.secondary(), |b| b.ghost())
                                    .rounded(px(9999.))
                                    .icon(Icon::new(IconName::ExternalLink))
                                    .tooltip("Paste file path to add")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_path_bar = !this.show_path_bar;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("lib-refresh-btn")
                                    .small()
                                    .secondary()
                                    .rounded(px(9999.))
                                    .icon(Icon::new(IconName::RefreshCw))
                                    .tooltip("Refresh global library")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.reload_library(cx);
                                    })),
                            ),
                    ),
            )
            // Collapsible path-paste bar
            .when(self.show_path_bar, |el| {
                el.child(
                    div()
                        .p_2()
                        .rounded(px(RADIUS_SM))
                        .border_1()
                        .border_color(palette.hair)
                        .bg(palette.ground)
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(Input::new(&self.path_input)))
                        .child(
                            Button::new("lib-add-path-submit")
                                .small()
                                .secondary()
                                .label("Add Path")
                                .disabled(self.busy || self.confirm.is_pending())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_from_path_input(window, cx);
                                })),
                        ),
                )
            })
            // Explicit storage-budget warning: Cancel writes nothing, Continue adds.
            .when_some(
                self.confirm
                    .pending()
                    .map(|(id, request)| (id, request.warning(), request.paths.clone())),
                |el, (id, warning, paths)| {
                    el.child(render_storage_confirm_banner(
                        "lib-confirm-cancel",
                        "lib-confirm-continue",
                        "Continue Add",
                        warning,
                        &palette,
                        cx.listener(move |this, _, _, cx| {
                            this.cancel_pending_add(id, cx);
                        }),
                        cx.listener(move |this, _, _, cx| {
                            this.continue_pending_add(id, paths.clone(), cx);
                        }),
                    ))
                },
            )
            // Status banner
            .when_some(self.status_msg.clone(), |el, msg| {
                el.child(render_status_banner(
                    "lib-dismiss-status",
                    msg,
                    &palette,
                    cx.listener(|this, _, _, cx| {
                        this.status_msg = None;
                        cx.notify();
                    }),
                ))
            })
            // Table area
            .child(if self.loading && total == 0 {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(palette.fg2)
                    .child("Loading global library…")
                    .into_any_element()
            } else if filtered.is_empty() {
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(40.))
                            .h(px(40.))
                            .rounded(px(12.))
                            .bg(palette.tile)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(palette.fg3)
                            .child(Icon::new(IconName::FolderOpen).size(px(18.))),
                    )
                    .child(div().text_sm().font_medium().text_color(palette.fg).child(
                        if total == 0 {
                            "Global library is empty"
                        } else {
                            "No matching items"
                        },
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.fg2)
                            .child(if total == 0 {
                                "Use Add Files above to store reusable media in the global library."
                            } else {
                                "Try clearing your search or choosing another media filter."
                            }),
                    )
                    .into_any_element()
            } else {
                let rows = Rc::new(filtered);
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    // Table column headers
                    .child(
                        div()
                            .h(px(34.))
                            .px_3()
                            .border_b_1()
                            .border_color(palette.hair)
                            .flex()
                            .items_center()
                            .gap_3()
                            .text_xs()
                            .text_color(palette.fg2)
                            .child(div().flex_1().min_w_0().child("Name"))
                            .child(div().w(px(136.)).flex_shrink_0().child("Type"))
                            .child(div().w(px(220.)).flex_shrink_0().child("Size / Details"))
                            .child(
                                div()
                                    .w(px(236.))
                                    .flex_shrink_0()
                                    .text_right()
                                    .child("Actions"),
                            ),
                    )
                    // Virtualized rows
                    .child(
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
                                                let asset_id = item.id.clone();
                                                let id_str = item.id.as_str().to_owned();
                                                let is_selected =
                                                    this.selected_ids.contains(&id_str);
                                                let id_for_toggle = id_str.clone();
                                                let id_for_place = id_str.clone();
                                                let drag_payload = DraggedWorkbenchItem {
                                                    kind: DraggedItemKind::LibraryItem(
                                                        id_str.clone(),
                                                    ),
                                                    label: item.name.clone(),
                                                };
                                                let drag_label = item.name.clone();
                                                let details = if item.tags.is_empty() {
                                                    format_bytes(item.size)
                                                } else {
                                                    format!(
                                                        "{} · #{}",
                                                        format_bytes(item.size),
                                                        item.tags.join(" #")
                                                    )
                                                };
                                                let type_label =
                                                    friendly_media_label(&item.media_type);

                                                div()
                                                    .id(SharedString::from(format!(
                                                        "lib-row-{id_str}"
                                                    )))
                                                    .w_full()
                                                    .h(px(46.))
                                                    .px_3()
                                                    .border_b_1()
                                                    .border_color(palette.hair_soft)
                                                    .when_bg(is_selected, palette.accent_tint)
                                                    .when(!is_selected, |el| {
                                                        el.hover(|s| s.bg(palette.hover))
                                                    })
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .gap_3()
                                                    .on_drag(drag_payload, move |_, _, _, cx| {
                                                        cx.new(|_| {
                                                            DragItemPreview::new(drag_label.clone())
                                                        })
                                                    })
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
                                                    // Name column
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .flex()
                                                            .items_center()
                                                            .gap_2p5()
                                                            .child(
                                                                Icon::new(media_icon_for_type(
                                                                    &item.media_type,
                                                                ))
                                                                .size(px(15.))
                                                                .text_color(if is_selected {
                                                                    palette.accent
                                                                } else {
                                                                    palette.fg3
                                                                }),
                                                            )
                                                            .child(
                                                                div()
                                                                    .truncate()
                                                                    .text_xs()
                                                                    .font_medium()
                                                                    .text_color(palette.fg)
                                                                    .child(item.name.clone()),
                                                            ),
                                                    )
                                                    // Type column
                                                    .child(
                                                        div()
                                                            .w(px(136.))
                                                            .flex_shrink_0()
                                                            .truncate()
                                                            .text_xs()
                                                            .text_color(palette.fg2)
                                                            .child(type_label),
                                                    )
                                                    // Size / Details column
                                                    .child(
                                                        div()
                                                            .w(px(220.))
                                                            .flex_shrink_0()
                                                            .truncate()
                                                            .text_xs()
                                                            .text_color(palette.fg2)
                                                            .child(details),
                                                    )
                                                    // Actions column
                                                    .child(
                                                        div()
                                                            .w(px(236.))
                                                            .flex_shrink_0()
                                                            .flex()
                                                            .items_center()
                                                            .justify_end()
                                                            .gap_1p5()
                                                            .child(
                                                                Button::new(SharedString::from(
                                                                    format!("lib-place-{id_str}"),
                                                                ))
                                                                .xsmall()
                                                                .secondary()
                                                                .rounded(px(9999.))
                                                                .icon(Icon::new(IconName::Plus))
                                                                .label("Place on Canvas")
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        cx.stop_propagation();
                                                                        this.place_items(
                                                                            vec![
                                                                                id_for_place
                                                                                    .clone(),
                                                                            ],
                                                                            cx,
                                                                        );
                                                                    },
                                                                )),
                                                            )
                                                            .child(
                                                                Button::new(SharedString::from(
                                                                    format!("lib-remove-{id_str}"),
                                                                ))
                                                                .xsmall()
                                                                .ghost()
                                                                .rounded(px(9999.))
                                                                .label("Remove")
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        cx.stop_propagation();
                                                                        this.remove_item(
                                                                            asset_id.clone(),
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
                            .child(Scrollbar::vertical(&self.scroll_handle)),
                    )
                    .into_any_element()
            })
    }
}
