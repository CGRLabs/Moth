//! End-to-end tests against a real loopback server, a real engine and a real
//! temporary SQLite database.

use std::path::PathBuf;

use moth_core::TransferSettings;
use moth_db::Database;
use moth_db::schema::migrate;
use moth_engine::DownloadEngine;
use moth_ingest::{IngestConfig, IngestHandle, start_ingest_server};
use moth_net::HttpClient;
use serde_json::{Value, json};

const EXTENSION_ID: &str = "legoanmlgfmocgoghjnacbgejbnifjmk";

struct Fixture {
    dir: PathBuf,
    engine: DownloadEngine,
    handle: IngestHandle,
    base: String,
    token: String,
    client: reqwest::Client,
}

impl Fixture {
    async fn start(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("moth-ingest-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db = Database::open(dir.join("moth.db")).expect("open test database");
        migrate(&db).expect("migrate test database");
        let settings = TransferSettings {
            download_directory: dir.clone(),
            auto_categorize: false,
            max_concurrent_downloads: 1,
            ..TransferSettings::default()
        };
        let engine = DownloadEngine::new(db, settings, HttpClient::new().expect("http client"))
            .expect("create engine");
        let token = "t".repeat(64);
        let handle = start_ingest_server(IngestConfig {
            port: 0,
            token: token.clone(),
            extension_id: Some(EXTENSION_ID.to_string()),
            engine: engine.clone(),
            logs_path: None,
            on_port: None,
        })
        .await
        .expect("start ingest server");
        let base = format!("http://127.0.0.1:{}", handle.port);
        Self {
            dir,
            engine,
            handle,
            base,
            token,
            client: reqwest::Client::new(),
        }
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        token: Option<&str>,
    ) -> (u16, Value) {
        let mut request = self.client.request(method, format!("{}{path}", self.base));
        if let Some(token) = token {
            request = request.header("x-moth-token", token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("send request");
        let status = response.status().as_u16();
        let text = response.text().await.expect("read body");
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.send(reqwest::Method::GET, path, None, Some(&self.token))
            .await
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.send(reqwest::Method::POST, path, Some(body), Some(&self.token))
            .await
    }

    async fn finish(self) {
        self.handle.close().await;
        self.engine.shutdown().await;
        drop(self.engine);
        drop(self.client);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn rejects_missing_wrong_and_malformed_tokens() {
    let fixture = Fixture::start("auth").await;

    let (status, _) = fixture
        .send(reqwest::Method::GET, "/status", None, None)
        .await;
    assert_eq!(status, 401);

    let wrong = "x".repeat(64);
    let (status, _) = fixture
        .send(reqwest::Method::GET, "/status", None, Some(wrong.as_str()))
        .await;
    assert_eq!(status, 401);

    let (status, _) = fixture
        .send(reqwest::Method::GET, "/status", None, Some("short"))
        .await;
    assert_eq!(status, 401);

    fixture.finish().await;
}

#[tokio::test]
async fn health_answers_with_the_token() {
    let fixture = Fixture::start("health").await;
    for path in ["/", "/status"] {
        let (status, body) = fixture.get(path).await;
        assert_eq!(status, 200);
        assert_eq!(body, json!({ "ok": true, "app": "moth-dlm", "version": 1 }));
    }
    fixture.finish().await;
}

#[tokio::test]
async fn ingest_accepts_http_and_rejects_non_http_urls() {
    let fixture = Fixture::start("ingest").await;

    for url in [
        "file:///C:/Windows/win.ini",
        "javascript:alert(1)",
        "data:text/plain,hi",
    ] {
        let (status, body) = fixture.post("/ingest", json!({ "url": url })).await;
        assert_eq!(status, 400, "{url} should be rejected");
        assert_eq!(body["ok"], json!(false));
    }

    let (status, body) = fixture
        .post(
            "/ingest",
            json!({
                "url": "http://127.0.0.1:1/file.bin",
                "filename": "file.bin",
                "referer": "https://example.com/page",
                "cookies": "session=abc",
                "userAgent": "moth-test",
                "format": "video",
                "videoQuality": 2160,
                "audioFormat": "mp3",
            }),
        )
        .await;
    assert_eq!(status, 200);
    let id = body["id"].as_str().expect("download id").to_string();

    let (status, body) = fixture.get("/api/v1/downloads").await;
    assert_eq!(status, 200);
    let row = body["data"]
        .as_array()
        .expect("download list")
        .iter()
        .find(|row| row["id"] == json!(id))
        .expect("download is listed")
        .clone();
    assert!(
        row.get("headers").is_none(),
        "request headers must never leave the process"
    );
    assert_eq!(row["url"], json!("http://127.0.0.1:1/file.bin"));

    fixture.finish().await;
}

#[tokio::test]
async fn public_views_strip_headers_and_redact_url_credentials() {
    let fixture = Fixture::start("redact").await;

    let (status, body) = fixture
        .post(
            "/ingest",
            json!({
                "url": "http://alice:s3cret@127.0.0.1:1/file.bin?token=abc&keep=1&api_key=zzz&x-sig=deadbeef",
                "cookies": "a=b",
                "referer": "https://example.com/",
            }),
        )
        .await;
    assert_eq!(status, 200);
    let id = body["id"].as_str().expect("download id").to_string();

    let (status, body) = fixture.get(&format!("/downloads/{id}")).await;
    assert_eq!(status, 200);
    let download = &body["download"];
    assert!(download.get("headers").is_none());
    assert_eq!(
        download["url"],
        json!(
            "http://REDACTED:REDACTED@127.0.0.1:1/file.bin?token=REDACTED&keep=1&api_key=REDACTED&x-sig=REDACTED"
        )
    );
    assert_eq!(download["finalUrl"], Value::Null);

    let (status, body) = fixture.get("/downloads").await;
    assert_eq!(status, 200);
    let row = body["downloads"]
        .as_array()
        .expect("download list")
        .iter()
        .find(|row| row["id"] == json!(id))
        .expect("download is listed");
    assert!(row.get("headers").is_none());

    fixture.finish().await;
}

#[tokio::test]
async fn unknown_and_malformed_ids_are_404() {
    let fixture = Fixture::start("ids").await;

    let (status, body) = fixture.get("/downloads/does-not-exist").await;
    assert_eq!(status, 404);
    assert_eq!(body["ok"], json!(false));

    let (status, _) = fixture.get("/downloads/not%20valid").await;
    assert_eq!(status, 404);

    let (status, _) = fixture.get("/api/v1/downloads/does-not-exist").await;
    assert_eq!(status, 404);

    fixture.finish().await;
}

#[tokio::test]
async fn pairing_is_restricted_to_the_extension_origin() {
    let fixture = Fixture::start("pair").await;
    let pair_url = format!("{}/api/v1/pair", fixture.base);

    let response = fixture
        .client
        .get(&pair_url)
        .header("origin", "https://example.com")
        .send()
        .await
        .expect("pair request");
    assert_eq!(response.status(), 403);

    let response = fixture
        .client
        .get(&pair_url)
        .send()
        .await
        .expect("pair request");
    assert_eq!(response.status(), 403);

    let extension_origin = format!("chrome-extension://{EXTENSION_ID}");
    let response = fixture
        .client
        .get(&pair_url)
        .header("origin", &extension_origin)
        .send()
        .await
        .expect("pair request");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .expect("cors header")
            .to_str()
            .expect("cors value"),
        extension_origin
    );
    let body: Value =
        serde_json::from_str(&response.text().await.expect("pair body")).expect("pair json");
    assert_eq!(
        body,
        json!({
            "ok": true,
            "data": { "port": fixture.handle.port, "token": fixture.token },
        })
    );

    fixture.finish().await;
}

#[tokio::test]
async fn agent_api_reports_status_and_round_trips_actions() {
    let fixture = Fixture::start("agent").await;

    let (status, body) = fixture.get("/api/v1/status").await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["app"], json!("moth-dlm"));
    assert_eq!(body["data"]["version"], json!(1));
    assert!(body["data"]["stats"].is_object());

    let (status, body) = fixture
        .post("/api/v1/downloads", json!({ "url": 42 }))
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["code"], json!("INVALID_REQUEST"));

    let (status, body) = fixture
        .post(
            "/api/v1/downloads",
            json!({ "url": "http://127.0.0.1:1/agent.bin" }),
        )
        .await;
    assert_eq!(status, 201);
    let id = body["data"]["id"]
        .as_str()
        .expect("download id")
        .to_string();
    assert!(body["data"]["filename"].is_string());

    for action in ["pause", "resume", "cancel"] {
        let (status, body) = fixture
            .post(&format!("/api/v1/downloads/{id}/{action}"), json!({}))
            .await;
        assert_eq!(status, 200, "{action} failed: {body}");
        assert_eq!(body["data"]["id"], json!(id));
    }

    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ingest_accepts_magnets_and_still_rejects_javascript() {
    let fixture = Fixture::start("magnet").await;
    // A v2-only magnet is accepted by the ingest layer and reaches the engine
    // as a torrent row; the torrent task then rejects it immediately because
    // librqbit resolves magnets through their v1 info hash. A v1 magnet would
    // wait forever for swarm metadata in a test with no peers, which would
    // also stall the engine shutdown.
    let magnet = format!("magnet:?xt=urn:btmh:1220{}", "ab".repeat(32));

    let (status, body) = fixture.post("/ingest", json!({ "url": magnet })).await;
    assert_eq!(status, 200, "magnet rejected: {body}");
    let ingest_id = body["id"].as_str().expect("download id").to_string();

    let (status, body) = fixture
        .post("/api/v1/downloads", json!({ "url": magnet }))
        .await;
    assert_eq!(status, 201, "agent magnet rejected: {body}");
    let agent_id = body["data"]["id"]
        .as_str()
        .expect("download id")
        .to_string();

    let (status, body) = fixture.get("/api/v1/downloads").await;
    assert_eq!(status, 200);
    let rows = body["data"].as_array().expect("download list");
    for id in [&ingest_id, &agent_id] {
        let row = rows
            .iter()
            .find(|row| row["id"] == json!(id))
            .unwrap_or_else(|| panic!("torrent row {id} is listed"));
        // The public view re-serializes the URL, so colons in the query are
        // percent-encoded; the info hash is what identifies the magnet.
        let row_url = row["url"].as_str().expect("row url");
        assert!(row_url.starts_with("magnet:?"), "{row_url}");
        assert!(row_url.contains(&"ab".repeat(32)), "{row_url}");
        assert_eq!(row["contentType"], json!("application/x-bittorrent"));
    }

    let (status, body) = fixture
        .post("/ingest", json!({ "url": "javascript:alert(1)" }))
        .await;
    assert_eq!(status, 400, "javascript: must stay rejected");
    assert_eq!(body["ok"], json!(false));

    fixture.finish().await;
}

#[tokio::test]
async fn rejects_bodies_over_the_64_kib_cap() {
    let fixture = Fixture::start("body").await;
    let oversized = json!({
        "url": "http://127.0.0.1:1/file.bin",
        "padding": "a".repeat(70_000),
    });
    let (status, _) = fixture.post("/ingest", oversized).await;
    assert_eq!(status, 400);
    fixture.finish().await;
}
