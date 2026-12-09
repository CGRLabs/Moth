//! Domain types for media metadata.
//!
//! These mirror `src/shared/media.ts` in the TypeScript app: every metadata
//! field is optional because real-world tag data is partial, malformed or
//! simply absent. A parser that invents a value is worse than one that reports
//! only what it could actually read.

use serde::{Deserialize, Serialize};

/// Container formats Moth can read tags from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaFormat {
    Mp3,
    Mp4,
    Matroska,
    Flac,
    Ogg,
    Wav,
    #[default]
    Unknown,
}

impl MediaFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Mp4 => "mp4",
            Self::Matroska => "matroska",
            Self::Flac => "flac",
            Self::Ogg => "ogg",
            Self::Wav => "wav",
            Self::Unknown => "unknown",
        }
    }

    /// Unknown strings degrade to [`MediaFormat::Unknown`].
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mp3" => Self::Mp3,
            "mp4" | "m4a" | "m4v" | "mov" => Self::Mp4,
            "matroska" | "mkv" | "webm" => Self::Matroska,
            "flac" => Self::Flac,
            "ogg" | "oga" | "opus" => Self::Ogg,
            "wav" => Self::Wav,
            _ => Self::Unknown,
        }
    }
}

/// Image types accepted for artwork. Determined by magic bytes, never by a
/// declared MIME header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ArtworkMime {
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/gif")]
    Gif,
    #[serde(rename = "image/webp")]
    Webp,
}

impl ArtworkMime {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Gif => "gif",
            Self::Webp => "webp",
        }
    }

    /// Accepts both full MIME values and bare extensions, case-insensitively.
    pub fn parse(raw: &str) -> Option<Self> {
        let cleaned = raw.trim().to_ascii_lowercase();
        let cleaned = cleaned.strip_prefix("image/").unwrap_or(&cleaned);
        match cleaned {
            "png" => Some(Self::Png),
            "jpeg" | "jpg" => Some(Self::Jpeg),
            "gif" => Some(Self::Gif),
            "webp" => Some(Self::Webp),
            _ => None,
        }
    }
}

/// An embedded cover image plus the type sniffed from its bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artwork {
    pub data: Vec<u8>,
    pub mime: ArtworkMime,
}

/// Metadata read from, or written to, a media file.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MediaTags {
    pub format: MediaFormat,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub year: Option<u32>,
    pub genre: Option<String>,
    pub artwork: Option<Artwork>,
}

impl MediaTags {
    /// An all-null tag set for `format`.
    pub fn empty(format: MediaFormat) -> Self {
        Self {
            format,
            ..Self::default()
        }
    }

    /// True when at least one human-meaningful field is populated.
    pub fn has_any_tag(&self) -> bool {
        self.title.is_some()
            || self.artist.is_some()
            || self.album_artist.is_some()
            || self.album.is_some()
            || self.genre.is_some()
            || self.year.is_some()
            || self.track.is_some()
            || self.disc.is_some()
            || self.artwork.is_some()
    }

    /// Fills every field that is still empty from `other`.
    pub fn fill_missing_from(&mut self, other: &Self) {
        if self.title.is_none() {
            self.title.clone_from(&other.title);
        }
        if self.artist.is_none() {
            self.artist.clone_from(&other.artist);
        }
        if self.album_artist.is_none() {
            self.album_artist.clone_from(&other.album_artist);
        }
        if self.album.is_none() {
            self.album.clone_from(&other.album);
        }
        if self.track.is_none() {
            self.track = other.track;
        }
        if self.disc.is_none() {
            self.disc = other.disc;
        }
        if self.year.is_none() {
            self.year = other.year;
        }
        if self.genre.is_none() {
            self.genre.clone_from(&other.genre);
        }
        if self.artwork.is_none() {
            self.artwork.clone_from(&other.artwork);
        }
    }
}

/// An all-null tag set, so callers never build one by hand.
pub fn empty_tags(format: MediaFormat) -> MediaTags {
    MediaTags::empty(format)
}

/// True when at least one human-meaningful field is populated.
pub fn has_any_tag(tags: &MediaTags) -> bool {
    tags.has_any_tag()
}

/// Where a metadata value came from. `manual` always wins over inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaMetadataSource {
    #[default]
    File,
    Page,
    Filename,
    Manual,
}

impl MediaMetadataSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Page => "page",
            Self::Filename => "filename",
            Self::Manual => "manual",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "page" => Self::Page,
            "filename" => Self::Filename,
            "manual" => Self::Manual,
            _ => Self::File,
        }
    }
}

/// Outcome of a tag write. `reason` is set whenever `written` is false.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaWriteResult {
    pub written: bool,
    pub reason: Option<String>,
}

impl MediaWriteResult {
    pub fn success() -> Self {
        Self {
            written: true,
            reason: None,
        }
    }

    pub fn skipped(reason: impl Into<String>) -> Self {
        Self {
            written: false,
            reason: Some(reason.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_tags_have_nothing() {
        let tags = empty_tags(MediaFormat::Mp3);
        assert_eq!(tags.format, MediaFormat::Mp3);
        assert!(!has_any_tag(&tags));
        assert!(!tags.has_any_tag());
    }

    #[test]
    fn any_populated_field_counts() {
        for tags in [
            MediaTags {
                title: Some("x".into()),
                ..MediaTags::default()
            },
            MediaTags {
                track: Some(1),
                ..MediaTags::default()
            },
            MediaTags {
                artwork: Some(Artwork {
                    data: vec![1],
                    mime: ArtworkMime::Png,
                }),
                ..MediaTags::default()
            },
        ] {
            assert!(tags.has_any_tag());
        }
    }

    #[test]
    fn formats_and_mimes_parse_leniently() {
        assert_eq!(MediaFormat::parse("OGG"), MediaFormat::Ogg);
        assert_eq!(MediaFormat::parse("m4a"), MediaFormat::Mp4);
        assert_eq!(MediaFormat::parse("nope"), MediaFormat::Unknown);
        assert_eq!(ArtworkMime::parse("image/jpeg"), Some(ArtworkMime::Jpeg));
        assert_eq!(ArtworkMime::parse("PNG"), Some(ArtworkMime::Png));
        assert_eq!(ArtworkMime::parse("bmp"), None);
        assert_eq!(ArtworkMime::Jpeg.as_str(), "image/jpeg");
    }
}
