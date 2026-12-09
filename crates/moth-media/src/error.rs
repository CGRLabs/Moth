//! Error type for the media crate.
//!
//! Parsers never panic on hostile input: every malformed length, truncated
//! buffer or impossible box size becomes one of these variants. Callers that
//! must not fail a download (the tag-reading path) swallow the error; callers
//! that need to know (the tag-writing path, tests) match on it.

use crate::types::MediaFormat;

/// Result alias used throughout the crate.
pub type MediaResult<T> = Result<T, MediaError>;

/// A recoverable media metadata failure.
#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("format {0:?} does not support tags")]
    UnsupportedFormat(MediaFormat),

    #[error("nothing to write")]
    NothingToWrite,

    #[error("file has no moov box")]
    NoMoovBox,

    #[error("malformed {format}: {detail}")]
    Malformed { format: &'static str, detail: String },

    #[error("truncated {format}: needed {needed} bytes but only {available} are available")]
    Truncated {
        format: &'static str,
        needed: usize,
        available: usize,
    },

    #[error("unsupported {what}: {detail}")]
    Unsupported { what: &'static str, detail: String },

    #[error("artwork is too large: {bytes} bytes (limit {limit})")]
    ArtworkTooLarge { bytes: usize, limit: usize },

    #[error("unrecognised artwork image signature")]
    UnsupportedArtwork,

    #[error("verification failed for {field}: expected {expected}, read back {actual}")]
    VerificationFailed {
        field: &'static str,
        expected: String,
        actual: String,
    },

    #[error("size overflow while writing {0}")]
    SizeOverflow(&'static str),
}

impl MediaError {
    pub(crate) fn malformed(format: &'static str, detail: impl Into<String>) -> Self {
        Self::Malformed {
            format,
            detail: detail.into(),
        }
    }

    pub(crate) fn truncated(format: &'static str, needed: usize, available: usize) -> Self {
        Self::Truncated {
            format,
            needed,
            available,
        }
    }

    pub(crate) fn unsupported(what: &'static str, detail: impl Into<String>) -> Self {
        Self::Unsupported {
            what,
            detail: detail.into(),
        }
    }
}
