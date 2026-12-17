//! Moth domain model, errors and pure transfer logic.
//!
//! Nothing in this crate performs I/O. That is deliberate: chunk planning,
//! rate limiting and range arithmetic are the parts that must be exhaustively
//! testable without a disk, a socket or a clock.

pub mod backoff;
pub mod bytes;
pub mod error;
pub mod if_range;
pub mod job_spec;
pub mod planner;
pub mod queue_plan;
pub mod rate_limiter;
pub mod torrent;
pub mod types;

pub use error::{EngineError, is_canceled};
pub use job_spec::{
    JOB_SPEC_VERSION, JobSpec, JobSpecEntry, MAX_PATTERN_LENGTH, MAX_SELECTION_PATTERNS,
    MAX_SPEC_JOBS, PathSelection, PathSelectionResult, SpecOptions, SpecPlan, ai_primer,
    parse_job_spec, path_matches_glob, select_paths,
};
pub use queue_plan::{
    CreateQueuePlanRequest, QueuePlan, QueuePlanEndAction, QueuePlanMode, QueuePlanStatus,
    QueuePlanStrategy,
};
pub use torrent::{
    MagnetInfo, is_imported_torrent_file_uri, is_torrent_file_url, is_torrent_source,
    parse_magnet_uri,
};
pub use types::*;
