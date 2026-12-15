use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    WindowControlArea, div, px,
};
use mera_app_host::dto::ProjectDto;

use crate::panels::WhenBg as _;
use crate::state::BoardStore;
use crate::theme::{
    MeraPalette, RADIUS_LG, RADIUS_SM, RADIUS_XS, SIDEBAR_WIDTH, ShellRoute, TOPBAR_HEIGHT,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarEvent {
    Collapse,
    GoBack,
    GoForward,
    Navigate(ShellRoute),
    OpenCommandPalette,
    ToggleTheme,
    OpenSettings,
}

#[cfg(target_os = "macos")]
const SEARCH_HINT: &str = "⌘K";
#[cfg(not(target_os = "macos"))]
const SEARCH_HINT: &str = "Ctrl+K";

/// Fixed 264px left workbench rail matching the Tauri `WorkbenchSidebar` layout.
pub struct WorkbenchSidebar {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    active_route: ShellRoute,
    can_go_back: bool,
    can_go_forward: bool,
    create_open: bool,
    new_name_input: Entity<InputState>,
    editing_project_id: Option<String>,
    edit_name_input: Entity<InputState>,
    confirm_delete_id: Option<String>,
    _subs: Vec<Subscription>,
}

impl WorkbenchSidebar {
    pub fn new(store: Entity<BoardStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let new_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Workspace name..."));
        let edit_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Workspace name..."));

        let create_sub = cx.subscribe_in(
            &new_name_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_create(window, cx);
                }
            },
        );
        let edit_sub = cx.subscribe_in(
            &edit_name_input,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_rename(cx);
                }
            },
        );
        let store_sub = cx.observe(&store, |_, _, cx| cx.notify());

        Self {
            focus_handle: cx.focus_handle(),
            store,
            active_route: ShellRoute::Canvas,
            can_go_back: false,
            can_go_forward: false,
            create_open: false,
            new_name_input,
            editing_project_id: None,
            edit_name_input,
            confirm_delete_id: None,
            _subs: vec![create_sub, edit_sub, store_sub],
        }
    }

    pub fn sync_navigation(
        &mut self,
        active_route: ShellRoute,
        can_go_back: bool,
        can_go_forward: bool,
        cx: &mut Context<Self>,
    ) {
        if self.active_route != active_route
            || self.can_go_back != can_go_back
            || self.can_go_forward != can_go_forward
        {
            self.active_route = active_route;
            self.can_go_back = can_go_back;
            self.can_go_forward = can_go_forward;
            cx.notify();
        }
    }

    fn toggle_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.create_open = !self.create_open;
        self.editing_project_id = None;
        self.confirm_delete_id = None;
        if self.create_open {
            self.new_name_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            let focus = self.new_name_input.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    fn submit_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_name_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        self.create_open = false;
        self.new_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.store.update(cx, |store, cx| {
            store.create_and_switch_project(name, String::new(), cx);
        });
        cx.notify();
    }

    fn start_rename(&mut self, project: &ProjectDto, window: &mut Window, cx: &mut Context<Self>) {
        self.create_open = false;
        self.confirm_delete_id = None;
        self.editing_project_id = Some(project.id.clone());
        let name = project.name.clone();
        self.edit_name_input
            .update(cx, |s, cx| s.set_value(name, window, cx));
        let focus = self.edit_name_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn submit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.editing_project_id.take() else {
            return;
        };
        let name = self.edit_name_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            cx.notify();
            return;
        }
        let existing_desc = self
            .store
            .read(cx)
            .projects()
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.description.clone())
            .unwrap_or_default();
        self.store.update(cx, |store, cx| {
            store.rename_project(id, name, existing_desc, cx);
        });
        cx.notify();
    }

    fn render_top_icon_button(
        id: &'static str,
        icon: IconName,
        enabled: bool,
        palette: &MeraPalette,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(id)
            .w(px(28.))
            .h(px(28.))
            .rounded(px(RADIUS_SM))
            .flex()
            .items_center()
            .justify_center()
            .text_color(if enabled {
                palette.fg2
            } else {
                palette.fg4.opacity(0.6)
            })
            .when(enabled, |el| {
                el.cursor_pointer()
                    .hover(|s| s.bg(palette.hover).text_color(palette.fg))
                    .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
            })
            .child(Icon::new(icon).size(px(15.)))
    }

    fn render_mode_pill(
        &self,
        route: ShellRoute,
        icon: IconName,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.active_route == route;
        let id = SharedString::from(format!("sidebar-mode-{route:?}"));
        div()
            .id(id)
            .h(px(32.))
            .when(active, |el| {
                el.px_3()
                    .bg(palette.accent_tint)
                    .border_1()
                    .border_color(palette.accent_line)
                    .text_color(palette.accent)
                    .font_medium()
            })
            .when(!active, |el| {
                el.px_2p5()
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .text_color(palette.fg3)
                    .hover(|s| s.bg(palette.hover).text_color(palette.fg))
            })
            .rounded(px(RADIUS_SM))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .gap_1p5()
            .text_xs()
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(SidebarEvent::Navigate(route));
            }))
            .child(Icon::new(icon).size(px(15.)))
            .when(active, |el| el.child(route.label()))
    }

    fn render_nav_row(
        &self,
        route: ShellRoute,
        icon: IconName,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.active_route == route;
        let id = SharedString::from(format!("sidebar-nav-{route:?}"));
        div()
            .id(id)
            .h(px(32.))
            .w_full()
            .px_2p5()
            .rounded(px(RADIUS_SM))
            .cursor_pointer()
            .when_bg(active, palette.active)
            .when(!active, |el| {
                el.hover(|s| s.bg(palette.hover).text_color(palette.fg))
            })
            .flex()
            .items_center()
            .gap_2p5()
            .text_xs()
            .when(active, |el| el.font_medium().text_color(palette.fg))
            .when(!active, |el| el.text_color(palette.fg2))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(SidebarEvent::Navigate(route));
            }))
            .child(Icon::new(icon).size(px(15.)).text_color(if active {
                palette.fg
            } else {
                palette.fg2
            }))
            .child(div().flex_1().truncate().child(route.label()))
    }
}

impl EventEmitter<SidebarEvent> for WorkbenchSidebar {}

impl Focusable for WorkbenchSidebar {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WorkbenchSidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let palette = MeraPalette::for_theme(theme);
        let is_dark = theme.mode.is_dark();

        let (active_id, projects) = {
            let store_ref = self.store.read(cx);
            (
                store_ref.active_project_id().as_str().to_owned(),
                store_ref.projects().to_vec(),
            )
        };
        let can_delete_any = projects.len() > 1;

        let top_row = div()
            .h(px(TOPBAR_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_0p5()
            .when(cfg!(target_os = "macos"), |el| el.pl(px(76.)))
            .child(Self::render_top_icon_button(
                "sidebar-collapse-btn",
                IconName::PanelLeft,
                true,
                &palette,
                |_, _, cx| cx.emit(SidebarEvent::Collapse),
                cx,
            ))
            .child(Self::render_top_icon_button(
                "sidebar-back-btn",
                IconName::ArrowLeft,
                self.can_go_back,
                &palette,
                |_, _, cx| cx.emit(SidebarEvent::GoBack),
                cx,
            ))
            .child(Self::render_top_icon_button(
                "sidebar-forward-btn",
                IconName::ArrowRight,
                self.can_go_forward,
                &palette,
                |_, _, cx| cx.emit(SidebarEvent::GoForward),
                cx,
            ))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .window_control_area(WindowControlArea::Drag),
            );

        div()
            .id("workbench-sidebar")
            .track_focus(&self.focus_handle)
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_shrink_0()
            .bg(palette.app)
            .px_3()
            .pb_3()
            .flex()
            .flex_col()
            .text_color(palette.fg)
            .child(top_row)
            .child(
                div()
                    .mt_2()
                    .mb_3()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(self.render_mode_pill(
                        ShellRoute::Canvas,
                        IconName::LayoutGrid,
                        &palette,
                        cx,
                    ))
                    .child(self.render_mode_pill(
                        ShellRoute::Library,
                        IconName::Library,
                        &palette,
                        cx,
                    ))
                    .child(self.render_mode_pill(
                        ShellRoute::Assets,
                        IconName::Images,
                        &palette,
                        cx,
                    )),
            )
            .child(
                div()
                    .id("sidebar-search-btn")
                    .h(px(32.))
                    .w_full()
                    .px_2p5()
                    .rounded(px(RADIUS_SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(palette.hover).text_color(palette.fg))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .text_xs()
                    .text_color(palette.fg2)
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(SidebarEvent::OpenCommandPalette);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .child(
                                Icon::new(IconName::Search)
                                    .size(px(14.))
                                    .text_color(palette.fg2),
                            )
                            .child("Search..."),
                    )
                    .child(div().text_xs().text_color(palette.fg4).child(SEARCH_HINT)),
            )
            .child(
                div()
                    .mt_4()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(26.))
                            .pl_2p5()
                            .pr_1()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(palette.fg4)
                                    .child("Workspaces"),
                            )
                            .child(
                                div()
                                    .id("sidebar-new-workspace-btn")
                                    .w(px(24.))
                                    .h(px(24.))
                                    .rounded(px(RADIUS_XS))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(palette.fg3)
                                    .hover(|s| s.bg(palette.hover).text_color(palette.fg))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_create(window, cx);
                                    }))
                                    .child(Icon::new(IconName::Plus).size(px(14.))),
                            ),
                    )
                    .when(self.create_open, |el| {
                        el.child(
                            div()
                                .id("sidebar-create-workspace-box")
                                .mt_1()
                                .mb_1p5()
                                .p_2()
                                .rounded(px(RADIUS_SM))
                                .bg(palette.surface)
                                .border_1()
                                .border_color(palette.accent_line)
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                                    if event.keystroke.key == "escape" {
                                        this.create_open = false;
                                        cx.notify();
                                        cx.stop_propagation();
                                    }
                                }))
                                .child(Input::new(&self.new_name_input))
                                .child(
                                    div()
                                        .flex()
                                        .justify_end()
                                        .gap_1()
                                        .child(
                                            Button::new("sidebar-create-cancel")
                                                .xsmall()
                                                .ghost()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.create_open = false;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("sidebar-create-confirm")
                                                .xsmall()
                                                .primary()
                                                .label("Create")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.submit_create(window, cx);
                                                })),
                                        ),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id("sidebar-workspaces-scroll")
                            .flex_1()
                            .min_h_0()
                            .mt_1()
                            .overflow_y_scrollbar()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .children(projects.into_iter().map(|project| {
                                let is_active = project.id == active_id;
                                let is_editing =
                                    self.editing_project_id.as_deref() == Some(&project.id);
                                let is_confirming_del =
                                    self.confirm_delete_id.as_deref() == Some(&project.id);

                                if is_editing {
                                    return div()
                                        .id(SharedString::from(format!("ws-edit-{}", project.id)))
                                        .p_1p5()
                                        .rounded(px(RADIUS_SM))
                                        .bg(palette.surface)
                                        .border_1()
                                        .border_color(palette.accent_line)
                                        .flex()
                                        .flex_col()
                                        .gap_1p5()
                                        .on_key_down(cx.listener(
                                            |this, event: &KeyDownEvent, _, cx| {
                                                if event.keystroke.key == "escape" {
                                                    this.editing_project_id = None;
                                                    cx.notify();
                                                    cx.stop_propagation();
                                                }
                                            },
                                        ))
                                        .child(Input::new(&self.edit_name_input))
                                        .child(
                                            div()
                                                .flex()
                                                .justify_end()
                                                .gap_1()
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "ws-edit-cancel-{}",
                                                        project.id
                                                    )))
                                                    .xsmall()
                                                    .ghost()
                                                    .label("Cancel")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.editing_project_id = None;
                                                        cx.notify();
                                                    })),
                                                )
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "ws-edit-save-{}",
                                                        project.id
                                                    )))
                                                    .xsmall()
                                                    .primary()
                                                    .label("Save")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.submit_rename(cx);
                                                    })),
                                                ),
                                        )
                                        .into_any_element();
                                }

                                if is_confirming_del {
                                    let pid_del = project.id.clone();
                                    return div()
                                        .id(SharedString::from(format!("ws-del-{}", project.id)))
                                        .px_2()
                                        .py_1p5()
                                        .rounded(px(RADIUS_SM))
                                        .bg(palette.surface)
                                        .border_1()
                                        .border_color(palette.err.opacity(0.4))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_1()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_xs()
                                                .text_color(palette.fg)
                                                .child(format!("Delete `{}`?", project.name)),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1()
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "ws-del-no-{}",
                                                        project.id
                                                    )))
                                                    .xsmall()
                                                    .ghost()
                                                    .label("No")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_delete_id = None;
                                                        cx.notify();
                                                    })),
                                                )
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "ws-del-yes-{}",
                                                        project.id
                                                    )))
                                                    .xsmall()
                                                    .danger()
                                                    .label("Delete")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.confirm_delete_id = None;
                                                        let id = pid_del.clone();
                                                        this.store.update(cx, |store, cx| {
                                                            store.delete_project(id, cx);
                                                        });
                                                    })),
                                                ),
                                        )
                                        .into_any_element();
                                }

                                let group_name: SharedString =
                                    format!("ws-group-{}", project.id).into();
                                let pid_switch = project.id.clone();
                                let pid_del_ask = project.id.clone();
                                let proj_for_edit = project.clone();

                                div()
                                    .id(SharedString::from(format!("ws-row-{}", project.id)))
                                    .group(group_name.clone())
                                    .h(px(32.))
                                    .w_full()
                                    .px_2()
                                    .rounded(px(RADIUS_SM))
                                    .border_1()
                                    .border_color(if is_active {
                                        palette.hair
                                    } else {
                                        gpui_kit::transparent_black()
                                    })
                                    .when_bg(is_active, palette.surface)
                                    .when(!is_active, |el| {
                                        el.hover(|s| s.bg(palette.hover).text_color(palette.fg))
                                    })
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .text_xs()
                                    .text_color(if is_active { palette.fg } else { palette.fg2 })
                                    .when(is_active, |el| el.font_medium())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.confirm_delete_id = None;
                                        if !is_active {
                                            let id = pid_switch.clone();
                                            this.store.update(cx, |store, cx| {
                                                store.switch_project(id, cx);
                                            });
                                        }
                                    }))
                                    .when(is_active, |el| {
                                        el.child(
                                            div()
                                                .w(px(2.5))
                                                .h(px(14.))
                                                .rounded(px(RADIUS_LG))
                                                .bg(palette.accent)
                                                .flex_shrink_0(),
                                        )
                                    })
                                    .child(
                                        Icon::new(if is_active {
                                            IconName::FolderOpen
                                        } else {
                                            IconName::Folder
                                        })
                                        .size(px(14.))
                                        .text_color(
                                            if is_active {
                                                palette.accent
                                            } else {
                                                palette.fg3
                                            },
                                        ),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .child(project.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_0p5()
                                            .opacity(0.0)
                                            .group_hover(group_name, |s| s.opacity(1.0))
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation();
                                            })
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "ws-rename-{}",
                                                        project.id
                                                    )))
                                                    .w(px(22.))
                                                    .h(px(22.))
                                                    .rounded(px(RADIUS_XS))
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_color(palette.fg3)
                                                    .hover(|s| {
                                                        s.bg(palette.hover).text_color(palette.fg)
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.start_rename(
                                                                &proj_for_edit,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child(
                                                        Icon::new(IconName::Pencil).size(px(12.)),
                                                    ),
                                            )
                                            .when(can_delete_any, |el| {
                                                el.child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "ws-trash-{}",
                                                            project.id
                                                        )))
                                                        .w(px(22.))
                                                        .h(px(22.))
                                                        .rounded(px(RADIUS_XS))
                                                        .cursor_pointer()
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .text_color(palette.fg3)
                                                        .hover(|s| {
                                                            s.bg(palette.err.opacity(0.12))
                                                                .text_color(palette.err)
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.confirm_delete_id =
                                                                    Some(pid_del_ask.clone());
                                                                cx.notify();
                                                            },
                                                        ))
                                                        .child(
                                                            Icon::new(IconName::Trash)
                                                                .size(px(12.)),
                                                        ),
                                                )
                                            }),
                                    )
                                    .into_any_element()
                            })),
                    ),
            )
            .child(
                div()
                    .mt_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(palette.hair_soft)
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(self.render_nav_row(
                        ShellRoute::Collections,
                        IconName::Layers,
                        &palette,
                        cx,
                    ))
                    .child(self.render_nav_row(ShellRoute::Mods, IconName::Blocks, &palette, cx))
                    .child(self.render_nav_row(
                        ShellRoute::Scripts,
                        IconName::Terminal,
                        &palette,
                        cx,
                    )),
            )
            .child(
                div()
                    .mt_2()
                    .pt_2p5()
                    .border_t_1()
                    .border_color(palette.hair_soft)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(
                                div()
                                    .w(px(24.))
                                    .h(px(24.))
                                    .flex_shrink_0()
                                    .rounded(px(999.))
                                    .bg(palette.surface)
                                    .border_1()
                                    .border_color(palette.hair_strong)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(palette.fg)
                                    .child("M"),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(palette.fg)
                                    .child("Mera"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .child(Self::render_top_icon_button(
                                "sidebar-theme-btn",
                                if is_dark {
                                    IconName::Sun
                                } else {
                                    IconName::Moon
                                },
                                true,
                                &palette,
                                |_, _, cx| cx.emit(SidebarEvent::ToggleTheme),
                                cx,
                            ))
                            .child(Self::render_top_icon_button(
                                "sidebar-settings-btn",
                                IconName::Settings,
                                true,
                                &palette,
                                |_, _, cx| cx.emit(SidebarEvent::OpenSettings),
                                cx,
                            )),
                    ),
            )
    }
}
