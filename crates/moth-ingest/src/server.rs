//! The loopback HTTP server: browser handoff (`/ingest`) and the agent API
//! (`/api/v1`), plus the read-only download views the CLI uses.
//!
//! Security model (unchanged from the TypeScript app): bind `127.0.0.1` only,
//! require the pairing token on every request except CORS preflight and the
//! extension-only pairing endpoint, and compare that token in constant time.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use moth_core::{AddDownloadRequest, EngineError, ErrorCode};
use moth_engine::DownloadEngine;
use moth_engine::recovery::{RecoveryActionKind, RecoveryReport};
use serde_json::{Value, json};

use crate::redact::public_download;
use crate::token::token_matches;
use crate::validate::validate_ingest_request;

/// Default port; the app may override it when the port is already taken.
pub const DEFAULT_INGEST_PORT: u16 = 24678;
const MAX_PORT_ATTEMPTS: u16 = 12;
const MAX_BODY_BYTES: usize = 64 * 1024;

/// Everything the server needs. The engine is shared with the rest of the app.
pub struct IngestConfig {
    pub port: u16,
    pub token: String,
    /// Signed companion extension ID allowed to pair automatically.
    pub extension_id: Option<String>,
    pub engine: DownloadEngine,
    /// Optional log file served by `GET /api/v1/logs`.
    pub logs_path: Option<PathBuf>,
    /// Called with the port that was actually bound (matters when 0 was
    /// requested, as in tests).
    pub on_port: Option<Arc<dyn Fn(u16) + Send + Sync>>,
}

/// A running ingest server. Dropping it without `close` still stops it.
pub struct IngestHandle {
    pub port: u16,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl IngestHandle {
    /// Stops accepting work and waits for in-flight requests to finish.
    pub async fn close(mut self) {
        self.signal_shutdown();
        if let Some(task) = self.task.take() {
            let mut task = task;
            if tokio::time::timeout(Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }

    fn signal_shutdown(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

impl Drop for IngestHandle {
    fn drop(&mut self) {
        self.signal_shutdown();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

struct IngestState {
    engine: DownloadEngine,
    token: String,
    extension_id: Option<String>,
    logs_path: Option<PathBuf>,
    port: u16,
}

/// Binds `127.0.0.1` and serves the ingest API.
///
/// A requested port is tried as-is and then incremented, up to
/// [`MAX_PORT_ATTEMPTS`] times, only while the address is in use. Port `0`
/// asks the OS for a free port.
pub async fn start_ingest_server(config: IngestConfig) -> Result<IngestHandle, EngineError> {
    let IngestConfig {
        port: requested_port,
        token,
        extension_id,
        engine,
        logs_path,
        on_port,
    } = config;

    let attempts = if requested_port == 0 {
        1
    } else {
        MAX_PORT_ATTEMPTS
    };
    let mut listener = None;
    let mut last_error: Option<std::io::Error> = None;
    for offset in 0..attempts {
        let Some(port) = requested_port.checked_add(offset) else {
            break;
        };
        match tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await {
            Ok(bound) => {
                listener = Some(bound);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                last_error = Some(error);
            }
            Err(error) => {
                return Err(EngineError::new(
                    ErrorCode::Internal,
                    format!("Could not bind 127.0.0.1:{port}: {error}"),
                ));
            }
        }
    }
    let listener = listener.ok_or_else(|| {
        EngineError::new(
            ErrorCode::Internal,
            format!(
                "Could not bind an ingest port (tried {attempts} ports): {}",
                last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "port range exhausted".to_string())
            ),
        )
    })?;
    let port = listener
        .local_addr()
        .map_err(|error| {
            EngineError::new(
                ErrorCode::Internal,
                format!("Could not determine the bound ingest port: {error}"),
            )
        })?
        .port();

    let state = Arc::new(IngestState {
        engine,
        token,
        extension_id,
        logs_path,
        port,
    });
    let app = build_router(state);

    if let Some(callback) = on_port {
        callback(port);
    }

    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let served = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
        if let Err(error) = served {
            tracing::error!(%error, "Ingest server stopped with an error");
        }
    });

    tracing::info!(host = "127.0.0.1", port, "Ingest server listening");
    Ok(IngestHandle {
        port,
        shutdown: Some(shutdown),
        task: Some(task),
    })
}

fn build_router(state: Arc<IngestState>) -> Router {
    Router::new()
        .route("/", get(health))
        .route("/status", get(health))
        .route("/api/v1/pair", get(pair))
        .route("/ingest", post(ingest))
        .route("/downloads", get(list_downloads))
        .route("/downloads/{id}", get(get_download))
        .route("/api/v1/status", get(agent_status))
        .route("/api/v1/downloads", get(agent_list).post(agent_add))
        .route("/api/v1/downloads/{id}", get(agent_get))
        .route("/api/v1/downloads/{id}/{action}", post(agent_action))
        .route("/api/v1/logs", get(agent_logs))
        .route("/api/v1/maintenance/rescan", post(agent_rescan))
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state)
}

// --- middleware -------------------------------------------------------------

async fn auth_middleware(
    State(state): State<Arc<IngestState>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    // CORS preflight carries no token by design.
    if request.method() == Method::OPTIONS {
        return preflight_response();
    }
    // The one endpoint that may reveal the token, and only to the extension
    // origin; `pair` enforces the Origin check itself.
    if request.method() == Method::GET && request.uri().path() == "/api/v1/pair" {
        return next.run(request).await;
    }
    let provided = request
        .headers()
        .get("x-moth-token")
        .and_then(|value| value.to_str().ok());
    match provided {
        Some(token) if token_matches(token, &state.token) => next.run(request).await,
        _ => {
            tracing::warn!("Rejected ingest request with a bad token");
            error_response(
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "Invalid or missing X-Moth-Token",
            )
        }
    }
}

// --- browser handoff endpoints ----------------------------------------------

async fn health() -> Response {
    json_response(
        StatusCode::OK,
        json!({ "ok": true, "app": "moth-dlm", "version": 1 }),
    )
}

async fn pair(State(state): State<Arc<IngestState>>, headers: HeaderMap) -> Response {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let extension_origin = state
        .extension_id
        .as_ref()
        .map(|id| format!("chrome-extension://{id}"));
    match (extension_origin, origin) {
        (Some(expected), Some(origin)) if origin == expected => json_response_with_origin(
            StatusCode::OK,
            json!({
                "ok": true,
                "data": { "port": state.port, "token": state.token },
            }),
            origin,
        ),
        (_, origin) => {
            tracing::warn!(
                origin = origin.unwrap_or("[missing]"),
                "Rejected automatic extension pairing request"
            );
            error_response(
                StatusCode::FORBIDDEN,
                "FORBIDDEN",
                "Pairing is only available to the signed browser extension",
            )
        }
    }
}

async fn ingest(State(state): State<Arc<IngestState>>, body: Body) -> Response {
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let parsed = match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) => value,
        Err(error) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                format!("Invalid JSON: {error}"),
            );
        }
    };
    let payload = match validate_ingest_request(parsed) {
        Ok(payload) => payload,
        Err(message) => {
            tracing::warn!(%message, "Ingest request rejected");
            return error_response(StatusCode::BAD_REQUEST, "INVALID_REQUEST", message);
        }
    };
    let media_options = payload.media_options();
    let request = payload.into_add_request();
    let added = match media_options {
        Some(options) => state.engine.add_media(request, options),
        None => state.engine.add(request),
    };
    match added {
        Ok(download) => {
            tracing::info!(url = %download.url, id = %download.id, "Accepted download from the browser extension");
            json_response(StatusCode::OK, json!({ "ok": true, "id": download.id }))
        }
        Err(error) => engine_error_response(error),
    }
}

async fn list_downloads(State(state): State<Arc<IngestState>>) -> Response {
    match state.engine.get_snapshots() {
        Ok(snapshots) => json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "downloads": snapshots.iter().map(public_download).collect::<Vec<_>>(),
            }),
        ),
        Err(error) => engine_error_response(error),
    }
}

async fn get_download(State(state): State<Arc<IngestState>>, Path(id): Path<String>) -> Response {
    if !valid_download_id(&id) {
        return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Unknown download id");
    }
    match state.engine.get_snapshot(&id) {
        Ok(Some(snapshot)) => json_response(
            StatusCode::OK,
            json!({ "ok": true, "download": public_download(&snapshot) }),
        ),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Unknown download id"),
        Err(error) => engine_error_response(error),
    }
}

// --- agent API --------------------------------------------------------------

async fn agent_status(State(state): State<Arc<IngestState>>) -> Response {
    json_response(
        StatusCode::OK,
        json!({
            "ok": true,
            "data": {
                "app": "moth-dlm",
                "version": 1,
                "stats": state.engine.get_stats(),
            },
        }),
    )
}

async fn agent_list(State(state): State<Arc<IngestState>>) -> Response {
    match state.engine.get_snapshots() {
        Ok(snapshots) => json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "data": snapshots.iter().map(public_download).collect::<Vec<_>>(),
            }),
        ),
        Err(error) => engine_error_response(error),
    }
}

async fn agent_add(State(state): State<Arc<IngestState>>, body: Body) -> Response {
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    // `AddDownloadRequest::headers` is the only non-Option field besides the
    // URL, and serde does not apply `Default` to missing fields: treat an
    // absent/null header map as empty, the way the TypeScript schema did.
    let mut value = match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) => value,
        Err(error) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                format!("Invalid JSON: {error}"),
            );
        }
    };
    if let Some(object) = value.as_object_mut() {
        if matches!(object.get("headers"), None | Some(Value::Null)) {
            object.insert("headers".to_string(), json!({}));
        }
    }
    let request = match serde_json::from_value::<AddDownloadRequest>(value) {
        Ok(request) => request,
        Err(error) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                error.to_string(),
            );
        }
    };
    match state.engine.add(request) {
        Ok(download) => json_response(
            StatusCode::CREATED,
            json!({
                "ok": true,
                "data": {
                    "id": download.id,
                    "filename": download.filename,
                    "fileSize": download.file_size,
                    "acceptRanges": download.accept_ranges,
                },
            }),
        ),
        Err(error) => engine_error_response(error),
    }
}

async fn agent_get(State(state): State<Arc<IngestState>>, Path(id): Path<String>) -> Response {
    if !valid_download_id(&id) {
        return error_response(StatusCode::BAD_REQUEST, "INVALID_ID", "Invalid download id");
    }
    match state.engine.get_snapshot(&id) {
        Ok(Some(snapshot)) => json_response(
            StatusCode::OK,
            json!({ "ok": true, "data": public_download(&snapshot) }),
        ),
        Ok(None) => not_found_download(),
        Err(error) => engine_error_response(error),
    }
}

async fn agent_action(
    State(state): State<Arc<IngestState>>,
    Path((id, action)): Path<(String, String)>,
) -> Response {
    if !valid_download_id(&id) {
        return error_response(StatusCode::BAD_REQUEST, "INVALID_ID", "Invalid download id");
    }
    match state.engine.get_snapshot(&id) {
        Ok(Some(_)) => {}
        Ok(None) => return not_found_download(),
        Err(error) => return engine_error_response(error),
    }
    let result = match action.as_str() {
        "pause" => state.engine.pause(&id),
        "resume" => state.engine.resume(&id),
        "retry" => state.engine.retry(&id),
        "cancel" => state.engine.cancel(&id),
        _ => return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found"),
    };
    match result {
        Ok(_) => match state.engine.get_snapshot(&id) {
            Ok(Some(snapshot)) => json_response(
                StatusCode::OK,
                json!({ "ok": true, "data": public_download(&snapshot) }),
            ),
            Ok(None) => not_found_download(),
            Err(error) => engine_error_response(error),
        },
        Err(error) => engine_error_response(error),
    }
}

async fn agent_logs(
    State(state): State<Arc<IngestState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let lines = match params.get("lines") {
        None => 100usize,
        Some(raw) => match raw.parse::<usize>() {
            Ok(value) if (1..=500).contains(&value) => value,
            _ => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "INVALID_REQUEST",
                    "lines must be between 1 and 500",
                );
            }
        },
    };
    let entries = match &state.logs_path {
        None => Vec::new(),
        Some(path) => match tokio::fs::read_to_string(path).await {
            Ok(text) => {
                let all: Vec<&str> = text.lines().collect();
                all[all.len().saturating_sub(lines)..]
                    .iter()
                    .map(|line| line.to_string())
                    .collect()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "INTERNAL",
                    format!("Could not read logs: {error}"),
                );
            }
        },
    };
    json_response(StatusCode::OK, json!({ "ok": true, "data": entries }))
}

async fn agent_rescan(State(state): State<Arc<IngestState>>, body: Body) -> Response {
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let mut id = None;
    if !String::from_utf8_lossy(&bytes).trim().is_empty() {
        let value = match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) => value,
            Err(error) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "INVALID_REQUEST",
                    format!("Invalid JSON: {error}"),
                );
            }
        };
        let Some(object) = value.as_object() else {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Body must be an object",
            );
        };
        if let Some(raw_id) = object.get("id") {
            match raw_id.as_str() {
                Some(raw_id) if valid_download_id(raw_id) => id = Some(raw_id.to_string()),
                _ => {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        "INVALID_ID",
                        "Invalid download id",
                    );
                }
            }
        }
    }
    if let Some(id) = &id {
        match state.engine.get_snapshot(id) {
            Ok(Some(_)) => {}
            Ok(None) => return not_found_download(),
            Err(error) => return engine_error_response(error),
        }
    }
    match state.engine.rescan(id.as_deref()).await {
        Ok(report) => json_response(
            StatusCode::OK,
            json!({ "ok": true, "data": recovery_report_json(&report) }),
        ),
        Err(error) => engine_error_response(error),
    }
}

/// `DownloadEngine::rescan` holds a non-`Send` database guard across awaits,
/// so it cannot run directly inside an axum handler future. A blocking thread
/// with its own current-thread runtime drives it instead; the engine handle
/// (and therefore the SQLite connection) is `Send`.
fn recovery_report_json(report: &RecoveryReport) -> Value {
    json!({
        "scanned": report.scanned,
        "repaired": report.repaired,
        "bytesRecovered": report.bytes_recovered,
        "durationMs": report.duration_ms,
        "details": report
            .details
            .iter()
            .map(|action| json!({
                "id": action.id,
                "action": recovery_action_name(action.action),
                "bytesKept": action.bytes_kept,
                "chunksKept": action.chunks_kept,
                "chunksReset": action.chunks_reset,
                "note": action.note,
            }))
            .collect::<Vec<_>>(),
    })
}

fn recovery_action_name(kind: RecoveryActionKind) -> &'static str {
    match kind {
        RecoveryActionKind::Resumable => "resumable",
        RecoveryActionKind::Repaired => "repaired",
        RecoveryActionKind::Replanned => "replanned",
        RecoveryActionKind::Reset => "reset",
        RecoveryActionKind::Orphaned => "orphaned",
        RecoveryActionKind::Skipped => "skipped",
    }
}

// --- helpers ----------------------------------------------------------------

async fn not_found() -> Response {
    error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found")
}

fn not_found_download() -> Response {
    error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Download not found")
}

fn valid_download_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

async fn read_body(body: Body) -> Result<Vec<u8>, Response> {
    axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|_| {
            error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Request body too large or unreadable",
            )
        })
}

fn engine_error_response(error: EngineError) -> Response {
    if error
        .message
        .to_ascii_lowercase()
        .contains("unknown download")
    {
        return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", error.message);
    }
    let status = if error.retryable {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::BAD_REQUEST
    };
    error_response(status, error.code.as_str(), error.message)
}

fn error_response(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(
        status,
        json!({
            "ok": false,
            "error": { "code": code, "message": message.into() },
        }),
    )
}

fn json_response(status: StatusCode, body: Value) -> Response {
    json_response_with_origin(status, body, "*")
}

fn json_response_with_origin(status: StatusCode, body: Value, allowed_origin: &str) -> Response {
    let mut response = (status, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    apply_cors(&mut response, allowed_origin);
    response
}

fn preflight_response() -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    apply_cors(&mut response, "*");
    response.headers_mut().insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    response
}

fn apply_cors(response: &mut Response, allowed_origin: &str) {
    let headers = response.headers_mut();
    let origin =
        HeaderValue::from_str(allowed_origin).unwrap_or_else(|_| HeaderValue::from_static("*"));
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("content-type,x-moth-token"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET,POST,OPTIONS"),
    );
}
