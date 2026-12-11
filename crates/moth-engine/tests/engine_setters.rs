//! Setter integration: a real temp database and the real engine.
//!
//! Rows are inserted directly through the repository and the engine is never
//! started, so no transfer runs; the setters only read and patch persisted
//! rows, which is exactly what these tests check.

use std::path::{Path, PathBuf};

use moth_core::{Download, DownloadCategory, DownloadStatus, ErrorCode, TransferSettings};
use moth_db::schema::migrate;
use moth_db::{Database, DownloadRepository};
use moth_engine::DownloadEngine;
use moth_net::HttpClient;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("moth-setters-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_db(dir: &Path) -> Database {
    let db = Database::open(dir.join("moth.db")).expect("open test database");
    migrate(&db).expect("migrate test database");
    db
}

fn make_engine(dir: &Path, db: Database) -> DownloadEngine {
    DownloadEngine::new(
        db,
        TransferSettings {
            download_directory: dir.to_path_buf(),
            auto_categorize: false,
            max_concurrent_downloads: 1,
            ..TransferSettings::default()
        },
        HttpClient::new().expect("http client"),
    )
    .expect("engine")
}

fn download_row(id: &str, url: &str) -> Download {
    let now = 1_700_000_000_000i64;
    Download {
        id: id.to_owned(),
        url: url.to_owned(),
        final_url: None,
        filename: format!("{id}.bin"),
        temp_path: String::new(),
        final_path: None,
        file_size: 0,
        accept_ranges: true,
        etag: None,
        last_modified: None,
        content_type: None,
        category: DownloadCategory::Other,
        status: DownloadStatus::Queued,
        downloaded_bytes: 0,
        expected_checksum: None,
        computed_checksum: None,
        priority: 0,
        retry_count: 0,
        max_retries: 0,
        error_code: None,
        error_message: None,
        speed_limit: None,
        upload_speed_limit: None,
        torrent_files: None,
        quota_bytes: None,
        scheduled_start_at: None,
        connections: None,
        headers: Default::default(),
        media_format: None,
        video_quality: None,
        audio_format: None,
        subtitle_languages: Vec::new(),
        destination: None,
        created_at: now,
        updated_at: now,
        started_at: None,
        completed_at: None,
    }
}

fn insert_downloads(db: &Database, rows: &[Download]) {
    let repository = DownloadRepository::new(db);
    for row in rows {
        repository.insert(row).expect("insert download");
    }
}

fn snapshot(engine: &DownloadEngine, id: &str) -> Download {
    engine
        .get_snapshot(id)
        .expect("snapshot query")
        .expect("download row")
        .download
}

const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
const HTTP_URL: &str = "https://example.com/file.bin";
const YOUTUBE_URL: &str = "https://www.youtube.com/watch?v=abc123";

#[tokio::test]
async fn upload_speed_limit_persists_for_torrents_only() {
    let dir = TempDir::new("upload");
    let db = test_db(&dir.0);
    insert_downloads(
        &db,
        &[download_row("torrent", MAGNET), download_row("http", HTTP_URL)],
    );
    let engine = make_engine(&dir.0, db);

    let updated = engine
        .set_upload_speed_limit("torrent", Some(64 * 1024))
        .expect("set upload limit");
    assert_eq!(updated.upload_speed_limit, Some(64 * 1024));
    assert_eq!(snapshot(&engine, "torrent").upload_speed_limit, Some(64 * 1024));

    let cleared = engine
        .set_upload_speed_limit("torrent", None)
        .expect("clear upload limit");
    assert_eq!(cleared.upload_speed_limit, None);
    assert_eq!(snapshot(&engine, "torrent").upload_speed_limit, None);

    let error = engine
        .set_upload_speed_limit("http", Some(1024))
        .expect_err("non-torrents cannot upload");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);

    let error = engine
        .set_upload_speed_limit("missing", Some(1024))
        .expect_err("unknown id");
    assert_eq!(error.code, ErrorCode::Internal);

    engine.shutdown().await;
}

#[tokio::test]
async fn download_quota_persists_for_http_rows_only() {
    let dir = TempDir::new("quota");
    let db = test_db(&dir.0);
    insert_downloads(
        &db,
        &[
            download_row("http", HTTP_URL),
            download_row("torrent", MAGNET),
            download_row("youtube", YOUTUBE_URL),
        ],
    );
    let engine = make_engine(&dir.0, db);

    let updated = engine
        .set_download_quota("http", Some(1_000_000))
        .expect("set quota");
    assert_eq!(updated.quota_bytes, Some(1_000_000));
    assert_eq!(snapshot(&engine, "http").quota_bytes, Some(1_000_000));

    let cleared = engine
        .set_download_quota("http", None)
        .expect("clear quota");
    assert_eq!(cleared.quota_bytes, None);

    let error = engine
        .set_download_quota("torrent", Some(1024))
        .expect_err("torrents do not honor quotas");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);
    let error = engine
        .set_download_quota("youtube", Some(1024))
        .expect_err("yt-dlp transfers do not honor quotas");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);

    engine.shutdown().await;
}

#[tokio::test]
async fn set_status_overwrites_the_persisted_status() {
    let dir = TempDir::new("status");
    let db = test_db(&dir.0);
    insert_downloads(&db, &[download_row("http", HTTP_URL)]);
    let engine = make_engine(&dir.0, db);

    for status in [
        DownloadStatus::Paused,
        DownloadStatus::Connecting,
        DownloadStatus::Completed,
        DownloadStatus::Queued,
    ] {
        let updated = engine.set_status("http", status).expect("set status");
        assert_eq!(updated.status, status);
        assert_eq!(snapshot(&engine, "http").status, status);
    }

    let error = engine
        .set_status("missing", DownloadStatus::Paused)
        .expect_err("unknown id");
    assert_eq!(error.code, ErrorCode::Internal);

    engine.shutdown().await;
}
