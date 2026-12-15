use std::collections::BTreeSet;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel, PanelEvent};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window, div, px,
};
use mera_app_host::CollectionSummary;
use mera_core::board::BoardItemKind;
use mera_core::model::CollectionId;

use crate::bridge::{CollectionDetail, ProjectAssetItem};
use crate::canvas::BoardCanvasPanel;
use crate::panels::{WhenBg as _, canvas_place_coords};
use crate::state::{BoardStore, DragItemPreview, DraggedItemKind, DraggedWorkbenchItem};
use crate::theme::{MeraPalette, RADIUS_SM, RADIUS_XS};

/// Left dock panel for creating, inspecting, and placing Collections onto the Board.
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

impl EventEmitter<PanelEvent> for CollectionsPanel {}

impl Focusable for CollectionsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for CollectionsPanel {
    fn panel_name(&self) -> &'static str {
        "CollectionsPanel"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }
}

impl Panel for CollectionsPanel {
    fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        "Collections"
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

        let inspected = self.inspected_detail.clone();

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
                    .p_2p5()
                    .rounded(px(RADIUS_SM))
                    .border_1()
                    .border_color(palette.hair_strong)
                    .bg(palette.surface)
                    .flex()
                    .flex_col()
                    .gap_2()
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
                                    .text_xs()
                                    .font_semibold()
                                    .child(Icon::new(IconName::Layers).size(px(14.)))
                                    .child("Create Collection"),
                            )
                            .child(div().text_xs().text_color(palette.fg3).child(format!(
                                "{} asset(s) picked",
                                self.selected_asset_ids.len()
                            ))),
                    )
                    .child(Input::new(&self.name_input))
                    .when(!self.project_assets.is_empty(), |el| {
                        el.child(
                            div()
                                .id("col-asset-picker")
                                .max_h(px(108.))
                                .overflow_y_scrollbar()
                                .flex()
                                .flex_wrap()
                                .gap_1()
                                .children(self.project_assets.iter().map(|asset| {
                                    let aid = asset.id.clone();
                                    let picked = self.selected_asset_ids.contains(&aid);
                                    let aid_click = aid.clone();
                                    div()
                                        .id(SharedString::from(format!("col-pick-{aid}")))
                                        .px_2()
                                        .py_1()
                                        .rounded(px(RADIUS_XS))
                                        .border_1()
                                        .border_color(if picked {
                                            palette.accent
                                        } else {
                                            palette.hair_strong
                                        })
                                        .when_bg(picked, palette.accent_tint)
                                        .when(!picked, |d| d.bg(palette.tile))
                                        .text_xs()
                                        .text_color(if picked { palette.fg } else { palette.fg2 })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if this.selected_asset_ids.contains(&aid_click) {
                                                this.selected_asset_ids.remove(&aid_click);
                                            } else {
                                                this.selected_asset_ids.insert(aid_click.clone());
                                            }
                                            cx.notify();
                                        }))
                                        .child(asset.name.clone())
                                })),
                        )
                    })
                    .child(
                        div().flex().justify_end().child(
                            Button::new("col-create-btn")
                                .small()
                                .primary()
                                .icon(Icon::new(IconName::Plus))
                                .label("Create & Place")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_create(window, cx);
                                })),
                        ),
                    ),
            )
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
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().flex_1().child(Input::new(&self.search_input)))
                    .child(
                        Button::new("col-refresh-btn")
                            .small()
                            .ghost()
                            .icon(Icon::new(IconName::RefreshCw))
                            .tooltip("Refresh collections")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reload(cx);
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
                    .child(format!("Collections ({})", filtered.len())),
            )
            .child(
                div()
                    .id("collections-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .when(filtered.is_empty(), |el| {
                        el.child(
                            div()
                                .py_4()
                                .text_xs()
                                .text_color(palette.fg3)
                                .child("No collections in this project yet."),
                        )
                    })
                    .children(filtered.into_iter().map(|col| {
                        let cid = col.id.as_str().to_owned();
                        let is_inspected = self.inspected_id.as_deref() == Some(&cid);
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
                                cx.new(|_| DragItemPreview::new(drag_label.clone()))
                            })
                            .p_2()
                            .rounded(px(RADIUS_SM))
                            .border_1()
                            .border_color(if is_inspected {
                                palette.accent_line
                            } else {
                                palette.hair_strong
                            })
                            .when_bg(is_inspected, palette.accent_tint)
                            .when(!is_inspected, |d| d.bg(palette.surface))
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("col-inspect-{cid}")))
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.inspect_collection(cid_inspect.clone(), cx);
                                            }))
                                            .child(
                                                div().text_color(palette.accent).child(
                                                    Icon::new(IconName::Layers).size(px(14.)),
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
                                                            .child(col.name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(palette.fg3)
                                                            .child(format!(
                                                                "{} slot(s) · v{}",
                                                                col.slot_count, col.version
                                                            )),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("col-place-{cid}")))
                                            .xsmall()
                                            .secondary()
                                            .label("Place")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.place_collection(&cid_place, cx);
                                            })),
                                    ),
                            )
                            .when(is_inspected, |el| {
                                if let Some(ref detail) = inspected
                                    && detail.id == cid
                                {
                                    el.child(
                                        div()
                                            .pt_1()
                                            .border_t_1()
                                            .border_color(palette.hair_strong)
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .when(detail.slots.is_empty(), |s| {
                                                s.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(palette.fg3)
                                                        .child("No slots"),
                                                )
                                            })
                                            .children(detail.slots.iter().map(|slot| {
                                                div()
                                                    .px_1p5()
                                                    .py_1()
                                                    .rounded(px(4.))
                                                    .bg(palette.tile)
                                                    .flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_1()
                                                    .text_xs()
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_color(palette.fg2)
                                                            .child(format!(
                                                                "{}: {}",
                                                                slot.slot_id, slot.asset_id
                                                            )),
                                                    )
                                                    .when(slot.stale_count > 0, |s| {
                                                        s.child(
                                                            div()
                                                                .text_color(palette.warn)
                                                                .child("stale"),
                                                        )
                                                    })
                                            })),
                                    )
                                } else {
                                    el
                                }
                            })
                    })),
            )
    }
}
