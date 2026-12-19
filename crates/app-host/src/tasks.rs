//! Persistent host-owned work. Each project has one writer and FIFO worker.
//! Only typed, restart-safe requests can be recovered from disk.
mod queue;
mod service;

pub use service::TaskService;

use mera_core::{
    command::CommandActor,
    model::{DocumentVersion, ProjectId},
    task::TaskState,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskKind {
    BoardSummary,
    OfflineShell,
    #[cfg(test)]
    Wait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskResult {
    OfflineShell,
    BoardSummary {
        version: DocumentVersion,
        items: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskFailure {
    Interrupted,
    BoardUnavailable,
    ApprovalExpired,
    CommandFailed,
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskRecord {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request: Option<([u8; 32], [u8; 32])>,
    pub project: ProjectId,
    pub actor: CommandActor,
    pub kind: TaskKind,
    pub state: TaskState,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub result: Option<TaskResult>,
    pub failure: Option<TaskFailure>,
}

#[cfg(test)]
mod tests;
