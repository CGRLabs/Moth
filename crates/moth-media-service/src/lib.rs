//! Media metadata service: resolves tags for a download, applies merge
//! precedence and persists the result through `moth-db`.
//!
//! Precedence, highest first: `manual` > `page` > `file` > `filename`. The
//! service is the single place those rules live, so the download task, the
//! extension ingest endpoint and the UI cannot drift apart.
//!
//! Metadata is an enhancement: a failure here must never be able to fail a
//! download. Every public fallible operation catches its own errors, logs them
//! and returns the best view it already has.

pub mod service;
pub mod types;

pub use service::{
    ARTWORK_FETCH_TIMEOUT, MediaService, MediaServiceOptions, resolve_within, to_view,
};
pub use types::{
    MediaHint, MediaMetadataPatch, MediaMetadataView, MediaResolutionOptions, MediaWriteOutcome,
    Patch,
};
