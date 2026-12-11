//! Review queue integration: staging, link lookup, configuration and start.
//!
//! Every test uses a real temporary SQLite database and a local axum server.
//! The server records HEAD probes separately so a test can prove that startup
//! re-ran a lookup without starting a transfer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{header::RANGE, HeaderMap as AxumHeaders, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use moth_core::{
    AddDownloadRequest, ChecksumAlgorithm, DownloadCategory, DownloadStatus, ErrorCode,
    TransferSettings,
};
use moth_db::schema::migrate;
use moth_db::Database;
use moth_engine::DownloadEngine;
use moth_net::HttpClient;

// --- harness ----------------------------------------------------------------

/// Unique temp directory removed on drop. Declared before the database so the
/// SQLite handle drops first on Windows.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("moth-review-{tag}-{}", uuid::Uuid::new_v4()));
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
        max_concurrent_downloads: 2,
        ..TransferSettings::default()
    }
}

fn engine(dir: &Path) -> DownloadEngine {
    DownloadEngine::new(
        test_db(dir),
        settings(dir),
        HttpClient::new().expect("client"),
    )
    .expect("engine")
}

fn payload(length: usize) -> Vec<u8> {
    (0..length).map(|index| (index % 251) as u8).collect()
}

struct ServerState {
    bytes: Vec<u8>,
    /// HEAD probes only: one per link lookup on the success route.
    heads: AtomicUsize,
}

async fn serve(
    bytes: Vec<u8>,
) -> (String, Arc<ServerState>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("addr");
    let state = Arc::new(ServerState {
        bytes,
        heads: AtomicUsize::new(0),
    });
    let app = Router::new()
        .route("/file.bin", get(handle_file))
        .route("/missing", get(handle_missing))
        .with_state(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (format!("http://{address}/file.bin"), state, server)
}

async fn handle_file(
    State(state): State<Arc<ServerState>>,
    method: Method,
    headers: AxumHeaders,
) -> Response {
    if method == Method::HEAD {
        state.heads.fetch_add(1, Ordering::SeqCst);
    }
    let requested = headers
        .get(RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("bytes="))
        .and_then(|value| value.split_once('-'))
        .and_then(|(start, end)| {
            let start: usize = start.parse().ok()?;
            let end: usize = end.parse().unwrap_or(state.bytes.len().saturating_sub(1));
            Some((start, end.min(state.bytes.len().saturating_sub(1))))
        });
    let mut response_headers = AxumHeaders::new();
    response_headers.insert(axum::http::header::ETAG, "\"v1\"".parse().expect("etag"));
    response_headers.insert(
        axum::http::header::ACCEPT_RANGES,
        "bytes".parse().expect("accept-ranges"),
    );
    response_headers.insert(
        axum::http::header::CONTENT_DISPOSITION,
        "attachment; filename=\"probed.bin\"".parse().expect("disposition"),
    );
    response_headers.insert(
        axum::http::header::CONTENT_TYPE,
        "application/octet-stream".parse().expect("content type"),
    );
    match requested {
        Some((start, end)) if start <= end && start < state.bytes.len() => {
            response_headers.insert(
                axum::http::header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{}", state.bytes.len())
                    .parse()
                    .expect("range"),
            );
            (
                StatusCode::PARTIAL_CONTENT,
                response_headers,
                state.bytes[start..=end].to_vec(),
            )
                .into_response()
        }
        _ => (StatusCode::OK, response_headers, state.bytes.clone()).into_response(),
    }
}

async fn handle_missing() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "lookup failed").into_response()
}

fn snapshot_of(engine: &DownloadEngine, id: &str) -> moth_core::DownloadSnapshot {
    engine
        .get_snapshot(id)
        .expect("snapshot")
        .expect("persisted row")
}

// --- tests ------------------------------------------------------------------

#[tokio::test]
async fn staging_keeps_the_row_in_review_and_never_starts_it() {
    let dir = TempDir::new("stage");
    let (url, server, _server) = serve(payload(64 * 1024)).await;
    let engine = engine(&dir.0);

    let download = engine
        .stage_download(AddDownloadRequest {
            url,
            ..AddDownloadRequest::default()
        })
        .expect("stage");
    assert_eq!(download.status, DownloadStatus::Review);

    engine.run_review_lookup(&download.id).await.expect("lookup");
    let row = snapshot_of(&engine, &download.id).download;
    assert_eq!(row.status, DownloadStatus::Review);
    assert_eq!(row.downloaded_bytes, 0);
    assert_eq!(row.final_path, None);
    assert_eq!(row.started_at, None);
    assert!(!engine.is_active(&download.id));
    assert!(engine.wait_until_idle(Duration::from_millis(200)).await);
    assert!(server.heads.load(Ordering::SeqCst) >= 1, "the lookup probed");
}

#[tokio::test]
async fn lookup_fills_the_row_from_the_server_response() {
    let dir = TempDir::new("lookup");
    let bytes = payload(32 * 1024);
    let (url, _server, _server_handle) = serve(bytes.clone()).await;
    let engine = engine(&dir.0);

    let download = engine
        .stage_download(AddDownloadRequest {
            url,
            ..AddDownloadRequest::default()
        })
        .expect("stage");
    engine.run_review_lookup(&download.id).await.expect("lookup");

    let row = snapshot_of(&engine, &download.id).download;
    assert_eq!(row.status, DownloadStatus::Review);
    assert_eq!(row.filename, "probed.bin");
    assert_eq!(row.file_size, bytes.len() as u64);
    assert_eq!(row.content_type.as_deref(), Some("application/octet-stream"));
    assert!(row.accept_ranges);
    assert_eq!(row.etag.as_deref(), Some("\"v1\""));
    assert_eq!(row.error_code, None);
    assert!(row.final_url.is_some());
    assert_eq!(row.final_path, None, "a lookup never prepares a transfer");
}

#[tokio::test]
async fn configure_updates_the_persisted_request_while_in_review() {
    let dir = TempDir::new("configure");
    let (url, _server, _server_handle) = serve(payload(1024)).await;
    let engine = engine(&dir.0);

    let download = engine
        .stage_download(AddDownloadRequest {
            url: url.clone(),
            ..AddDownloadRequest::default()
        })
        .expect("stage");
    let reconstructed = engine.get_review_request(&download.id).expect("request");
    assert_eq!(reconstructed.url, url);
    assert_eq!(reconstructed.category, Some(DownloadCategory::Other));

    let configured = engine
        .configure_review(
            &download.id,
            AddDownloadRequest {
                url: url.clone(),
                filename: Some("renamed.bin".into()),
                category: Some(DownloadCategory::Document),
                headers: BTreeMap::from([("x-test".to_string(), "1".to_string())]),
                expected_checksum: Some("abc".into()),
                checksum_algorithm: Some(ChecksumAlgorithm::Md5),
                speed_limit: Some(1024),
                ..AddDownloadRequest::default()
            },
        )
        .expect("configure");
    assert_eq!(configured.status, DownloadStatus::Review);
    assert_eq!(configured.filename, "renamed.bin");
    assert_eq!(configured.category, DownloadCategory::Document);
    assert_eq!(configured.headers.get("x-test").map(String::as_str), Some("1"));
    let checksum = configured.expected_checksum.expect("checksum");
    assert_eq!(checksum.value, "abc");
    assert_eq!(checksum.algorithm, ChecksumAlgorithm::Md5);
    assert_eq!(configured.speed_limit, Some(1024));

    // The lookup must not overwrite a filename the user chose.
    engine.run_review_lookup(&download.id).await.expect("lookup");
    assert_eq!(snapshot_of(&engine, &download.id).download.filename, "renamed.bin");

    // The source link cannot be changed by configure.
    let error = engine
        .configure_review(
            &download.id,
            AddDownloadRequest {
                url: "http://example.invalid/other.bin".into(),
                ..AddDownloadRequest::default()
            },
        )
        .expect_err("changing the URL is rejected");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);
}

#[tokio::test]
async fn start_leaves_review_and_completes_the_transfer() {
    let dir = TempDir::new("start");
    let bytes = payload(128 * 1024);
    let (url, _server, _server_handle) = serve(bytes.clone()).await;
    let engine = engine(&dir.0);

    let download = engine
        .stage_download(AddDownloadRequest {
            url,
            ..AddDownloadRequest::default()
        })
        .expect("stage");
    engine.run_review_lookup(&download.id).await.expect("lookup");

    let started = engine
        .start_review_download(&download.id)
        .await
        .expect("start");
    assert_ne!(started.status, DownloadStatus::Review);
    assert!(engine.wait_until_idle(Duration::from_secs(15)).await);

    let row = snapshot_of(&engine, &download.id).download;
    assert_eq!(
        row.status,
        DownloadStatus::Completed,
        "error: {:?} {:?}",
        row.error_code,
        row.error_message
    );
    let final_path = row.final_path.expect("final path");
    assert_eq!(tokio::fs::read(final_path).await.expect("read"), bytes);

    // Starting again is a precondition failure, not a second transfer.
    let error = engine
        .start_review_download(&download.id)
        .await
        .expect_err("already started");
    assert_eq!(error.code, ErrorCode::PreconditionFailed);
}

#[tokio::test]
async fn a_failed_lookup_records_the_error_but_keeps_review() {
    let dir = TempDir::new("failed-lookup");
    let (url, _server, _server_handle) = serve(payload(1024)).await;
    let failing = url.replace("/file.bin", "/missing");
    let engine = engine(&dir.0);

    let download = engine
        .stage_download(AddDownloadRequest {
            url: failing,
            ..AddDownloadRequest::default()
        })
        .expect("stage");
    engine.run_review_lookup(&download.id).await.expect("lookup");

    let row = snapshot_of(&engine, &download.id).download;
    assert_eq!(row.status, DownloadStatus::Review);
    assert_eq!(row.error_code, Some(ErrorCode::HttpServerError));
    assert!(row.error_message.is_some());
    assert_eq!(row.final_url, None);
    assert!(!engine.is_active(&download.id));
}

#[tokio::test]
async fn startup_resumes_review_lookups_without_changing_status() {
    let dir = TempDir::new("startup");
    let (url, server, _server_handle) = serve(payload(4096)).await;
    let download_id;
    {
        let engine = engine(&dir.0);
        let download = engine
            .stage_download(AddDownloadRequest {
                url,
                ..AddDownloadRequest::default()
            })
            .expect("stage");
        engine.run_review_lookup(&download.id).await.expect("lookup");
        download_id = download.id;
    }

    let probes_before = server.heads.load(Ordering::SeqCst);
    assert!(probes_before >= 1);

    let engine = engine(&dir.0);
    engine.start().await.expect("start");
    let deadline = Instant::now() + Duration::from_secs(10);
    while server.heads.load(Ordering::SeqCst) <= probes_before && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        server.heads.load(Ordering::SeqCst) > probes_before,
        "startup must re-run the review lookup"
    );
    let row = snapshot_of(&engine, &download_id).download;
    assert_eq!(row.status, DownloadStatus::Review);
    assert!(!engine.is_active(&download_id));
}

#[tokio::test]
async fn staging_a_magnet_keeps_it_in_review_without_a_probe() {
    let dir = TempDir::new("magnet");
    let engine = engine(&dir.0);
    let url = format!(
        "magnet:?xt=urn:btih:{}&dn=Example",
        "0".repeat(40)
    );

    let download = engine
        .stage_download(AddDownloadRequest {
            url,
            ..AddDownloadRequest::default()
        })
        .expect("stage");
    assert_eq!(download.status, DownloadStatus::Review);
    assert_eq!(download.filename, "Example");
    assert!(!download.temp_path.is_empty(), "the torrent sidecar path is staged");

    engine.run_review_lookup(&download.id).await.expect("lookup");
    let row = snapshot_of(&engine, &download.id).download;
    assert_eq!(row.status, DownloadStatus::Review);
    assert!(!engine.is_active(&download.id));
}

#[tokio::test]
async fn review_round_trip_preserves_media_shape_destination_and_subtitles() {
    let dir = TempDir::new("media-round-trip");
    let bytes = payload(16 * 1024);
    let (url, _server, _server_handle) = serve(bytes.clone()).await;
    let engine = engine(&dir.0);

    let staged = engine
        .stage_download(AddDownloadRequest {
            url: url.clone(),
            destination: Some("D:/downloads/requested".into()),
            format: Some("video".into()),
            video_quality: Some(1080),
            audio_format: Some("mp3".into()),
            subtitle_languages: vec!["en".into(), "es".into()],
            ..AddDownloadRequest::default()
        })
        .expect("stage");

    let reconstructed = engine.get_review_request(&staged.id).expect("request");
    assert_eq!(
        reconstructed.destination.as_deref(),
        Some("D:/downloads/requested")
    );
    assert_eq!(reconstructed.format.as_deref(), Some("video"));
    assert_eq!(reconstructed.video_quality, Some(1080));
    assert_eq!(reconstructed.audio_format.as_deref(), Some("mp3"));
    assert_eq!(reconstructed.subtitle_languages, vec!["en", "es"]);

    engine
        .configure_review(
            &staged.id,
            AddDownloadRequest {
                destination: Some("D:/downloads/other".into()),
                format: Some("audio".into()),
                video_quality: Some(480),
                audio_format: Some("source".into()),
                subtitle_languages: vec!["de".into()],
                ..reconstructed
            },
        )
        .expect("configure");

    let reread = engine.get_review_request(&staged.id).expect("reread");
    assert_eq!(reread.destination.as_deref(), Some("D:/downloads/other"));
    assert_eq!(reread.format.as_deref(), Some("audio"));
    assert_eq!(reread.video_quality, Some(480));
    assert_eq!(reread.audio_format.as_deref(), Some("source"));
    assert_eq!(reread.subtitle_languages, vec!["de".to_owned()]);

    engine.run_review_lookup(&staged.id).await.expect("lookup");
    engine
        .start_review_download(&staged.id)
        .await
        .expect("start");
    assert!(engine.wait_until_idle(Duration::from_secs(15)).await);

    // Leaving review does not drop the requested shape or destination.
    let row = snapshot_of(&engine, &staged.id).download;
    assert_eq!(
        row.status,
        DownloadStatus::Completed,
        "error: {:?} {:?}",
        row.error_code,
        row.error_message
    );
    assert_eq!(row.media_format.as_deref(), Some("audio"));
    assert_eq!(row.video_quality, Some(480));
    assert_eq!(row.audio_format.as_deref(), Some("source"));
    assert_eq!(row.subtitle_languages, vec!["de".to_owned()]);
    assert_eq!(row.destination.as_deref(), Some("D:/downloads/other"));
}

#[tokio::test]
async fn torrent_selection_survives_default_configure_and_clears_explicitly() {
    let dir = TempDir::new("torrent-clear");
    let engine = engine(&dir.0);
    let url = format!("magnet:?xt=urn:btih:{}&dn=Example", "0".repeat(40));

    let staged = engine
        .stage_download(AddDownloadRequest {
            url: url.clone(),
            torrent_files: Some(vec![0]),
            ..AddDownloadRequest::default()
        })
        .expect("stage");
    assert_eq!(staged.torrent_files, Some(vec![0]));

    // `torrent_files: None` keeps the current selection.
    engine
        .configure_review(
            &staged.id,
            AddDownloadRequest {
                url: url.clone(),
                ..AddDownloadRequest::default()
            },
        )
        .expect("configure");
    assert_eq!(
        engine
            .get_review_request(&staged.id)
            .expect("request")
            .torrent_files,
        Some(vec![0])
    );

    // The explicit flag clears it back to "all files".
    engine
        .configure_review(
            &staged.id,
            AddDownloadRequest {
                url,
                clear_torrent_selection: true,
                ..AddDownloadRequest::default()
            },
        )
        .expect("clear");
    assert_eq!(
        engine
            .get_review_request(&staged.id)
            .expect("request")
            .torrent_files,
        None
    );
}
