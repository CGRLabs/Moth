//! SQLite persistence. Every SQL statement in the app lives under this crate.

pub mod driver;
pub mod media_repository;
pub mod repositories;
pub mod schema;

pub use driver::{Database, DatabaseOptions, DbError, DbResult, SyncMode};
pub use media_repository::{
    MediaFormat, MediaMetadata, MediaMetadataSource, MediaRepository,
};
pub use repositories::{
    ChunkProgressUpdate, ChunkRepository, ChunkStats, DownloadPatch, DownloadRepository,
    QueuePlan, QueuePlanEndAction, QueuePlanMode, QueuePlanRepository, QueuePlanStatus,
    QueuePlanStrategy, SettingsRepository,
};
