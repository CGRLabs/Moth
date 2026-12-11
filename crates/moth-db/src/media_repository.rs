//! Media metadata persistence.
//!
//! Owns the `media_metadata` table, mirroring the TypeScript app's
//! `mediaRepository.ts`. Row mapping follows the same defensive style as the
//! other repositories: every column is coerced with an explicit fallback and
//! enum-like strings are validated, because a database written by a different
//! version must not be able to produce a half-populated record.

use rusqlite::Row;
use rusqlite::types::Value;

use crate::driver::{Database, DbResult};
use crate::repositories::{
    col_i64, col_opt_i64, col_opt_text, col_text, column_list, placeholders, upsert_clause,
    value_i64, value_owned_opt_text, value_text,
};

const MEDIA_COLUMN_LIST: &[&str] = &[
    "download_id",
    "format",
    "title",
    "artist",
    "album_artist",
    "album",
    "track",
    "disc",
    "year",
    "genre",
    "artwork_path",
    "artwork_mime",
    "artwork_bytes",
    "source",
    "written_at",
    "created_at",
    "updated_at",
];

/// `created_at` is set once on insert, like the TypeScript upsert.
const MEDIA_UPSERT_SKIP: &[&str] = &["download_id", "created_at"];

/// Container formats Moth can read tags from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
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
    pub fn as_str(self) -> &'static str {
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
        match raw {
            "mp3" => Self::Mp3,
            "mp4" => Self::Mp4,
            "matroska" => Self::Matroska,
            "flac" => Self::Flac,
            "ogg" => Self::Ogg,
            "wav" => Self::Wav,
            _ => Self::Unknown,
        }
    }
}

/// Where a metadata value came from. `manual` always wins over inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaMetadataSource {
    #[default]
    File,
    Page,
    Filename,
    Manual,
}

impl MediaMetadataSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Page => "page",
            Self::Filename => "filename",
            Self::Manual => "manual",
        }
    }

    /// Unknown strings degrade to [`MediaMetadataSource::File`].
    pub fn parse(raw: &str) -> Self {
        match raw {
            "page" => Self::Page,
            "filename" => Self::Filename,
            "manual" => Self::Manual,
            _ => Self::File,
        }
    }
}

/// A `media_metadata` row as stored.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaMetadata {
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
    pub artwork_path: Option<String>,
    pub artwork_mime: Option<String>,
    pub artwork_bytes: Option<i64>,
    pub source: MediaMetadataSource,
    pub written_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

fn row_to_metadata(row: &Row<'_>) -> MediaMetadata {
    MediaMetadata {
        download_id: col_text(row, "download_id", ""),
        format: MediaFormat::parse(&col_text(row, "format", "unknown")),
        title: col_opt_text(row, "title"),
        artist: col_opt_text(row, "artist"),
        album_artist: col_opt_text(row, "album_artist"),
        album: col_opt_text(row, "album"),
        track: col_opt_i64(row, "track"),
        disc: col_opt_i64(row, "disc"),
        year: col_opt_i64(row, "year"),
        genre: col_opt_text(row, "genre"),
        artwork_path: col_opt_text(row, "artwork_path"),
        artwork_mime: col_opt_text(row, "artwork_mime"),
        artwork_bytes: col_opt_i64(row, "artwork_bytes"),
        source: MediaMetadataSource::parse(&col_text(row, "source", "file")),
        written_at: col_opt_i64(row, "written_at"),
        created_at: col_i64(row, "created_at", 0),
        updated_at: col_i64(row, "updated_at", 0),
    }
}

fn metadata_params(metadata: &MediaMetadata) -> Vec<Value> {
    // Order must match MEDIA_COLUMN_LIST.
    vec![
        value_text(&metadata.download_id),
        value_text(metadata.format.as_str()),
        value_owned_opt_text(&metadata.title),
        value_owned_opt_text(&metadata.artist),
        value_owned_opt_text(&metadata.album_artist),
        value_owned_opt_text(&metadata.album),
        metadata.track.map_or(Value::Null, value_i64),
        metadata.disc.map_or(Value::Null, value_i64),
        metadata.year.map_or(Value::Null, value_i64),
        value_owned_opt_text(&metadata.genre),
        value_owned_opt_text(&metadata.artwork_path),
        value_owned_opt_text(&metadata.artwork_mime),
        metadata.artwork_bytes.map_or(Value::Null, value_i64),
        value_text(metadata.source.as_str()),
        metadata.written_at.map_or(Value::Null, value_i64),
        value_i64(metadata.created_at),
        value_i64(metadata.updated_at),
    ]
}

pub struct MediaRepository<'a> {
    db: &'a Database,
}

impl<'a> MediaRepository<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    pub fn get(&self, download_id: &str) -> DbResult<Option<MediaMetadata>> {
        self.db.query_one(
            &format!(
                "SELECT {} FROM media_metadata WHERE download_id = ?",
                column_list(MEDIA_COLUMN_LIST)
            ),
            [download_id],
            row_to_metadata,
        )
    }

    /// Inserts or replaces the metadata for a download.
    ///
    /// Null fields are written as NULL rather than ignored, so clearing a
    /// value (the user removing a wrong title) actually clears it.
    pub fn upsert(&self, metadata: &MediaMetadata) -> DbResult<()> {
        self.db.execute(
            &format!(
                "INSERT INTO media_metadata ({columns}) VALUES ({placeholders})
                 ON CONFLICT(download_id) DO UPDATE SET {updates}",
                columns = column_list(MEDIA_COLUMN_LIST),
                placeholders = placeholders(MEDIA_COLUMN_LIST),
                updates = upsert_clause(MEDIA_COLUMN_LIST, MEDIA_UPSERT_SKIP),
            ),
            rusqlite::params_from_iter(metadata_params(metadata)),
        )?;
        Ok(())
    }

    /// Records that tags were written into the file.
    pub fn mark_written(&self, download_id: &str, at: i64) -> DbResult<()> {
        self.db.execute(
            "UPDATE media_metadata SET written_at = ?, updated_at = ? WHERE download_id = ?",
            rusqlite::params![at, at, download_id],
        )?;
        Ok(())
    }

    pub fn remove(&self, download_id: &str) -> DbResult<()> {
        self.db.execute(
            "DELETE FROM media_metadata WHERE download_id = ?",
            [download_id],
        )?;
        Ok(())
    }

    /// Every record, for a bulk view.
    pub fn list(&self) -> DbResult<Vec<MediaMetadata>> {
        self.db.query_all(
            &format!(
                "SELECT {} FROM media_metadata ORDER BY created_at ASC, download_id ASC",
                column_list(MEDIA_COLUMN_LIST)
            ),
            [],
            row_to_metadata,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::test_support::TempDir;
    use crate::repositories::DownloadRepository;
    use crate::schema::migrate;
    use moth_core::{ChecksumAlgorithm, ChecksumSpec, Download, DownloadCategory, DownloadStatus};
    use std::collections::BTreeMap;

    fn test_db(tag: &str) -> (TempDir, Database) {
        let dir = TempDir::new(tag);
        let db = Database::open(dir.db_path()).expect("open test database");
        migrate(&db).expect("migrate test database");
        (dir, db)
    }

    fn sample_download(id: &str) -> Download {
        Download {
            id: id.to_owned(),
            url: "https://example.test/file.mp3".to_owned(),
            final_url: None,
            filename: "file.mp3".to_owned(),
            temp_path: "C:/downloads/file.mp3.mothpart".to_owned(),
            final_path: None,
            file_size: 10,
            accept_ranges: false,
            etag: None,
            last_modified: None,
            content_type: None,
            category: DownloadCategory::Audio,
            status: DownloadStatus::Completed,
            downloaded_bytes: 10,
            expected_checksum: Some(ChecksumSpec {
                algorithm: ChecksumAlgorithm::Md5,
                value: "abc".to_owned(),
            }),
            computed_checksum: None,
            priority: 0,
            retry_count: 0,
            max_retries: 5,
            error_code: None,
            error_message: None,
            speed_limit: None,
            upload_speed_limit: None,
            torrent_files: None,
            quota_bytes: None,
            scheduled_start_at: None,
            connections: None,
            headers: BTreeMap::new(),
            media_format: None,
            video_quality: None,
            audio_format: None,
            subtitle_languages: Vec::new(),
            destination: None,
            created_at: 1,
            updated_at: 1,
            started_at: None,
            completed_at: None,
        }
    }

    fn sample_metadata(download_id: &str) -> MediaMetadata {
        MediaMetadata {
            download_id: download_id.to_owned(),
            format: MediaFormat::Mp3,
            title: Some("Title".to_owned()),
            artist: Some("Artist".to_owned()),
            album_artist: None,
            album: Some("Album".to_owned()),
            track: Some(3),
            disc: Some(1),
            year: Some(2020),
            genre: Some("Electronic".to_owned()),
            artwork_path: Some("artwork/abc.png".to_owned()),
            artwork_mime: Some("image/png".to_owned()),
            artwork_bytes: Some(1234),
            source: MediaMetadataSource::Manual,
            written_at: None,
            created_at: 100,
            updated_at: 100,
        }
    }

    #[test]
    fn media_metadata_round_trip() {
        let (_dir, db) = test_db("media-round-trip");
        DownloadRepository::new(&db)
            .insert(&sample_download("dl"))
            .unwrap();
        let repo = MediaRepository::new(&db);
        let metadata = sample_metadata("dl");

        repo.upsert(&metadata).unwrap();
        assert_eq!(repo.get("dl").unwrap(), Some(metadata.clone()));
        assert_eq!(repo.list().unwrap(), vec![metadata.clone()]);

        let mut cleared = metadata;
        cleared.title = None;
        cleared.updated_at = 200;
        repo.upsert(&cleared).unwrap();
        let stored = repo.get("dl").unwrap().unwrap();
        assert_eq!(stored.title, None);
        assert_eq!(stored.created_at, 100, "created_at is preserved on upsert");

        repo.mark_written("dl", 300).unwrap();
        let stored = repo.get("dl").unwrap().unwrap();
        assert_eq!(stored.written_at, Some(300));
        assert_eq!(stored.updated_at, 300);

        repo.remove("dl").unwrap();
        assert_eq!(repo.get("dl").unwrap(), None);
    }

    #[test]
    fn media_metadata_cascades_with_its_download() {
        let (_dir, db) = test_db("media-cascade");
        let downloads = DownloadRepository::new(&db);
        downloads.insert(&sample_download("dl")).unwrap();
        MediaRepository::new(&db)
            .upsert(&sample_metadata("dl"))
            .unwrap();

        downloads.remove("dl").unwrap();
        assert_eq!(MediaRepository::new(&db).get("dl").unwrap(), None);
    }

    #[test]
    fn corrupt_media_row_falls_back_instead_of_panicking() {
        let (_dir, db) = test_db("media-corrupt");
        DownloadRepository::new(&db)
            .insert(&sample_download("dl"))
            .unwrap();
        let repo = MediaRepository::new(&db);
        repo.upsert(&sample_metadata("dl")).unwrap();

        db.execute_batch(
            "UPDATE media_metadata SET format = 'bogus', source = 'bogus',
                    track = 'nope', artwork_bytes = x'00', year = NULL
             WHERE download_id = 'dl'",
        )
        .unwrap();

        let stored = repo.get("dl").unwrap().unwrap();
        assert_eq!(stored.format, MediaFormat::Unknown);
        assert_eq!(stored.source, MediaMetadataSource::File);
        assert_eq!(stored.track, None);
        assert_eq!(stored.artwork_bytes, None);
        assert_eq!(stored.year, None);
    }

    #[test]
    fn unknown_enum_strings_parse_to_defaults() {
        assert_eq!(MediaFormat::parse("ogg"), MediaFormat::Ogg);
        assert_eq!(MediaFormat::parse("nope"), MediaFormat::Unknown);
        assert_eq!(MediaMetadataSource::parse("page"), MediaMetadataSource::Page);
        assert_eq!(MediaMetadataSource::parse("nope"), MediaMetadataSource::File);
        assert_eq!(MediaMetadataSource::Manual.as_str(), "manual");
    }
}
