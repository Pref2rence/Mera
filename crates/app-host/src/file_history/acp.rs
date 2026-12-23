//! ACP `fs/write_text_file` backend: authorized workspace writes with pre-write
//! snapshot capture and boundary-safe atomic replacement.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use mera_core::command::CommandActor;
use mera_core::event::Timestamp;
use mera_core::model::WorkspaceFolderId;
use mera_core::project::WorkspaceFolder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::scanner::{ensure_parent_dirs_sync, new_snapshot_id, verify_mutation_path_sync};
use super::store::{
    append_index_lines_sync, read_scan_state_sync, remove_file_sync, store_blob_sync,
    write_scan_state_sync,
};
use super::types::{
    CachedFileState, FileEntryKind, FileSnapshotRecord, IndexLine, SnapshotSource,
    file_history_caller_error, metadata_mtime, normalize_rel_path, verified_workspace_folder_root,
};
use crate::{AppHostError, AppHostResult};

/// Outcome of one ACP-mediated text file write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpWriteOutcome {
    pub folder_id: WorkspaceFolderId,
    pub rel_path: String,
    pub pre_write_snapshot: Option<FileSnapshotRecord>,
    pub created: bool,
    pub written_bytes: u64,
}

fn next_acp_nonce() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn atomic_write_text_file(target: &Path, content: &str, existing: bool) -> AppHostResult<()> {
    let parent = target.parent().ok_or_else(|| AppHostError::Io {
        path: target.to_path_buf(),
        message: "target path has no parent directory".to_owned(),
    })?;
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);
    let nonce = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = jiff::Timestamp::now().as_nanosecond();
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(".{file_name}.mera-acp-{nanos:x}-{nonce:x}.tmp"));

    let existing_perms = if existing {
        std::fs::symlink_metadata(target)
            .ok()
            .map(|meta| meta.permissions())
    } else {
        None
    };

    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = remove_file_sync(&tmp_path);
        return Err(AppHostError::Io {
            path: target.to_path_buf(),
            message: err.to_string(),
        });
    }

    if let Some(perms) = existing_perms {
        let _ = std::fs::set_permissions(&tmp_path, perms);
    }

    if let Err(err) = std::fs::rename(&tmp_path, target) {
        let _ = remove_file_sync(&tmp_path);
        return Err(AppHostError::Io {
            path: target.to_path_buf(),
            message: err.to_string(),
        });
    }
    Ok(())
}

/// Write `content` to `raw_rel_path` inside an authorized workspace folder, recording
/// the previous content as an `AcpWrite` snapshot before touching the file.
pub(crate) fn acp_write_text_file_sync(
    history_dir: &Path,
    folder: &WorkspaceFolder,
    raw_rel_path: &str,
    content: &str,
    turn_id: Option<String>,
    actor: Option<CommandActor>,
    max_file_bytes: u64,
) -> AppHostResult<(AcpWriteOutcome, u64)> {
    let rel_path = normalize_rel_path(raw_rel_path)?;
    let folder_root = verified_workspace_folder_root(folder)?;
    let canonical_root = folder_root.clone();
    verify_mutation_path_sync(&folder_root, &canonical_root, &rel_path)?;

    let target_path = folder_root.join(&rel_path);
    let mut existing = match std::fs::symlink_metadata(&target_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(file_history_caller_error(
                    "TARGET_IS_SYMLINK",
                    format!(
                        "refusing to write through symlink target `{}`",
                        target_path.display()
                    ),
                ));
            }
            if meta.is_dir() {
                return Err(file_history_caller_error(
                    "TARGET_IS_DIRECTORY",
                    format!(
                        "refusing to overwrite directory `{}` with a text file",
                        target_path.display()
                    ),
                ));
            }
            if !meta.is_file() {
                return Err(file_history_caller_error(
                    "NOT_A_FILE",
                    format!("`{}` is not a regular file", target_path.display()),
                ));
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(AppHostError::Io {
                path: target_path,
                message: err.to_string(),
            });
        }
    };

    // The existing parent prefix was verified strictly above; only now create
    // the missing directory components one by one under the verified root.
    let parent = ensure_parent_dirs_sync(&folder_root, &canonical_root, &rel_path)?;
    let expected_parent = match rel_path.rsplit_once('/') {
        Some((parent_rel, _)) => canonical_root.join(parent_rel),
        None => canonical_root.clone(),
    };
    let canonical_parent = std::fs::canonicalize(&parent).map_err(|err| AppHostError::Io {
        path: parent.clone(),
        message: err.to_string(),
    })?;
    if canonical_parent != expected_parent || canonical_parent != parent {
        return Err(file_history_caller_error(
            "TARGET_PARENT_SYMLINK",
            format!(
                "target parent `{}` is not its own canonical directory inside workspace folder root `{}`",
                parent.display(),
                canonical_root.display()
            ),
        ));
    }

    // Re-check the final component after parent creation so a symlink is never followed.
    match std::fs::symlink_metadata(&target_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(file_history_caller_error(
                    "TARGET_IS_SYMLINK",
                    format!(
                        "refusing to write through symlink target `{}`",
                        target_path.display()
                    ),
                ));
            }
            if meta.is_dir() {
                return Err(file_history_caller_error(
                    "TARGET_IS_DIRECTORY",
                    format!(
                        "refusing to overwrite directory `{}` with a text file",
                        target_path.display()
                    ),
                ));
            }
            if !meta.is_file() {
                return Err(file_history_caller_error(
                    "NOT_A_FILE",
                    format!("`{}` is not a regular file", target_path.display()),
                ));
            }
            existing = true;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(AppHostError::Io {
                path: target_path,
                message: err.to_string(),
            });
        }
    }

    let mut added_blob_bytes = 0u64;
    let pre_write_snapshot = if existing {
        let meta = std::fs::symlink_metadata(&target_path).map_err(|err| AppHostError::Io {
            path: target_path.clone(),
            message: err.to_string(),
        })?;
        let (mtime_secs, mtime_nanos) = metadata_mtime(&meta);
        let size = meta.len();
        let now_ts = Timestamp::new(jiff::Timestamp::now().to_string());
        let nonce = next_acp_nonce();
        let record = if size > max_file_bytes {
            FileSnapshotRecord {
                id: new_snapshot_id(nonce),
                folder_id: folder.id().clone(),
                rel_path: rel_path.clone(),
                kind: FileEntryKind::File,
                hash: None,
                size,
                mtime_secs,
                mtime_nanos,
                recorded_at: now_ts,
                source: SnapshotSource::AcpWrite,
                turn_id: turn_id.clone(),
                actor: actor.clone(),
                oversized: true,
                symlink_target: None,
                pinned: false,
                note: None,
            }
        } else {
            let (hash, actual_size, added_bytes) = store_blob_sync(history_dir, &target_path)?;
            added_blob_bytes = added_blob_bytes.saturating_add(added_bytes);
            FileSnapshotRecord {
                id: new_snapshot_id(nonce),
                folder_id: folder.id().clone(),
                rel_path: rel_path.clone(),
                kind: FileEntryKind::File,
                hash: Some(hash),
                size: actual_size,
                mtime_secs,
                mtime_nanos,
                recorded_at: now_ts,
                source: SnapshotSource::AcpWrite,
                turn_id: turn_id.clone(),
                actor: actor.clone(),
                oversized: false,
                symlink_target: None,
                pinned: false,
                note: None,
            }
        };
        append_index_lines_sync(
            history_dir,
            &[IndexLine::Snapshot(Box::new(record.clone()))],
        )?;
        Some(record)
    } else {
        None
    };

    atomic_write_text_file(&target_path, content, existing)?;

    let written_bytes = content.len() as u64;
    let new_meta = std::fs::symlink_metadata(&target_path).map_err(|err| AppHostError::Io {
        path: target_path.clone(),
        message: err.to_string(),
    })?;
    let (mtime_secs, mtime_nanos) = metadata_mtime(&new_meta);
    let oversized = written_bytes > max_file_bytes;
    let hash = if oversized {
        None
    } else {
        Some(format!("{:x}", Sha256::digest(content.as_bytes())))
    };

    let folder_key = folder.id().as_str().to_owned();
    let mut scan_state = read_scan_state_sync(history_dir);
    scan_state
        .entries
        .entry(folder_key.clone())
        .or_default()
        .insert(
            rel_path.clone(),
            CachedFileState {
                kind: FileEntryKind::File,
                size: written_bytes,
                mtime_secs,
                mtime_nanos,
                hash,
                oversized,
                symlink_target: None,
            },
        );
    let segments: Vec<&str> = rel_path.split('/').collect();
    for end in 1..segments.len() {
        let prefix = segments[..end].join("/");
        scan_state
            .dirs
            .entry(folder_key.clone())
            .or_default()
            .insert(prefix);
    }
    write_scan_state_sync(history_dir, &scan_state)?;

    Ok((
        AcpWriteOutcome {
            folder_id: folder.id().clone(),
            rel_path,
            pre_write_snapshot,
            created: !existing,
            written_bytes,
        },
        added_blob_bytes,
    ))
}
