//! Engine gaps: torrent file selection, imported `.torrent` metainfo, URL
//! refresh and URL preview.
//!
//! Real temp database, real engine and a local axum server; no live swarm.
//! Torrent tests use tiny locally built v1 metainfo, like the other engine
//! integration tests.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{
    HeaderMap, StatusCode,
    header::{CONTENT_RANGE, CONTENT_TYPE, ETAG, RANGE},
};
use axum::response::{IntoResponse, Response};
use axum::Router;
use base64::Engine as _;
use moth_core::planner::{PlanOptions, plan_chunks};
use moth_core::{
    AddDownloadRequest, Download, DownloadCategory, DownloadSnapshot, DownloadStatus, ErrorCode,
    PreviewKind, ResumeSupport, TransferSettings,
};
use moth_db::schema::migrate;
use moth_db::{ChunkRepository, Database, DownloadRepository};
use moth_engine::DownloadEngine;
use moth_net::HttpClient;
use sha1::Sha1;
use sha2::{Digest, Sha256};

const BASE64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// Unique temp directory removed on drop. Declared before the engine so the
/// engine (and its SQLite handle) drops first on Windows.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("moth-gaps-{tag}-{}", uuid::Uuid::new_v4()));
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

fn settings(dir: &Path) -> TransferSettings {
    TransferSettings {
        download_directory: dir.to_path_buf(),
        auto_categorize: false,
        max_concurrent_downloads: 1,
        chunk_size: 1024,
        ..TransferSettings::default()
    }
}

fn make_engine(dir: &Path, db: Database) -> DownloadEngine {
    DownloadEngine::new(db, settings(dir), HttpClient::new().expect("http client"))
        .expect("engine")
}

fn settings_with_retries(dir: &Path, max_retries: u32) -> TransferSettings {
    TransferSettings {
        max_retries,
        ..settings(dir)
    }
}

fn payload(length: usize) -> Vec<u8> {
    (0..length).map(|index| (index % 251) as u8).collect()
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

fn bencode_str(value: &[u8]) -> Vec<u8> {
    let mut out = format!("{}:", value.len()).into_bytes();
    out.extend_from_slice(value);
    out
}

fn bencode_int(value: u64) -> Vec<u8> {
    format!("i{value}e").into_bytes()
}

/// Builds a two-file v1 torrent ("a.txt", "b.txt", 8 bytes each) with correct
/// SHA-1 piece hashes.
fn tiny_multifile() -> Vec<u8> {
    let files: [(&str, &[u8]); 2] = [("a.txt", b"12345678"), ("b.txt", b"abcdefgh")];
    let piece_length: u64 = 8;

    let mut pieces = Vec::new();
    for (_, content) in &files {
        for chunk in content.chunks(piece_length as usize) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
    }

    let mut info = b"d".to_vec();
    info.extend(bencode_str(b"files"));
    info.push(b'l');
    for (path, content) in &files {
        info.push(b'd');
        info.extend(bencode_str(b"length"));
        info.extend(bencode_int(content.len() as u64));
        info.extend(bencode_str(b"path"));
        info.push(b'l');
        info.extend(bencode_str(path.as_bytes()));
        info.push(b'e');
        info.push(b'e');
    }
    info.push(b'e');
    info.extend(bencode_str(b"name"));
    info.extend(bencode_str(b"tiny"));
    info.extend(bencode_str(b"piece length"));
    info.extend(bencode_int(piece_length));
    info.extend(bencode_str(b"pieces"));
    info.extend(bencode_str(&pieces));
    info.push(b'e');

    let mut torrent = b"d".to_vec();
    torrent.extend(bencode_str(b"info"));
    torrent.extend(info);
    torrent.push(b'e');
    torrent
}

fn torrent_uri(bytes: &[u8]) -> String {
    format!("moth-torrent-file:{}", hex::encode(Sha256::digest(bytes)))
}

// --- local HTTP server ------------------------------------------------------

struct ServerState {
    bytes: Vec<u8>,
    etag: Option<String>,
    content_type: String,
}

/// Serves `bytes` on every path of an ephemeral local port, honouring Range.
async fn serve_file(
    bytes: Vec<u8>,
    etag: Option<&str>,
    content_type: &str,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let state = Arc::new(ServerState {
        bytes,
        etag: etag.map(str::to_string),
        content_type: content_type.to_string(),
    });
    let app = Router::new().fallback(handle_file).with_state(state);
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (format!("http://{address}"), server)
}

async fn handle_file(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    let length = state.bytes.len();
    let requested = headers
        .get(RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("bytes="))
        .and_then(|value| value.split_once('-'))
        .map(|(start, end)| {
            (
                start.parse::<usize>().unwrap_or(0),
                end.parse::<usize>().unwrap_or(length.saturating_sub(1)),
            )
        });

    let mut response_headers = HeaderMap::new();
    if let Some(etag) = &state.etag {
        response_headers.insert(ETAG, etag.parse().expect("etag"));
    }
    response_headers.insert(
        CONTENT_TYPE,
        state.content_type.parse().expect("content type"),
    );

    match requested {
        Some((start, end)) if start < length => {
            let end = end.min(length.saturating_sub(1));
            response_headers.insert(
                CONTENT_RANGE,
                format!("bytes {start}-{end}/{length}")
                    .parse()
                    .expect("content range"),
            );
            (
                StatusCode::PARTIAL_CONTENT,
                response_headers,
                state.bytes[start..=end].to_vec(),
            )
                .into_response()
        }
        Some(_) => (StatusCode::RANGE_NOT_SATISFIABLE, response_headers).into_response(),
        None => (StatusCode::OK, response_headers, state.bytes.clone()).into_response(),
    }
}

async fn wait_for_snapshot<F>(
    engine: &DownloadEngine,
    id: &str,
    timeout: Duration,
    mut predicate: F,
) -> DownloadSnapshot
where
    F: FnMut(&DownloadSnapshot) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let snapshot = engine
            .get_snapshot(id)
            .expect("snapshot query")
            .expect("download row");
        if predicate(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for download {id}; last status {:?}",
            snapshot.download.status
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// --- imported metainfo ------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn imported_metainfo_is_staged_and_started_as_a_torrent() {
    let dir = TempDir::new("import");
    let engine = make_engine(&dir.0, test_db(&dir.0));
    let torrent = tiny_multifile();

    let download = engine
        .add(AddDownloadRequest {
            url: torrent_uri(&torrent),
            torrent_metainfo: Some(BASE64.encode(&torrent)),
            ..AddDownloadRequest::default()
        })
        .expect("an imported .torrent is accepted");

    // The sidecar is written before `add` returns; the torrent task reads it.
    let sidecar = dir
        .0
        .join(".moth-torrents")
        .join(format!("{}.torrent", download.id));
    assert_eq!(std::fs::read(&sidecar).expect("sidecar"), torrent);
    assert_eq!(
        download.temp_path,
        dir.0
            .join(".moth-torrents")
            .join(&download.id)
            .to_string_lossy()
    );
    assert_eq!(
        download.content_type.as_deref(),
        Some("application/x-bittorrent")
    );

    // The file list is available immediately from the staged metainfo.
    let files = engine
        .get_torrent_files(&download.id)
        .expect("list")
        .expect("torrent files");
    assert_eq!(files.len(), 2);

    // And the torrent task accepts the imported sidecar and starts.
    wait_for_snapshot(&engine, &download.id, Duration::from_secs(30), |snapshot| {
        matches!(
            snapshot.download.status,
            DownloadStatus::Connecting | DownloadStatus::Downloading
        )
    })
    .await;

    engine.cancel(&download.id).expect("cancel");
    assert!(engine.wait_until_idle(Duration::from_secs(30)).await);
    engine.remove(&download.id, true).await.expect("remove");
    assert!(!sidecar.exists(), "removing a torrent deletes its metainfo");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn imported_metainfo_must_match_the_uri_digest() {
    let dir = TempDir::new("import-digest");
    let engine = make_engine(&dir.0, test_db(&dir.0));
    let torrent = tiny_multifile();
    let wrong = format!("moth-torrent-file:{}", "0".repeat(64));

    let error = engine
        .add(AddDownloadRequest {
            url: wrong,
            torrent_metainfo: Some(BASE64.encode(&torrent)),
            ..AddDownloadRequest::default()
        })
        .expect_err("a digest mismatch is rejected");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);
    assert!(engine.get_snapshots().expect("rows").is_empty());

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn imported_torrent_uri_requires_metainfo() {
    let dir = TempDir::new("import-missing");
    let engine = make_engine(&dir.0, test_db(&dir.0));
    let torrent = tiny_multifile();

    let error = engine
        .add(AddDownloadRequest {
            url: torrent_uri(&torrent),
            ..AddDownloadRequest::default()
        })
        .expect_err("the file data is required");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);
    assert!(engine.get_snapshots().expect("rows").is_empty());

    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn imported_metainfo_is_validated_before_it_is_staged() {
    let dir = TempDir::new("import-invalid");
    let engine = make_engine(&dir.0, test_db(&dir.0));

    for (url, metainfo) in [
        (
            format!("moth-torrent-file:{}", "0".repeat(64)),
            "this is not base64!".to_string(),
        ),
        (
            torrent_uri(b"this is not bencode"),
            BASE64.encode(b"this is not bencode"),
        ),
    ] {
        let error = engine
            .add(AddDownloadRequest {
                url,
                torrent_metainfo: Some(metainfo),
                ..AddDownloadRequest::default()
            })
            .expect_err("invalid metainfo is rejected");
        assert_eq!(error.code, ErrorCode::PreconditionFailed);
    }
    assert!(engine.get_snapshots().expect("rows").is_empty());
    let sidecar_dir = dir.0.join(".moth-torrents");
    assert!(
        !sidecar_dir.exists() || std::fs::read_dir(&sidecar_dir).unwrap().next().is_none(),
        "nothing is staged for rejected imports"
    );

    engine.shutdown().await;
}

// --- torrent file listing and selection ------------------------------------

fn stage_torrent_row(dir: &Path, db: &Database, id: &str, torrent: &[u8]) -> Download {
    let sidecar_dir = dir.join(".moth-torrents");
    std::fs::create_dir_all(&sidecar_dir).expect("sidecar dir");
    std::fs::write(sidecar_dir.join(format!("{id}.torrent")), torrent).expect("sidecar");

    let mut row = download_row(id, &torrent_uri(torrent));
    row.temp_path = sidecar_dir.join(id).to_string_lossy().into_owned();
    row.content_type = Some("application/x-bittorrent".into());
    row.accept_ranges = false;
    DownloadRepository::new(db).insert(&row).expect("insert");
    row
}

#[tokio::test]
async fn torrent_files_are_listed_and_selection_is_validated_and_persisted() {
    let dir = TempDir::new("selection");
    let db = test_db(&dir.0);
    let torrent = tiny_multifile();
    let row = stage_torrent_row(&dir.0, &db, "torrent-row", &torrent);
    let engine = make_engine(&dir.0, db);

    let files = engine
        .get_torrent_files(&row.id)
        .expect("list")
        .expect("files");
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].index, 0);
    assert_eq!(files[0].name, "a.txt");
    assert_eq!(files[0].size, 8);
    assert_eq!(files[0].downloaded, 0);
    assert!(files.iter().all(|file| file.wanted && file.priority == 1));

    let updated = engine
        .set_torrent_files(&row.id, &[1])
        .expect("select one file");
    assert_eq!(updated.torrent_files, Some(vec![1]));
    let files = engine
        .get_torrent_files(&row.id)
        .expect("list")
        .expect("files");
    assert!(!files[0].wanted);
    assert_eq!(files[0].priority, 0);
    assert!(files[1].wanted);
    assert_eq!(files[1].priority, 1);

    for invalid in [vec![], vec![9], vec![0, 0]] {
        let error = engine
            .set_torrent_files(&row.id, &invalid)
            .expect_err("invalid selection");
        assert_eq!(
            error.code,
            ErrorCode::PreconditionFailed,
            "selection {invalid:?}"
        );
    }
    // A rejected selection changes nothing.
    assert_eq!(
        engine
            .get_snapshot(&row.id)
            .expect("snapshot")
            .expect("row")
            .download
            .torrent_files,
        Some(vec![1])
    );

    // A completed torrent reports its wanted files as fully downloaded.
    engine
        .set_status(&row.id, DownloadStatus::Completed)
        .expect("mark completed");
    let files = engine
        .get_torrent_files(&row.id)
        .expect("list")
        .expect("files");
    assert_eq!(files[0].downloaded, 0, "skipped files report no progress");
    assert_eq!(files[1].downloaded, files[1].size);

    engine.shutdown().await;
}

#[tokio::test]
async fn torrent_files_are_unavailable_for_other_rows_and_without_metainfo() {
    let dir = TempDir::new("selection-none");
    let db = test_db(&dir.0);
    DownloadRepository::new(&db)
        .insert(&download_row("http-row", "https://example.com/file.bin"))
        .expect("insert http row");
    let mut magnet = download_row(
        "magnet-row",
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
    );
    magnet.status = DownloadStatus::Paused;
    DownloadRepository::new(&db).insert(&magnet).expect("insert magnet");
    let engine = make_engine(&dir.0, db);

    assert_eq!(engine.get_torrent_files("http-row").expect("list"), None);
    assert_eq!(engine.get_torrent_files("magnet-row").expect("list"), None);
    assert!(engine.get_torrent_files("missing").is_err());

    let error = engine
        .set_torrent_files("http-row", &[0])
        .expect_err("not a torrent");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);
    let error = engine
        .set_torrent_files("magnet-row", &[0])
        .expect_err("metainfo is not staged yet");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);

    engine.shutdown().await;
}

// --- URL refresh -----------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn refresh_keeps_progress_when_size_and_validator_match() {
    let dir = TempDir::new("refresh-keep");
    let bytes = payload(4096);
    let (base, server) =
        serve_file(bytes.clone(), Some("\"v1\""), "application/octet-stream").await;
    let new_url = format!("{base}/file.bin");

    let db = test_db(&dir.0);
    let mut row = download_row("refresh-keep", "https://old.example.com/file.bin");
    row.status = DownloadStatus::Paused;
    row.file_size = bytes.len() as u64;
    row.accept_ranges = true;
    row.etag = Some("\"v1\"".into());
    row.downloaded_bytes = 1024;
    row.temp_path = dir.0.join("file.bin.mothpart").to_string_lossy().into_owned();
    std::fs::write(&row.temp_path, &bytes[..1024]).expect("partial file");
    DownloadRepository::new(&db).insert(&row).expect("insert");
    let old_chunks = plan_chunks(&PlanOptions {
        download_id: row.id.clone(),
        file_size: bytes.len() as u64,
        desired_chunk_size: Some(1024),
        max_chunks: None,
        now: Some(0),
    })
    .expect("plan");
    let old_ids: Vec<String> = old_chunks.iter().map(|chunk| chunk.id.clone()).collect();
    ChunkRepository::new(&db)
        .replace_all(&row.id, &old_chunks)
        .expect("chunks");

    let engine = make_engine(&dir.0, db);
    let observer = Database::open(dir.0.join("moth.db")).expect("observer");

    let refreshed = engine
        .refresh_download_url(&row.id, &new_url)
        .await
        .expect("refresh");
    assert_eq!(refreshed.url, new_url);
    assert_eq!(refreshed.downloaded_bytes, 1024, "progress is kept");
    assert_eq!(refreshed.etag.as_deref(), Some("\"v1\""));
    assert_eq!(refreshed.file_size, bytes.len() as u64);
    assert!(
        std::path::Path::new(&row.temp_path).exists(),
        "the partial file survives a compatible refresh"
    );

    let chunks = ChunkRepository::new(&observer)
        .list_by_download(&row.id)
        .expect("chunks");
    assert_eq!(chunks.len(), old_ids.len());
    assert!(
        chunks.iter().all(|chunk| old_ids.contains(&chunk.id)),
        "the verified chunk map is reused"
    );

    engine.shutdown().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_discards_progress_when_the_validator_changes() {
    let dir = TempDir::new("refresh-etag");
    let bytes = payload(4096);
    let (base, server) =
        serve_file(bytes.clone(), Some("\"v2\""), "application/octet-stream").await;
    let new_url = format!("{base}/file.bin");

    let db = test_db(&dir.0);
    let mut row = download_row("refresh-etag", "https://old.example.com/file.bin");
    row.status = DownloadStatus::Paused;
    row.file_size = bytes.len() as u64;
    row.accept_ranges = true;
    row.etag = Some("\"v1\"".into());
    row.downloaded_bytes = 1024;
    row.temp_path = dir.0.join("file.bin.mothpart").to_string_lossy().into_owned();
    std::fs::write(&row.temp_path, &bytes[..1024]).expect("partial file");
    DownloadRepository::new(&db).insert(&row).expect("insert");
    let old_chunks = plan_chunks(&PlanOptions {
        download_id: row.id.clone(),
        file_size: bytes.len() as u64,
        desired_chunk_size: Some(1024),
        max_chunks: None,
        now: Some(0),
    })
    .expect("plan");
    let old_ids: Vec<String> = old_chunks.iter().map(|chunk| chunk.id.clone()).collect();
    ChunkRepository::new(&db)
        .replace_all(&row.id, &old_chunks)
        .expect("chunks");

    let engine = make_engine(&dir.0, db);
    let observer = Database::open(dir.0.join("moth.db")).expect("observer");

    let refreshed = engine
        .refresh_download_url(&row.id, &new_url)
        .await
        .expect("refresh");
    assert_eq!(refreshed.downloaded_bytes, 0, "progress is discarded");
    assert_eq!(refreshed.etag.as_deref(), Some("\"v2\""));
    assert!(
        !std::path::Path::new(&row.temp_path).exists(),
        "the old partial file is deleted"
    );

    let chunks = ChunkRepository::new(&observer)
        .list_by_download(&row.id)
        .expect("chunks");
    assert!(!chunks.is_empty(), "a fresh chunk map is planned");
    assert!(
        chunks.iter().all(|chunk| !old_ids.contains(&chunk.id)),
        "no chunk from the old source survives"
    );

    engine.shutdown().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_discards_progress_when_the_size_changes() {
    let dir = TempDir::new("refresh-size");
    let bytes = payload(8192);
    let (base, server) =
        serve_file(bytes.clone(), Some("\"v1\""), "application/octet-stream").await;
    let new_url = format!("{base}/file.bin");

    let db = test_db(&dir.0);
    let mut row = download_row("refresh-size", "https://old.example.com/file.bin");
    row.status = DownloadStatus::Paused;
    row.file_size = 4096;
    row.accept_ranges = true;
    row.etag = Some("\"v1\"".into());
    row.downloaded_bytes = 1024;
    DownloadRepository::new(&db).insert(&row).expect("insert");
    let old_chunks = plan_chunks(&PlanOptions {
        download_id: row.id.clone(),
        file_size: 4096,
        desired_chunk_size: Some(1024),
        max_chunks: None,
        now: Some(0),
    })
    .expect("plan");
    ChunkRepository::new(&db)
        .replace_all(&row.id, &old_chunks)
        .expect("chunks");

    let engine = make_engine(&dir.0, db);

    let refreshed = engine
        .refresh_download_url(&row.id, &new_url)
        .await
        .expect("refresh");
    assert_eq!(refreshed.file_size, bytes.len() as u64);
    assert_eq!(refreshed.downloaded_bytes, 0);

    engine.shutdown().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_requires_a_paused_or_failed_direct_download() {
    let dir = TempDir::new("refresh-guard");
    let db = test_db(&dir.0);
    DownloadRepository::new(&db)
        .insert(&download_row("running", "https://example.com/file.bin"))
        .expect("insert");
    let mut torrent = download_row(
        "torrent",
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
    );
    torrent.status = DownloadStatus::Paused;
    DownloadRepository::new(&db).insert(&torrent).expect("insert torrent");
    let engine = make_engine(&dir.0, db);

    let error = engine
        .refresh_download_url("running", "https://example.com/other.bin")
        .await
        .expect_err("queued rows cannot be refreshed");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);

    let error = engine
        .refresh_download_url("torrent", "https://example.com/other.bin")
        .await
        .expect_err("torrents have no replaceable URL");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);

    let error = engine
        .refresh_download_url("running", "not a url")
        .await
        .expect_err("invalid replacement");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);

    engine.shutdown().await;
}

// --- preview ---------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn preview_classifies_and_probes() {
    let dir = TempDir::new("preview");
    let engine = make_engine(&dir.0, test_db(&dir.0));

    let torrent = engine
        .preview("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Example")
        .await
        .expect("torrent preview");
    assert_eq!(torrent.kind, PreviewKind::Torrent);
    assert_eq!(torrent.filename, "Example");

    let page = engine
        .preview("https://www.youtube.com/watch?v=abc123")
        .await
        .expect("page preview");
    assert_eq!(page.kind, PreviewKind::Page);
    assert_eq!(page.category, DownloadCategory::Video);

    let bytes = payload(2048);
    let (base, server) =
        serve_file(bytes.clone(), Some("\"v1\""), "application/octet-stream").await;
    let direct = engine
        .preview(&format!("{base}/file.bin"))
        .await
        .expect("direct preview");
    assert_eq!(direct.kind, PreviewKind::Direct);
    assert_eq!(direct.file_size, Some(bytes.len() as u64));
    assert!(direct.accept_ranges);
    assert_eq!(direct.resume_support, ResumeSupport::Safe);
    assert!(!direct.undetermined);

    // An extension-less URL is decided by the response: a document stays a
    // page, a file type is promoted to a direct file.
    let (html_base, html_server) =
        serve_file(b"<html></html>".to_vec(), None, "text/html").await;
    let page = engine
        .preview(&format!("{html_base}/download/pc/"))
        .await
        .expect("html preview");
    assert_eq!(page.kind, PreviewKind::Page);

    let (octet_base, octet_server) =
        serve_file(payload(64), None, "application/octet-stream").await;
    let direct = engine
        .preview(&format!("{octet_base}/download/pc/"))
        .await
        .expect("octet preview");
    assert_eq!(direct.kind, PreviewKind::Direct);

    let error = engine.preview("not a url").await.expect_err("invalid URL");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);
    let error = engine
        .preview("ftp://example.com/file.bin")
        .await
        .expect_err("non-http scheme");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);

    engine.shutdown().await;
    server.abort();
    html_server.abort();
    octet_server.abort();
}

// --- automatic retry -------------------------------------------------------

struct FlakyState {
    bytes: Vec<u8>,
    serve: Arc<AtomicBool>,
}

/// Serves `bytes` like `serve_file`, but every transfer range request fails
/// with a 500 until `serve` is flipped. Probe requests (HEAD and `bytes=0-0`)
/// always succeed so the failure happens mid-transfer.
async fn serve_flaky(bytes: Vec<u8>) -> (String, Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let serve = Arc::new(AtomicBool::new(false));
    let state = Arc::new(FlakyState {
        bytes,
        serve: serve.clone(),
    });
    let app = Router::new().fallback(handle_flaky).with_state(state);
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (format!("http://{address}"), serve, server)
}

async fn handle_flaky(State(state): State<Arc<FlakyState>>, headers: HeaderMap) -> Response {
    let requested = headers
        .get(RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let is_probe = requested.as_deref() == Some("bytes=0-0");
    if requested.is_some() && !is_probe && !state.serve.load(Ordering::SeqCst) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let length = state.bytes.len();
    let range = requested
        .as_deref()
        .and_then(|value| value.strip_prefix("bytes="))
        .and_then(|value| value.split_once('-'))
        .map(|(start, end)| {
            (
                start.parse::<usize>().unwrap_or(0),
                end.parse::<usize>()
                    .unwrap_or(length.saturating_sub(1)),
            )
        });
    match range {
        Some((start, end)) if start < length => {
            let end = end.min(length.saturating_sub(1));
            (
                StatusCode::PARTIAL_CONTENT,
                [(
                    CONTENT_RANGE,
                    format!("bytes {start}-{end}/{length}"),
                )],
                state.bytes[start..=end].to_vec(),
            )
                .into_response()
        }
        Some(_) => StatusCode::RANGE_NOT_SATISFIABLE.into_response(),
        None => (StatusCode::OK, state.bytes.clone()).into_response(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn retryable_failures_are_retried_automatically() {
    let dir = TempDir::new("auto-retry");
    let engine = DownloadEngine::new(
        test_db(&dir.0),
        settings_with_retries(&dir.0, 1),
        HttpClient::new().expect("http client"),
    )
    .expect("engine");
    let bytes = payload(4096);
    let (base, serve, server) = serve_flaky(bytes.clone()).await;

    let download = engine
        .add(AddDownloadRequest {
            url: format!("{base}/file.bin"),
            filename: Some("auto-retry.bin".into()),
            ..AddDownloadRequest::default()
        })
        .expect("add");

    // The transfer fails while the server is broken, and the engine schedules
    // the first automatic retry without any user action.
    let failed = wait_for_snapshot(&engine, &download.id, Duration::from_secs(20), |snapshot| {
        snapshot.download.status == DownloadStatus::Failed && snapshot.download.retry_count == 1
    })
    .await;
    assert!(failed.download.error_message.is_some());

    // Let the pending retry succeed.
    serve.store(true, Ordering::SeqCst);
    let completed = wait_for_snapshot(&engine, &download.id, Duration::from_secs(20), |snapshot| {
        snapshot.download.status == DownloadStatus::Completed
    })
    .await;
    assert_eq!(completed.download.downloaded_bytes, bytes.len() as u64);

    engine.shutdown().await;
    server.abort();
}
