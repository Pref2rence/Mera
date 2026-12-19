use std::collections::BTreeSet;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, WeakEntity, Window, div, px,
};
use mera_app_host::CollectionSummary;
use mera_core::board::BoardItemKind;
use mera_core::model::CollectionId;

use crate::bridge::{CollectionDetail, ProjectAssetItem};
use crate::canvas::BoardCanvasPanel;
use crate::panels::{WhenBg as _, canvas_place_coords, render_pill, render_status_banner};
use crate::state::{BoardStore, DragItemPreview, DraggedItemKind, DraggedWorkbenchItem};
use crate::theme::{MeraPalette, RADIUS_LG, RADIUS_SM, RADIUS_XS};

/// Full-page panel for creating, inspecting, and placing Collections onto the Board.
pub struct CollectionsPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    canvas: WeakEntity<BoardCanvasPanel>,
    name_input: Entity<InputState>,
    search_input: Entity<InputState>,
    collections: Vec<CollectionSummary>,
    project_assets: Vec<ProjectAssetItem>,
    selected_asset_ids: BTreeSet<String>,
    inspected_id: Option<String>,
    inspected_detail: Option<CollectionDetail>,
    last_collection_epoch: u64,
    last_asset_epoch: u64,
    last_project_epoch: u64,
    status_msg: Option<String>,
    _subs: Vec<Subscription>,
}

impl CollectionsPanel {
    pub fn new(
        store: Entity<BoardStore>,
        canvas: WeakEntity<BoardCanvasPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New collection name..."));
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter collections..."));

        let name_sub = cx.subscribe_in(
            &name_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_create(window, cx);
                }
            },
        );
        let search_sub =
            cx.subscribe_in(&search_input, window, |_, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
        let store_sub = cx.observe(&store, |this, store, cx| {
            let (col_epoch, asset_epoch, proj_epoch) = {
                let s = store.read(cx);
                (s.collection_epoch(), s.asset_epoch(), s.project_epoch())
            };
            if col_epoch != this.last_collection_epoch
                || asset_epoch != this.last_asset_epoch
                || proj_epoch != this.last_project_epoch
            {
                let project_changed = proj_epoch != this.last_project_epoch;
                this.last_collection_epoch = col_epoch;
                this.last_asset_epoch = asset_epoch;
                this.last_project_epoch = proj_epoch;
                if project_changed {
                    this.selected_asset_ids.clear();
                    this.inspected_id = None;
                    this.inspected_detail = None;
                }
                this.reload(cx);
            }
        });

        let mut panel = Self {
            focus_handle: cx.focus_handle(),
            store,
            canvas,
            name_input,
            search_input,
            collections: Vec::new(),
            project_assets: Vec::new(),
            selected_asset_ids: BTreeSet::new(),
            inspected_id: None,
            inspected_detail: None,
            last_collection_epoch: 0,
            last_asset_epoch: 0,
            last_project_epoch: 0,
            status_msg: None,
            _subs: vec![name_sub, search_sub, store_sub],
        };
        panel.reload(cx);
        panel
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        let inspected = self.inspected_id.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let collections = bridge.list_collections()?;
                    let assets = bridge.list_project_assets()?;
                    let detail = match inspected {
                        Some(ref cid) if collections.iter().any(|c| c.id.as_str() == cid) => {
                            bridge.get_collection(cid).ok()
                        }
                        _ => None,
                    };
                    Ok::<_, mera_app_host::AppHostError>((collections, assets, detail))
                })
                .await;

            _ = this.update(cx, |panel, cx| {
                match result {
                    Ok((collections, assets, detail)) => {
                        panel
                            .selected_asset_ids
                            .retain(|aid| assets.iter().any(|a| &a.id == aid));
                        panel.collections = collections;
                        panel.project_assets = assets;
                        panel.inspected_detail = detail;
                        if panel.inspected_detail.is_none() {
                            panel.inspected_id = None;
                        }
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

    fn inspect_collection(&mut self, collection_id: String, cx: &mut Context<Self>) {
        if self.inspected_id.as_deref() == Some(&collection_id) {
            self.inspected_id = None;
            self.inspected_detail = None;
            cx.notify();
            return;
        }
        self.inspected_id = Some(collection_id.clone());
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.get_collection(&collection_id) })
                .await;
            _ = this.update(cx, |panel, cx| {
                match result {
                    Ok(detail) => panel.inspected_detail = Some(detail),
                    Err(err) => panel.status_msg = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn submit_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.status_msg = Some("Enter a collection name first.".to_owned());
            cx.notify();
            return;
        }
        let assets: Vec<String> = if self.selected_asset_ids.is_empty() {
            // Convenience: if user has AssetRef items selected on the Board, include them.
            let store_ref = self.store.read(cx);
            store_ref
                .items()
                .iter()
                .filter(|item| store_ref.is_selected(item.id()))
                .filter_map(|item| match item.kind() {
                    BoardItemKind::AssetRef { artifact_id } => {
                        Some(artifact_id.as_str().to_owned())
                    }
                    _ => None,
                })
                .collect()
        } else {
            self.selected_asset_ids.iter().cloned().collect()
        };

        self.name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.selected_asset_ids.clear();
        self.status_msg = None;
        self.store.update(cx, |store, cx| {
            store.create_collection(name, assets, cx);
        });
    }

    fn place_collection(&self, col_id_str: &str, cx: &mut Context<Self>) {
        let Ok(col_id) = CollectionId::try_new(col_id_str) else {
            return;
        };
        let (x, y) = canvas_place_coords(&self.canvas, cx);
        self.store.update(cx, |store, cx| {
            store.place_collection(col_id, x, y, cx);
        });
    }
}

impl Focusable for CollectionsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for CollectionsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = MeraPalette::for_theme(cx.theme());
        let query = self.search_input.read(cx).value().trim().to_lowercase();
        let filtered: Vec<CollectionSummary> = self
            .collections
            .iter()
            .filter(|c| {
                query.is_empty()
                    || c.name.to_lowercase().contains(&query)
                    || c.id.as_str().to_lowercase().contains(&query)
            })
            .cloned()
            .collect();

        let total_count = self.collections.len();
        let inspected = self.inspected_detail.clone();

        div()
            .id("collections-panel-scroll")
            .size_full()
            .rounded_b(px(crate::theme::RADIUS_SHELL_INNER))
            .bg(palette.ground)
            .overflow_y_scrollbar()
            .text_color(palette.fg)
            .child(
                div().w_full().flex().justify_center().child(
                    div()
                        .w_full()
                        .max_w(px(896.))
                        .px(px(32.))
                        .py(px(28.))
                        .flex()
                        .flex_col()
                        .gap_5()
                        // Page header
                        .child(
                            div()
                                .flex()
                                .items_start()
                                .justify_between()
                                .gap_4()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xl()
                                                .font_semibold()
                                                .text_color(palette.fg)
                                                .child("Collections"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(palette.fg2)
                                                .child("Group project assets into multi-slot collections, inspect slots, and place them onto the canvas."),
                                        ),
                                )
                                .child(
                                    Button::new("col-refresh-btn")
                                        .small()
                                        .ghost()
                                        .icon(Icon::new(IconName::RefreshCw))
                                        .label("Refresh")
                                        .tooltip("Refresh collections")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.reload(cx);
                                        })),
                                ),
                        )
                        // Status banner
                        .when_some(self.status_msg.clone(), |el, msg| {
                            el.child(render_status_banner(
                                "col-dismiss-status",
                                msg,
                                &palette,
                                cx.listener(|this, _, _, cx| {
                                    this.status_msg = None;
                                    cx.notify();
                                }),
                            ))
                        })
                        // Two-column editorial workspace
                        .child(
                            div()
                                .flex()
                                .items_start()
                                .gap_6()
                                // Left column: Search + Collections List & Slot Inspection
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_3()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_3()
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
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
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(palette.fg3)
                                                        .child(format!(
                                                            "{}/{} collections",
                                                            filtered.len(),
                                                            total_count
                                                        )),
                                                ),
                                        )
                                        .when(filtered.is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .p_5()
                                                    .rounded(px(RADIUS_LG))
                                                    .border_1()
                                                    .border_color(palette.hair)
                                                    .bg(palette.surface)
                                                    .shadow_xs()
                                                    .text_xs()
                                                    .text_color(palette.fg2)
                                                    .child(if total_count == 0 {
                                                        "No collections in this project yet. Create one using the form on the right."
                                                    } else {
                                                        "No collections match your filter."
                                                    }),
                                            )
                                        })
                                        .children(filtered.into_iter().map(|col| {
                                            let cid = col.id.as_str().to_owned();
                                            let is_inspected =
                                                self.inspected_id.as_deref() == Some(&cid);
                                            let cid_inspect = cid.clone();
                                            let cid_place = cid.clone();
                                            let drag_payload = DraggedWorkbenchItem {
                                                kind: DraggedItemKind::Collection(col.id.clone()),
                                                label: col.name.clone(),
                                            };
                                            let drag_label = col.name.clone();

                                            div()
                                                .id(SharedString::from(format!("col-row-{cid}")))
                                                .on_drag(drag_payload, move |_, _, _, cx| {
                                                    cx.new(|_| {
                                                        DragItemPreview::new(drag_label.clone())
                                                    })
                                                })
                                                .p_4()
                                                .rounded(px(RADIUS_LG))
                                                .border_1()
                                                .border_color(if is_inspected {
                                                    palette.accent_line
                                                } else {
                                                    palette.hair
                                                })
                                                .when_bg(is_inspected, palette.accent_tint)
                                                .when(!is_inspected, |d| d.bg(palette.surface))
                                                .shadow_xs()
                                                .flex()
                                                .flex_col()
                                                .gap_3()
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_3()
                                                        .child(
                                                            div()
                                                                .id(SharedString::from(format!(
                                                                    "col-inspect-{cid}"
                                                                )))
                                                                .flex_1()
                                                                .min_w_0()
                                                                .cursor_pointer()
                                                                .flex()
                                                                .items_center()
                                                                .gap_2p5()
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.inspect_collection(
                                                                            cid_inspect.clone(),
                                                                            cx,
                                                                        );
                                                                    },
                                                                ))
                                                                .child(
                                                                    div()
                                                                        .w(px(32.))
                                                                        .h(px(32.))
                                                                        .rounded(px(RADIUS_SM))
                                                                        .bg(palette.tile)
                                                                        .text_color(palette.accent)
                                                                        .flex()
                                                                        .items_center()
                                                                        .justify_center()
                                                                        .flex_shrink_0()
                                                                        .child(
                                                                            Icon::new(
                                                                                IconName::Layers,
                                                                            )
                                                                            .size(px(15.)),
                                                                        ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .flex()
                                                                        .flex_col()
                                                                        .gap_0p5()
                                                                        .child(
                                                                            div()
                                                                                .truncate()
                                                                                .text_sm()
                                                                                .font_semibold()
                                                                                .text_color(
                                                                                    palette.fg,
                                                                                )
                                                                                .child(
                                                                                    col.name
                                                                                        .clone(),
                                                                                ),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .flex()
                                                                                .items_center()
                                                                                .gap_1p5()
                                                                                .child(render_pill(
                                                                                    format!(
                                                                                        "{} slot(s)",
                                                                                        col.slot_count
                                                                                    ),
                                                                                    palette.fg2,
                                                                                    palette.tile,
                                                                                ))
                                                                                .child(
                                                                                    div()
                                                                                        .text_xs()
                                                                                        .text_color(
                                                                                            palette
                                                                                                .fg3,
                                                                                        )
                                                                                        .child(format!(
                                                                                            "v{}",
                                                                                            col.version
                                                                                        )),
                                                                                ),
                                                                        ),
                                                                ),
                                                        )
                                                        .child(
                                                            Button::new(SharedString::from(
                                                                format!("col-place-{cid}"),
                                                            ))
                                                            .small()
                                                            .secondary()
                                                            .rounded(px(9999.))
                                                            .icon(Icon::new(IconName::Plus))
                                                            .label("Place")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.place_collection(
                                                                        &cid_place, cx,
                                                                    );
                                                                },
                                                            )),
                                                        ),
                                                )
                                                .when(is_inspected, |el| {
                                                    if let Some(ref detail) = inspected
                                                        && detail.id == cid
                                                    {
                                                        el.child(
                                                            div()
                                                                .pt_3()
                                                                .border_t_1()
                                                                .border_color(palette.hair_soft)
                                                                .flex()
                                                                .flex_col()
                                                                .gap_1p5()
                                                                .when(
                                                                    detail.slots.is_empty(),
                                                                    |s| {
                                                                        s.child(
                                                                            div()
                                                                                .text_xs()
                                                                                .text_color(
                                                                                    palette.fg3,
                                                                                )
                                                                                .child("No slots"),
                                                                        )
                                                                    },
                                                                )
                                                                .children(detail.slots.iter().map(
                                                                    |slot| {
                                                                        div()
                                                                            .px_2p5()
                                                                            .py_1p5()
                                                                            .rounded(px(RADIUS_XS))
                                                                            .bg(palette.ground)
                                                                            .border_1()
                                                                            .border_color(
                                                                                palette.hair_soft,
                                                                            )
                                                                            .flex()
                                                                            .items_center()
                                                                            .justify_between()
                                                                            .gap_2()
                                                                            .text_xs()
                                                                            .child(
                                                                                div()
                                                                                    .truncate()
                                                                                    .text_color(
                                                                                        palette.fg2,
                                                                                    )
                                                                                    .child(format!(
                                                                                        "{}: {}",
                                                                                        slot.slot_id,
                                                                                        slot.asset_id
                                                                                    )),
                                                                            )
                                                                            .when(
                                                                                slot.stale_count
                                                                                    > 0,
                                                                                |s| {
                                                                                    s.child(
                                                                                        render_pill(
                                                                                            "stale",
                                                                                            palette
                                                                                                .warn,
                                                                                            palette
                                                                                                .warn
                                                                                                .opacity(
                                                                                                    0.14,
                                                                                                ),
                                                                                        ),
                                                                                    )
                                                                                },
                                                                            )
                                                                    },
                                                                )),
                                                        )
                                                    } else {
                                                        el
                                                    }
                                                })
                                        })),
                                )
                                // Right column: Create Collection Form Card
                                .child(
                                    div()
                                        .w(px(312.))
                                        .flex_shrink_0()
                                        .p_4()
                                        .rounded(px(RADIUS_LG))
                                        .border_1()
                                        .border_color(palette.hair)
                                        .bg(palette.surface)
                                        .shadow_xs()
                                        .flex()
                                        .flex_col()
                                        .gap_3()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .text_sm()
                                                        .font_semibold()
                                                        .child(
                                                            Icon::new(IconName::Layers)
                                                                .size(px(15.)),
                                                        )
                                                        .child("Create Collection"),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(palette.fg3)
                                                        .child(format!(
                                                            "{} picked",
                                                            self.selected_asset_ids.len()
                                                        )),
                                                ),
                                        )
                                        .child(Input::new(&self.name_input))
                                        .when(!self.project_assets.is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_1p5()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(palette.fg2)
                                                            .child("Include project assets (optional)"),
                                                    )
                                                    .child(
                                                        div()
                                                            .id("col-asset-picker")
                                                            .max_h(px(160.))
                                                            .overflow_y_scrollbar()
                                                            .flex()
                                                            .flex_wrap()
                                                            .gap_1p5()
                                                            .children(self.project_assets.iter().map(
                                                                |asset| {
                                                                    let aid = asset.id.clone();
                                                                    let picked = self
                                                                        .selected_asset_ids
                                                                        .contains(&aid);
                                                                    let aid_click = aid.clone();
                                                                    div()
                                                                        .id(SharedString::from(
                                                                            format!(
                                                                                "col-pick-{aid}"
                                                                            ),
                                                                        ))
                                                                        .px_2()
                                                                        .py_1()
                                                                        .rounded(px(9999.))
                                                                        .cursor_pointer()
                                                                        .border_1()
                                                                        .border_color(if picked {
                                                                            palette.accent_line
                                                                        } else {
                                                                            palette.hair
                                                                        })
                                                                        .when_bg(
                                                                            picked,
                                                                            palette.accent_tint,
                                                                        )
                                                                        .when(!picked, |d| {
                                                                            d.bg(palette.ground)
                                                                        })
                                                                        .text_xs()
                                                                        .text_color(if picked {
                                                                            palette.accent
                                                                        } else {
                                                                            palette.fg2
                                                                        })
                                                                        .on_click(cx.listener(
                                                                            move |this, _, _, cx| {
                                                                                if this
                                                                                    .selected_asset_ids
                                                                                    .contains(&aid_click)
                                                                                {
                                                                                    this.selected_asset_ids
                                                                                        .remove(&aid_click);
                                                                                } else {
                                                                                    this.selected_asset_ids
                                                                                        .insert(aid_click.clone());
                                                                                }
                                                                                cx.notify();
                                                                            },
                                                                        ))
                                                                        .child(asset.name.clone())
                                                                },
                                                            )),
                                                    ),
                                            )
                                        })
                                        .child(
                                            div().flex().justify_end().child(
                                                Button::new("col-create-btn")
                                                    .small()
                                                    .primary()
                                                    .rounded(px(9999.))
                                                    .icon(Icon::new(IconName::Plus))
                                                    .label("Create & Place")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.submit_create(window, cx);
                                                    })),
                                            ),
                                        ),
                                ),
                        ),
                ),
            )
    }
}
