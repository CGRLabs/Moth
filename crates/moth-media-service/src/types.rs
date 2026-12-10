//! Public data types for the media metadata service.
//!
//! These mirror the TypeScript contract in `src/shared/media.ts`: every
//! metadata field is nullable, the view is camelCase on the wire, and a patch
//! distinguishes "leave alone" (field absent) from "clear" (JSON `null`).

use moth_db::{MediaFormat, MediaMetadataSource};
use moth_media::{ArtworkMime, MediaFormat as TagFormat, MediaTags, MediaWriteResult};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Metadata offered by the browser extension, or inferred from a URL.
///
/// Mirrors `MediaHint` in `src/shared/media.ts`. The page image is an absolute
/// HTTP(S) URL; it is fetched, validated and stored content-addressed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MediaHint {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    pub year: Option<u32>,
    pub track: Option<u32>,
    /// Absolute URL of a poster frame or cover image to fetch and store.
    pub page_image: Option<String>,
}

impl MediaHint {
    /// True when the hint carries anything worth persisting.
    pub fn has_content(&self) -> bool {
        self.title.is_some()
            || self.artist.is_some()
            || self.album.is_some()
            || self.album_artist.is_some()
            || self.genre.is_some()
            || self.year.is_some()
            || self.track.is_some()
            || self.page_image.is_some()
    }

    /// Maps the hint onto a tag set. Fields the hint does not carry stay null.
    pub fn to_tags(&self, format: TagFormat) -> MediaTags {
        let mut tags = MediaTags::empty(format);
        tags.title.clone_from(&self.title);
        tags.artist.clone_from(&self.artist);
        tags.album.clone_from(&self.album);
        tags.album_artist.clone_from(&self.album_artist);
        tags.genre.clone_from(&self.genre);
        tags.year = self.year;
        tags.track = self.track;
        tags
    }
}

/// One field of a manual edit.
///
/// The three states matter: a missing JSON field is [`Patch::Unchanged`], an
/// explicit `null` is [`Patch::Clear`], and a value is [`Patch::Set`]. Plain
/// `Option<Option<T>>` cannot express this because serde maps both a missing
/// field and `null` to `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Patch<T> {
    Unchanged,
    Clear,
    Set(T),
}

impl<T> Default for Patch<T> {
    fn default() -> Self {
        Self::Unchanged
    }
}

impl<T> Patch<T> {
    pub fn is_unchanged(&self) -> bool {
        matches!(self, Self::Unchanged)
    }

    /// Applies the patch to a nullable field.
    pub fn apply_to(&self, target: &mut Option<T>)
    where
        T: Clone,
    {
        match self {
            Self::Unchanged => {}
            Self::Clear => *target = None,
            Self::Set(value) => *target = Some(value.clone()),
        }
    }
}

impl<T: Serialize> Serialize for Patch<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            // Unchanged fields are skipped by the container; Clear is `null`.
            Self::Unchanged | Self::Clear => serializer.serialize_none(),
            Self::Set(value) => value.serialize(serializer),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Patch<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(match Option::<T>::deserialize(deserializer)? {
            Some(value) => Self::Set(value),
            None => Self::Clear,
        })
    }
}

/// A manual edit from the UI. Omitted fields are left alone; explicit nulls
/// clear. `source` is not patchable - applying an edit always makes the row
/// `manual`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MediaMetadataPatch {
    #[serde(skip_serializing_if = "Patch::is_unchanged")]
    pub title: Patch<String>,
    #[serde(skip_serializing_if = "Patch::is_unchanged")]
    pub artist: Patch<String>,
    #[serde(skip_serializing_if = "Patch::is_unchanged")]
    pub album_artist: Patch<String>,
    #[serde(skip_serializing_if = "Patch::is_unchanged")]
    pub album: Patch<String>,
    #[serde(skip_serializing_if = "Patch::is_unchanged")]
    pub track: Patch<i64>,
    #[serde(skip_serializing_if = "Patch::is_unchanged")]
    pub disc: Patch<i64>,
    #[serde(skip_serializing_if = "Patch::is_unchanged")]
    pub year: Patch<i64>,
    #[serde(skip_serializing_if = "Patch::is_unchanged")]
    pub genre: Patch<String>,
}

/// A resolved metadata record as the UI consumes it.
///
/// `artwork_url` is built from the stored file name only - never a filesystem
/// path - because the renderer has no filesystem access and the artwork
/// protocol resolves the real location server-side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaMetadataView {
    pub download_id: String,
    pub format: MediaFormat,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<i64>,
    pub disc: Option<i64>,
    pub year: Option<i64>,
    pub genre: Option<String>,
    pub artwork_url: Option<String>,
    pub artwork_mime: Option<ArtworkMime>,
    pub artwork_bytes: Option<i64>,
    pub source: MediaMetadataSource,
    /// Set once the tags have been written into the downloaded file.
    pub written_at: Option<i64>,
}

/// Serializable form of [`MediaWriteResult`] for the IPC boundary.
///
/// `moth-media` deliberately keeps the write result free of serde; the desktop
/// shell needs the `{ written, reason? }` shape the renderer expects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaWriteOutcome {
    pub written: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl From<MediaWriteResult> for MediaWriteOutcome {
    fn from(result: MediaWriteResult) -> Self {
        Self {
            written: result.written,
            reason: result.reason,
        }
    }
}

/// Per-call overrides for [`crate::MediaService::resolve_after_download_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaResolutionOptions {
    /// Allow writing resolved tags into the file (still gated by the service's
    /// `write_media_tags` option).
    pub write_tags: bool,
    /// Allow fetching the hint's page image.
    pub fetch_artwork: bool,
}

impl Default for MediaResolutionOptions {
    fn default() -> Self {
        Self {
            write_tags: true,
            fetch_artwork: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hint_maps_only_the_fields_it_carries() {
        let hint = MediaHint {
            title: Some("T".into()),
            year: Some(1999),
            ..MediaHint::default()
        };
        let tags = hint.to_tags(TagFormat::Mp3);
        assert_eq!(tags.format, TagFormat::Mp3);
        assert_eq!(tags.title.as_deref(), Some("T"));
        assert_eq!(tags.year, Some(1999));
        assert_eq!(tags.artist, None);
        assert!(hint.has_content());
        assert!(!MediaHint::default().has_content());
    }

    #[test]
    fn write_outcome_matches_the_renderer_shape() {
        let success = MediaWriteOutcome::from(MediaWriteResult::success());
        assert_eq!(
            serde_json::to_value(&success).unwrap(),
            serde_json::json!({ "written": true })
        );

        let skipped = MediaWriteOutcome::from(MediaWriteResult::skipped("Nothing to write"));
        assert_eq!(
            serde_json::to_value(&skipped).unwrap(),
            serde_json::json!({ "written": false, "reason": "Nothing to write" })
        );
    }

    #[test]
    fn patch_distinguishes_missing_null_and_value() {
        let patch: MediaMetadataPatch =
            serde_json::from_str(r#"{"title": null, "artist": "A", "year": 2001}"#).unwrap();
        assert_eq!(patch.title, Patch::Clear);
        assert_eq!(patch.artist, Patch::Set("A".to_owned()));
        assert_eq!(patch.year, Patch::Set(2001));
        assert_eq!(patch.album, Patch::Unchanged);

        let mut title = Some("old".to_owned());
        patch.title.apply_to(&mut title);
        assert_eq!(title, None);

        let json = serde_json::to_value(&patch).unwrap();
        assert_eq!(json["title"], serde_json::Value::Null);
        assert!(json.get("album").is_none(), "unchanged fields are skipped");
    }
}
