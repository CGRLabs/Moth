//! The download engine: one task per transfer, crash recovery, and the queue.

pub mod checksum;
pub mod engine;
pub mod recovery;
pub mod task;
pub mod writer;

pub use engine::{DownloadEngine, EngineEvent};
pub use recovery::{run_recovery, verify_against_disk, RecoveryOptions, RecoveryReport, VerifyMode};
pub use task::{DownloadTask, TaskContext, TaskEvent, TaskProgress};
