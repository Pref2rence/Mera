//! Workspace file history browser: recorded file versions, snapshot preview with
//! a line diff against the current file, and safe single-file restore.

use std::path::Path;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use mera_app_host::AppHostError;
use mera_app_host::file_history::{
    DiffLineKind, FileEntryKind, FileHistoryFileSummary, FileHistoryScanStatus, FileSnapshotRecord,
    SnapshotSource, SnapshotView,
};
use mera_core::command::{CommandActor, CommandActorKind};
use mera_core::model::{FileSnapshotId, WorkspaceFolderId};
use mera_core::project::WorkspaceFolder;

use crate::panels::{
    WhenBg as _, format_bytes, render_empty_card, render_page_header, render_pill,
    render_refresh_pill, render_status_banner,
};
use crate::state::BoardStore;
use crate::theme::{
    FONT_SIZE_CAPTION, FONT_SIZE_MONO, FONT_SIZE_UI, MeraPalette, RADIUS_FULL, RADIUS_LG,
    RADIUS_SM, RADIUS_XS,
};

/// Widest file-list column; the version detail takes the remaining width.
const FILE_COLUMN_WIDTH: f32 = 320.0;
/// Lines of a stored version rendered before the preview is truncated.
const MAX_PREVIEW_LINES: usize = 400;
/// Characters per rendered line; longer lines are clipped so one pathological
/// line cannot force a huge layout pass.
const MAX_PREVIEW_LINE_CHARS: usize = 240;
/// Diff rows rendered before the remaining rows collapse into a count note.
const MAX_DIFF_LINES: usize = 320;

/// Request lifecycle for one background load.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum LoadState {
    #[default]
    Idle,
    Loading,
    Loaded,
    Failed(String),
}

/// Identity of one workspace file inside the history browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileKey {
    pub folder_id: WorkspaceFolderId,
    pub rel_path: String,
}

/// One folder section of the file list, already filtered by the search query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FolderGroup<'a> {
    pub label: String,
    pub files: Vec<&'a FileHistoryFileSummary>,
}

/// Visual class of one diff row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffTone {
    Equal,
    Added,
    Removed,
}

/// Rendering metadata for one diff row: tone, gutter marker, and line numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffRowMeta {
    pub tone: DiffTone,
    pub prefix: &'static str,
    pub old_label: String,
    pub new_label: String,
}

pub(crate) const OVERSIZED_REASON_TEXT: &str = "This file is too large to restore or preview.";
pub(crate) const BLOB_MISSING_TEXT: &str = "Stored version is missing (may have been cleaned up).";
pub(crate) const TEXT_TOO_LARGE_TEXT: &str = "Version is too large to preview as text.";
pub(crate) const BINARY_CONTENT_TEXT: &str = "Binary file — preview unavailable.";

/// Human label for a recorded snapshot source.
pub(crate) fn source_label(source: SnapshotSource) -> &'static str {
    match source {
        SnapshotSource::TurnStart => "Turn start",
        SnapshotSource::TurnEnd => "Turn end",
        SnapshotSource::AcpWrite => "ACP write",
        SnapshotSource::Manual => "Manual",
        SnapshotSource::PreRestore => "Pre-restore",
    }
}

/// Human label for the recorded filesystem entry kind.
pub(crate) fn kind_label(kind: FileEntryKind) -> &'static str {
    match kind {
        FileEntryKind::File => "file",
        FileEntryKind::Symlink => "symlink",
        FileEntryKind::Deleted => "deleted",
    }
}

/// Compact, safe rendering of an RFC 3339 timestamp: `YYYY-MM-DD HH:MM`.
///
/// Accepts any displayable timestamp (string or typed) and never panics on
/// short or unusual input.
pub(crate) fn compact_timestamp(raw: impl std::fmt::Display) -> String {
    let text = raw.to_string();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "—".to_owned();
    }
    let normalized: String = trimmed.chars().take(19).collect();
    let normalized = normalized.replace('T', " ");
    let compact: String = normalized.trim().chars().take(16).collect();
    compact.trim().to_owned()
}

/// Short display form of a turn id: keeps the discriminating tail.
pub(crate) fn short_turn_id(turn_id: &str) -> String {
    let trimmed = turn_id.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 12 {
        return trimmed.to_owned();
    }
    let tail: String = chars[chars.len() - 8..].iter().collect();
    format!("…{tail}")
}

/// Human label for the actor recorded on a snapshot.
pub(crate) fn actor_label(actor: Option<&CommandActor>) -> String {
    let Some(actor) = actor else {
        return "Unknown actor".to_owned();
    };
    let kind = match actor.kind() {
        CommandActorKind::Human => "Human",
        CommandActorKind::Agent => "Agent",
        CommandActorKind::Importer => "Importer",
        CommandActorKind::System => "System",
    };
    match (actor.label(), actor.id()) {
        (Some(label), _) if !label.trim().is_empty() => format!("{kind} · {}", label.trim()),
        (_, Some(id)) if !id.trim().is_empty() => format!("{kind} · {}", id.trim()),
        _ => kind.to_owned(),
    }
}

/// Friendly text for the reason codes a snapshot view reports.
pub(crate) fn unavailable_reason_text(reason: &str) -> String {
    match reason {
        "OVERSIZED_NOT_RESTORABLE" => OVERSIZED_REASON_TEXT.to_owned(),
        "BLOB_MISSING" => BLOB_MISSING_TEXT.to_owned(),
        "TEXT_TOO_LARGE" => TEXT_TOO_LARGE_TEXT.to_owned(),
        "BINARY_CONTENT" => BINARY_CONTENT_TEXT.to_owned(),
        "NOT_A_TEXT_FILE" => "Symlink version — no text preview".to_owned(),
        other if other.trim().is_empty() => "Preview unavailable.".to_owned(),
        other => format!("Preview unavailable ({other})."),
    }
}

/// Why restoring this snapshot is refused, or `None` when it may be restored.
///
/// A version that is merely unreadable as text (binary or too large to preview)
/// still restores: only an oversized capture or a missing stored blob blocks it.
pub(crate) fn restore_blocked_reason(view: &SnapshotView) -> Option<String> {
    if view.record.oversized {
        return Some(OVERSIZED_REASON_TEXT.to_owned());
    }
    match view.unavailable_reason.as_deref() {
        Some("OVERSIZED_NOT_RESTORABLE") => Some(OVERSIZED_REASON_TEXT.to_owned()),
        Some("BLOB_MISSING") => Some(BLOB_MISSING_TEXT.to_owned()),
        _ => None,
    }
}

/// Label for the restore button. A Deleted version represents the time before
/// the file existed, so restoring it removes the current file (after an
/// explicit second confirmation) instead of silently overwriting it.
pub(crate) fn restore_button_label(kind: FileEntryKind, pending: bool, busy: bool) -> &'static str {
    if busy {
        return if kind == FileEntryKind::Deleted {
            "Removing…"
        } else {
            "Restoring…"
        };
    }
    match kind {
        FileEntryKind::Deleted if pending => "Confirm move to trash",
        FileEntryKind::Deleted => "Remove file…",
        _ => "Restore",
    }
}

/// Tooltip for the restore button, including the destructive Deleted case.
pub(crate) fn restore_button_tooltip(
    kind: FileEntryKind,
    blocked: Option<&str>,
    pending: bool,
) -> String {
    if let Some(reason) = blocked {
        return reason.to_owned();
    }
    if kind == FileEntryKind::Deleted {
        return if pending {
            "Confirm: the current file moves to the OS trash. A pre-restore version is saved."
                .to_owned()
        } else {
            "This version is before the file existed. Restoring moves the current file to the OS trash (a pre-restore version is saved)."
                .to_owned()
        };
    }
    "Restore this version into the workspace folder".to_owned()
}

/// Confirmation banner text shown after the first click on a Deleted version.
pub(crate) const REMOVE_CURRENT_CONFIRM_TEXT: &str = "Move the current file to the OS trash? A pre-restore version is saved so you can restore it again.";

/// Clip one displayed line so a pathological diff/preview line cannot force an
/// enormous layout row.
pub(crate) fn clip_line_text(line: &str, max_chars: usize) -> String {
    let cleaned = line.strip_suffix('\r').unwrap_or(line);
    let max_chars = max_chars.max(1);
    if cleaned.chars().count() <= max_chars {
        return cleaned.to_owned();
    }
    let clipped: String = cleaned.chars().take(max_chars).collect();
    format!("{clipped}…")
}

/// Message shown where the stored text would be when the version has no body.
pub(crate) fn snapshot_body_message(view: &SnapshotView) -> Option<String> {
    if let Some(reason) = view.unavailable_reason.as_deref() {
        return Some(unavailable_reason_text(reason));
    }
    if view.text.is_some() {
        return None;
    }
    match view.record.kind {
        FileEntryKind::Deleted => Some("File did not exist at this version".to_owned()),
        FileEntryKind::Symlink => Some("Symlink version — no text preview".to_owned()),
        FileEntryKind::File => Some("No text preview — binary file".to_owned()),
    }
}

/// Notice about the current on-disk file shown beside a snapshot preview.
pub(crate) fn current_file_notice(view: &SnapshotView) -> Option<&'static str> {
    if view.current_missing {
        Some("Current file is missing on disk")
    } else if !view.current_available {
        Some("Current file is unavailable for diff (revoked folder, unreadable, or too large)")
    } else {
        None
    }
}

/// Visual class of one diff line.
pub(crate) fn diff_tone(kind: DiffLineKind) -> DiffTone {
    match kind {
        DiffLineKind::Equal => DiffTone::Equal,
        DiffLineKind::Added => DiffTone::Added,
        DiffLineKind::Removed => DiffTone::Removed,
    }
}

/// Single-character gutter marker for a diff tone.
pub(crate) fn diff_prefix(tone: DiffTone) -> &'static str {
    match tone {
        DiffTone::Equal => " ",
        DiffTone::Added => "+",
        DiffTone::Removed => "-",
    }
}

/// Color of a diff row in the active palette.
pub(crate) fn diff_tone_color(tone: DiffTone, palette: &MeraPalette) -> Hsla {
    match tone {
        DiffTone::Equal => palette.fg2,
        DiffTone::Added => palette.ok,
        DiffTone::Removed => palette.err,
    }
}

/// Row metadata for one diff line: tone, gutter marker, and both line numbers.
pub(crate) fn diff_row_meta(
    kind: DiffLineKind,
    old_line: Option<u32>,
    new_line: Option<u32>,
) -> DiffRowMeta {
    let tone = diff_tone(kind);
    DiffRowMeta {
        tone,
        prefix: diff_prefix(tone),
        old_label: old_line.map(|line| line.to_string()).unwrap_or_default(),
        new_label: new_line.map(|line| line.to_string()).unwrap_or_default(),
    }
}

/// Text shown for a stored version whose head line combines source and time.
pub(crate) fn version_head_line(record: &FileSnapshotRecord) -> String {
    format!(
        "{} · {}",
        source_label(record.source),
        compact_timestamp(&record.recorded_at)
    )
}

/// Secondary line for one version row: turn, actor, kind, size, pin marker.
pub(crate) fn version_meta_line(record: &FileSnapshotRecord) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(turn) = record
        .turn_id
        .as_deref()
        .filter(|turn| !turn.trim().is_empty())
    {
        parts.push(format!("turn {}", short_turn_id(turn)));
    }
    parts.push(actor_label(record.actor.as_ref()));
    parts.push(kind_label(record.kind).to_owned());
    parts.push(format_bytes(record.size));
    if record.pinned {
        parts.push("Pinned".to_owned());
    }
    parts.join(" · ")
}

/// Secondary line for one file row: latest source, kind, time, and counts.
pub(crate) fn file_summary_line(summary: &FileHistoryFileSummary) -> String {
    let versions = if summary.version_count == 1 {
        "1 version".to_owned()
    } else {
        format!("{} versions", summary.version_count)
    };
    let pinned = if summary.pinned_count == 0 {
        String::new()
    } else if summary.pinned_count == 1 {
        " · 1 pinned".to_owned()
    } else {
        format!(" · {} pinned", summary.pinned_count)
    };
    format!(
        "{} · {} · {}{pinned} · {versions}",
        source_label(summary.latest_source),
        kind_label(summary.latest_kind),
        compact_timestamp(&summary.latest_recorded_at),
    )
}

/// Folder display label for a workspace folder id, falling back to the raw id
/// when the folder was revoked since the history was recorded.
pub(crate) fn folder_label(folder_id: &WorkspaceFolderId, folders: &[WorkspaceFolder]) -> String {
    match folders.iter().find(|folder| folder.id() == folder_id) {
        Some(folder) => Path::new(folder.path())
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("folder")
            .to_owned(),
        None => folder_id.as_str().to_owned(),
    }
}

/// Whether a file row survives the current search query.
///
/// Matches the folder label, workspace-relative path, and the latest source and
/// kind labels, all case-insensitively.
pub(crate) fn file_matches_query(
    summary: &FileHistoryFileSummary,
    folder_label: &str,
    query: &str,
) -> bool {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return true;
    }
    let haystacks = [
        folder_label.to_ascii_lowercase(),
        summary.rel_path.to_ascii_lowercase(),
        source_label(summary.latest_source).to_ascii_lowercase(),
        kind_label(summary.latest_kind).to_ascii_lowercase(),
    ];
    haystacks.iter().any(|hay| hay.contains(&query))
}

/// Group the recorded files by workspace folder and apply the search query.
///
/// Group order follows the first appearance of each folder in the backend's
/// sorted list; files keep the backend order inside their group. Empty groups
/// are dropped so a query never leaves a bare folder header behind.
pub(crate) fn group_files<'a>(
    files: &'a [FileHistoryFileSummary],
    folders: &[WorkspaceFolder],
    query: &str,
) -> Vec<FolderGroup<'a>> {
    let mut groups: Vec<FolderGroup<'a>> = Vec::new();
    for summary in files {
        let label = folder_label(&summary.folder_id, folders);
        if !file_matches_query(summary, &label, query) {
            continue;
        }
        match groups.iter_mut().find(|group| group.label == label) {
            Some(group) => group.files.push(summary),
            None => groups.push(FolderGroup {
                label,
                files: vec![summary],
            }),
        }
    }
    groups
}

/// Order snapshot records newest-first with a stable id tie-breaker.
pub(crate) fn sort_versions_newest_first(versions: &mut [FileSnapshotRecord]) {
    versions.sort_by(|a, b| {
        b.recorded_at
            .as_str()
            .cmp(a.recorded_at.as_str())
            .then_with(|| b.id.as_str().cmp(a.id.as_str()))
    });
}

/// Guard a background result against a newer request, a project switch, or a
/// response that lands after the active project moved on.
pub(crate) fn load_applies(
    request_seq: u64,
    current_seq: u64,
    request_epoch: u64,
    current_epoch: u64,
    project_still_active: bool,
) -> bool {
    request_seq == current_seq && request_epoch == current_epoch && project_still_active
}

/// Bound the lines rendered for a stored text version.
///
/// Returns the rendered lines and whether anything was clipped (extra lines or
/// an over-long line).
pub(crate) fn bounded_preview_lines(
    text: &str,
    max_lines: usize,
    max_chars_per_line: usize,
) -> (Vec<String>, bool) {
    let mut truncated = false;
    let max_lines = max_lines.max(1);
    let max_chars_per_line = max_chars_per_line.max(1);
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        if lines.len() == max_lines {
            truncated = true;
            break;
        }
        let cleaned = raw.strip_suffix('\r').unwrap_or(raw);
        if cleaned.chars().count() > max_chars_per_line {
            lines.push(clip_line_text(cleaned, max_chars_per_line));
            truncated = true;
        } else {
            lines.push(cleaned.to_owned());
        }
    }
    (lines, truncated)
}

/// Success status after one snapshot restore.
pub(crate) fn restore_success_message(rel_path: &str) -> String {
    format!("Restored {rel_path} · Previous state saved as a version")
}

/// Error status after a failed restore or pin request.
pub(crate) fn restore_error_message(error: &AppHostError) -> String {
    let raw = error.to_string();
    if raw.contains("Project changed") {
        raw
    } else {
        format!("Restore failed: {raw}")
    }
}

/// Status line after a manual scan finishes.
pub(crate) fn scan_status_message(status: &FileHistoryScanStatus) -> String {
    if let Some(err) = status.error.as_deref().filter(|err| !err.trim().is_empty()) {
        return format!("Scan failed: {err}");
    }
    if status.cancelled {
        return "Scan cancelled".to_owned();
    }
    if status.skipped_over_budget > 0 {
        return format!(
            "Scan complete · {} files recorded ({} skipped: storage limit or disk safety floor)",
            status.recorded_snapshots, status.skipped_over_budget
        );
    }
    format!(
        "Scan complete · {} files recorded",
        status.recorded_snapshots
    )
}

/// Workspace file history browser backed by the bridge file-history facade.
pub struct HistoryPanel {
    focus_handle: FocusHandle,
    store: Entity<BoardStore>,
    search_input: Entity<InputState>,
    epoch: u64,
    asset_epoch: u64,
    list_seq: u64,
    versions_seq: u64,
    view_seq: u64,
    action_seq: u64,
    folders: Vec<WorkspaceFolder>,
    files: Vec<FileHistoryFileSummary>,
    list_state: LoadState,
    selected_file: Option<FileKey>,
    versions: Vec<FileSnapshotRecord>,
    versions_state: LoadState,
    selected_snapshot: Option<FileSnapshotId>,
    view: Option<SnapshotView>,
    view_state: LoadState,
    restore_busy: bool,
    restore_pending: Option<FileSnapshotId>,
    pin_busy: bool,
    scan_busy: bool,
    status: Option<String>,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

impl HistoryPanel {
    pub fn new(store: Entity<BoardStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter files…"));
        let search_sub =
            cx.subscribe_in(&search_input, window, |_, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
        let (epoch, asset_epoch) = {
            let s = store.read(cx);
            (s.project_epoch(), s.asset_epoch())
        };
        let store_sub = cx.observe_in(&store, window, |this, store, window, cx| {
            let (epoch, asset_epoch) = {
                let s = store.read(cx);
                (s.project_epoch(), s.asset_epoch())
            };
            if epoch != this.epoch {
                this.epoch = epoch;
                this.asset_epoch = asset_epoch;
                this.reset_for_project(window, cx);
                this.reload_list(cx);
                cx.notify();
            } else if asset_epoch != this.asset_epoch {
                this.asset_epoch = asset_epoch;
                this.reload_list(cx);
            }
        });
        let mut panel = Self {
            focus_handle: cx.focus_handle(),
            store,
            search_input,
            epoch,
            asset_epoch,
            list_seq: 0,
            versions_seq: 0,
            view_seq: 0,
            action_seq: 0,
            folders: Vec::new(),
            files: Vec::new(),
            list_state: LoadState::Idle,
            selected_file: None,
            versions: Vec::new(),
            versions_state: LoadState::Idle,
            selected_snapshot: None,
            view: None,
            view_state: LoadState::Idle,
            restore_busy: false,
            restore_pending: None,
            pin_busy: false,
            scan_busy: false,
            status: None,
            error: None,
            _subs: vec![search_sub, store_sub],
        };
        panel.reload_list(cx);
        panel
    }

    /// Refresh whenever the route becomes visible so the list never shows a
    /// stale snapshot of the workspace after other panels changed files.
    pub fn activate(&mut self, cx: &mut Context<Self>) {
        self.reload_all(cx);
    }

    fn ready(&self) -> bool {
        !self.restore_busy && !self.pin_busy && !self.scan_busy
    }

    fn reset_for_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.list_seq = self.list_seq.wrapping_add(1);
        self.versions_seq = self.versions_seq.wrapping_add(1);
        self.view_seq = self.view_seq.wrapping_add(1);
        self.action_seq = self.action_seq.wrapping_add(1);
        self.folders.clear();
        self.files.clear();
        self.list_state = LoadState::Idle;
        self.selected_file = None;
        self.versions.clear();
        self.versions_state = LoadState::Idle;
        self.selected_snapshot = None;
        self.view = None;
        self.view_state = LoadState::Idle;
        self.restore_busy = false;
        self.restore_pending = None;
        self.pin_busy = false;
        self.scan_busy = false;
        self.status = None;
        self.error = None;
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    fn reload_all(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.reload_list(cx);
        if self.selected_file.is_some() {
            self.reload_versions(cx);
        }
        cx.notify();
    }

    fn reload_list(&mut self, cx: &mut Context<Self>) {
        self.list_seq = self.list_seq.wrapping_add(1);
        let seq = self.list_seq;
        let epoch = self.epoch;
        let bridge = self.store.read(cx).bridge().clone();
        let project = self.store.read(cx).active_project_id().clone();
        self.list_state = LoadState::Loading;
        cx.spawn(async move |this, cx| {
            let bridge_bg = bridge.clone();
            let project_bg = project.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let files = bridge_bg.file_history_list_files(&project_bg)?;
                    let folders = bridge_bg.project_folders(&project_bg)?;
                    Ok::<_, AppHostError>((files, folders))
                })
                .await;
            let still_active = bridge.active_project_id() == project;
            _ = this.update(cx, |panel, cx| {
                if !load_applies(seq, panel.list_seq, epoch, panel.epoch, still_active) {
                    return;
                }
                match result {
                    Ok((files, folders)) => {
                        panel.files = files;
                        panel.folders = folders;
                        panel.list_state = LoadState::Loaded;
                        let selection_still_exists =
                            panel.selected_file.as_ref().is_some_and(|key| {
                                panel.files.iter().any(|file| {
                                    file.folder_id == key.folder_id && file.rel_path == key.rel_path
                                })
                            });
                        if !selection_still_exists && panel.selected_file.is_some() {
                            panel.selected_file = None;
                            panel.versions.clear();
                            panel.versions_state = LoadState::Idle;
                            panel.selected_snapshot = None;
                            panel.view = None;
                            panel.view_state = LoadState::Idle;
                        }
                    }
                    Err(err) => {
                        panel.files.clear();
                        panel.list_state = LoadState::Failed(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn select_file(
        &mut self,
        folder_id: WorkspaceFolderId,
        rel_path: String,
        cx: &mut Context<Self>,
    ) {
        let key = FileKey {
            folder_id,
            rel_path,
        };
        if self.selected_file.as_ref() == Some(&key) {
            return;
        }
        self.selected_file = Some(key);
        self.versions.clear();
        self.versions_state = LoadState::Loading;
        self.selected_snapshot = None;
        self.view = None;
        self.view_state = LoadState::Idle;
        self.restore_pending = None;
        self.status = None;
        self.error = None;
        self.reload_versions(cx);
        cx.notify();
    }

    fn reload_versions(&mut self, cx: &mut Context<Self>) {
        self.versions_seq = self.versions_seq.wrapping_add(1);
        let seq = self.versions_seq;
        let epoch = self.epoch;
        let bridge = self.store.read(cx).bridge().clone();
        let project = self.store.read(cx).active_project_id().clone();
        let Some(key) = self.selected_file.clone() else {
            self.versions.clear();
            self.versions_state = LoadState::Idle;
            self.selected_snapshot = None;
            self.view = None;
            self.view_state = LoadState::Idle;
            cx.notify();
            return;
        };
        self.versions_state = LoadState::Loading;
        cx.spawn(async move |this, cx| {
            let bridge_bg = bridge.clone();
            let project_bg = project.clone();
            let key_bg = key.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    bridge_bg.file_history_list_versions(
                        &project_bg,
                        Some(&key_bg.folder_id),
                        Some(&key_bg.rel_path),
                    )
                })
                .await;
            let still_active = bridge.active_project_id() == project;
            _ = this.update(cx, |panel, cx| {
                if !load_applies(seq, panel.versions_seq, epoch, panel.epoch, still_active) {
                    return;
                }
                if panel.selected_file.as_ref() != Some(&key) {
                    return;
                }
                match result {
                    Ok(mut versions) => {
                        sort_versions_newest_first(&mut versions);
                        let keep = panel
                            .selected_snapshot
                            .take()
                            .filter(|id| versions.iter().any(|record| &record.id == id));
                        panel.selected_snapshot =
                            keep.or_else(|| versions.first().map(|record| record.id.clone()));
                        panel.versions = versions;
                        panel.versions_state = LoadState::Loaded;
                        panel.reload_view(cx);
                    }
                    Err(err) => {
                        panel.versions.clear();
                        panel.versions_state = LoadState::Failed(err.to_string());
                        panel.selected_snapshot = None;
                        panel.view = None;
                        panel.view_state = LoadState::Idle;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn select_snapshot(&mut self, snapshot_id: FileSnapshotId, cx: &mut Context<Self>) {
        if self.selected_snapshot.as_ref() == Some(&snapshot_id) {
            return;
        }
        self.selected_snapshot = Some(snapshot_id);
        self.restore_pending = None;
        self.status = None;
        self.error = None;
        self.reload_view(cx);
        cx.notify();
    }

    fn reload_view(&mut self, cx: &mut Context<Self>) {
        self.view_seq = self.view_seq.wrapping_add(1);
        let seq = self.view_seq;
        let epoch = self.epoch;
        let Some(snapshot_id) = self.selected_snapshot.clone() else {
            self.view = None;
            self.view_state = LoadState::Idle;
            return;
        };
        let bridge = self.store.read(cx).bridge().clone();
        let project = self.store.read(cx).active_project_id().clone();
        self.view = None;
        self.view_state = LoadState::Loading;
        cx.spawn(async move |this, cx| {
            let bridge_bg = bridge.clone();
            let project_bg = project.clone();
            let snapshot_bg = snapshot_id.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    bridge_bg.file_history_snapshot_view(&project_bg, &snapshot_bg, None)
                })
                .await;
            let still_active = bridge.active_project_id() == project;
            _ = this.update(cx, |panel, cx| {
                if !load_applies(seq, panel.view_seq, epoch, panel.epoch, still_active) {
                    return;
                }
                if panel.selected_snapshot.as_ref() != Some(&snapshot_id) {
                    return;
                }
                match result {
                    Ok(view) => {
                        panel.view = Some(view);
                        panel.view_state = LoadState::Loaded;
                    }
                    Err(err) => {
                        panel.view = None;
                        panel.view_state = LoadState::Failed(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn restore_snapshot(&mut self, snapshot_id: FileSnapshotId, cx: &mut Context<Self>) {
        if !self.ready() {
            return;
        }
        let Some(view) = self.view.as_ref() else {
            return;
        };
        if let Some(reason) = restore_blocked_reason(view) {
            self.status = None;
            self.error = Some(reason);
            cx.notify();
            return;
        }
        if view.record.kind == FileEntryKind::Deleted
            && self.restore_pending.as_ref() != Some(&snapshot_id)
        {
            self.restore_pending = Some(snapshot_id);
            self.status = Some("Confirm moving the current file to the trash.".to_owned());
            self.error = None;
            cx.notify();
            return;
        }
        self.restore_pending = None;
        self.restore_busy = true;
        self.status = Some("Restoring…".to_owned());
        self.error = None;
        self.action_seq = self.action_seq.wrapping_add(1);
        let seq = self.action_seq;
        let epoch = self.epoch;
        let bridge = self.store.read(cx).bridge().clone();
        let project = self.store.read(cx).active_project_id().clone();
        cx.spawn(async move |this, cx| {
            let bridge_bg = bridge.clone();
            let project_bg = project.clone();
            let snapshot_bg = snapshot_id.clone();
            let result =
                cx.background_executor()
                    .spawn(async move {
                        bridge_bg.file_history_restore_snapshot(&project_bg, &snapshot_bg)
                    })
                    .await;
            let still_active = bridge.active_project_id() == project;
            _ = this.update(cx, |panel, cx| {
                if !load_applies(seq, panel.action_seq, epoch, panel.epoch, still_active) {
                    if panel.action_seq == seq && panel.epoch == epoch {
                        panel.restore_busy = false;
                        cx.notify();
                    }
                    return;
                }
                panel.restore_busy = false;
                match result {
                    Ok(outcome) => {
                        panel.status = Some(restore_success_message(&outcome.rel_path));
                        panel.error = None;
                        panel.reload_list(cx);
                        panel.reload_versions(cx);
                    }
                    Err(err) => {
                        panel.status = None;
                        panel.error = Some(restore_error_message(&err));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn toggle_pin(&mut self, snapshot_id: FileSnapshotId, pinned: bool, cx: &mut Context<Self>) {
        if !self.ready() {
            return;
        }
        self.pin_busy = true;
        self.error = None;
        self.action_seq = self.action_seq.wrapping_add(1);
        let seq = self.action_seq;
        let epoch = self.epoch;
        let bridge = self.store.read(cx).bridge().clone();
        let project = self.store.read(cx).active_project_id().clone();
        cx.spawn(async move |this, cx| {
            let bridge_bg = bridge.clone();
            let project_bg = project.clone();
            let snapshot_bg = snapshot_id.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    bridge_bg.file_history_set_pinned(&project_bg, &snapshot_bg, pinned)
                })
                .await;
            let still_active = bridge.active_project_id() == project;
            _ = this.update(cx, |panel, cx| {
                if !load_applies(seq, panel.action_seq, epoch, panel.epoch, still_active) {
                    if panel.action_seq == seq && panel.epoch == epoch {
                        panel.pin_busy = false;
                        cx.notify();
                    }
                    return;
                }
                panel.pin_busy = false;
                match result {
                    Ok(_) => {
                        panel.status = Some(if pinned {
                            "Version pinned".to_owned()
                        } else {
                            "Version unpinned".to_owned()
                        });
                        panel.error = None;
                        panel.reload_list(cx);
                        panel.reload_versions(cx);
                    }
                    Err(err) => {
                        panel.status = None;
                        panel.error = Some(format!("Could not update pin: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn scan_now(&mut self, cx: &mut Context<Self>) {
        if !self.ready() {
            return;
        }
        self.scan_busy = true;
        self.status = Some("Scanning workspace files…".to_owned());
        self.error = None;
        self.action_seq = self.action_seq.wrapping_add(1);
        let seq = self.action_seq;
        let epoch = self.epoch;
        let bridge = self.store.read(cx).bridge().clone();
        let project = self.store.read(cx).active_project_id().clone();
        cx.spawn(async move |this, cx| {
            let bridge_bg = bridge.clone();
            let project_bg = project.clone();
            let result = cx
                .background_executor()
                .spawn(async move { bridge_bg.file_history_scan_now(&project_bg) })
                .await;
            let still_active = bridge.active_project_id() == project;
            _ = this.update(cx, |panel, cx| {
                if !load_applies(seq, panel.action_seq, epoch, panel.epoch, still_active) {
                    if panel.action_seq == seq && panel.epoch == epoch {
                        panel.scan_busy = false;
                        cx.notify();
                    }
                    return;
                }
                panel.scan_busy = false;
                match result {
                    Ok(status) => {
                        panel.status = Some(scan_status_message(&status));
                        panel.error = None;
                        panel.reload_list(cx);
                        if panel.selected_file.is_some() {
                            panel.reload_versions(cx);
                        }
                    }
                    Err(err) => {
                        panel.status = None;
                        panel.error = Some(format!("Scan failed: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn render_error_banner(
        msg: String,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .min_w_0()
            .px_3()
            .py_2()
            .rounded(px(RADIUS_XS))
            .border_1()
            .border_color(palette.err.opacity(0.45))
            .bg(palette.err.opacity(0.08))
            .flex()
            .items_start()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(palette.err)
                    .child(msg),
            )
            .child(
                div().flex_shrink_0().child(
                    Button::new("history-dismiss-error")
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(IconName::X))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.error = None;
                            cx.notify();
                        })),
                ),
            )
    }

    fn render_file_column(
        &self,
        groups: &[FolderGroup<'_>],
        has_files: bool,
        list_loading: bool,
        list_error: Option<String>,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let body: AnyElement = if list_loading && !has_files {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(palette.fg2)
                .child("Loading file history…")
                .into_any_element()
        } else if let Some(err) = list_error {
            div()
                .flex_1()
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(render_empty_card(
                    IconName::TriangleAlert,
                    "File history unavailable",
                    "Reload file history to try again.",
                    palette,
                ))
                .child(div().text_xs().text_color(palette.err).child(err))
                .into_any_element()
        } else if !has_files {
            div()
                .flex_1()
                .flex()
                .items_center()
                .p_3()
                .child(render_empty_card(
                    IconName::FileClock,
                    "No workspace file history yet",
                    "Add a workspace folder and let TARS edit files, or scan now.",
                    palette,
                ))
                .into_any_element()
        } else if groups.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .p_3()
                .child(render_empty_card(
                    IconName::Search,
                    "No matching files",
                    "Try a different path or folder name.",
                    palette,
                ))
                .into_any_element()
        } else {
            let mut rows: Vec<AnyElement> = Vec::new();
            for (group_ix, group) in groups.iter().enumerate() {
                rows.push(
                    div()
                        .px_3()
                        .pt_2p5()
                        .pb_1()
                        .text_xs()
                        .font_medium()
                        .text_color(palette.fg4)
                        .child(group.label.clone())
                        .into_any_element(),
                );
                for (row_ix, summary) in group.files.iter().enumerate() {
                    let summary = *summary;
                    let selected = self.selected_file.as_ref().is_some_and(|key| {
                        key.folder_id == summary.folder_id && key.rel_path == summary.rel_path
                    });
                    let click_folder = summary.folder_id.clone();
                    let click_path = summary.rel_path.clone();
                    rows.push(
                        div()
                            .id(SharedString::from(format!(
                                "history-file-{group_ix}-{row_ix}"
                            )))
                            .w_full()
                            .px_3()
                            .py_2()
                            .cursor_pointer()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .when_bg(selected, palette.accent_tint)
                            .when(!selected, |el| el.hover(|s| s.bg(palette.hover)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_file(click_folder.clone(), click_path.clone(), cx);
                            }))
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
                                            .truncate()
                                            .text_size(px(FONT_SIZE_UI))
                                            .font_medium()
                                            .text_color(palette.fg)
                                            .child(summary.rel_path.clone()),
                                    )
                                    .when(summary.pinned_count > 0, |row| {
                                        row.child(render_pill(
                                            format!("{} pinned", summary.pinned_count),
                                            palette.accent,
                                            palette.accent_tint,
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(px(FONT_SIZE_CAPTION))
                                    .text_color(palette.fg3)
                                    .child(file_summary_line(summary)),
                            )
                            .when(summary.latest_oversized, |el| {
                                el.child(
                                    div()
                                        .text_size(px(FONT_SIZE_CAPTION))
                                        .text_color(palette.warn)
                                        .child("Too large — cannot restore"),
                                )
                            })
                            .into_any_element(),
                    );
                }
            }
            div()
                .id("history-file-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .flex()
                .flex_col()
                .children(rows)
                .into_any_element()
        };

        div()
            .w(px(FILE_COLUMN_WIDTH))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .rounded(px(RADIUS_LG))
            .border_1()
            .border_color(palette.hair)
            .bg(palette.ground)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .p_2p5()
                    .flex()
                    .items_center()
                    .gap_2()
                    .border_b_1()
                    .border_color(palette.hair_soft)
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
            .child(body)
            .into_any_element()
    }

    fn render_versions(&self, palette: &MeraPalette, cx: &mut Context<Self>) -> AnyElement {
        let body: AnyElement = match &self.versions_state {
            LoadState::Loading if self.versions.is_empty() => div()
                .px_3()
                .py_2()
                .text_xs()
                .text_color(palette.fg2)
                .child("Loading versions…")
                .into_any_element(),
            LoadState::Failed(err) => div()
                .px_3()
                .py_2()
                .text_xs()
                .text_color(palette.err)
                .child(format!("Could not load versions: {err}"))
                .into_any_element(),
            _ if self.versions.is_empty() => div()
                .px_3()
                .py_2()
                .text_xs()
                .text_color(palette.fg2)
                .child("No recorded versions for this file yet.")
                .into_any_element(),
            _ => div()
                .id("history-version-list")
                .max_h(px(190.))
                .overflow_y_scrollbar()
                .flex()
                .flex_col()
                .children(self.versions.iter().enumerate().map(|(ix, record)| {
                    let selected = self.selected_snapshot.as_ref() == Some(&record.id);
                    let snapshot_id = record.id.clone();
                    div()
                        .id(("history-version", ix))
                        .w_full()
                        .px_3()
                        .py_1p5()
                        .cursor_pointer()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .when_bg(selected, palette.accent_tint)
                        .when(!selected, |el| el.hover(|s| s.bg(palette.hover)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_snapshot(snapshot_id.clone(), cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .font_medium()
                                        .text_color(if selected {
                                            palette.accent
                                        } else {
                                            palette.fg
                                        })
                                        .child(version_head_line(record)),
                                )
                                .when(record.oversized, |row| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(palette.warn)
                                            .child("Too large — cannot restore"),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(FONT_SIZE_CAPTION))
                                .text_color(palette.fg3)
                                .child(version_meta_line(record)),
                        )
                        .into_any_element()
                }))
                .into_any_element(),
        };
        div()
            .w_full()
            .min_w_0()
            .rounded(px(RADIUS_LG))
            .border_1()
            .border_color(palette.hair)
            .bg(palette.ground)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .px_3()
                    .pt_2()
                    .pb_1()
                    .text_xs()
                    .font_medium()
                    .text_color(palette.fg4)
                    .child("Versions"),
            )
            .child(body)
            .into_any_element()
    }

    fn render_snapshot(
        &self,
        view: &SnapshotView,
        palette: &MeraPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let record = &view.record;
        let blocked = restore_blocked_reason(view);
        let restore_id = record.id.clone();
        let pin_id = record.id.clone();
        let pin_target = !record.pinned;
        let busy = !self.ready();
        let mono = cx.theme().mono_font_family.clone();
        let pending_delete = record.kind == FileEntryKind::Deleted
            && self.restore_pending.as_ref() == Some(&record.id.clone());
        let restore_tooltip =
            restore_button_tooltip(record.kind, blocked.as_deref(), pending_delete);

        let mut col = div().flex().flex_col().gap_2().min_w_0().w_full().child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_size(px(FONT_SIZE_UI))
                                .font_medium()
                                .text_color(palette.fg)
                                .child(version_head_line(record)),
                        )
                        .child(
                            div()
                                .text_size(px(FONT_SIZE_CAPTION))
                                .text_color(palette.fg3)
                                .child(version_meta_line(record)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .flex_shrink_0()
                        .child(
                            Button::new("history-pin")
                                .small()
                                .secondary()
                                .rounded(px(RADIUS_FULL))
                                .label(if record.pinned { "Unpin" } else { "Pin" })
                                .tooltip(if record.pinned {
                                    "Allow history cleanup to reclaim this version"
                                } else {
                                    "Keep this version when history is cleaned up"
                                })
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_pin(pin_id.clone(), pin_target, cx);
                                })),
                        )
                        .child(
                            Button::new("history-restore")
                                .small()
                                .primary()
                                .rounded(px(RADIUS_FULL))
                                .label(restore_button_label(
                                    record.kind,
                                    pending_delete,
                                    self.restore_busy,
                                ))
                                .when(record.kind == FileEntryKind::Deleted, |button| {
                                    button.secondary()
                                })
                                .when(record.kind != FileEntryKind::Deleted, |button| {
                                    button.primary()
                                })
                                .tooltip(restore_tooltip)
                                .disabled(busy || blocked.is_some())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.restore_snapshot(restore_id.clone(), cx);
                                })),
                        ),
                ),
        );

        if pending_delete && !busy && record.kind == FileEntryKind::Deleted {
            let cancel_id = record.id.clone();
            let confirm_id = record.id.clone();
            col = col.child(
                div()
                    .w_full()
                    .min_w_0()
                    .p_2p5()
                    .rounded(px(RADIUS_SM))
                    .border_1()
                    .border_color(palette.warn.opacity(0.5))
                    .bg(palette.warn.opacity(0.08))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.fg)
                            .child(REMOVE_CURRENT_CONFIRM_TEXT),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_1p5()
                            .child(
                                Button::new("history-remove-cancel")
                                    .small()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.restore_pending.as_ref() == Some(&cancel_id) {
                                            this.restore_pending = None;
                                        }
                                        this.status = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("history-remove-confirm")
                                    .small()
                                    .danger()
                                    .label("Move to trash")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.restore_snapshot(confirm_id.clone(), cx);
                                    })),
                            ),
                    ),
            );
        }

        if let Some(notice) = current_file_notice(view) {
            col = col.child(div().text_xs().text_color(palette.fg2).child(notice));
        }

        if let Some(message) = snapshot_body_message(view) {
            col = col.child(
                div()
                    .w_full()
                    .min_w_0()
                    .p_3()
                    .rounded(px(RADIUS_SM))
                    .border_1()
                    .border_color(palette.hair)
                    .bg(palette.ground)
                    .text_xs()
                    .text_color(palette.fg2)
                    .child(message),
            );
        }

        if let Some(text) = view.text.as_deref() {
            let (lines, truncated) = if text.is_empty() {
                (vec!["(empty file)".to_owned()], false)
            } else {
                bounded_preview_lines(text, MAX_PREVIEW_LINES, MAX_PREVIEW_LINE_CHARS)
            };
            col = col.child(
                div()
                    .id("history-snapshot-text")
                    .w_full()
                    .min_w_0()
                    .max_h(px(240.))
                    .overflow_y_scrollbar()
                    .p_2p5()
                    .rounded(px(RADIUS_SM))
                    .border_1()
                    .border_color(palette.hair)
                    .bg(palette.ground)
                    .font_family(mono.clone())
                    .text_size(px(FONT_SIZE_MONO))
                    .text_color(palette.fg)
                    .flex()
                    .flex_col()
                    .children(lines.into_iter().map(|line| {
                        div().whitespace_nowrap().child(if line.is_empty() {
                            " ".to_owned()
                        } else {
                            line
                        })
                    }))
                    .when(truncated, |el| {
                        el.child(
                            div()
                                .pt_1()
                                .text_color(palette.fg3)
                                .child("Preview truncated"),
                        )
                    }),
            );
        }

        if !view.diff.is_empty() {
            let total = view.diff.len();
            let shown = total.min(MAX_DIFF_LINES);
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .min_w_0()
                    .w_full()
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(palette.fg2)
                            .child("Changes from this version to current file"),
                    )
                    .child(
                        div()
                            .id("history-diff")
                            .w_full()
                            .min_w_0()
                            .max_h(px(260.))
                            .overflow_scrollbar()
                            .p_2()
                            .rounded(px(RADIUS_SM))
                            .border_1()
                            .border_color(palette.hair)
                            .bg(palette.ground)
                            .font_family(mono.clone())
                            .text_size(px(FONT_SIZE_MONO))
                            .flex()
                            .flex_col()
                            .children(view.diff.iter().take(shown).map(|line| {
                                let meta = diff_row_meta(line.kind, line.old_line, line.new_line);
                                let color = diff_tone_color(meta.tone, palette);
                                div()
                                    .flex()
                                    .items_start()
                                    .gap_1p5()
                                    .whitespace_nowrap()
                                    .child(
                                        div()
                                            .w(px(28.))
                                            .flex_shrink_0()
                                            .text_right()
                                            .text_color(palette.fg4)
                                            .child(meta.old_label),
                                    )
                                    .child(
                                        div()
                                            .w(px(28.))
                                            .flex_shrink_0()
                                            .text_right()
                                            .text_color(palette.fg4)
                                            .child(meta.new_label),
                                    )
                                    .child(
                                        div()
                                            .w(px(12.))
                                            .flex_shrink_0()
                                            .text_color(color)
                                            .child(meta.prefix),
                                    )
                                    .child(
                                        div().flex_shrink_0().text_color(color).child(
                                            clip_line_text(&line.text, MAX_PREVIEW_LINE_CHARS),
                                        ),
                                    )
                            }))
                            .when(total > shown, |el| {
                                el.child(
                                    div()
                                        .pt_1()
                                        .text_color(palette.fg3)
                                        .child(format!("… {} more lines not shown", total - shown)),
                                )
                            }),
                    ),
            );
        }

        div()
            .id("history-snapshot-scroll")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .overflow_y_scrollbar()
            .flex()
            .flex_col()
            .gap_2()
            .child(col)
            .into_any_element()
    }

    fn render_detail(&self, palette: &MeraPalette, cx: &mut Context<Self>) -> AnyElement {
        let Some(key) = self.selected_file.as_ref() else {
            return div()
                .flex_1()
                .min_w_0()
                .h_full()
                .min_h_0()
                .flex()
                .flex_col()
                .justify_center()
                .child(render_empty_card(
                    IconName::FileClock,
                    "Select a file",
                    "Pick a file to browse its recorded versions and compare them with the current file.",
                    palette,
                ))
                .into_any_element();
        };
        let folder = folder_label(&key.folder_id, &self.folders);
        let header = div().flex().items_center().justify_between().gap_3().child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(
                    div()
                        .truncate()
                        .text_size(px(16.))
                        .font_semibold()
                        .text_color(palette.fg)
                        .child(key.rel_path.clone()),
                )
                .child(
                    div()
                        .text_size(px(FONT_SIZE_CAPTION))
                        .text_color(palette.fg3)
                        .child(format!("Workspace folder · {folder}")),
                ),
        );

        let snapshot: AnyElement = match &self.selected_snapshot {
            None => div()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(palette.fg2)
                .child("Select a version to preview it.")
                .into_any_element(),
            Some(_) => match (&self.view_state, &self.view) {
                (LoadState::Failed(err), _) => div()
                    .text_xs()
                    .text_color(palette.err)
                    .child(format!("Could not load version: {err}"))
                    .into_any_element(),
                (_, Some(view)) => self.render_snapshot(view, palette, cx),
                _ => div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(palette.fg2)
                    .child("Loading version preview…")
                    .into_any_element(),
            },
        };

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .child(header)
            .child(self.render_versions(palette, cx))
            .child(snapshot)
            .into_any_element()
    }
}

impl Focusable for HistoryPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for HistoryPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = MeraPalette::for_theme(cx.theme());
        let query = self
            .search_input
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();
        let groups = group_files(&self.files, &self.folders, &query);
        let has_files = !self.files.is_empty();
        let list_loading = self.list_state == LoadState::Loading;
        let list_error = match &self.list_state {
            LoadState::Failed(err) => Some(err.clone()),
            _ => None,
        };

        let trailing = div()
            .flex()
            .items_center()
            .gap_2()
            .child(render_refresh_pill(
                "history-refresh",
                "Reload file history",
                cx.listener(|this, _, _, cx| this.reload_all(cx)),
            ))
            .child(
                Button::new("history-scan-now")
                    .small()
                    .secondary()
                    .rounded(px(RADIUS_FULL))
                    .label(if self.scan_busy {
                        "Scanning…"
                    } else {
                        "Scan now"
                    })
                    .tooltip("Record the current state of workspace files")
                    .disabled(!self.ready())
                    .on_click(cx.listener(|this, _, _, cx| this.scan_now(cx))),
            )
            .into_any_element();

        div()
            .size_full()
            .rounded_b(px(crate::theme::RADIUS_SHELL_INNER))
            .bg(palette.surface)
            .px(px(24.))
            .pt(px(20.))
            .pb(px(24.))
            .flex()
            .flex_col()
            .gap_4()
            .text_color(palette.fg)
            .child(render_page_header(
                "File History",
                None,
                "Browse recorded workspace file versions, compare them with the current file, and restore safely. Times shown in UTC.",
                trailing,
                &palette,
            ))
            .when_some(self.status.clone(), |el, msg| {
                el.child(render_status_banner(
                    "history-dismiss-status",
                    msg,
                    &palette,
                    cx.listener(|this, _, _, cx| {
                        this.status = None;
                        cx.notify();
                    }),
                ))
            })
            .when_some(self.error.clone(), |el, msg| {
                el.child(Self::render_error_banner(msg, &palette, cx))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .gap_4()
                    .child(self.render_file_column(
                        &groups,
                        has_files,
                        list_loading,
                        list_error,
                        &palette,
                        cx,
                    ))
                    .child(self.render_detail(&palette, cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mera_app_host::file_history::{FileHistoryScanStatus, ScanPhase, TextDiffLine};
    use mera_core::event::Timestamp;
    use mera_core::model::ProjectId;

    fn folder(id: &str, path: &str) -> WorkspaceFolder {
        WorkspaceFolder::new(WorkspaceFolderId::new(id), path)
    }

    fn summary(
        folder_id: &str,
        rel_path: &str,
        source: SnapshotSource,
        version_count: usize,
        pinned_count: usize,
    ) -> FileHistoryFileSummary {
        FileHistoryFileSummary {
            folder_id: WorkspaceFolderId::new(folder_id),
            rel_path: rel_path.to_owned(),
            latest_kind: FileEntryKind::File,
            latest_source: source,
            latest_recorded_at: "2026-12-21T02:48:11.123456789Z".to_owned(),
            latest_oversized: false,
            version_count,
            pinned_count,
        }
    }

    fn record(id: &str, source: SnapshotSource, at: &str) -> FileSnapshotRecord {
        FileSnapshotRecord {
            id: FileSnapshotId::new(id),
            folder_id: WorkspaceFolderId::new("folder-1"),
            rel_path: "notes.md".to_owned(),
            kind: FileEntryKind::File,
            hash: Some("deadbeef".to_owned()),
            size: 2048,
            mtime_secs: 0,
            mtime_nanos: 0,
            recorded_at: Timestamp::new(at),
            source,
            turn_id: Some("turn-1730000000000000000-abc123".to_owned()),
            actor: Some(CommandActor::new(CommandActorKind::Agent).with_id("tars")),
            oversized: false,
            symlink_target: None,
            pinned: false,
            note: None,
        }
    }

    fn view(
        record: FileSnapshotRecord,
        text: Option<&str>,
        unavailable: Option<&str>,
        diff: Vec<TextDiffLine>,
    ) -> SnapshotView {
        SnapshotView {
            record,
            text: text.map(str::to_owned),
            unavailable_reason: unavailable.map(str::to_owned),
            current_text: None,
            current_available: true,
            current_missing: false,
            diff,
        }
    }

    #[test]
    fn source_and_kind_labels_cover_every_variant() {
        assert_eq!(source_label(SnapshotSource::TurnStart), "Turn start");
        assert_eq!(source_label(SnapshotSource::TurnEnd), "Turn end");
        assert_eq!(source_label(SnapshotSource::AcpWrite), "ACP write");
        assert_eq!(source_label(SnapshotSource::Manual), "Manual");
        assert_eq!(source_label(SnapshotSource::PreRestore), "Pre-restore");
        assert_eq!(kind_label(FileEntryKind::File), "file");
        assert_eq!(kind_label(FileEntryKind::Symlink), "symlink");
        assert_eq!(kind_label(FileEntryKind::Deleted), "deleted");
    }

    #[test]
    fn compact_timestamps_are_short_and_never_panic() {
        assert_eq!(
            compact_timestamp("2026-12-21T02:48:11.123456789Z"),
            "2026-12-21 02:48"
        );
        assert_eq!(
            compact_timestamp("2026-12-21T02:48:11+00:00"),
            "2026-12-21 02:48"
        );
        assert_eq!(compact_timestamp("2026-12-21"), "2026-12-21");
        assert_eq!(compact_timestamp(""), "—");
        assert_eq!(compact_timestamp("   "), "—");
        assert_eq!(
            compact_timestamp(Timestamp::new("2026-01-02T03:04:05Z")),
            "2026-01-02 03:04"
        );
    }

    #[test]
    fn turn_ids_and_actors_render_compactly() {
        assert_eq!(short_turn_id("turn-1"), "turn-1");
        assert_eq!(
            short_turn_id("turn-1730000000000000000-abc123"),
            "…0-abc123"
        );
        assert_eq!(actor_label(None), "Unknown actor");
        assert_eq!(
            actor_label(Some(&CommandActor::new(CommandActorKind::Human))),
            "Human"
        );
        assert_eq!(
            actor_label(Some(
                &CommandActor::new(CommandActorKind::Agent).with_id("tars")
            )),
            "Agent · tars"
        );
        assert_eq!(
            actor_label(Some(
                &CommandActor::new(CommandActorKind::System).with_label("host")
            )),
            "System · host"
        );
    }

    #[test]
    fn unavailable_reasons_map_to_friendly_text() {
        assert_eq!(
            unavailable_reason_text("OVERSIZED_NOT_RESTORABLE"),
            "This file is too large to restore or preview."
        );
        assert_eq!(
            unavailable_reason_text("BLOB_MISSING"),
            "Stored version is missing (may have been cleaned up)."
        );
        assert_eq!(
            unavailable_reason_text("TEXT_TOO_LARGE"),
            "Version is too large to preview as text."
        );
        assert_eq!(
            unavailable_reason_text("BINARY_CONTENT"),
            "Binary file — preview unavailable."
        );
        assert_eq!(
            unavailable_reason_text("NOT_A_TEXT_FILE"),
            "Symlink version — no text preview"
        );
        assert!(
            unavailable_reason_text("SOMETHING_NEW").contains("SOMETHING_NEW"),
            "raw reason stays visible as a fallback"
        );
        assert_eq!(unavailable_reason_text("   "), "Preview unavailable.");
    }

    #[test]
    fn restore_is_blocked_only_for_missing_blobs_and_oversized_captures() {
        let oversized_record = {
            let mut record = record("snap-1", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z");
            record.oversized = true;
            record
        };
        let blocked = view(oversized_record, None, None, Vec::new());
        assert_eq!(
            restore_blocked_reason(&blocked).as_deref(),
            Some(OVERSIZED_REASON_TEXT)
        );

        let oversized_reason = view(
            record("snap-2", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z"),
            None,
            Some("OVERSIZED_NOT_RESTORABLE"),
            Vec::new(),
        );
        assert_eq!(
            restore_blocked_reason(&oversized_reason).as_deref(),
            Some(OVERSIZED_REASON_TEXT)
        );

        let missing_blob = view(
            record("snap-3", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z"),
            None,
            Some("BLOB_MISSING"),
            Vec::new(),
        );
        assert_eq!(
            restore_blocked_reason(&missing_blob).as_deref(),
            Some(BLOB_MISSING_TEXT)
        );

        // Binary and too-large-to-preview versions still restore.
        let binary = view(
            record("snap-4", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z"),
            None,
            Some("BINARY_CONTENT"),
            Vec::new(),
        );
        assert_eq!(restore_blocked_reason(&binary), None);
        let too_large = view(
            record("snap-5", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z"),
            None,
            Some("TEXT_TOO_LARGE"),
            Vec::new(),
        );
        assert_eq!(restore_blocked_reason(&too_large), None);
        let text = view(
            record("snap-6", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z"),
            Some("hello"),
            None,
            Vec::new(),
        );
        assert_eq!(restore_blocked_reason(&text), None);
    }

    #[test]
    fn body_messages_distinguish_deleted_binary_and_unavailable_versions() {
        let mut deleted = record("snap-1", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z");
        deleted.kind = FileEntryKind::Deleted;
        assert_eq!(
            snapshot_body_message(&view(deleted, None, None, Vec::new())).as_deref(),
            Some("File did not exist at this version")
        );

        let binary = view(
            record("snap-2", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z"),
            None,
            Some("BINARY_CONTENT"),
            Vec::new(),
        );
        assert_eq!(
            snapshot_body_message(&binary).as_deref(),
            Some(BINARY_CONTENT_TEXT)
        );

        let mut symlink = record("snap-3", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z");
        symlink.kind = FileEntryKind::Symlink;
        assert!(
            snapshot_body_message(&view(symlink, None, None, Vec::new()))
                .as_deref()
                .is_some_and(|text| text.contains("Symlink"))
        );

        let text = view(
            record("snap-4", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z"),
            Some("hello"),
            None,
            Vec::new(),
        );
        assert_eq!(snapshot_body_message(&text), None);
    }

    #[test]
    fn current_file_notices_describe_missing_and_unavailable_files() {
        let mut missing = view(
            record("snap-1", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z"),
            Some("hello"),
            None,
            Vec::new(),
        );
        missing.current_missing = true;
        missing.current_available = false;
        missing.current_text = None;
        assert_eq!(
            current_file_notice(&missing),
            Some("Current file is missing on disk")
        );

        let mut unavailable = view(
            record("snap-2", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z"),
            Some("hello"),
            None,
            Vec::new(),
        );
        unavailable.current_available = false;
        assert_eq!(
            current_file_notice(&unavailable),
            Some("Current file is unavailable for diff (revoked folder, unreadable, or too large)")
        );

        let ready = view(
            record("snap-3", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z"),
            Some("hello"),
            None,
            Vec::new(),
        );
        assert_eq!(current_file_notice(&ready), None);
    }

    #[test]
    fn deleted_restore_requires_an_explicit_second_confirmation() {
        assert_eq!(
            restore_button_label(FileEntryKind::File, false, false),
            "Restore"
        );
        assert_eq!(
            restore_button_label(FileEntryKind::Deleted, false, false),
            "Remove file…"
        );
        assert_eq!(
            restore_button_label(FileEntryKind::Deleted, true, false),
            "Confirm move to trash"
        );
        assert_eq!(
            restore_button_label(FileEntryKind::Deleted, true, true),
            "Removing…"
        );
        assert_eq!(
            restore_button_label(FileEntryKind::File, false, true),
            "Restoring…"
        );
        assert!(restore_button_tooltip(FileEntryKind::Deleted, None, false).contains("OS trash"));
        assert!(restore_button_tooltip(FileEntryKind::Deleted, None, true).contains("Confirm"));
        assert!(restore_button_tooltip(FileEntryKind::File, Some("Blocked"), false) == "Blocked");
        assert!(REMOVE_CURRENT_CONFIRM_TEXT.contains("pre-restore version"));
    }

    #[test]
    fn long_diff_and_preview_lines_are_clipped() {
        let long = "x".repeat(MAX_PREVIEW_LINE_CHARS + 25);
        let clipped = clip_line_text(&long, MAX_PREVIEW_LINE_CHARS);
        assert_eq!(clipped.chars().count(), MAX_PREVIEW_LINE_CHARS + 1);
        assert!(clipped.ends_with('…'));
        assert_eq!(
            clip_line_text(&"y".repeat(MAX_PREVIEW_LINE_CHARS), MAX_PREVIEW_LINE_CHARS),
            "y".repeat(MAX_PREVIEW_LINE_CHARS)
        );
        assert_eq!(clip_line_text("short\r", 40), "short");
        let (lines, truncated) = bounded_preview_lines(&long, 10, MAX_PREVIEW_LINE_CHARS);
        assert_eq!(lines.len(), 1);
        assert!(truncated);
        assert!(lines[0].ends_with('…'));
    }

    #[test]
    fn diff_rows_classify_tone_prefix_and_line_numbers() {
        let added = diff_row_meta(DiffLineKind::Added, None, Some(4));
        assert_eq!(added.tone, DiffTone::Added);
        assert_eq!(added.prefix, "+");
        assert_eq!(added.old_label, "");
        assert_eq!(added.new_label, "4");

        let removed = diff_row_meta(DiffLineKind::Removed, Some(12), None);
        assert_eq!(removed.tone, DiffTone::Removed);
        assert_eq!(removed.prefix, "-");
        assert_eq!(removed.old_label, "12");
        assert_eq!(removed.new_label, "");

        let equal = diff_row_meta(DiffLineKind::Equal, Some(1), Some(1));
        assert_eq!(equal.tone, DiffTone::Equal);
        assert_eq!(equal.prefix, " ");
        assert_eq!(equal.old_label, "1");
        assert_eq!(equal.new_label, "1");

        let palette = MeraPalette::dark();
        assert_eq!(diff_tone_color(DiffTone::Added, &palette), palette.ok);
        assert_eq!(diff_tone_color(DiffTone::Removed, &palette), palette.err);
        assert_eq!(diff_tone_color(DiffTone::Equal, &palette), palette.fg2);
    }

    #[test]
    fn files_group_by_folder_and_filter_by_query() {
        let folders = vec![
            folder("f-docs", "/workspace/docs"),
            folder("f-src", "/workspace/src"),
        ];
        let files = vec![
            summary("f-docs", "notes.md", SnapshotSource::TurnEnd, 3, 1),
            summary("f-docs", "plan.txt", SnapshotSource::Manual, 1, 0),
            summary("f-src", "main.rs", SnapshotSource::AcpWrite, 2, 0),
            summary("f-gone", "orphan.md", SnapshotSource::TurnStart, 1, 0),
        ];

        let groups = group_files(&files, &folders, "");
        assert_eq!(
            groups
                .iter()
                .map(|group| group.label.as_str())
                .collect::<Vec<_>>(),
            ["docs", "src", "f-gone"]
        );
        assert_eq!(groups[0].files.len(), 2);
        assert_eq!(groups[1].files.len(), 1);
        assert_eq!(
            groups[2].files.len(),
            1,
            "revoked folders fall back to the id"
        );

        let narrowed = group_files(&files, &folders, "NOTES");
        assert_eq!(narrowed.len(), 1);
        assert_eq!(narrowed[0].label, "docs");
        assert_eq!(narrowed[0].files.len(), 1);
        assert_eq!(narrowed[0].files[0].rel_path, "notes.md");

        let by_folder = group_files(&files, &folders, "src");
        assert_eq!(by_folder.len(), 1);
        assert_eq!(by_folder[0].label, "src");

        let by_source = group_files(&files, &folders, "manual");
        assert_eq!(by_source.len(), 1);
        assert_eq!(by_source[0].files[0].rel_path, "plan.txt");

        assert!(group_files(&files, &folders, "no-such-file").is_empty());
        assert!(group_files(&[], &folders, "").is_empty());
        assert_eq!(
            folder_label(&WorkspaceFolderId::new("missing"), &folders),
            "missing"
        );
        assert_eq!(
            folder_label(&WorkspaceFolderId::new("f-docs"), &[]),
            "f-docs"
        );
    }

    #[test]
    fn versions_are_ordered_newest_first() {
        let mut versions = vec![
            record(
                "snap-old",
                SnapshotSource::TurnStart,
                "2026-12-21T01:00:00Z",
            ),
            record("snap-new", SnapshotSource::TurnEnd, "2026-12-21T02:00:00Z"),
            record("snap-mid", SnapshotSource::Manual, "2026-12-21T01:30:00Z"),
        ];
        sort_versions_newest_first(&mut versions);
        assert_eq!(
            versions
                .iter()
                .map(|record| record.id.as_str())
                .collect::<Vec<_>>(),
            ["snap-new", "snap-mid", "snap-old"]
        );

        // A stable tie-breaker keeps ids deterministic for identical timestamps.
        let mut tied = vec![
            record("snap-a", SnapshotSource::TurnEnd, "2026-12-21T02:00:00Z"),
            record("snap-b", SnapshotSource::TurnEnd, "2026-12-21T02:00:00Z"),
        ];
        sort_versions_newest_first(&mut tied);
        assert_eq!(tied[0].id.as_str(), "snap-b");
        assert_eq!(tied[1].id.as_str(), "snap-a");
    }

    #[test]
    fn stale_load_results_are_ignored() {
        assert!(load_applies(2, 2, 7, 7, true));
        assert!(!load_applies(1, 2, 7, 7, true), "older request");
        assert!(!load_applies(2, 2, 6, 7, true), "older project epoch");
        assert!(
            !load_applies(2, 2, 7, 7, false),
            "project is no longer active"
        );
    }

    #[test]
    fn preview_lines_are_bounded_and_flag_truncation() {
        let (lines, truncated) = bounded_preview_lines("one\ntwo\nthree", 10, 20);
        assert_eq!(lines, vec!["one", "two", "three"]);
        assert!(!truncated);

        let (lines, truncated) = bounded_preview_lines("one\ntwo\nthree", 2, 20);
        assert_eq!(lines, vec!["one", "two"]);
        assert!(truncated);

        let long = "x".repeat(500);
        let (lines, truncated) = bounded_preview_lines(&long, 10, 12);
        assert_eq!(lines.len(), 1);
        assert!(truncated);
        assert!(lines[0].ends_with('…'));
        assert_eq!(lines[0].chars().count(), 13);

        let (lines, _) = bounded_preview_lines("windows\r\nlines", 10, 20);
        assert_eq!(lines, vec!["windows", "lines"]);
    }

    #[test]
    fn version_and_file_lines_name_source_time_and_counts() {
        let head = version_head_line(&record(
            "snap-1",
            SnapshotSource::AcpWrite,
            "2026-12-21T02:48:11.5Z",
        ));
        assert_eq!(head, "ACP write · 2026-12-21 02:48");

        let meta = version_meta_line(&record(
            "snap-1",
            SnapshotSource::AcpWrite,
            "2026-12-21T02:48:11.5Z",
        ));
        assert!(meta.contains("turn …0-abc123"), "{meta}");
        assert!(meta.contains("Agent · tars"), "{meta}");
        assert!(meta.contains("file"), "{meta}");
        assert!(meta.contains("2.0 KiB"), "{meta}");
        assert!(!meta.contains("Pinned"), "{meta}");

        let mut pinned = record("snap-2", SnapshotSource::TurnEnd, "2026-12-21T02:48:11Z");
        pinned.pinned = true;
        assert!(version_meta_line(&pinned).contains("Pinned"));

        let line = file_summary_line(&summary(
            "f-docs",
            "notes.md",
            SnapshotSource::TurnEnd,
            1,
            0,
        ));
        assert!(line.contains("Turn end"), "{line}");
        assert!(line.contains("file"), "{line}");
        assert!(line.contains("2026-12-21 02:48"), "{line}");
        assert!(line.contains("1 version"), "{line}");
        assert!(!line.contains("pinned"), "{line}");

        let plural =
            file_summary_line(&summary("f-docs", "notes.md", SnapshotSource::Manual, 4, 2));
        assert!(plural.contains("4 versions"), "{plural}");
        assert!(plural.contains("2 pinned"), "{plural}");
    }

    #[test]
    fn restore_success_and_scan_status_messages_are_explicit() {
        assert_eq!(
            restore_success_message("notes.md"),
            "Restored notes.md · Previous state saved as a version"
        );
        let mut status = FileHistoryScanStatus {
            project_id: ProjectId::new("default"),
            phase: ScanPhase::Ready,
            ready: true,
            visited_files: 3,
            hashed_files: 2,
            recorded_snapshots: 2,
            skipped_ignored: 0,
            skipped_oversized: 0,
            skipped_over_budget: 0,
            deleted_files: 0,
            cancelled: false,
            error: None,
            started_at: None,
            finished_at: None,
        };
        assert_eq!(
            scan_status_message(&status),
            "Scan complete · 2 files recorded"
        );
        status.skipped_over_budget = 3;
        assert_eq!(
            scan_status_message(&status),
            "Scan complete · 2 files recorded (3 skipped: storage limit or disk safety floor)"
        );
        status.skipped_over_budget = 0;
        status.cancelled = true;
        assert_eq!(scan_status_message(&status), "Scan cancelled");
        status.error = Some("disk unavailable".to_owned());
        assert_eq!(
            scan_status_message(&status),
            "Scan failed: disk unavailable"
        );
    }
}
