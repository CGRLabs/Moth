//! Errors raised by the torrent engine.
//!
//! Every variant maps onto the application's [`ErrorCode`] vocabulary so the
//! engine can persist a stable `error_code` without parsing messages.

use moth_core::ErrorCode;

/// Failures from the native BitTorrent engine.
#[derive(Debug, thiserror::Error)]
pub enum TorrentError {
    #[error("invalid torrent source: {0}")]
    InvalidSource(String),

    #[error("magnet links with only a v2 (btmh) info hash are not supported by the native engine")]
    UnsupportedMagnetV2,

    #[error("the .torrent file is empty or exceeds the {0} byte size limit")]
    MetainfoTooLarge(usize),

    #[error("invalid .torrent metainfo: {0}")]
    InvalidMetainfo(String),

    #[error("saved torrent file selection does not match this torrent: {0}")]
    InvalidFileSelection(String),

    #[error("path escapes the managed download directory: {0}")]
    PathEscape(String),

    #[error("{0} speed limit must be at least 1 KiB/s")]
    LimitTooSmall(&'static str),

    #[error("torrent engine error: {0}")]
    Engine(String),

    #[error("torrent {0} is not managed by this engine")]
    UnknownTorrent(usize),

    #[error("could not fetch .torrent metadata: {0}")]
    Fetch(String),

    #[error("torrent metadata is not resolved yet")]
    NotResolved,

    #[error("torrent was stopped before it completed")]
    StoppedBeforeCompletion,

    #[error("torrent was stopped")]
    Stopped,

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl TorrentError {
    /// Stable application error code for this failure.
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::Fetch(_) => ErrorCode::Network,
            Self::Io(_) => ErrorCode::FileIo,
            Self::Stopped => ErrorCode::Canceled,
            Self::StoppedBeforeCompletion => ErrorCode::Paused,
            Self::InvalidSource(_)
            | Self::UnsupportedMagnetV2
            | Self::MetainfoTooLarge(_)
            | Self::InvalidMetainfo(_)
            | Self::InvalidFileSelection(_)
            | Self::PathEscape(_)
            | Self::LimitTooSmall(_) => ErrorCode::PreconditionFailed,
            Self::Engine(_) | Self::UnknownTorrent(_) | Self::NotResolved => ErrorCode::Internal,
        }
    }

    /// Whether retrying the same operation could succeed.
    pub fn retryable(&self) -> bool {
        matches!(self, Self::Fetch(_))
    }
}
