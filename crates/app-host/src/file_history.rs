//! Per-project workspace file history, incremental scanning, single-file restore,
//! turn boundary records, whole-turn rollback, ACP write snapshots, history viewing,
//! and protected storage reclamation.

mod acp;
mod recovery;
mod restore;
mod rollback;
mod scanner;
mod service;
mod store;
mod turn;
mod types;
mod view;

pub use acp::AcpWriteOutcome;
pub use recovery::FileHistoryRecoveryHook;
pub use rollback::{
    TurnConflict, TurnRollbackAction, TurnRollbackChange, TurnRollbackOutcome, TurnRollbackPath,
    TurnRollbackPreview,
};
pub use service::FileHistoryService;
pub use turn::{
    TurnChangeKind, TurnDirRef, TurnEntryState, TurnFileChange, TurnFolderRef, TurnOutcome,
    TurnScanState, WorkspaceTurnRecord,
};
pub use types::{
    DEFAULT_MAX_FILE_BYTES, FileEntryKind, FileHistoryCleanOutcome, FileHistoryScanStatus,
    FileSnapshotRecord, RestoreOutcome, ScanOptions, ScanPhase, ScanSummary, SnapshotSource,
    SystemTrashMover, TrashMover,
};
pub use view::{
    DIFF_MAX_LINES, DiffLineKind, FileHistoryFileSummary, SnapshotView, TextDiffLine, diff_lines,
};
