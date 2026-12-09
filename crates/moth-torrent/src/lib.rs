//! BitTorrent engine for Moth.
//!
//! A separate engine from the HTTP range downloader: it tracks piece state,
//! not chunk state. Magnets and `.torrent` sources are accepted, file
//! selection is per torrent, and seeding stops at completion.
//!
//! # Library choice
//!
//! This crate embeds [`librqbit`] 9.1 (the library behind the rqbit client)
//! instead of the TypeScript app's Transmission sidecar. It was chosen because
//! it is actively maintained, embeddable in-process, and verifies every piece
//! itself against the metainfo hashes; it also provides magnet resolution,
//! DHT/trackers, per-torrent file selection, per-torrent rate limits, pause and
//! resume, and a stats surface that reports wanted bytes and verified bytes -
//! the fields Moth's completion rule needs. The alternatives on crates.io were
//! either unmaintained (`cratetorrent` 0.1), not embeddable, or did not verify
//! pieces. See `DECISIONS.md` D4.
//!
//! Known limitation: librqbit resolves magnets through the v1 (`btih`) info
//! hash, so pure v2 (`btmh`-only) magnets are rejected with
//! [`TorrentError::UnsupportedMagnetV2`]; hybrid magnets work through v1.
//!
//! # Completion and seeding
//!
//! A torrent is complete only when its wanted-file size is positive and
//! `left_until_done == 0` - the same rule the Transmission integration used, so
//! partial file selections finish correctly. [`TorrentHandle::wait_for_completion`]
//! stops the torrent once complete; Moth never seeds.

pub mod engine;
pub mod error;
pub mod fetcher;
pub mod handle;
pub mod limits;
pub mod magnet;
pub mod metainfo;
pub mod paths;

pub use engine::{
    AddTorrentOptions, TORRENT_METAINFO_LIMIT, TorrentEngine, TorrentEngineConfig, TorrentSource,
};
pub use error::TorrentError;
pub use fetcher::{FetchFuture, MetainfoFetcher, MothNetFetcher};
pub use handle::{PROGRESS_POLL_INTERVAL, TorrentHandle, TorrentProgress, TorrentStatus};
pub use limits::{MIN_LIMIT_BYTES_PER_SECOND, limit_from_bytes_per_second};
pub use magnet::{MAX_MAGNET_LENGTH, MagnetInfo, parse_magnet};
pub use metainfo::{
    MAX_METAINFO_BYTES, TorrentFileEntry, TorrentMetainfo, check_metainfo_len, parse_metainfo,
    validate_file_selection,
};
pub use paths::{ensure_contained, resolve_within};
