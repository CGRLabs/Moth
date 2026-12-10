//! The download engine: one task per transfer, crash recovery, and the queue.

pub mod checksum;
pub mod engine;
pub mod recovery;
pub mod task;
pub mod torrent_task;
pub mod video_task;
pub mod writer;

pub use engine::{DownloadEngine, EngineEvent};
pub use recovery::{run_recovery, verify_against_disk, RecoveryOptions, RecoveryReport, VerifyMode};
pub use task::{DownloadTask, TaskContext, TaskEvent, TaskProgress};
pub use torrent_task::{
    TorrentContext, TorrentControl, TorrentIntent, TorrentTask, ensure_torrent_engine,
};
pub use video_task::{
    MediaPageResolution, MediaRequestOptions, TaskRoute, VideoContext, VideoControl, VideoIntent,
    VideoTask, clear_video_work_directory, resolve_media_page, route_task_source,
};
