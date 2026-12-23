use super::*;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{Context, IntoElement, ParentElement as _, Styled as _, div, px};
use mera_core::project::WorkspaceFolder;
use std::path::Path;

/// Longest folder label rendered in the authorized-folder rows before it is elided.
const MAX_FOLDER_LABEL_CHARS: usize = 24;

/// Bounded height of the scrollable authorized-folder list in the folder scope block.
const FOLDER_LIST_MAX_H: f32 = 140.;

/// Outcome of a revoke applied to the locally displayed authorized list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RevokeOutcome {
    removed: bool,
    selected_cleared: bool,
}

impl RevokeOutcome {
    pub(super) fn removed(self) -> bool {
        self.removed
    }

    pub(super) fn selected_cleared(self) -> bool {
        self.selected_cleared
    }
}

/// How a folder request finished. Every variant maps to a terminal status so that
/// `"Choosing a folder…"` and `"Revoking …"` can never outlive their request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FolderSettlement {
    Loaded,
    LoadFailed,
    Added,
    AddFailed,
    PickerCancelled,
    ProjectChanged,
    RevokeFailed,
    AlreadyRevoked,
}

/// Terminal status text for a settled folder request.
pub(super) fn settled_folder_status(settlement: FolderSettlement) -> &'static str {
    match settlement {
        FolderSettlement::Loaded | FolderSettlement::Added => "Ready",
        FolderSettlement::LoadFailed => "Could not load folders",
        FolderSettlement::AddFailed => "Folder unavailable or already authorized",
        FolderSettlement::PickerCancelled => "Folder not added",
        FolderSettlement::ProjectChanged => "Project changed; folder not added",
        FolderSettlement::RevokeFailed => "Could not revoke folder",
        FolderSettlement::AlreadyRevoked => "Folder was already revoked",
    }
}

pub(super) fn folder_display_name(folder: &WorkspaceFolder) -> String {
    Path::new(folder.path())
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("folder")
        .to_owned()
}

/// Elide a label to at most `max_chars` characters, keeping a single trailing ellipsis.
pub(super) fn shorten_label(label: &str, max_chars: usize) -> String {
    if label.chars().count() <= max_chars {
        return label.to_owned();
    }
    let mut out: String = label.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Short label for a folder row; long folder names cannot widen the row.
pub(super) fn folder_row_label(folder: &WorkspaceFolder) -> String {
    shorten_label(&folder_display_name(folder), MAX_FOLDER_LABEL_CHARS)
}

/// Pick the folder that should be selected after reloading the authorized list.
/// A still-authorized previous selection wins; otherwise the first folder is used.
pub(super) fn reconcile_loaded_selection(
    previous: Option<&WorkspaceFolder>,
    folders: &[WorkspaceFolder],
) -> Option<WorkspaceFolder> {
    previous
        .filter(|selected| folders.contains(selected))
        .cloned()
        .or_else(|| folders.first().cloned())
}

/// Apply a successful revoke locally without touching anything on disk.
pub(super) fn remove_authorized_folder(
    folders: &mut Vec<WorkspaceFolder>,
    selected: &mut Option<WorkspaceFolder>,
    access: &mut Access,
    revoked: &WorkspaceFolder,
) -> RevokeOutcome {
    let before = folders.len();
    folders.retain(|folder| folder.id() != revoked.id());
    let removed = folders.len() != before;
    let selected_cleared = selected
        .as_ref()
        .is_some_and(|current| current.id() == revoked.id() || !folders.contains(current));
    if selected_cleared {
        *selected = None;
        *access = Access::Read;
    }
    RevokeOutcome {
        removed,
        selected_cleared,
    }
}

pub(super) fn revoked_folder_notice(folder: &WorkspaceFolder) -> String {
    format!(
        "Revoked {} · Files on disk were not deleted",
        folder_display_name(folder)
    )
}

/// Guard every async folder result against a newer request, a project switch,
/// or a slow response that arrives after the active project moved on.
pub(super) fn folder_result_applies(
    request_seq: u64,
    current_seq: u64,
    request_epoch: u64,
    current_epoch: u64,
    project_still_active: bool,
) -> bool {
    request_seq == current_seq && request_epoch == current_epoch && project_still_active
}

impl AgentPanel {
    fn folder_idle(&self) -> bool {
        !self.running && !self.loading && !self.folder_busy
    }

    fn begin_folder_request(&mut self) -> u64 {
        self.folder_seq = self.folder_seq.wrapping_add(1);
        self.folder_seq
    }

    /// Replace the in-flight status with a terminal one so the folder block never
    /// keeps showing `"Choosing a folder…"` or `"Revoking …"`.
    fn settle_folder_status(&mut self, settlement: FolderSettlement) {
        self.status = settled_folder_status(settlement).into();
    }

    fn after_folder_change(
        &mut self,
        notice: Option<String>,
        keep_menu: bool,
        cx: &mut Context<Self>,
    ) {
        self.store
            .read(cx)
            .bridge()
            .desktop_host()
            .workspace_arc()
            .task_service()
            .revoke_command_scope();
        if !self.running {
            self.store.read(cx).bridge().disconnect_agent();
            self.current = None;
            self.snapshot = None;
            self.session = None;
            self.sessions.clear();
        }
        self.prompts = None;
        self.picker = false;
        self.folder_open = keep_menu;
        if let Some(text) = notice
            && !self.timeline.items.is_empty()
        {
            self.timeline.push_notice(NoticeSeverity::Info, text);
            self.persist_timeline(cx);
        }
        cx.notify();
    }

    pub(super) fn sync_folders(&mut self, announce: bool, cx: &mut Context<Self>) {
        let epoch = self.epoch;
        let store = self.store.read(cx);
        let bridge = store.bridge().clone();
        let project = store.active_project_id().clone();
        let seq = self.begin_folder_request();
        self.loading = true;
        self.folder_busy = true;
        let request_bridge = bridge.clone();
        let active_project = project.clone();
        let workspace = bridge.desktop_host().workspace_arc();
        let task = bridge
            .runtime()
            .spawn(async move { workspace.project_service().folders(&project).await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let still_active = request_bridge.active_project_id() == active_project;
            _ = this.update(cx, |panel, cx| {
                if !folder_result_applies(seq, panel.folder_seq, epoch, panel.epoch, still_active) {
                    // A newer request owns the busy/loading flags, but a superseded
                    // load must not leave them stuck when nothing else took over.
                    if panel.folder_seq == seq && panel.epoch == epoch {
                        panel.loading = false;
                        panel.folder_busy = false;
                        cx.notify();
                    }
                    return;
                }
                panel.loading = false;
                panel.folder_busy = false;
                let previous = panel.selected.clone();
                panel.folders = Vec::new();
                match result {
                    Ok(Ok(folders)) => {
                        let selected = reconcile_loaded_selection(previous.as_ref(), &folders);
                        panel.folders = folders;
                        panel.selected = selected;
                        panel.access = Access::Read;
                        panel.settle_folder_status(FolderSettlement::Loaded);
                    }
                    _ => {
                        panel.selected = None;
                        panel.access = Access::Read;
                        panel.settle_folder_status(FolderSettlement::LoadFailed);
                    }
                }
                let notice = (announce && panel.selected != previous)
                    .then(|| format!("Switched to {}", panel.scope_label()));
                panel.changed_scope(notice, cx);
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn select_folder(&mut self, folder: WorkspaceFolder, cx: &mut Context<Self>) {
        if !self.folder_idle() || !self.folders.contains(&folder) {
            return;
        }
        if self.selected.as_ref() == Some(&folder) {
            self.folder_open = false;
            cx.notify();
            return;
        }
        self.begin_folder_request();
        self.selected = Some(folder);
        self.access = Access::Read;
        self.settle_folder_status(FolderSettlement::Loaded);
        let notice = format!("Switched to {}", self.scope_label());
        self.changed_scope(Some(notice), cx);
    }

    pub(super) fn select_canvas_only(&mut self, cx: &mut Context<Self>) {
        if !self.folder_idle() || self.selected.is_none() {
            return;
        }
        self.begin_folder_request();
        self.selected = None;
        self.access = Access::Read;
        self.settle_folder_status(FolderSettlement::Loaded);
        self.changed_scope(Some("Switched to Canvas only".into()), cx);
    }

    pub(super) fn set_folder_access(&mut self, access: Access, cx: &mut Context<Self>) {
        if !self.folder_idle() || self.selected.is_none() || self.access == access {
            return;
        }
        self.begin_folder_request();
        self.access = access;
        self.settle_folder_status(FolderSettlement::Loaded);
        let notice = format!("Switched to {}", self.scope_label());
        self.changed_scope(Some(notice), cx);
    }

    pub(super) fn add_folder(&mut self, cx: &mut Context<Self>) {
        if !self.folder_idle() {
            return;
        }
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Authorize project workspace folder".into()),
        });
        let epoch = self.epoch;
        let store = self.store.read(cx);
        let bridge = store.bridge().clone();
        let project = store.active_project_id().clone();
        let seq = self.begin_folder_request();
        self.folder_busy = true;
        self.status = "Choosing a folder…".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let picked = match rx.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            let Some(path) = picked else {
                _ = this.update(cx, |panel, cx| {
                    if panel.folder_seq == seq && panel.epoch == epoch {
                        panel.folder_busy = false;
                        panel.settle_folder_status(FolderSettlement::PickerCancelled);
                        cx.notify();
                    }
                });
                return;
            };
            if bridge.active_project_id() != project {
                _ = this.update(cx, |panel, cx| {
                    if panel.folder_seq == seq && panel.epoch == epoch {
                        panel.folder_busy = false;
                        panel.settle_folder_status(FolderSettlement::ProjectChanged);
                        cx.notify();
                    }
                });
                return;
            }
            let result = bridge
                .runtime()
                .spawn({
                    let workspace = bridge.desktop_host().workspace_arc();
                    let project = project.clone();
                    async move { workspace.project_service().add_folder(&project, path).await }
                })
                .await;
            let still_active = bridge.active_project_id() == project;
            _ = this.update(cx, |panel, cx| {
                if !folder_result_applies(seq, panel.folder_seq, epoch, panel.epoch, still_active) {
                    if panel.folder_seq == seq && panel.epoch == epoch {
                        panel.folder_busy = false;
                        panel.settle_folder_status(FolderSettlement::ProjectChanged);
                        cx.notify();
                    }
                    return;
                }
                panel.folder_busy = false;
                match result {
                    Ok(Ok(folder)) => {
                        if !panel.folders.contains(&folder) {
                            panel.folders.push(folder.clone());
                        }
                        panel.selected = Some(folder);
                        panel.access = Access::Read;
                        panel.settle_folder_status(FolderSettlement::Added);
                        let notice = format!("Switched to {}", panel.scope_label());
                        panel.changed_scope(Some(notice), cx);
                        return;
                    }
                    _ => panel.settle_folder_status(FolderSettlement::AddFailed),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn revoke_folder(&mut self, folder: WorkspaceFolder, cx: &mut Context<Self>) {
        if !self.folder_idle() || !self.folders.contains(&folder) {
            return;
        }
        let epoch = self.epoch;
        let store = self.store.read(cx);
        let bridge = store.bridge().clone();
        let project = store.active_project_id().clone();
        let seq = self.begin_folder_request();
        self.folder_busy = true;
        self.status = format!("Revoking {}…", folder_display_name(&folder));
        let folder_id = folder.id().clone();
        let request_bridge = bridge.clone();
        let active_project = project.clone();
        let task = bridge.runtime().spawn({
            let workspace = bridge.desktop_host().workspace_arc();
            let project = project.clone();
            async move {
                workspace
                    .project_service()
                    .remove_folder(&project, &folder_id)
                    .await
            }
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let still_active = request_bridge.active_project_id() == active_project;
            _ = this.update(cx, |panel, cx| {
                if !folder_result_applies(seq, panel.folder_seq, epoch, panel.epoch, still_active) {
                    if panel.folder_seq == seq && panel.epoch == epoch {
                        panel.folder_busy = false;
                        panel.settle_folder_status(FolderSettlement::ProjectChanged);
                        cx.notify();
                    }
                    return;
                }
                panel.folder_busy = false;
                match result {
                    Ok(Ok(())) => {
                        let outcome = remove_authorized_folder(
                            &mut panel.folders,
                            &mut panel.selected,
                            &mut panel.access,
                            &folder,
                        );
                        let notice = revoked_folder_notice(&folder);
                        if outcome.selected_cleared() || outcome.removed() {
                            panel.status = notice.clone();
                        } else {
                            panel.settle_folder_status(FolderSettlement::AlreadyRevoked);
                        }
                        panel.after_folder_change(Some(notice), true, cx);
                        return;
                    }
                    _ => panel.settle_folder_status(FolderSettlement::RevokeFailed),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_folder_scope(
        &self,
        p: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let idle = self.folder_idle();
        let selected_path = self
            .selected
            .as_ref()
            .map(|folder| folder.path().to_owned())
            .unwrap_or_else(|| "Canvas only · Workspace file tools disabled".into());
        div()
            .p_2()
            .rounded(px(RADIUS_SM))
            .bg(p.ground)
            .border_1()
            .border_color(p.hair)
            .flex()
            .flex_col()
            .gap_1p5()
            .min_w_0()
            .text_xs()
            .text_color(p.fg2)
            .child(div().min_w_0().truncate().child(selected_path))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_color(p.fg3)
                            .child("Authorized folders for this project"),
                    )
                    .child(
                        // The list is bounded and scrollable so a long folder list, or a
                        // folder with a very long name, cannot push the scope controls or
                        // the Revoke button out of a narrow dock.
                        div()
                            .id("tars-folder-list")
                            .max_h(px(FOLDER_LIST_MAX_H))
                            .overflow_y_scrollbar()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .gap_1()
                            .when(self.folders.is_empty(), |col| {
                                col.child(
                                    div()
                                        .text_color(p.fg3)
                                        .child("No folders authorized yet."),
                                )
                            })
                            .children(self.folders.iter().enumerate().map(|(ix, folder)| {
                                let selected = self.selected.as_ref() == Some(folder);
                                let name = folder_row_label(folder);
                                let path = folder.path().to_owned();
                                let tooltip = folder.path().to_owned();
                                let select_target = folder.clone();
                                let config_path = std::path::PathBuf::from(folder.path());
                                let revoke_target = folder.clone();
                                div()
                                    .p_1p5()
                                    .rounded(px(RADIUS_XS))
                                    .border_1()
                                    .border_color(if selected {
                                        p.accent_line
                                    } else {
                                        p.hair_soft
                                    })
                                    .bg(if selected {
                                        p.accent_tint.opacity(0.45)
                                    } else {
                                        p.surface
                                    })
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .min_w_0()
                                    .w_full()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_1p5()
                                            .min_w_0()
                                            .w_full()
                                            .child(
                                                div().flex().items_center().min_w_0().child(
                                                    Button::new(("tars-folder-select", ix))
                                                        .small()
                                                        .when(selected, |b| b.primary())
                                                        .disabled(!idle)
                                                        .label(name)
                                                        .tooltip(tooltip)
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.select_folder(
                                                                    select_target.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                ),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .child(
                                                        Button::new(("tars-folder-configure", ix))
                                                            .small()
                                                            .ghost()
                                                            .rounded(px(RADIUS_XS))
                                                            .label("Configure")
                                                            .tooltip(
                                                                "Configure .tars/ profiles & trust",
                                                            )
                                                            .on_click(cx.listener(
                                                                move |_, _, _, cx| {
                                                                    cx.emit(
                                                                        super::OpenProjectFolderSettings(
                                                                            config_path.clone(),
                                                                        ),
                                                                    );
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new(("tars-folder-revoke", ix))
                                                            .small()
                                                            .ghost()
                                                            .rounded(px(RADIUS_XS))
                                                            .disabled(!idle)
                                                            .label("Revoke")
                                                            .tooltip(
                                                                "Revoke access only · files on disk are not deleted",
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.revoke_folder(
                                                                        revoke_target.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .px_1()
                                            .truncate()
                                            .text_color(p.fg3)
                                            .child(path),
                                    )
                            })),
                    ),
            )
            .child(
                div().text_color(p.fg3).child(
                    "Revoking removes workspace access only. Files on disk are not deleted.",
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new("tars-scope-canvas")
                            .small()
                            .when(self.selected.is_none(), |b| b.primary())
                            .disabled(!idle)
                            .label("Canvas only")
                            .on_click(cx.listener(|this, _, _, cx| this.select_canvas_only(cx))),
                    )
                    .child(
                        Button::new("tars-folder-add")
                            .small()
                            .disabled(!idle)
                            .label("Add folder")
                            .on_click(cx.listener(|this, _, _, cx| this.add_folder(cx))),
                    )
                    .when(self.selected.is_some(), |row| {
                        row.child(
                            Button::new("tars-access-read")
                                .small()
                                .when(self.access == Access::Read, |b| b.primary())
                                .disabled(!idle)
                                .label("Read")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_folder_access(Access::Read, cx)
                                })),
                        )
                        .child(
                            Button::new("tars-access-edit")
                                .small()
                                .when(self.access == Access::Edit, |b| b.primary())
                                .disabled(!idle)
                                .label("Edit")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_folder_access(Access::Edit, cx)
                                })),
                        )
                        .child(
                            Button::new("tars-access-shell")
                                .small()
                                .disabled(!self.mcp || !idle)
                                .when(self.access == Access::Commands, |b| b.primary())
                                .label("Shell")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_folder_access(Access::Commands, cx)
                                })),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mera_core::model::WorkspaceFolderId;

    fn folder(id: &str, path: &str) -> WorkspaceFolder {
        WorkspaceFolder::new(WorkspaceFolderId::new(id), path)
    }

    const ALL_SETTLEMENTS: [FolderSettlement; 8] = [
        FolderSettlement::Loaded,
        FolderSettlement::LoadFailed,
        FolderSettlement::Added,
        FolderSettlement::AddFailed,
        FolderSettlement::PickerCancelled,
        FolderSettlement::ProjectChanged,
        FolderSettlement::RevokeFailed,
        FolderSettlement::AlreadyRevoked,
    ];

    #[test]
    fn loading_folders_keeps_previous_selection_or_defaults_to_first() {
        let one = folder("f-1", "/workspace/one");
        let two = folder("f-2", "/workspace/two");
        let folders = vec![one.clone(), two.clone()];
        assert_eq!(
            reconcile_loaded_selection(Some(&two), &folders),
            Some(two.clone())
        );
        assert_eq!(
            reconcile_loaded_selection(Some(&folder("gone", "/workspace/gone")), &folders),
            Some(one.clone())
        );
        assert_eq!(reconcile_loaded_selection(None, &folders), Some(one));
        assert_eq!(reconcile_loaded_selection(Some(&two), &[]), None);
    }

    #[test]
    fn revoking_selected_or_other_folder_updates_list_and_policy() {
        let one = folder("f-1", "/workspace/one");
        let two = folder("f-2", "/workspace/two");
        let mut folders = vec![one.clone(), two.clone()];
        let mut selected = Some(one.clone());
        let mut access = Access::Edit;
        let outcome = remove_authorized_folder(&mut folders, &mut selected, &mut access, &one);
        assert!(outcome.removed() && outcome.selected_cleared());
        assert_eq!(folders, vec![two.clone()]);
        assert_eq!(selected, None);
        assert_eq!(access, Access::Read);

        let mut folders = vec![one.clone(), two.clone()];
        let mut selected = Some(one.clone());
        let mut access = Access::Commands;
        let outcome = remove_authorized_folder(&mut folders, &mut selected, &mut access, &two);
        assert!(outcome.removed() && !outcome.selected_cleared());
        assert_eq!(folders, vec![one.clone()]);
        assert_eq!(selected, Some(one.clone()));
        assert_eq!(access, Access::Commands, "unrelated access is unchanged");

        let mut folders = vec![two];
        let mut selected = Some(folder("gone", "/workspace/gone"));
        let mut access = Access::Edit;
        let outcome = remove_authorized_folder(&mut folders, &mut selected, &mut access, &one);
        assert!(!outcome.removed());
        assert!(
            outcome.selected_cleared(),
            "stale selection must not survive"
        );
        assert_eq!(selected, None);
        assert_eq!(access, Access::Read);
    }

    #[test]
    fn revoke_notice_states_files_are_not_deleted() {
        let notice = revoked_folder_notice(&folder("f-1", "/workspace/one"));
        assert!(notice.contains("one"));
        assert!(notice.contains("not deleted"));
        assert_eq!(
            folder_display_name(&folder("f-1", "/")),
            "folder",
            "root path still renders a label"
        );
    }

    #[test]
    fn stale_or_cross_project_folder_responses_are_ignored() {
        assert!(folder_result_applies(2, 2, 7, 7, true));
        assert!(!folder_result_applies(1, 2, 7, 7, true));
        assert!(!folder_result_applies(2, 2, 6, 7, true));
        assert!(!folder_result_applies(2, 2, 7, 7, false));
    }

    #[test]
    fn settled_statuses_always_leave_the_in_flight_wording() {
        for settlement in ALL_SETTLEMENTS {
            let status = settled_folder_status(settlement);
            assert!(!status.is_empty(), "{settlement:?} must produce a status");
            assert!(
                !status.contains("Choosing a folder"),
                "{settlement:?} must not leave the picker status"
            );
            assert!(
                !status.contains("Revoking"),
                "{settlement:?} must not leave the revoke status"
            );
        }
    }

    #[test]
    fn successful_add_resets_status_to_ready_but_keeps_the_notice() {
        assert_eq!(
            settled_folder_status(FolderSettlement::Added),
            "Ready",
            "add_folder success must clear \"Choosing a folder…\""
        );
        assert_eq!(settled_folder_status(FolderSettlement::Loaded), "Ready");
        assert_eq!(
            settled_folder_status(FolderSettlement::PickerCancelled),
            "Folder not added"
        );
        assert_eq!(
            settled_folder_status(FolderSettlement::ProjectChanged),
            "Project changed; folder not added"
        );
        assert_eq!(
            settled_folder_status(FolderSettlement::AddFailed),
            "Folder unavailable or already authorized"
        );
        assert_eq!(
            settled_folder_status(FolderSettlement::RevokeFailed),
            "Could not revoke folder"
        );
        assert_eq!(
            settled_folder_status(FolderSettlement::AlreadyRevoked),
            "Folder was already revoked"
        );
        assert_ne!(
            FolderSettlement::Added,
            FolderSettlement::AddFailed,
            "added and rejected folders must be distinguishable"
        );
    }

    #[test]
    fn every_non_ready_settlement_has_a_distinct_status() {
        let mut statuses: Vec<&str> = ALL_SETTLEMENTS
            .iter()
            .map(|settlement| settled_folder_status(*settlement))
            .filter(|status| *status != "Ready")
            .collect();
        let before = statuses.len();
        statuses.sort_unstable();
        statuses.dedup();
        assert_eq!(
            statuses.len(),
            before,
            "settled failure/cancel statuses must not collide across outcomes"
        );
    }

    #[test]
    fn long_folder_labels_are_elided_so_revoke_stays_visible() {
        let long = "a".repeat(200);
        let label = shorten_label(&long, MAX_FOLDER_LABEL_CHARS);
        assert_eq!(label.chars().count(), MAX_FOLDER_LABEL_CHARS);
        assert!(label.ends_with('…'));
        assert_eq!(shorten_label("short", MAX_FOLDER_LABEL_CHARS), "short");
        assert_eq!(shorten_label("", MAX_FOLDER_LABEL_CHARS), "");
        assert_eq!(shorten_label("abcdef", 6), "abcdef");
        assert_eq!(shorten_label("abcdefg", 6), "abcde…");

        let deep = format!("/workspace/{}", "nested-folder-name-".repeat(20));
        let row_label = folder_row_label(&folder("f-1", &deep));
        assert!(row_label.chars().count() <= MAX_FOLDER_LABEL_CHARS);
        assert!(
            row_label.ends_with('…'),
            "long names must be elided, not rendered in full"
        );
        assert_eq!(folder_row_label(&folder("f-2", "/workspace/one")), "one");
        assert_eq!(folder_row_label(&folder("f-3", "/")), "folder");
    }
}
