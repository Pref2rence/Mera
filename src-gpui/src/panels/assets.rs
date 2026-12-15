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
use mera_core::model::AssetId;

use crate::bridge::ProjectAssetItem;
use crate::canvas::BoardCanvasPanel;
use crate::panels::{canvas_place_coords, format_bytes, media_icon_for_type};
use crate::state::{BoardStore, DragItemPreview, DraggedItemKind, DraggedWorkbenchItem};
use crate::theme::{MeraPalette, RADIUS_SM, RADIUS_XS};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssetMediaFilter {
    All,
    Images,
    Text,
    Other,
}

impl AssetMediaFilter {
    fn matches(self, media_type: &str) -> bool {
        match self {
            Self::All => true,
            Self::Images => media_type.starts_with("image/"),
            Self::Text => media_type.starts_with("text/") || media_type == "application/json",
            Self::Other => {
                !media_type.starts_with("image/")
                    && !media_type.starts_with("text/")
                    && media_type != "application/json"
            }
        }
    }
}

/// Left dock panel for browsing, importing, and placing project assets onto the Board.
pub struct AssetsPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    canvas: WeakEntity<BoardCanvasPanel>,
    search_input: Entity<InputState>,
    path_input: Entity<InputState>,
    scroll_handle: VirtualListScrollHandle,
    filter: AssetMediaFilter,
    assets: Vec<ProjectAssetItem>,
    last_asset_epoch: u64,
    last_project_epoch: u64,
    loading: bool,
    status_msg: Option<String>,
    _subs: Vec<Subscription>,
}

impl AssetsPanel {
    pub fn new(
        store: Entity<BoardStore>,
        canvas: WeakEntity<BoardCanvasPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter project assets..."));
        let path_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Or paste file path + Enter to import...")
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
                    this.import_from_path_input(window, cx);
                }
            },
        );
        let store_sub = cx.observe(&store, |this, store, cx| {
            let (asset_epoch, project_epoch) = {
                let s = store.read(cx);
                (s.asset_epoch(), s.project_epoch())
            };
            if asset_epoch != this.last_asset_epoch || project_epoch != this.last_project_epoch {
                this.last_asset_epoch = asset_epoch;
                this.last_project_epoch = project_epoch;
                this.reload_assets(cx);
            }
        });

        let mut panel = Self {
            focus_handle: cx.focus_handle(),
            store,
            canvas,
            search_input,
            path_input,
            scroll_handle: VirtualListScrollHandle::new(),
            filter: AssetMediaFilter::All,
            assets: Vec::new(),
            last_asset_epoch: 0,
            last_project_epoch: 0,
            loading: false,
            status_msg: None,
            _subs: vec![search_sub, path_sub, store_sub],
        };
        panel.reload_assets(cx);
        panel
    }

    pub fn reload_assets(&mut self, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        self.loading = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.list_project_assets() })
                .await;
            _ = this.update(cx, |panel, cx| {
                panel.loading = false;
                match result {
                    Ok(list) => {
                        panel.assets = list;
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

    fn import_via_picker(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Import Assets into Project".into()),
        });
        let bridge = Arc::clone(self.store.read(cx).bridge());
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            let count = paths.len();
            let result = cx
                .background_executor()
                .spawn(async move { bridge.import_project_assets(paths) })
                .await;
            _ = this.update(cx, |panel, cx| {
                match result {
                    Ok(ids) => {
                        panel.status_msg =
                            Some(format!("Imported {} of {count} file(s)", ids.len()));
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_assets_changed(cx));
                        panel.reload_assets(cx);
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

    fn import_from_path_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                .spawn(async move { bridge.import_project_assets(vec![path]) })
                .await;
            _ = this.update(cx, |panel, cx| {
                match result {
                    Ok(ids) => {
                        panel.status_msg = Some(format!("Imported {} asset", ids.len()));
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_assets_changed(cx));
                        panel.reload_assets(cx);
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

    fn filtered_assets(&self, cx: &App) -> Vec<ProjectAssetItem> {
        let query = self.search_input.read(cx).value().trim().to_lowercase();
        self.assets
            .iter()
            .filter(|item| self.filter.matches(&item.media_type))
            .filter(|item| {
                query.is_empty()
                    || item.name.to_lowercase().contains(&query)
                    || item.id.to_lowercase().contains(&query)
                    || item.media_type.to_lowercase().contains(&query)
            })
            .cloned()
            .collect()
    }

    fn place_asset(&self, asset_id_str: &str, cx: &mut Context<Self>) {
        let Ok(asset_id) = AssetId::try_new(asset_id_str) else {
            return;
        };
        let (x, y) = canvas_place_coords(&self.canvas, cx);
        self.store.update(cx, |store, cx| {
            store.place_asset(asset_id, x, y, cx);
        });
    }
}

impl EventEmitter<PanelEvent> for AssetsPanel {}

impl Focusable for AssetsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for AssetsPanel {
    fn panel_name(&self) -> &'static str {
        "AssetsPanel"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }
}

impl Panel for AssetsPanel {
    fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        "Assets"
    }
}

impl Render for AssetsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = MeraPalette::for_theme(cx.theme());
        let filtered = self.filtered_assets(cx);
        let item_sizes = Rc::new(vec![size(px(260.), px(64.)); filtered.len()]);
        let total = self.assets.len();
        let shown = filtered.len();

        let filter_chip = |id: &'static str, label: &'static str, target: AssetMediaFilter| {
            let active = self.filter == target;
            Button::new(id)
                .xsmall()
                .when_else(active, |b| b.primary(), |b| b.ghost())
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.filter = target;
                    cx.notify();
                }))
        };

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
                        Button::new("assets-import-btn")
                            .small()
                            .primary()
                            .icon(Icon::new(IconName::Upload))
                            .label("Import Files…")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_via_picker(cx);
                            })),
                    )
                    .child(
                        Button::new("assets-refresh-btn")
                            .small()
                            .ghost()
                            .icon(Icon::new(IconName::RefreshCw))
                            .tooltip("Refresh project assets")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reload_assets(cx);
                            })),
                    ),
            )
            .child(Input::new(&self.path_input))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().flex_1().child(Input::new(&self.search_input))),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(filter_chip("asset-f-all", "All", AssetMediaFilter::All))
                    .child(filter_chip(
                        "asset-f-img",
                        "Images",
                        AssetMediaFilter::Images,
                    ))
                    .child(filter_chip("asset-f-txt", "Text", AssetMediaFilter::Text))
                    .child(filter_chip(
                        "asset-f-other",
                        "Other",
                        AssetMediaFilter::Other,
                    )),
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
                    .text_xs()
                    .text_color(palette.fg2)
                    .border_b_1()
                    .border_color(palette.hair_strong)
                    .pb_1()
                    .child(if self.loading {
                        "Loading project assets…".to_owned()
                    } else {
                        format!("Project Assets ({shown}/{total}) · drag or click Place")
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
                        "No project assets yet. Import files above."
                    } else {
                        "No assets match the current filter."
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
                            "project-assets-vlist",
                            item_sizes,
                            move |this, range, _, cx| {
                                let palette = MeraPalette::for_theme(cx.theme());
                                range
                                    .filter_map(|ix| rows.get(ix).cloned())
                                    .map(|asset| {
                                        let id_for_place = asset.id.clone();
                                        let drag_payload =
                                            AssetId::try_new(&asset.id).ok().map(|aid| {
                                                DraggedWorkbenchItem {
                                                    kind: DraggedItemKind::ProjectAsset(aid),
                                                    label: asset.name.clone(),
                                                }
                                            });
                                        let base = div()
                                            .id(SharedString::from(format!(
                                                "asset-row-{}",
                                                asset.id
                                            )))
                                            .w_full()
                                            .pb_1p5()
                                            .child(
                                                div()
                                                    .w_full()
                                                    .p_2()
                                                    .rounded(px(RADIUS_SM))
                                                    .border_1()
                                                    .border_color(palette.hair_strong)
                                                    .bg(palette.surface)
                                                    .hover(|s| s.border_color(palette.accent_line))
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .w(px(30.))
                                                            .h(px(30.))
                                                            .flex_shrink_0()
                                                            .rounded(px(RADIUS_XS))
                                                            .bg(palette.tile)
                                                            .text_color(palette.fg2)
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .child(
                                                                Icon::new(media_icon_for_type(
                                                                    &asset.media_type,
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
                                                                    .child(asset.name.clone()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .truncate()
                                                                    .text_xs()
                                                                    .text_color(palette.fg3)
                                                                    .child(format!(
                                                                        "{} · {}",
                                                                        asset.media_type,
                                                                        format_bytes(asset.size)
                                                                    )),
                                                            ),
                                                    )
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "asset-place-{}",
                                                            asset.id
                                                        )))
                                                        .xsmall()
                                                        .secondary()
                                                        .label("Place")
                                                        .on_click(
                                                            this.store_place_listener(
                                                                id_for_place,
                                                                cx,
                                                            ),
                                                        ),
                                                    ),
                                            );

                                        if let Some(payload) = drag_payload {
                                            let label = payload.label.clone();
                                            base.on_drag(payload, move |_, _, _, cx| {
                                                cx.new(|_| DragItemPreview::new(label.clone()))
                                            })
                                            .into_any_element()
                                        } else {
                                            base.into_any_element()
                                        }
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

impl AssetsPanel {
    fn store_place_listener(
        &self,
        asset_id: String,
        cx: &mut Context<Self>,
    ) -> impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static {
        cx.listener(move |this, _, _, cx| {
            this.place_asset(&asset_id, cx);
        })
    }
}
