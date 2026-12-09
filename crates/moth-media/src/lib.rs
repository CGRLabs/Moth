//! Media metadata for Moth: tag read/write (ID3v2.3, MP4, Vorbis), artwork
//! storage and format detection.
//!
//! This crate is pure library code - no database, no Electron, no UI. The
//! service layer that merges file, page and manual metadata lives elsewhere.
//!
//! Every failure is recoverable: metadata must never be able to fail a
//! download. Parsers return [`MediaError`] instead of panicking on hostile
//! input, and [`write_tags`] reports a skipped [`MediaWriteResult`] while
//! leaving the original file byte-identical.

pub mod artwork;
pub mod detect;
pub mod error;
pub mod id3;
pub mod mp4;
pub mod text;
pub mod types;
pub mod vorbis;
pub mod write;

pub use artwork::{
    MAX_ARTWORK_BYTES, StoredArtwork, remove_artwork, sniff_image_mime, store_artwork,
    validate_artwork,
};
pub use detect::{
    detect_format, detect_format_from_content_type, detect_format_from_extension,
    format_is_supported, format_supports_artwork,
};
pub use error::{MediaError, MediaResult};
pub use id3::{parse_id3v1, parse_id3v2};
pub use mp4::parse_mp4;
pub use types::{
    Artwork, ArtworkMime, MediaFormat, MediaMetadataSource, MediaTags, MediaWriteResult, empty_tags,
    has_any_tag,
};
pub use vorbis::{parse_flac, parse_ogg};
pub use write::{
    SNIFF_BYTES, WriteOptions, read_tags_from_file, try_read_tags_from_file, write_tags,
};
