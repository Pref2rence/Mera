//! Deterministic artifact-job fixture used to verify cancellation and recovery.
use super::{TaskFailure, TaskResult};
use std::{
    fs,
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) const ARTIFACT_DIR: &str = "artifacts";
pub(super) const STEPS: u32 = 8;
pub(super) const MAX_BYTES: usize = 1024;
const STEP_DELAY: Duration = Duration::from_millis(15);

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(super) fn reference(id: &str) -> Option<String> {
    valid_id(id).then(|| format!("{ARTIFACT_DIR}/fixture-{id}.artifact"))
}

pub(super) fn artifact_dir(root: &Path) -> PathBuf {
    root.join(ARTIFACT_DIR)
}

pub(super) fn partial_path(root: &Path, id: &str) -> Option<PathBuf> {
    valid_id(id).then(|| artifact_dir(root).join(format!(".fixture-{id}.partial")))
}

fn final_path(root: &Path, id: &str) -> Option<PathBuf> {
    valid_id(id).then(|| artifact_dir(root).join(format!("fixture-{id}.artifact")))
}

fn content(id: &str, progress: u32) -> String {
    format!("task={id}\nprogress={progress}/{STEPS}\n")
}

struct PartialGuard {
    path: PathBuf,
    committed: bool,
}

impl Drop for PartialGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Runs one bounded fixture artifact job. Progress is rewritten into one
/// partial file and the final artifact appears only after the last step.
/// Dropping the future removes the partial file, so cancellation and shutdown
/// never leave a phantom artifact behind.
pub(super) async fn execute(root: &Path, id: &str) -> Result<TaskResult, TaskFailure> {
    let reference = reference(id).ok_or(TaskFailure::ArtifactUnavailable)?;
    let partial = partial_path(root, id).ok_or(TaskFailure::ArtifactUnavailable)?;
    let final_path = final_path(root, id).ok_or(TaskFailure::ArtifactUnavailable)?;
    let dir = artifact_dir(root);
    if dir.is_symlink() || (dir.exists() && !dir.is_dir()) {
        return Err(TaskFailure::ArtifactUnavailable);
    }
    fs::create_dir_all(&dir).map_err(|_| TaskFailure::ArtifactUnavailable)?;
    if final_path.exists() || final_path.is_symlink() {
        return Err(TaskFailure::ArtifactUnavailable);
    }
    // Exclusive creation keeps one execution owner per job.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(|_| TaskFailure::ArtifactUnavailable)?;
    let mut guard = PartialGuard {
        path: partial.clone(),
        committed: false,
    };
    for step in 1..=STEPS {
        let body = content(id, step);
        if body.len() > MAX_BYTES {
            return Err(TaskFailure::ArtifactUnavailable);
        }
        file.set_len(0)
            .and_then(|_| file.seek(SeekFrom::Start(0)))
            .and_then(|_| file.write_all(body.as_bytes()))
            .and_then(|_| file.sync_data())
            .map_err(|_| TaskFailure::ArtifactUnavailable)?;
        tokio::time::sleep(STEP_DELAY).await;
    }
    drop(file);
    if fs::metadata(&partial)
        .map(|meta| meta.len())
        .unwrap_or(u64::MAX)
        > MAX_BYTES as u64
    {
        return Err(TaskFailure::ArtifactUnavailable);
    }
    fs::rename(&partial, &final_path).map_err(|_| TaskFailure::ArtifactUnavailable)?;
    guard.committed = true;
    Ok(TaskResult::Artifact {
        progress: STEPS,
        reference,
    })
}

/// Removes a stale partial left by a crashed run during queue recovery.
pub(super) fn discard_partial(root: &Path, id: &str) {
    if let Some(path) = partial_path(root, id)
        && !path.is_symlink()
        && path.is_file()
    {
        let _ = fs::remove_file(path);
    }
}
