use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::{ScrollableElement as _, Scrollbar};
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
use mera_core::model::AssetId;

use crate::bridge::{PreflightGate, ProjectAssetItem, StorageConfirmRequest, StorageConfirmSlot};
use crate::canvas::BoardCanvasPanel;
use crate::panels::{
    MediaFilter, canvas_place_coords, format_bytes, friendly_media_label, media_icon_for_type,
    render_filter_pill, render_pill, render_status_banner, render_storage_confirm_banner,
};
use crate::state::{BoardStore, DragItemPreview, DraggedItemKind, DraggedWorkbenchItem};
use crate::theme::{MeraPalette, RADIUS_LG, RADIUS_SM, RADIUS_XS};
use crate::thumbnails::{
    BoundedImageCache, DEFAULT_IMAGE_CACHE_MAX_BYTES, DEFAULT_IMAGE_CACHE_MAX_ENTRIES,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssetsViewMode {
    Grid,
    List,
}

/// Full-page panel for browsing, importing, and placing project assets onto the Board.
pub struct AssetsPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    canvas: WeakEntity<BoardCanvasPanel>,
    search_input: Entity<InputState>,
    path_input: Entity<InputState>,
    scroll_handle: VirtualListScrollHandle,
    filter: MediaFilter,
    view_mode: AssetsViewMode,
    show_path_bar: bool,
    assets: Vec<ProjectAssetItem>,
    last_asset_epoch: u64,
    last_project_epoch: u64,
    loading: bool,
    busy: bool,
    request: u64,
    /// Pending storage-budget confirmation for an import over budget.
    confirm: StorageConfirmSlot,
    image_cache: Entity<BoundedImageCache>,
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
        let store_sub = cx.observe_in(&store, window, |this, store, window, cx| {
            let (asset_epoch, project_epoch) = {
                let s = store.read(cx);
                (s.asset_epoch(), s.project_epoch())
            };
            if asset_epoch != this.last_asset_epoch || project_epoch != this.last_project_epoch {
                if project_epoch != this.last_project_epoch {
                    this.assets.clear();
                    this.filter = MediaFilter::All;
                    this.path_input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    this.search_input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    this.status_msg = None;
                    this.busy = false;
                    this.confirm.cancel();
                }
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
            filter: MediaFilter::All,
            view_mode: AssetsViewMode::Grid,
            show_path_bar: false,
            assets: Vec::new(),
            last_asset_epoch: 0,
            last_project_epoch: 0,
            loading: false,
            busy: false,
            request: 0,
            confirm: StorageConfirmSlot::default(),
            image_cache: BoundedImageCache::new(
                DEFAULT_IMAGE_CACHE_MAX_ENTRIES,
                DEFAULT_IMAGE_CACHE_MAX_BYTES,
                cx,
            ),
            status_msg: None,
            _subs: vec![search_sub, path_sub, store_sub],
        };
        panel.reload_assets(cx);
        panel
    }

    pub fn reload_assets(&mut self, cx: &mut Context<Self>) {
        let bridge = Arc::clone(self.store.read(cx).bridge());
        self.loading = true;
        self.request += 1;
        let request = self.request;
        let project = self.store.read(cx).active_project_id().clone();
        let epoch = self.store.read(cx).project_epoch();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.list_project_assets(&project) })
                .await;
            _ = this.update(cx, |panel, cx| {
                if request != panel.request || epoch != panel.store.read(cx).project_epoch() {
                    return;
                }
                panel.loading = false;
                match result {
                    Ok(list) => {
                        panel.assets = list;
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
        if self.busy {
            return;
        }
        self.busy = true;
        cx.notify();
        let epoch = self.store.read(cx).project_epoch();
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Import Assets into Project".into()),
        });
        cx.spawn(async move |this, cx| {
            let paths = rx.await;
            _ = this.update(cx, |panel, cx| {
                if panel.store.read(cx).project_epoch() != epoch {
                    return;
                }
                panel.busy = false;
                match paths {
                    Ok(Ok(Some(paths))) if !paths.is_empty() => panel.import(paths, cx),
                    Ok(Err(e)) => panel.status_msg = Some(e.to_string()),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn import_from_path_input(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.path_input.read(cx).value();
        let path = raw.trim().trim_matches('"').trim_matches('\'');
        if !path.is_empty() {
            self.import(vec![PathBuf::from(path)], cx);
        }
    }

    fn import(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        // Preflight runs before any write: an over-budget import must be
        // confirmed explicitly, and cancelling writes nothing.
        self.start_import(paths, false, cx);
    }

    /// Cancel an import awaiting explicit storage-budget confirmation.
    fn cancel_pending_import(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.confirm.decide(id, false).is_some() {
            self.status_msg = Some("Import cancelled · nothing was written".to_owned());
            cx.notify();
        }
    }

    /// Continue an import the user explicitly confirmed in the storage warning.
    fn continue_pending_import(&mut self, id: u64, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if self.confirm.decide(id, true) == Some(true) {
            self.start_import(paths, true, cx);
        }
    }

    fn start_import(&mut self, paths: Vec<PathBuf>, confirmed: bool, cx: &mut Context<Self>) {
        if self.busy || paths.is_empty() {
            return;
        }
        let count = paths.len();
        let store = self.store.read(cx);
        let bridge = Arc::clone(store.bridge());
        let project = store.active_project_id().clone();
        let epoch = store.project_epoch();
        self.busy = true;
        self.status_msg = Some(if confirmed {
            format!("Importing {count} file(s)…")
        } else {
            format!("Checking storage budget for {count} file(s)…")
        });
        cx.notify();
        let retry_paths = paths.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    bridge.import_project_assets_preflighted(&project, paths, confirmed)
                })
                .await;
            _ = this.update(cx, |panel, cx| {
                if panel.store.read(cx).project_epoch() != epoch {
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
                    Ok(PreflightGate::Completed(ids)) => {
                        panel.confirm.cancel();
                        panel.status_msg =
                            Some(format!("Import complete · {} asset(s)", ids.len()));
                        panel
                            .store
                            .update(cx, |store, cx| store.notify_assets_changed(cx));
                    }
                    Err(err) => {
                        panel.confirm.cancel();
                        panel.status_msg = Some(format!("Operation failed · {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn collect(&mut self, id: String, name: String, cx: &mut Context<Self>) {
        self.run_action(
            "Adding to global library…".into(),
            move |bridge, project| {
                bridge.collect_asset(project, &id, &name)?;
                Ok(format!("Added {name} to the global library"))
            },
            cx,
        );
    }

    fn run_action(
        &mut self,
        message: String,
        action: impl FnOnce(
            &crate::bridge::HostBridge,
            &mera_core::model::ProjectId,
        ) -> Result<String, mera_app_host::AppHostError>
        + Send
        + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        let store = self.store.read(cx);
        let bridge = Arc::clone(store.bridge());
        let project = store.active_project_id().clone();
        let epoch = store.project_epoch();
        self.busy = true;
        self.status_msg = Some(message);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { action(&bridge, &project) })
                .await;
            _ = this.update(cx, |panel, cx| {
                if panel.store.read(cx).project_epoch() != epoch {
                    return;
                }
                panel.busy = false;
                panel.status_msg =
                    Some(result.unwrap_or_else(|e| format!("Operation failed · {e}")));
                panel
                    .store
                    .update(cx, |store, cx| store.notify_assets_changed(cx));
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

    fn count_for_filter(&self, filter: MediaFilter) -> usize {
        self.assets
            .iter()
            .filter(|item| filter.matches(&item.media_type))
            .count()
    }

    fn place_asset(&self, asset_id_str: &str, cx: &mut Context<Self>) {
        let Ok(asset_id) = AssetId::try_new(asset_id_str) else {
            return;
        };
        let (x, y) = canvas_place_coords(&self.canvas, (260, 220), cx);
        self.store.update(cx, |store, cx| {
            store.place_asset(asset_id, x, y, cx);
        });
    }
}

impl Focusable for AssetsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for AssetsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = MeraPalette::for_theme(cx.theme());
        let filtered = self.filtered_assets(cx);
        let total = self.assets.len();

        let filter_pills: Vec<_> = MediaFilter::ALL
            .into_iter()
            .map(|f| {
                let count = self.count_for_filter(f);
                let selected = self.filter == f;
                render_filter_pill(
                    SharedString::from(format!("asset-f-{}", f.label())),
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

        let is_grid = self.view_mode == AssetsViewMode::Grid;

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
            .child(div().text_xs().text_color(palette.fg2).child(format!(
                "Project assets · {} of {} · Add to Library to reuse in other projects",
                filtered.len(),
                total
            )))
            // Top horizontal toolbar
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    // Rounded search pill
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
                    // Right-aligned view toggle & import actions
                    .child(
                        div()
                            .ml_auto()
                            .flex()
                            .items_center()
                            .gap_2()
                            // Grid / List view toggle
                            .child(
                                div()
                                    .p(px(2.))
                                    .rounded(px(RADIUS_SM))
                                    .border_1()
                                    .border_color(palette.hair)
                                    .bg(palette.tile)
                                    .flex()
                                    .items_center()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .id("assets-view-grid-btn")
                                            .w(px(26.))
                                            .h(px(24.))
                                            .rounded(px(RADIUS_XS))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when(is_grid, |el| {
                                                el.bg(palette.surface)
                                                    .text_color(palette.fg)
                                                    .shadow_xs()
                                            })
                                            .when(!is_grid, |el| {
                                                el.text_color(palette.fg3)
                                                    .hover(|s| s.text_color(palette.fg))
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.view_mode = AssetsViewMode::Grid;
                                                cx.notify();
                                            }))
                                            .child(Icon::new(IconName::LayoutGrid).size(px(14.))),
                                    )
                                    .child(
                                        div()
                                            .id("assets-view-list-btn")
                                            .w(px(26.))
                                            .h(px(24.))
                                            .rounded(px(RADIUS_XS))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when(!is_grid, |el| {
                                                el.bg(palette.surface)
                                                    .text_color(palette.fg)
                                                    .shadow_xs()
                                            })
                                            .when(is_grid, |el| {
                                                el.text_color(palette.fg3)
                                                    .hover(|s| s.text_color(palette.fg))
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.view_mode = AssetsViewMode::List;
                                                cx.notify();
                                            }))
                                            .child(Icon::new(IconName::List).size(px(14.))),
                                    ),
                            )
                            .child(
                                Button::new("assets-import-btn")
                                    .small()
                                    .secondary()
                                    .rounded(px(9999.))
                                    .icon(Icon::new(IconName::Upload))
                                    .label("Import Files")
                                    .disabled(self.busy || self.confirm.is_pending())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.import_via_picker(cx);
                                    })),
                            )
                            .child(
                                Button::new("assets-toggle-path-btn")
                                    .small()
                                    .when_else(self.show_path_bar, |b| b.secondary(), |b| b.ghost())
                                    .rounded(px(9999.))
                                    .icon(Icon::new(IconName::ExternalLink))
                                    .tooltip("Paste file path to import")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_path_bar = !this.show_path_bar;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("assets-refresh-btn")
                                    .small()
                                    .secondary()
                                    .rounded(px(9999.))
                                    .icon(Icon::new(IconName::RefreshCw))
                                    .tooltip("Refresh project assets")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.reload_assets(cx);
                                    })),
                            ),
                    ),
            )
            // Optional inline path-paste bar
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
                            Button::new("assets-import-path-submit")
                                .small()
                                .secondary()
                                .label("Import Path")
                                .disabled(self.busy || self.confirm.is_pending())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.import_from_path_input(window, cx);
                                })),
                        ),
                )
            })
            // Explicit storage-budget warning: Cancel writes nothing, Continue imports.
            .when_some(
                self.confirm
                    .pending()
                    .map(|(id, request)| (id, request.warning(), request.paths.clone())),
                |el, (id, warning, paths)| {
                    el.child(render_storage_confirm_banner(
                        "assets-confirm-cancel",
                        "assets-confirm-continue",
                        "Continue Import",
                        warning,
                        &palette,
                        cx.listener(move |this, _, _, cx| {
                            this.cancel_pending_import(id, cx);
                        }),
                        cx.listener(move |this, _, _, cx| {
                            this.continue_pending_import(id, paths.clone(), cx);
                        }),
                    ))
                },
            )
            // Status banner
            .when_some(self.status_msg.clone(), |el, msg| {
                el.child(render_status_banner(
                    "assets-dismiss-status",
                    msg,
                    &palette,
                    cx.listener(|this, _, _, cx| {
                        this.status_msg = None;
                        cx.notify();
                    }),
                ))
            })
            // Main content
            .child(if self.loading && total == 0 {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(palette.fg2)
                    .child("Loading project assets…")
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
                            .child(Icon::new(IconName::Images).size(px(18.))),
                    )
                    .child(div().text_sm().font_medium().text_color(palette.fg).child(
                        if total == 0 {
                            "No project assets yet"
                        } else {
                            "No matching assets"
                        },
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.fg2)
                            .child(if total == 0 {
                                "Import files above to add media and documents to this project."
                            } else {
                                "Try clearing your search or selecting a different media filter."
                            }),
                    )
                    .into_any_element()
            } else if is_grid {
                self.render_grid(filtered, &palette, cx).into_any_element()
            } else {
                self.render_list(filtered, &palette, cx).into_any_element()
            })
    }
}

impl AssetsPanel {
    fn collect_button(
        &self,
        asset: &ProjectAssetItem,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let name = asset.name.clone();
        let id = asset.id.clone();
        Button::new(SharedString::from(format!("collect-{id}")))
            .xsmall()
            .ghost()
            .label("Add to Library")
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, _, cx| this.collect(id.clone(), name.clone(), cx)))
    }
    fn render_grid(
        &self,
        filtered: Vec<ProjectAssetItem>,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("assets-grid-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_4()
                    .pb_4()
                    .children(filtered.into_iter().map(|asset| {
                        let id_for_place = asset.id.clone();
                        let media_label = friendly_media_label(&asset.media_type);
                        let drag_payload =
                            AssetId::try_new(&asset.id)
                                .ok()
                                .map(|aid| DraggedWorkbenchItem {
                                    kind: DraggedItemKind::ProjectAsset(aid),
                                    label: asset.name.clone(),
                                });

                        let card = div()
                            .id(SharedString::from(format!("asset-card-{}", asset.id)))
                            .w(px(248.))
                            .rounded(px(RADIUS_LG))
                            .border_1()
                            .border_color(palette.hair)
                            .bg(palette.surface)
                            .shadow_xs()
                            .overflow_hidden()
                            .hover(|s| s.border_color(palette.accent_line))
                            .flex()
                            .flex_col()
                            // Preview tile
                            .child(
                                div()
                                    .relative()
                                    .h(px(120.))
                                    .w_full()
                                    .bg(palette.tile)
                                    .border_b_1()
                                    .border_color(palette.hair_soft)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(if let Some(path) = asset.preview.clone() {
                                        crate::canvas::render_cached_image(
                                            path,
                                            &self.image_cache,
                                            gpui_kit::ObjectFit::Contain,
                                            asset.name.clone(),
                                            palette.tile,
                                            palette.fg3,
                                            false,
                                            12.,
                                        )
                                    } else {
                                        Icon::new(media_icon_for_type(&asset.media_type))
                                            .size(px(24.))
                                            .into_any_element()
                                    })
                                    .child(div().absolute().top(px(8.)).right(px(8.)).child(
                                        render_pill(
                                            media_label.clone(),
                                            palette.fg2,
                                            palette.surface,
                                        ),
                                    )),
                            )
                            // Card footer info
                            .child(
                                div()
                                    .p_3()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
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
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(palette.fg3)
                                                    .child(format_bytes(asset.size)),
                                            )
                                            .child(self.collect_button(&asset, cx))
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "asset-grid-place-{}",
                                                    asset.id
                                                )))
                                                .xsmall()
                                                .secondary()
                                                .rounded(px(9999.))
                                                .icon(Icon::new(IconName::Plus))
                                                .label("Place")
                                                .on_click(this_place_listener(cx, id_for_place)),
                                            ),
                                    ),
                            );

                        if let Some(payload) = drag_payload {
                            let label = payload.label.clone();
                            card.on_drag(payload, move |_, _, _, cx| {
                                cx.new(|_| DragItemPreview::new(label.clone()))
                            })
                            .into_any_element()
                        } else {
                            card.into_any_element()
                        }
                    })),
            )
    }

    fn render_list(
        &self,
        filtered: Vec<ProjectAssetItem>,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let item_sizes = Rc::new(vec![size(px(800.), px(46.)); filtered.len()]);
        let rows = Rc::new(filtered);

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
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
                    .child(div().w(px(96.)).flex_shrink_0().child("Type"))
                    .child(div().w(px(72.)).flex_shrink_0().child("Size"))
                    .child(div().w(px(96.)).flex_shrink_0().child("Origin"))
                    .child(
                        div()
                            .w(px(172.))
                            .flex_shrink_0()
                            .text_right()
                            .child("Actions"),
                    ),
            )
            .child(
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
                                        let origin_label = if asset.origin.is_empty() {
                                            "—".to_owned()
                                        } else {
                                            asset.origin.clone()
                                        };
                                        let base = div()
                                            .id(SharedString::from(format!(
                                                "asset-row-{}",
                                                asset.id
                                            )))
                                            .w_full()
                                            .h(px(46.))
                                            .px_3()
                                            .border_b_1()
                                            .border_color(palette.hair_soft)
                                            .hover(|s| s.bg(palette.hover))
                                            .flex()
                                            .items_center()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap_2p5()
                                                    .child(
                                                        Icon::new(media_icon_for_type(
                                                            &asset.media_type,
                                                        ))
                                                        .size(px(15.))
                                                        .text_color(palette.fg3),
                                                    )
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_xs()
                                                            .font_medium()
                                                            .text_color(palette.fg)
                                                            .child(asset.name.clone()),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .w(px(96.))
                                                    .flex_shrink_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(palette.fg2)
                                                    .child(friendly_media_label(&asset.media_type)),
                                            )
                                            .child(
                                                div()
                                                    .w(px(72.))
                                                    .flex_shrink_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(palette.fg2)
                                                    .child(format_bytes(asset.size)),
                                            )
                                            .child(
                                                div()
                                                    .w(px(96.))
                                                    .flex_shrink_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(palette.fg3)
                                                    .child(origin_label),
                                            )
                                            .child(
                                                div()
                                                    .w(px(172.))
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .justify_end()
                                                    .child(this.collect_button(&asset, cx))
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "asset-place-{}",
                                                            asset.id
                                                        )))
                                                        .xsmall()
                                                        .secondary()
                                                        .rounded(px(9999.))
                                                        .icon(Icon::new(IconName::Plus))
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
                    .child(Scrollbar::vertical(&self.scroll_handle)),
            )
    }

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

fn this_place_listener(
    cx: &mut Context<AssetsPanel>,
    asset_id: String,
) -> impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static {
    cx.listener(move |this, _, _, cx| {
        this.place_asset(&asset_id, cx);
    })
}
