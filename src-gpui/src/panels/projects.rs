use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, Styled as _, Subscription, Window, div,
    px,
};
use mera_app_host::dto::ProjectDto;

use crate::panels::{WhenBg as _, styled_input_box};
use crate::state::BoardStore;
use crate::theme::{
    FONT_SIZE_CAPTION, FONT_SIZE_UI, MeraPalette, RADIUS_FULL, RADIUS_LG, RADIUS_MD, RADIUS_XS,
};

/// Left dock panel for creating, renaming, deleting, and switching projects.
pub struct ProjectsPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    new_name_input: Entity<InputState>,
    new_desc_input: Entity<InputState>,
    editing_project_id: Option<String>,
    edit_name_input: Entity<InputState>,
    edit_desc_input: Entity<InputState>,
    confirm_delete_id: Option<String>,
    _subs: Vec<Subscription>,
}

impl ProjectsPanel {
    pub fn new(store: Entity<BoardStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let new_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New project name..."));
        let new_desc_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Description (optional)..."));
        let edit_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Project name..."));
        let edit_desc_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Description..."));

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
            new_name_input,
            new_desc_input,
            editing_project_id: None,
            edit_name_input,
            edit_desc_input,
            confirm_delete_id: None,
            _subs: vec![create_sub, edit_sub, store_sub],
        }
    }

    fn submit_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_name_input.read(cx).value().to_string();
        if name.trim().is_empty() {
            return;
        }
        let desc = self.new_desc_input.read(cx).value().to_string();
        self.store.update(cx, |store, cx| {
            store.create_and_switch_project(name, desc, cx);
        });
        self.new_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_desc_input
            .update(cx, |s, cx| s.set_value("", window, cx));
    }

    fn start_rename(&mut self, project: &ProjectDto, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_delete_id = None;
        self.editing_project_id = Some(project.id.clone());
        let name = project.name.clone();
        let desc = project.description.clone();
        self.edit_name_input
            .update(cx, |s, cx| s.set_value(name, window, cx));
        self.edit_desc_input
            .update(cx, |s, cx| s.set_value(desc, window, cx));
        let focus = self.edit_name_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn submit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.editing_project_id.take() else {
            return;
        };
        let name = self.edit_name_input.read(cx).value().to_string();
        let desc = self.edit_desc_input.read(cx).value().to_string();
        self.store.update(cx, |store, cx| {
            store.rename_project(id, name, desc, cx);
        });
        cx.notify();
    }
}

impl Focusable for ProjectsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ProjectsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = MeraPalette::for_theme(cx.theme());
        let store_ref = self.store.read(cx);
        let active_id = store_ref.active_project_id().as_str().to_owned();
        let projects: Vec<ProjectDto> = store_ref.projects().to_vec();
        let can_delete_any = projects.len() > 1;
        let last_error = store_ref.last_error().map(ToOwned::to_owned);

        div()
            .size_full()
            .rounded_b(px(crate::theme::RADIUS_SHELL_INNER))
            .bg(palette.ground)
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .text_color(palette.fg)
            .child(
                div()
                    .p_3()
                    .rounded(px(RADIUS_LG))
                    .border_1()
                    .border_color(palette.hair)
                    .bg(palette.surface)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_size(px(FONT_SIZE_UI))
                            .font_medium()
                            .child(Icon::new(IconName::FolderPlus).size(px(14.)))
                            .child("New Project"),
                    )
                    .child(styled_input_box(
                        &palette,
                        Input::new(&self.new_name_input)
                            .appearance(false)
                            .bordered(false)
                            .focus_bordered(false)
                            .small(),
                    ))
                    .child(styled_input_box(
                        &palette,
                        Input::new(&self.new_desc_input)
                            .appearance(false)
                            .bordered(false)
                            .focus_bordered(false)
                            .small(),
                    ))
                    .child(
                        div().flex().justify_end().child(
                            Button::new("proj-create-btn")
                                .small()
                                .primary()
                                .rounded(px(RADIUS_FULL))
                                .icon(Icon::new(IconName::Plus))
                                .label("Create & Switch")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_create(window, cx);
                                })),
                        ),
                    ),
            )
            .when_some(last_error, |el, err| {
                el.child(
                    div()
                        .p_2()
                        .rounded(px(RADIUS_XS))
                        .border_1()
                        .border_color(palette.err)
                        .text_xs()
                        .text_color(palette.err)
                        .child(err),
                )
            })
            .child(
                div()
                    .text_size(px(FONT_SIZE_CAPTION))
                    .font_medium()
                    .text_color(palette.fg3)
                    .border_b_1()
                    .border_color(palette.hair)
                    .pb_1p5()
                    .child(format!("Workspace Projects ({})", projects.len())),
            )
            .child(
                div()
                    .id("projects-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .children(projects.into_iter().map(|project| {
                        let is_active = project.id == active_id;
                        let is_editing = self.editing_project_id.as_deref() == Some(&project.id);
                        let is_confirming_del =
                            self.confirm_delete_id.as_deref() == Some(&project.id);

                        if is_editing {
                            return div()
                                .id(SharedString::from(format!("proj-edit-{}", project.id)))
                                .p_3()
                                .rounded(px(RADIUS_MD))
                                .border_1()
                                .border_color(palette.accent_line)
                                .bg(palette.surface)
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(palette.fg2)
                                        .child(format!("Editing `{}`", project.id)),
                                )
                                .child(styled_input_box(
                                    &palette,
                                    Input::new(&self.edit_name_input)
                                        .appearance(false)
                                        .bordered(false)
                                        .focus_bordered(false)
                                        .small(),
                                ))
                                .child(styled_input_box(
                                    &palette,
                                    Input::new(&self.edit_desc_input)
                                        .appearance(false)
                                        .bordered(false)
                                        .focus_bordered(false)
                                        .small(),
                                ))
                                .child(
                                    div()
                                        .flex()
                                        .justify_end()
                                        .gap_1()
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "proj-edit-cancel-{}",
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
                                                "proj-edit-save-{}",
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

                        let pid_switch = project.id.clone();
                        let pid_del = project.id.clone();
                        let pid_del_ask = project.id.clone();
                        let proj_for_edit = project.clone();

                        div()
                            .id(SharedString::from(format!("proj-row-{}", project.id)))
                            .p_3()
                            .rounded(px(RADIUS_MD))
                            .border_1()
                            .border_color(if is_active {
                                palette.accent_line
                            } else {
                                palette.hair
                            })
                            .when_bg(is_active, palette.accent_tint)
                            .when(!is_active, |el| el.bg(palette.surface))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .text_color(if is_active {
                                                        palette.accent
                                                    } else {
                                                        palette.fg3
                                                    })
                                                    .child(
                                                        Icon::new(if is_active {
                                                            IconName::FolderOpen
                                                        } else {
                                                            IconName::Folder
                                                        })
                                                        .size(px(14.)),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .truncate()
                                                    .text_size(px(FONT_SIZE_UI))
                                                    .font_medium()
                                                    .child(project.name.clone()),
                                            ),
                                    )
                                    .when(is_active, |el| {
                                        el.child(
                                            div()
                                                .px_2()
                                                .py(px(1.))
                                                .rounded(px(RADIUS_FULL))
                                                .bg(palette.accent_tint)
                                                .text_color(palette.accent)
                                                .text_xs()
                                                .font_medium()
                                                .child("Active"),
                                        )
                                    }),
                            )
                            .child(div().text_xs().text_color(palette.fg3).truncate().child(
                                if project.description.is_empty() {
                                    format!("id: {}", project.id)
                                } else {
                                    format!("{} · {}", project.id, project.description)
                                },
                            ))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_1()
                                    .pt_1()
                                    .child(if !is_active {
                                        Button::new(SharedString::from(format!(
                                            "proj-switch-{}",
                                            project.id
                                        )))
                                        .xsmall()
                                        .secondary()
                                        .label("Open")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.confirm_delete_id = None;
                                            let id = pid_switch.clone();
                                            this.store.update(cx, |store, cx| {
                                                store.switch_project(id, cx)
                                            });
                                        }))
                                        .into_any_element()
                                    } else {
                                        div().into_any_element()
                                    })
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "proj-rename-{}",
                                                    project.id
                                                )))
                                                .xsmall()
                                                .ghost()
                                                .icon(Icon::new(IconName::Pencil))
                                                .tooltip("Rename / Edit metadata")
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.start_rename(
                                                            &proj_for_edit,
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            )
                                            .child(if is_confirming_del {
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "proj-del-yes-{}",
                                                            project.id
                                                        )))
                                                        .xsmall()
                                                        .danger()
                                                        .label("Confirm")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.confirm_delete_id = None;
                                                                let id = pid_del.clone();
                                                                this.store.update(
                                                                    cx,
                                                                    |store, cx| {
                                                                        store
                                                                            .delete_project(id, cx);
                                                                    },
                                                                );
                                                            },
                                                        )),
                                                    )
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "proj-del-no-{}",
                                                            project.id
                                                        )))
                                                        .xsmall()
                                                        .ghost()
                                                        .label("Cancel")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.confirm_delete_id = None;
                                                            cx.notify();
                                                        })),
                                                    )
                                                    .into_any_element()
                                            } else {
                                                Button::new(SharedString::from(format!(
                                                    "proj-del-{}",
                                                    project.id
                                                )))
                                                .xsmall()
                                                .ghost()
                                                .icon(Icon::new(IconName::Trash))
                                                .disabled(!can_delete_any)
                                                .tooltip(if can_delete_any {
                                                    "Delete project"
                                                } else {
                                                    "Cannot delete the last remaining project"
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.confirm_delete_id =
                                                        Some(pid_del_ask.clone());
                                                    cx.notify();
                                                }))
                                                .into_any_element()
                                            }),
                                    ),
                            )
                            .into_any_element()
                    })),
            )
    }
}
