//! Torrent queue integration: a real temp database, the real engine and a
//! locally generated tiny `.torrent` served over a local HTTP server.
//!
//! No live swarm is involved. The torrent has no peers, so the transfer stays
//! in `connecting`/`downloading` until the test cancels it; what matters here
//! is that it is accepted, routed to the torrent task, staged, queued and that
//! a saved selection which does not match the file list is rejected.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::get;
use moth_core::{AddDownloadRequest, DownloadSnapshot, DownloadStatus, ErrorCode, TransferSettings};
use moth_db::Database;
use moth_db::schema::migrate;
use moth_engine::DownloadEngine;
use moth_net::HttpClient;
use sha1::{Digest, Sha1};

/// Unique temp directory removed on drop. Declared before the engine so the
/// engine (and its SQLite handle) drops first on Windows.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "moth-torrent-queue-{tag}-{}",
            uuid::Uuid::new_v4()
        ));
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
        max_concurrent_downloads: 3,
        ..TransferSettings::default()
    }
}

fn make_engine(dir: &Path, max_concurrent: usize) -> DownloadEngine {
    let mut config = settings(dir);
    config.max_concurrent_downloads = max_concurrent;
    DownloadEngine::new(test_db(dir), config, HttpClient::new().expect("http client"))
        .expect("engine")
}

fn bencode_str(value: &[u8]) -> Vec<u8> {
    let mut out = format!("{}:", value.len()).into_bytes();
    out.extend_from_slice(value);
    out
}

fn bencode_int(value: u64) -> Vec<u8> {
    format!("i{value}e").into_bytes()
}

/// Build a two-file v1 torrent with correct SHA-1 piece hashes.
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

/// Serve one `.torrent` file on an ephemeral local port.
async fn serve_torrent(bytes: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let app = Router::new().route(
        "/tiny.torrent",
        get(move || {
            let bytes = bytes.clone();
            async move { bytes }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (format!("http://{address}/tiny.torrent"), server)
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

async fn wait_for_path(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    path.exists()
}

#[tokio::test(flavor = "multi_thread")]
async fn accepts_stages_and_routes_a_torrent() {
    let dir = TempDir::new("route");
    let (url, server) = serve_torrent(tiny_multifile()).await;
    let engine = make_engine(&dir.0, 3);

    let download = engine
        .add(AddDownloadRequest {
            url,
            ..AddDownloadRequest::default()
        })
        .expect("a .torrent URL is accepted");

    // The row points at the per-download directory, not a `.mothpart` file.
    let expected_dir = dir.0.join(".moth-torrents").join(&download.id);
    assert_eq!(download.temp_path, expected_dir.to_string_lossy());
    assert!(!download.accept_ranges);

    // The torrent task fetched and staged the metainfo sidecar.
    let sidecar = dir
        .0
        .join(".moth-torrents")
        .join(format!("{}.torrent", download.id));
    assert!(
        wait_for_path(&sidecar, Duration::from_secs(30)).await,
        "metainfo should be staged in the managed sidecar"
    );

    // It was routed to the torrent task and is active in the queue.
    let snapshot = wait_for_snapshot(&engine, &download.id, Duration::from_secs(30), |snapshot| {
        matches!(
            snapshot.download.status,
            DownloadStatus::Connecting | DownloadStatus::Downloading
        )
    })
    .await;
    assert!(engine.is_active(&download.id));
    assert_eq!(snapshot.download.content_type.as_deref(), Some("application/x-bittorrent"));
    assert_eq!(snapshot.download.torrent_files, None);

    engine.cancel(&download.id).expect("cancel");
    assert!(engine.wait_until_idle(Duration::from_secs(30)).await);
    let canceled = engine
        .get_snapshot(&download.id)
        .expect("snapshot")
        .expect("row");
    assert_eq!(canceled.download.status, DownloadStatus::Canceled);

    engine
        .remove(&download.id, true)
        .await
        .expect("remove and delete torrent data");
    assert!(!expected_dir.exists(), "torrent data directory is removed");
    assert!(!sidecar.exists(), "staged metainfo is removed");

    engine.shutdown().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn pauses_and_removes_a_torrent() {
    let dir = TempDir::new("pause");
    let (url, server) = serve_torrent(tiny_multifile()).await;
    let engine = make_engine(&dir.0, 3);

    let download = engine
        .add(AddDownloadRequest {
            url,
            ..AddDownloadRequest::default()
        })
        .expect("add");

    wait_for_snapshot(&engine, &download.id, Duration::from_secs(30), |snapshot| {
        matches!(
            snapshot.download.status,
            DownloadStatus::Connecting | DownloadStatus::Downloading
        )
    })
    .await;

    engine.pause(&download.id).expect("pause");
    assert!(engine.wait_until_idle(Duration::from_secs(30)).await);
    let paused = engine
        .get_snapshot(&download.id)
        .expect("snapshot")
        .expect("row");
    assert_eq!(paused.download.status, DownloadStatus::Paused);

    // The stopped torrent is parked; remove can still release it and delete
    // its per-download directory.
    engine.remove(&download.id, true).await.expect("remove");
    assert!(!dir.0.join(".moth-torrents").join(&download.id).exists());

    engine.shutdown().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_a_saved_selection_that_does_not_match_the_torrent() {
    let dir = TempDir::new("selection");
    let (url, server) = serve_torrent(tiny_multifile()).await;
    let engine = make_engine(&dir.0, 3);

    let download = engine
        .add(AddDownloadRequest {
            url,
            torrent_files: Some(vec![9]),
            ..AddDownloadRequest::default()
        })
        .expect("the request is accepted; validation happens in the task");

    let failed = wait_for_snapshot(&engine, &download.id, Duration::from_secs(30), |snapshot| {
        snapshot.download.status == DownloadStatus::Failed
    })
    .await;
    assert_eq!(failed.download.error_code, Some(ErrorCode::PreconditionFailed));
    assert!(
        failed
            .download
            .error_message
            .unwrap_or_default()
            .contains("selection"),
        "the error should name the saved file selection"
    );

    engine.remove(&download.id, false).await.expect("remove");
    engine.shutdown().await;
    server.abort();
}
