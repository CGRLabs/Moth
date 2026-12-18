//! A server that discloses no size (chunked, no Content-Length) must stream
//! to completion instead of failing to plan ranges: real raw HTTP server,
//! real SQLite, real file.

use std::path::{Path, PathBuf};
use std::time::Duration;

use moth_core::{AddDownloadRequest, DownloadStatus, TransferSettings};
use moth_db::{schema::migrate, ChunkRepository, Database};
use moth_engine::DownloadEngine;
use moth_net::HttpClient;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("moth-stream-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn settings(dir: &Path) -> TransferSettings {
    TransferSettings {
        download_directory: dir.to_path_buf(),
        auto_categorize: false,
        max_concurrent_downloads: 2,
        max_retries: 0,
        default_connections: 1,
        ..TransferSettings::default()
    }
}

const PAYLOAD: usize = 4096;

/// A raw HTTP/1.1 server: every request gets a chunked 200 with no
/// Content-Length and no range support - the codeload shape.
async fn chunked_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut request = [0_u8; 4096];
                let _ = socket.read(&mut request).await;
                let header = "HTTP/1.1 200 OK\r\n\
                              Content-Type: application/zip\r\n\
                              Transfer-Encoding: chunked\r\n\r\n";
                if socket.write_all(header.as_bytes()).await.is_err() {
                    return;
                }
                for chunk in vec![0x42_u8; PAYLOAD].chunks(512) {
                    let size = format!("{:x}\r\n", chunk.len());
                    if socket.write_all(size.as_bytes()).await.is_err()
                        || socket.write_all(chunk).await.is_err()
                        || socket.write_all(b"\r\n").await.is_err()
                    {
                        return;
                    }
                }
                let _ = socket.write_all(b"0\r\n\r\n").await;
            });
        }
    });
    (format!("http://{address}/archive.zip"), handle)
}

async fn wait_status(engine: &DownloadEngine, id: &str, wanted: DownloadStatus) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let status = engine
            .get_snapshot(id)
            .expect("snapshot")
            .expect("download row")
            .download
            .status;
        if status == wanted {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "download {id} did not reach {wanted:?} (last {status:?})"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn a_chunked_response_without_a_size_streams_to_completion() {
    let dir = TempDir::new("chunked");
    let db = Database::open(dir.0.join("moth.db")).expect("open test database");
    migrate(&db).expect("migrate test database");
    let (url, server) = chunked_server().await;
    let engine = DownloadEngine::new(db, settings(&dir.0), HttpClient::new().expect("http client"))
        .expect("engine");

    let download = engine
        .add(AddDownloadRequest {
            url,
            filename: Some("archive.zip".to_string()),
            connections: Some(1),
            ..AddDownloadRequest::default()
        })
        .expect("add streamed download");
    wait_status(&engine, &download.id, DownloadStatus::Completed).await;

    let row = engine
        .get_snapshot(&download.id)
        .expect("snapshot")
        .expect("download row")
        .download;
    assert_eq!(row.file_size, PAYLOAD as u64, "the real size is recorded");
    let final_path = row.final_path.expect("final path");
    assert_eq!(
        std::fs::read(final_path).expect("read file"),
        vec![0x42_u8; PAYLOAD]
    );

    // The sequential path keeps no chunk rows; the range path would.
    let check_db = Database::open(dir.0.join("moth.db")).expect("reopen database");
    assert!(
        ChunkRepository::new(&check_db)
            .list_by_download(&download.id)
            .expect("list chunks")
            .is_empty(),
        "a streamed transfer must not leave chunk rows"
    );

    engine.shutdown().await;
    server.abort();
}
