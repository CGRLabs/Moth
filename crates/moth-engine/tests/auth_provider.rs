//! A per-download auth provider reaches the HTTP request while the token
//! stays out of the persisted row: real local server that rejects anonymous
//! requests, real SQLite, real file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use moth_core::{AddDownloadRequest, DownloadStatus, TransferSettings};
use moth_db::{schema::migrate, Database};
use moth_engine::{AuthHeaderProvider, DownloadEngine};
use moth_net::HttpClient;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("moth-auth-{tag}-{}", uuid::Uuid::new_v4()));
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

async fn guarded(headers: HeaderMap) -> Response {
    let authorized = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some("Bearer secret-token");
    if authorized {
        (StatusCode::OK, vec![0x5Au8; 2048]).into_response()
    } else {
        (StatusCode::UNAUTHORIZED, "missing token").into_response()
    }
}

async fn serve() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/file.bin", get(guarded)))
            .await
            .expect("serve");
    });
    (format!("http://{address}"), server)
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
async fn auth_provider_headers_reach_the_request_without_persisting() {
    let dir = TempDir::new("provider");
    let db = Database::open(dir.0.join("moth.db")).expect("open test database");
    migrate(&db).expect("migrate test database");
    let (base, server) = serve().await;
    let engine = DownloadEngine::new(db, settings(&dir.0), HttpClient::new().expect("http client"))
        .expect("engine");

    // The provider only returns the token for this server's origin, the same
    // containment the shell's Hugging Face provider uses.
    let provider_origin = base.clone();
    let provider: AuthHeaderProvider = Arc::new(move |url: &str| {
        let mut headers = BTreeMap::new();
        if url.starts_with(&provider_origin) {
            headers.insert(
                "Authorization".to_string(),
                "Bearer secret-token".to_string(),
            );
        }
        headers
    });

    let authed = engine
        .add_with_auth(
            AddDownloadRequest {
                url: format!("{base}/file.bin"),
                filename: Some("authed.bin".to_string()),
                connections: Some(1),
                ..AddDownloadRequest::default()
            },
            provider,
        )
        .expect("add with auth");
    wait_status(&engine, &authed.id, DownloadStatus::Completed).await;

    let snapshot = engine
        .get_snapshot(&authed.id)
        .expect("snapshot")
        .expect("download row");
    let final_path = snapshot.download.final_path.expect("final path");
    assert_eq!(std::fs::read(final_path).expect("read file"), vec![0x5A; 2048]);
    assert!(
        !snapshot
            .download
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("authorization")),
        "the token must not be persisted in the row headers"
    );
    assert!(
        !snapshot
            .download
            .headers
            .values()
            .any(|value| value.contains("secret-token"))
    );

    // Negative control: without a provider the same server answers 401 and
    // the download fails, so the positive case above is not a false pass.
    let anonymous = engine
        .add(AddDownloadRequest {
            url: format!("{base}/file.bin"),
            filename: Some("anon.bin".to_string()),
            connections: Some(1),
            ..AddDownloadRequest::default()
        })
        .expect("add anonymous");
    wait_status(&engine, &anonymous.id, DownloadStatus::Failed).await;

    engine.shutdown().await;
    server.abort();
}
