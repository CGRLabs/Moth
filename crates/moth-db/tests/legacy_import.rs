//! End-to-end tests for the legacy TypeScript database importer.
//!
//! Each test builds a real SQLite file from a trimmed copy of the TypeScript
//! DDL (`src/main/db/schema.ts`), then imports it into a fresh Rust database.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use moth_core::{ChunkStatus, DownloadStatus};
use moth_db::import::import_legacy_database;
use moth_db::media_repository::{MediaFormat, MediaMetadataSource, MediaRepository};
use moth_db::repositories::{
    ChunkRepository, DownloadRepository, QueuePlanRepository, SettingsRepository,
};
use moth_db::schema::migrate;
use moth_db::{Database, DbError, QueuePlanMode, QueuePlanStrategy};
use rusqlite::Connection;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique temporary directory removed on drop.
struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "moth-db-import-{tag}-{}-{nanos}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A migrated, empty Rust database.
fn target_db(tag: &str) -> (TestDir, Database) {
    let dir = TestDir::new(tag);
    let db = Database::open(dir.path().join("target.db")).expect("open target");
    migrate(&db).expect("migrate target");
    (dir, db)
}

/// Writes a legacy SQLite file and closes it cleanly (no leftover WAL).
fn legacy_db(dir: &TestDir, name: &str, ddl: &str, seed: &str) -> PathBuf {
    let path = dir.path().join(name);
    let connection = Connection::open(&path).expect("open legacy");
    connection.execute_batch(ddl).expect("legacy DDL");
    connection.execute_batch(seed).expect("legacy seed");
    drop(connection);
    path
}

// --- trimmed legacy DDL -----------------------------------------------------

const LEGACY_V1_DDL: &str = r#"
CREATE TABLE schema_migrations (
  version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at INTEGER NOT NULL
);
CREATE TABLE downloads (
  id                  TEXT PRIMARY KEY,
  url                 TEXT NOT NULL,
  final_url           TEXT,
  filename            TEXT NOT NULL,
  temp_path           TEXT NOT NULL,
  final_path          TEXT,
  file_size           INTEGER NOT NULL DEFAULT 0,
  accept_ranges       INTEGER NOT NULL DEFAULT 0,
  etag                TEXT,
  last_modified       TEXT,
  content_type        TEXT,
  category            TEXT NOT NULL DEFAULT 'other',
  status              TEXT NOT NULL,
  downloaded_bytes    INTEGER NOT NULL DEFAULT 0,
  expected_algorithm  TEXT,
  expected_checksum   TEXT,
  computed_checksum   TEXT,
  priority            INTEGER NOT NULL DEFAULT 0,
  retry_count         INTEGER NOT NULL DEFAULT 0,
  max_retries         INTEGER NOT NULL DEFAULT 5,
  error_code          TEXT,
  error_message       TEXT,
  speed_limit         INTEGER,
  scheduled_start_at  INTEGER,
  connections         INTEGER,
  headers             TEXT NOT NULL DEFAULT '{}',
  created_at          INTEGER NOT NULL,
  updated_at          INTEGER NOT NULL,
  started_at          INTEGER,
  completed_at        INTEGER
);
CREATE TABLE chunks (
  id            TEXT PRIMARY KEY,
  download_id   TEXT NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
  idx           INTEGER NOT NULL,
  start_byte    INTEGER NOT NULL,
  end_byte      INTEGER NOT NULL,
  size          INTEGER NOT NULL,
  status        TEXT NOT NULL,
  bytes_written INTEGER NOT NULL DEFAULT 0,
  attempts      INTEGER NOT NULL DEFAULT 0,
  last_error    TEXT,
  checksum      TEXT,
  updated_at    INTEGER NOT NULL,
  UNIQUE (download_id, idx)
);
CREATE TABLE settings (
  key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL
);
"#;

const LEGACY_V1_SEED: &str = r#"
INSERT INTO schema_migrations VALUES (1, 'initial_schema', 0);
INSERT INTO downloads
  (id, url, filename, temp_path, status, downloaded_bytes, created_at, updated_at)
VALUES
  ('old-1', 'https://old.test/f.bin', 'f.bin', 'C:/tmp/f.bin.mothpart', 'paused', 10, 1, 2);
INSERT INTO chunks
  (id, download_id, idx, start_byte, end_byte, size, status, bytes_written, checksum, updated_at)
VALUES
  ('old-1-0', 'old-1', 0, 0, 99, 100, 'complete', 100, 'digest-old', 2);
INSERT INTO settings VALUES ('theme', '"dark"', 2);
"#;

const LEGACY_V12_DDL: &str = r#"
CREATE TABLE schema_migrations (
  version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at INTEGER NOT NULL
);
CREATE TABLE downloads (
  id                  TEXT PRIMARY KEY,
  url                 TEXT NOT NULL,
  final_url           TEXT,
  filename            TEXT NOT NULL,
  temp_path           TEXT NOT NULL,
  final_path          TEXT,
  file_size           INTEGER NOT NULL DEFAULT 0,
  accept_ranges       INTEGER NOT NULL DEFAULT 0,
  etag                TEXT,
  last_modified       TEXT,
  content_type        TEXT,
  category            TEXT NOT NULL DEFAULT 'other',
  status              TEXT NOT NULL,
  downloaded_bytes    INTEGER NOT NULL DEFAULT 0,
  expected_algorithm  TEXT,
  expected_checksum   TEXT,
  computed_checksum   TEXT,
  priority            INTEGER NOT NULL DEFAULT 0,
  retry_count         INTEGER NOT NULL DEFAULT 0,
  max_retries         INTEGER NOT NULL DEFAULT 5,
  error_code          TEXT,
  error_message       TEXT,
  speed_limit         INTEGER,
  scheduled_start_at  INTEGER,
  connections         INTEGER,
  headers             TEXT NOT NULL DEFAULT '{}',
  created_at          INTEGER NOT NULL,
  updated_at          INTEGER NOT NULL,
  started_at          INTEGER,
  completed_at        INTEGER,
  quota_bytes         INTEGER
);
CREATE TABLE chunks (
  id            TEXT PRIMARY KEY,
  download_id   TEXT NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
  idx           INTEGER NOT NULL,
  start_byte    INTEGER NOT NULL,
  end_byte      INTEGER NOT NULL,
  size          INTEGER NOT NULL,
  status        TEXT NOT NULL,
  bytes_written INTEGER NOT NULL DEFAULT 0,
  attempts      INTEGER NOT NULL DEFAULT 0,
  last_error    TEXT,
  checksum      TEXT,
  updated_at    INTEGER NOT NULL,
  UNIQUE (download_id, idx)
);
CREATE TABLE settings (
  key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL
);
CREATE TABLE media_metadata (
  download_id   TEXT PRIMARY KEY REFERENCES downloads(id) ON DELETE CASCADE,
  format        TEXT NOT NULL DEFAULT 'unknown',
  title         TEXT, artist TEXT, album_artist TEXT, album TEXT,
  track         INTEGER, disc INTEGER, year INTEGER, genre TEXT,
  artwork_path  TEXT, artwork_mime TEXT, artwork_bytes INTEGER,
  source        TEXT NOT NULL DEFAULT 'file',
  written_at    INTEGER,
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL
);
CREATE TABLE queue_plans (
  id                TEXT PRIMARY KEY,
  name              TEXT NOT NULL,
  download_ids      TEXT NOT NULL,
  starts_at         INTEGER NOT NULL,
  duration_minutes  INTEGER NOT NULL,
  strategy          TEXT NOT NULL,
  end_action        TEXT NOT NULL,
  status            TEXT NOT NULL,
  created_at        INTEGER NOT NULL,
  ended_at          INTEGER
);
"#;

const LEGACY_V12_SEED: &str = r#"
INSERT INTO schema_migrations VALUES (12, 'torrent_selection_and_upload_limit', 0);
INSERT INTO downloads
  (id, url, filename, temp_path, status, created_at, updated_at, quota_bytes)
VALUES
  ('dl-12', 'https://example.test/old.bin', 'old.bin', 'C:/tmp/old.bin.mothpart', 'queued', 1, 2, 123456);
INSERT INTO queue_plans
  (id, name, download_ids, starts_at, duration_minutes, strategy, end_action, status, created_at, ended_at)
VALUES
  ('plan-12', 'Old plan', '[]', 10, 20, 'queue-order', 'continue', 'completed', 5, 30);
"#;

const LEGACY_V14_DDL: &str = r#"
CREATE TABLE schema_migrations (
  version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at INTEGER NOT NULL
);
CREATE TABLE downloads (
  id                  TEXT PRIMARY KEY,
  url                 TEXT NOT NULL,
  final_url           TEXT,
  filename            TEXT NOT NULL,
  temp_path           TEXT NOT NULL,
  final_path          TEXT,
  file_size           INTEGER NOT NULL DEFAULT 0,
  accept_ranges       INTEGER NOT NULL DEFAULT 0,
  etag                TEXT,
  last_modified       TEXT,
  content_type        TEXT,
  category            TEXT NOT NULL DEFAULT 'other',
  status              TEXT NOT NULL,
  downloaded_bytes    INTEGER NOT NULL DEFAULT 0,
  expected_algorithm  TEXT,
  expected_checksum   TEXT,
  computed_checksum   TEXT,
  priority            INTEGER NOT NULL DEFAULT 0,
  retry_count         INTEGER NOT NULL DEFAULT 0,
  max_retries         INTEGER NOT NULL DEFAULT 5,
  error_code          TEXT,
  error_message       TEXT,
  speed_limit         INTEGER,
  scheduled_start_at  INTEGER,
  connections         INTEGER,
  headers             TEXT NOT NULL DEFAULT '{}',
  created_at          INTEGER NOT NULL,
  updated_at          INTEGER NOT NULL,
  started_at          INTEGER,
  completed_at        INTEGER,
  quota_bytes         INTEGER,
  upload_speed_limit  INTEGER,
  torrent_files       TEXT
);
CREATE TABLE chunks (
  id            TEXT PRIMARY KEY,
  download_id   TEXT NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
  idx           INTEGER NOT NULL,
  start_byte    INTEGER NOT NULL,
  end_byte      INTEGER NOT NULL,
  size          INTEGER NOT NULL,
  status        TEXT NOT NULL,
  bytes_written INTEGER NOT NULL DEFAULT 0,
  attempts      INTEGER NOT NULL DEFAULT 0,
  last_error    TEXT,
  checksum      TEXT,
  updated_at    INTEGER NOT NULL,
  UNIQUE (download_id, idx)
);
CREATE TABLE settings (
  key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL
);
CREATE TABLE media_metadata (
  download_id   TEXT PRIMARY KEY REFERENCES downloads(id) ON DELETE CASCADE,
  format        TEXT NOT NULL DEFAULT 'unknown',
  title         TEXT, artist TEXT, album_artist TEXT, album TEXT,
  track         INTEGER, disc INTEGER, year INTEGER, genre TEXT,
  artwork_path  TEXT, artwork_mime TEXT, artwork_bytes INTEGER,
  source        TEXT NOT NULL DEFAULT 'file',
  written_at    INTEGER,
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL
);
CREATE TABLE queue_plans (
  id                TEXT PRIMARY KEY,
  name              TEXT NOT NULL,
  download_ids      TEXT NOT NULL,
  starts_at         INTEGER NOT NULL,
  duration_minutes  INTEGER NOT NULL,
  strategy          TEXT NOT NULL,
  end_action        TEXT NOT NULL,
  status            TEXT NOT NULL,
  created_at        INTEGER NOT NULL,
  ended_at          INTEGER,
  mode              TEXT NOT NULL DEFAULT 'window'
);
"#;

const LEGACY_V14_SEED: &str = r#"
INSERT INTO schema_migrations VALUES (14, 'huggingface_saved_repos', 0);

-- In-flight download with a chunk map and a partial chunk.
INSERT INTO downloads (
  id, url, final_url, filename, temp_path, final_path, file_size, accept_ranges,
  etag, last_modified, content_type, category, status, downloaded_bytes,
  expected_algorithm, expected_checksum, computed_checksum, priority, retry_count,
  max_retries, error_code, error_message, speed_limit, scheduled_start_at,
  connections, headers, created_at, updated_at, started_at, completed_at,
  quota_bytes, upload_speed_limit, torrent_files
) VALUES (
  'dl-partial', 'https://example.test/big.bin', 'https://cdn.example.test/big.bin',
  'big.bin', 'C:/tmp/big.bin.mothpart', NULL, 1000, 1,
  '"etag-1"', 'Wed, 21 Oct 2015 07:28:00 GMT', 'application/octet-stream',
  'archive', 'downloading', 350, 'sha256', 'abc123', NULL, 1, 0, 5, NULL, NULL,
  1024, NULL, 4, '{"User-Agent":"Moth"}', 100, 200, 150, NULL,
  500000, 2048, '[0,2]'
);

-- Completed download.
INSERT INTO downloads (
  id, url, filename, temp_path, final_path, file_size, accept_ranges, category,
  status, downloaded_bytes, priority, headers, created_at, updated_at,
  started_at, completed_at
) VALUES (
  'dl-done', 'https://example.test/song.mp3', 'song.mp3',
  'C:/tmp/song.mp3.mothpart', 'C:/downloads/song.mp3', 1000, 0, 'audio',
  'completed', 1000, 0, '{}', 110, 220, 120, 220
);

-- Corrupt enum-like values and a half-populated checksum.
INSERT INTO downloads (
  id, url, filename, temp_path, status, category, created_at, updated_at,
  expected_algorithm, expected_checksum, error_code
) VALUES (
  'dl-corrupt', 'https://example.test/x', 'x.bin', 'C:/tmp/x.mothpart',
  'bogus-status', 'bogus-category', 300, 300, 'rot13', 'deadbeef', 'WAT'
);

-- Same id as a row already present in the target: must not be overwritten.
INSERT INTO downloads (
  id, url, filename, temp_path, status, created_at, updated_at
) VALUES (
  'dl-existing', 'https://legacy.test/duplicate', 'dup.bin',
  'C:/tmp/dup.mothpart', 'failed', 400, 400
);

INSERT INTO chunks
  (id, download_id, idx, start_byte, end_byte, size, status, bytes_written, attempts, last_error, checksum, updated_at)
VALUES
  ('chunk-0', 'dl-partial', 0, 0, 299, 300, 'complete', 300, 0, NULL, 'sha256:c0', 200),
  ('chunk-1', 'dl-partial', 1, 300, 599, 300, 'active', 50, 1, NULL, NULL, 200);

INSERT INTO settings (key, value, updated_at) VALUES
  ('preferences', '{"theme":"dark"}', 123),
  ('target-directory', '"C:/downloads"', 124);

INSERT INTO media_metadata
  (download_id, format, title, artist, album, track, disc, year, genre, source, written_at, created_at, updated_at)
VALUES
  ('dl-done', 'mp3', 'Song', 'Artist', 'Album', 3, 1, 2020, 'Rock', 'manual', 300, 100, 200);

INSERT INTO queue_plans
  (id, name, download_ids, starts_at, duration_minutes, strategy, end_action, status, created_at, ended_at, mode)
VALUES
  ('plan-1', 'Night run', '["dl-partial","dl-done"]', 1000, 60, 'smallest-first', 'pause', 'scheduled', 900, NULL, 'focus');
"#;

fn raw_text(db: &Database, sql: &str, id: &str) -> String {
    db.query_one(sql, [id], |row| row.get::<_, String>(0).unwrap_or_default())
        .unwrap()
        .unwrap_or_default()
}

#[test]
fn imports_a_v14_legacy_database_and_preserves_progress() {
    let dir = TestDir::new("v14");
    let legacy_path = legacy_db(&dir, "legacy.db", LEGACY_V14_DDL, LEGACY_V14_SEED);
    let (_target_dir, db) = target_db("v14-target");

    // A row that already exists in the target, with the same id as a legacy row.
    db.execute(
        "INSERT INTO downloads (id, url, filename, temp_path, status, created_at, updated_at)
         VALUES ('dl-existing', 'https://target.test/original', 'existing.bin',
                 'C:/tmp/existing', 'completed', 1, 1)",
        [],
    )
    .unwrap();

    let before = std::fs::read(&legacy_path).unwrap();
    let report = import_legacy_database(&legacy_path, &db).unwrap();
    let after = std::fs::read(&legacy_path).unwrap();
    assert_eq!(before, after, "the legacy file must never be written to");

    assert_eq!(report.legacy_version, 14);
    assert_eq!(report.downloads_imported, 3);
    assert_eq!(report.downloads_skipped, 1);
    assert_eq!(report.chunks_imported, 2);
    assert_eq!(report.settings_imported, 2);
    assert_eq!(report.queue_plans_imported, 1);
    assert_eq!(report.media_imported, 1);
    assert!(report.summary().contains("v14"));
    assert!(
        report.warnings.iter().any(|w| w.contains("bogus-status")),
        "warnings: {:?}",
        report.warnings
    );

    // Resumed transfer keeps its byte counters, chunk checksums and state.
    let partial = DownloadRepository::new(&db)
        .get("dl-partial")
        .unwrap()
        .expect("partial download imported");
    assert_eq!(partial.downloaded_bytes, 350);
    assert_eq!(partial.status, DownloadStatus::Downloading);
    assert_eq!(partial.quota_bytes, Some(500_000));
    assert_eq!(partial.upload_speed_limit, Some(2048));
    assert_eq!(partial.torrent_files, Some(vec![0, 2]));
    assert_eq!(
        partial.headers.get("User-Agent").map(String::as_str),
        Some("Moth")
    );

    let chunks = ChunkRepository::new(&db)
        .list_by_download("dl-partial")
        .unwrap();
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].bytes_written, 300);
    assert_eq!(chunks[0].checksum.as_deref(), Some("sha256:c0"));
    assert_eq!(chunks[1].bytes_written, 50);
    assert_eq!(chunks[1].status, ChunkStatus::Active);

    let done = DownloadRepository::new(&db)
        .get("dl-done")
        .unwrap()
        .unwrap();
    assert_eq!(done.status, DownloadStatus::Completed);
    assert_eq!(done.downloaded_bytes, 1000);
    assert_eq!(done.final_path.as_deref(), Some("C:/downloads/song.mp3"));

    // Corrupt enums and checksum/error-code pairs fall back, with a warning.
    assert_eq!(
        raw_text(
            &db,
            "SELECT status FROM downloads WHERE id = ?",
            "dl-corrupt"
        ),
        "queued"
    );
    assert_eq!(
        raw_text(
            &db,
            "SELECT category FROM downloads WHERE id = ?",
            "dl-corrupt"
        ),
        "other"
    );
    assert_eq!(
        raw_text(
            &db,
            "SELECT COALESCE(expected_checksum, 'NULL') FROM downloads WHERE id = ?",
            "dl-corrupt"
        ),
        "NULL"
    );
    assert_eq!(
        raw_text(
            &db,
            "SELECT COALESCE(error_code, 'NULL') FROM downloads WHERE id = ?",
            "dl-corrupt"
        ),
        "NULL"
    );

    // Duplicate id: the target row wins.
    assert_eq!(
        raw_text(&db, "SELECT url FROM downloads WHERE id = ?", "dl-existing"),
        "https://target.test/original"
    );
    assert_eq!(
        raw_text(
            &db,
            "SELECT status FROM downloads WHERE id = ?",
            "dl-existing"
        ),
        "completed"
    );

    let plan = QueuePlanRepository::new(&db)
        .get("plan-1")
        .unwrap()
        .unwrap();
    assert_eq!(plan.mode, QueuePlanMode::Focus);
    assert_eq!(plan.strategy, QueuePlanStrategy::SmallestFirst);
    assert_eq!(
        plan.download_ids,
        vec!["dl-partial".to_owned(), "dl-done".to_owned()]
    );

    let media = MediaRepository::new(&db).get("dl-done").unwrap().unwrap();
    assert_eq!(media.format, MediaFormat::Mp3);
    assert_eq!(media.title.as_deref(), Some("Song"));
    assert_eq!(media.source, MediaMetadataSource::Manual);
    assert_eq!(media.year, Some(2020));

    assert_eq!(
        SettingsRepository::new(&db)
            .get("preferences")
            .unwrap()
            .as_deref(),
        Some(r#"{"theme":"dark"}"#)
    );
}

#[test]
fn second_import_is_idempotent() {
    let dir = TestDir::new("idempotent");
    let legacy_path = legacy_db(&dir, "legacy.db", LEGACY_V14_DDL, LEGACY_V14_SEED);
    let (_target_dir, db) = target_db("idempotent-target");

    let first = import_legacy_database(&legacy_path, &db).unwrap();
    assert_eq!(first.downloads_imported, 4);

    let counts = (
        db.query_i64("SELECT COUNT(*) FROM downloads", []).unwrap(),
        db.query_i64("SELECT COUNT(*) FROM chunks", []).unwrap(),
        db.query_i64("SELECT COUNT(*) FROM settings", []).unwrap(),
        db.query_i64("SELECT COUNT(*) FROM queue_plans", [])
            .unwrap(),
        db.query_i64("SELECT COUNT(*) FROM media_metadata", [])
            .unwrap(),
    );

    let second = import_legacy_database(&legacy_path, &db).unwrap();
    assert_eq!(second.legacy_version, 14);
    assert_eq!(second.downloads_imported, 0);
    assert_eq!(second.downloads_skipped, 4);
    assert_eq!(second.chunks_imported, 0);
    assert_eq!(second.settings_imported, 0);
    assert_eq!(second.queue_plans_imported, 0);
    assert_eq!(second.media_imported, 0);

    assert_eq!(
        counts,
        (
            db.query_i64("SELECT COUNT(*) FROM downloads", []).unwrap(),
            db.query_i64("SELECT COUNT(*) FROM chunks", []).unwrap(),
            db.query_i64("SELECT COUNT(*) FROM settings", []).unwrap(),
            db.query_i64("SELECT COUNT(*) FROM queue_plans", [])
                .unwrap(),
            db.query_i64("SELECT COUNT(*) FROM media_metadata", [])
                .unwrap(),
        )
    );

    // Progress is still the imported progress, not reset by the second pass.
    let chunks = ChunkRepository::new(&db)
        .list_by_download("dl-partial")
        .unwrap();
    assert_eq!(chunks[1].bytes_written, 50);
}

#[test]
fn failed_import_leaves_the_target_untouched() {
    let dir = TestDir::new("failure");
    let legacy_path = legacy_db(&dir, "legacy.db", LEGACY_V14_DDL, LEGACY_V14_SEED);
    let (_target_dir, db) = target_db("failure-target");

    db.execute(
        "INSERT INTO downloads (id, url, filename, temp_path, status, created_at, updated_at)
         VALUES ('sentinel', 'https://target.test/sentinel', 'sentinel', 'C:/tmp/sentinel',
                 'completed', 1, 1)",
        [],
    )
    .unwrap();
    // Force a structural failure after downloads have already been copied.
    db.execute_batch("DROP TABLE chunks").unwrap();

    let error = import_legacy_database(&legacy_path, &db).unwrap_err();
    assert!(
        matches!(error, DbError::Sqlite(_)),
        "unexpected error: {error:?}"
    );

    assert_eq!(
        db.query_i64("SELECT COUNT(*) FROM downloads", []).unwrap(),
        1
    );
    assert_eq!(
        db.query_i64("SELECT COUNT(*) FROM settings", []).unwrap(),
        0
    );
    assert!(
        db.query_one(
            "SELECT 1 FROM downloads WHERE id = 'dl-partial'",
            [],
            |_| ()
        )
        .unwrap()
        .is_none(),
        "the transaction must have rolled back every imported row"
    );
    assert_eq!(
        raw_text(&db, "SELECT status FROM downloads WHERE id = ?", "sentinel"),
        "completed"
    );
}

#[test]
fn imports_a_minimal_v1_database_with_defaults() {
    let dir = TestDir::new("v1");
    let legacy_path = legacy_db(&dir, "legacy.db", LEGACY_V1_DDL, LEGACY_V1_SEED);
    let (_target_dir, db) = target_db("v1-target");

    let report = import_legacy_database(&legacy_path, &db).unwrap();
    assert_eq!(report.legacy_version, 1);
    assert_eq!(report.downloads_imported, 1);
    assert_eq!(report.chunks_imported, 1);
    assert_eq!(report.settings_imported, 1);
    assert_eq!(report.queue_plans_imported, 0);
    assert_eq!(report.media_imported, 0);

    let download = DownloadRepository::new(&db).get("old-1").unwrap().unwrap();
    assert_eq!(download.downloaded_bytes, 10);
    assert_eq!(download.quota_bytes, None);
    assert_eq!(download.upload_speed_limit, None);
    assert_eq!(download.torrent_files, None);
    assert_eq!(download.max_retries, 5);

    let chunk = ChunkRepository::new(&db)
        .list_by_download("old-1")
        .unwrap()
        .remove(0);
    assert_eq!(chunk.bytes_written, 100);
    assert_eq!(chunk.checksum.as_deref(), Some("digest-old"));
    assert_eq!(
        SettingsRepository::new(&db)
            .get("theme")
            .unwrap()
            .as_deref(),
        Some(r#""dark""#)
    );
}

#[test]
fn imports_a_v12_queue_plan_with_default_window_mode() {
    let dir = TestDir::new("v12");
    let legacy_path = legacy_db(&dir, "legacy.db", LEGACY_V12_DDL, LEGACY_V12_SEED);
    let (_target_dir, db) = target_db("v12-target");

    let report = import_legacy_database(&legacy_path, &db).unwrap();
    assert_eq!(report.legacy_version, 12);
    assert_eq!(report.downloads_imported, 1);
    assert_eq!(report.queue_plans_imported, 1);

    let download = DownloadRepository::new(&db).get("dl-12").unwrap().unwrap();
    assert_eq!(download.quota_bytes, Some(123_456));
    assert_eq!(download.upload_speed_limit, None);
    assert_eq!(download.torrent_files, None);

    let plan = QueuePlanRepository::new(&db)
        .get("plan-12")
        .unwrap()
        .unwrap();
    assert_eq!(plan.mode, QueuePlanMode::Window);
    assert_eq!(plan.status.as_str(), "completed");
    assert_eq!(plan.ended_at, Some(30));
}

#[test]
fn rejects_an_unsupported_legacy_version() {
    let dir = TestDir::new("future");
    let legacy_path = legacy_db(
        &dir,
        "legacy.db",
        "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at INTEGER NOT NULL);",
        "INSERT INTO schema_migrations VALUES (15, 'from-the-future', 0);",
    );
    let (_target_dir, db) = target_db("future-target");

    let error = import_legacy_database(&legacy_path, &db).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unsupported legacy schema version 15")
    );
}

#[test]
fn rejects_a_file_that_is_not_a_database() {
    let dir = TestDir::new("garbage");
    let path = dir.path().join("not-a-db.sqlite");
    std::fs::write(&path, b"this is definitely not sqlite").unwrap();
    let (_target_dir, db) = target_db("garbage-target");

    assert!(import_legacy_database(&path, &db).is_err());
}
