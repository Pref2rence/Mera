//! File-history viewing helpers for the desktop UI: per-file summaries, snapshot
//! text views with live current-file comparison, and bounded line diffs.

use std::collections::BTreeMap;
use std::path::Path;

use mera_core::model::{FileSnapshotId, WorkspaceFolderId};
use mera_core::project::WorkspaceFolder;
use serde::{Deserialize, Serialize};

use super::scanner::verify_mutation_path_sync;
use super::store::{blob_path, read_index_records_sync};
use super::types::{
    FileEntryKind, FileSnapshotRecord, SnapshotSource, file_history_caller_error,
    normalize_rel_path, verified_workspace_folder_root,
};
use crate::AppHostResult;

/// Maximum number of lines per side accepted by the bounded LCS diff before
/// falling back to a remove-all/add-all diff.
pub const DIFF_MAX_LINES: usize = 20_000;
/// Maximum DP table cell count accepted by the bounded LCS diff.
const DIFF_MAX_LCS_CELLS: usize = 4_000_000;

/// Summary of the history recorded for one `(folder, rel_path)` pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHistoryFileSummary {
    pub folder_id: WorkspaceFolderId,
    pub rel_path: String,
    pub latest_kind: FileEntryKind,
    pub latest_source: SnapshotSource,
    pub latest_recorded_at: String,
    pub latest_oversized: bool,
    pub version_count: usize,
    pub pinned_count: usize,
}

/// Kind of one line in a text diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Equal,
    Added,
    Removed,
}

/// One line of a bounded line diff between two texts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextDiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
}

/// Snapshot text view with optional live current-file text and line diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotView {
    pub record: FileSnapshotRecord,
    pub text: Option<String>,
    pub unavailable_reason: Option<String>,
    pub current_text: Option<String>,
    pub current_available: bool,
    pub current_missing: bool,
    pub diff: Vec<TextDiffLine>,
}

fn line_number(index: usize) -> u32 {
    u32::try_from(index.saturating_add(1)).unwrap_or(u32::MAX)
}

/// Bounded LCS line diff. Oversized inputs fall back to remove-all/add-all so the
/// diff stays deterministic and memory-bounded.
#[must_use]
pub fn diff_lines(old: &str, new: &str) -> Vec<TextDiffLine> {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();

    let cell_count = (old_lines.len() + 1).saturating_mul(new_lines.len() + 1);
    if old_lines.len() > DIFF_MAX_LINES
        || new_lines.len() > DIFF_MAX_LINES
        || cell_count > DIFF_MAX_LCS_CELLS
    {
        let mut out = Vec::with_capacity(old_lines.len() + new_lines.len());
        for (index, line) in old_lines.iter().enumerate() {
            out.push(TextDiffLine {
                kind: DiffLineKind::Removed,
                old_line: Some(line_number(index)),
                new_line: None,
                text: (*line).to_owned(),
            });
        }
        for (index, line) in new_lines.iter().enumerate() {
            out.push(TextDiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(line_number(index)),
                text: (*line).to_owned(),
            });
        }
        return out;
    }

    let n = old_lines.len();
    let m = new_lines.len();
    let cols = m + 1;
    let mut dp = vec![0u32; (n + 1) * cols];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * cols + j] = if old_lines[i] == new_lines[j] {
                dp[(i + 1) * cols + j + 1].saturating_add(1)
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + j + 1])
            };
        }
    }

    let mut out = Vec::with_capacity(n + m);
    let mut i = 0usize;
    let mut j = 0usize;
    while i < n && j < m {
        if old_lines[i] == new_lines[j] {
            out.push(TextDiffLine {
                kind: DiffLineKind::Equal,
                old_line: Some(line_number(i)),
                new_line: Some(line_number(j)),
                text: old_lines[i].to_owned(),
            });
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + j + 1] {
            out.push(TextDiffLine {
                kind: DiffLineKind::Removed,
                old_line: Some(line_number(i)),
                new_line: None,
                text: old_lines[i].to_owned(),
            });
            i += 1;
        } else {
            out.push(TextDiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(line_number(j)),
                text: new_lines[j].to_owned(),
            });
            j += 1;
        }
    }
    while i < n {
        out.push(TextDiffLine {
            kind: DiffLineKind::Removed,
            old_line: Some(line_number(i)),
            new_line: None,
            text: old_lines[i].to_owned(),
        });
        i += 1;
    }
    while j < m {
        out.push(TextDiffLine {
            kind: DiffLineKind::Added,
            old_line: None,
            new_line: Some(line_number(j)),
            text: new_lines[j].to_owned(),
        });
        j += 1;
    }
    out
}

fn decode_text(bytes: &[u8]) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes.to_vec()).ok()
}

/// List distinct `(folder, rel_path)` history summaries sorted by path.
pub(crate) fn list_files_sync(
    history_dir: &Path,
    folder_filter: Option<&WorkspaceFolderId>,
) -> AppHostResult<Vec<FileHistoryFileSummary>> {
    let records = read_index_records_sync(history_dir)?;
    let mut groups: BTreeMap<(WorkspaceFolderId, String), FileHistoryFileSummary> = BTreeMap::new();
    for record in records {
        if let Some(filter) = folder_filter
            && &record.folder_id != filter
        {
            continue;
        }
        let key = (record.folder_id.clone(), record.rel_path.clone());
        let summary = groups.entry(key).or_insert_with(|| FileHistoryFileSummary {
            folder_id: record.folder_id.clone(),
            rel_path: record.rel_path.clone(),
            latest_kind: record.kind,
            latest_source: record.source,
            latest_recorded_at: record.recorded_at.as_str().to_owned(),
            latest_oversized: record.oversized,
            version_count: 0,
            pinned_count: 0,
        });
        summary.version_count = summary.version_count.saturating_add(1);
        if record.pinned {
            summary.pinned_count = summary.pinned_count.saturating_add(1);
        }
        summary.latest_kind = record.kind;
        summary.latest_source = record.source;
        summary.latest_recorded_at = record.recorded_at.as_str().to_owned();
        summary.latest_oversized = record.oversized;
    }
    Ok(groups.into_values().collect())
}

/// Build a snapshot view for `snapshot_id`, reading at most `max_text_bytes` of
/// snapshot and current-file text.
pub(crate) fn snapshot_view_sync(
    history_dir: &Path,
    folders: &[WorkspaceFolder],
    snapshot_id: &FileSnapshotId,
    max_text_bytes: usize,
    max_file_bytes: u64,
) -> AppHostResult<SnapshotView> {
    let records = read_index_records_sync(history_dir)?;
    let record = records
        .into_iter()
        .find(|record| &record.id == snapshot_id)
        .ok_or_else(|| {
            file_history_caller_error(
                "SNAPSHOT_NOT_FOUND",
                format!("unknown file snapshot `{snapshot_id}`"),
            )
        })?;

    let max_text_u64 = u64::try_from(max_text_bytes).unwrap_or(u64::MAX);
    let mut text: Option<String> = None;
    let mut unavailable_reason: Option<String> = None;

    match record.kind {
        FileEntryKind::Deleted => {}
        FileEntryKind::Symlink => {
            // Symlinks have no text body; the UI labels the kind directly.
        }
        FileEntryKind::File => {
            if record.oversized {
                unavailable_reason = Some("OVERSIZED_NOT_RESTORABLE".to_owned());
            } else {
                match record.hash.as_deref() {
                    None => unavailable_reason = Some("BLOB_MISSING".to_owned()),
                    Some(hash) => {
                        let path = blob_path(history_dir, hash);
                        match std::fs::symlink_metadata(&path) {
                            Ok(meta) if meta.is_file() => {
                                if meta.len() > max_text_u64 {
                                    unavailable_reason = Some("TEXT_TOO_LARGE".to_owned());
                                } else {
                                    match std::fs::read(&path) {
                                        Ok(bytes) => match decode_text(&bytes) {
                                            Some(decoded) => text = Some(decoded),
                                            None => {
                                                unavailable_reason =
                                                    Some("BINARY_CONTENT".to_owned());
                                            }
                                        },
                                        Err(_) => {
                                            unavailable_reason = Some("BLOB_MISSING".to_owned());
                                        }
                                    }
                                }
                            }
                            _ => unavailable_reason = Some("BLOB_MISSING".to_owned()),
                        }
                    }
                }
            }
        }
    }

    let mut current_text: Option<String> = None;
    let mut current_available = false;
    let mut current_missing = false;

    if let Some(folder) = folders
        .iter()
        .find(|folder| folder.id() == &record.folder_id)
        && let Ok(root) = verified_workspace_folder_root(folder)
        && let Ok(rel_path) = normalize_rel_path(&record.rel_path)
        && verify_mutation_path_sync(&root, &root, &rel_path).is_ok()
    {
        let target = root.join(&rel_path);
        match std::fs::symlink_metadata(&target) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                current_missing = true;
            }
            Ok(meta)
                if !meta.file_type().is_symlink()
                    && meta.is_file()
                    && meta.len() <= max_file_bytes
                    && meta.len() <= max_text_u64 =>
            {
                if let Ok(bytes) = std::fs::read(&target)
                    && let Some(decoded) = decode_text(&bytes)
                {
                    current_text = Some(decoded);
                    current_available = true;
                }
            }
            _ => {}
        }
    }

    let old_text: Option<String> = match record.kind {
        FileEntryKind::Deleted => Some(String::new()),
        FileEntryKind::File => text.clone(),
        FileEntryKind::Symlink => None,
    };
    let diff = match (old_text.as_deref(), current_text.as_deref()) {
        (Some(old), Some(new)) => diff_lines(old, new),
        _ => Vec::new(),
    };

    Ok(SnapshotView {
        record,
        text,
        unavailable_reason,
        current_text,
        current_available,
        current_missing,
        diff,
    })
}
