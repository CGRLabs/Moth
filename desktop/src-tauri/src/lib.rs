//! Moth desktop shell: Tauri v2 host for the React renderer.
//!
//! The renderer talks to exactly one generic command, [`moth_dispatch`], using
//! the IPC channel names from the original Electron preload contract. Engine
//! broadcasts are re-emitted as Tauri events with the same `moth:event:*`
//! names the renderer already subscribes to.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use moth_core::{
    AddDownloadRequest, Download, EngineError, ErrorCode, TransferSettings,
};
use moth_db::schema::migrate;
use moth_db::{
    Database, DownloadRepository, QueuePlanRepository, SettingsRepository,
};
use moth_engine::{DownloadEngine, EngineEvent, MediaRequestOptions, RecoveryReport};
use moth_huggingface::{inspect as inspect_hugging_face, ReqwestJsonFetcher};
use moth_media_service::{
    MediaMetadataPatch, MediaService, MediaServiceOptions, MediaWriteOutcome,
};
use moth_net::HttpClient;
use moth_video::{AudioOutputFormat, EnsureHelpersOptions, VideoCaptureFormat};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State};

const SETTINGS_KEY: &str = "appSettings";

// Event names mirror src/shared/ipc.ts in the original app.
const EVENT_DOWNLOAD_UPSERTED: &str = "moth:event:download:upserted";
const EVENT_DOWNLOAD_REMOVED: &str = "moth:event:download:removed";
const EVENT_DOWNLOAD_PROGRESS: &str = "moth:event:download:progress";
const EVENT_DOWNLOAD_FINISHED: &str = "moth:event:download:finished";
const EVENT_DOWNLOAD_FAILED: &str = "moth:event:download:failed";
const EVENT_ENGINE_STATS: &str = "moth:event:engine:stats";
const EVENT_SPEED_HISTORY: &str = "moth:event:speed:history";
const EVENT_RECOVERY_REPORT: &str = "moth:event:recovery:report";
const EVENT_QUEUE_PLANS_CHANGED: &str = "moth:event:queuePlans:changed";
const EVENT_SETTINGS_CHANGED: &str = "moth:event:settings:changed";
const EVENT_MEDIA_UPDATED: &str = "moth:event:media:updated";

pub struct AppState {
    engine: DownloadEngine,
    /// Shared with the artwork protocol handler and completion hook.
    media: Arc<MediaService>,
    /// Second connection for metadata reads (settings, queue plans) that the
    /// engine does not expose directly. SQLite WAL supports this safely.
    db: Mutex<Database>,
    /// AppSettings JSON as the renderer expects it (camelCase, full shape).
    settings: Mutex<Value>,
    startup_recovery: Mutex<Option<RecoveryReport>>,
}

pub fn run() {
    tauri::Builder::default()
        .register_uri_scheme_protocol("moth-artwork", |ctx, request| {
            use tauri::http::Response;

            let not_found = || {
                let body: std::borrow::Cow<'static, [u8]> =
                    std::borrow::Cow::Borrowed(&[]);
                Response::builder()
                    .status(404)
                    .body(body)
                    .expect("static 404 response")
            };

            let Some(state) = ctx.app_handle().try_state::<AppState>() else {
                return not_found();
            };
            // Artwork names are content-addressed (hex + extension), so the URL
            // segment needs no percent-decoding.
            let Some(filename) = request.uri().path().rsplit('/').next() else {
                return not_found();
            };
            let Some(path) = state.media.resolve_artwork_request(filename) else {
                return not_found();
            };
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let mime = match path.extension().and_then(|value| value.to_str()) {
                        Some("png") => "image/png",
                        Some("jpg") | Some("jpeg") => "image/jpeg",
                        Some("gif") => "image/gif",
                        Some("webp") => "image/webp",
                        _ => "application/octet-stream",
                    };
                    Response::builder()
                        .header("content-type", mime)
                        .body(bytes.into())
                        .unwrap_or_else(|_| not_found())
                }
                Err(_) => not_found(),
            }
        })
        .setup(|app| {
            let handle = app.handle().clone();
            let state = tauri::async_runtime::block_on(init_state(&handle))?;
            app.manage(state);
            start_event_forwarder(&handle);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![moth_dispatch])
        .run(tauri::generate_context!())
        .expect("error while running Moth");
}

async fn init_state(
    app: &AppHandle,
) -> Result<AppState, Box<dyn std::error::Error>> {
    let data_dir = app.path().app_data_dir()?;
    std::fs::create_dir_all(&data_dir)?;
    let db_path = data_dir.join("moth.db");
    let db = Database::open(&db_path)?;
    migrate(&db)?;

    let stored: Option<Value> = SettingsRepository::new(&db).get_json(SETTINGS_KEY)?;

    let fallback_download_dir = app
        .path()
        .download_dir()
        .unwrap_or_else(|_| data_dir.join("downloads"));
    let download_dir = stored
        .as_ref()
        .and_then(|value| value.get("downloadDirectory"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or(fallback_download_dir);
    std::fs::create_dir_all(&download_dir)?;

    let helper_dir = data_dir.join("bin");
    let defaults = default_settings(&download_dir, &helper_dir);
    let settings = merge_settings(stored, defaults);
    let transfer = transfer_settings(&settings, &download_dir);

    let engine = DownloadEngine::new(db, transfer, HttpClient::new()?)?;
    // Media helper binaries live under the app data dir unless the user chose
    // another folder; versions are pinned by the persisted settings.
    engine.set_video_options(EnsureHelpersOptions {
        user_data_dir: data_dir.clone(),
        helper_dir: settings
            .get("helperDir")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
        yt_dlp_version: settings
            .get("ytDlpVersion")
            .and_then(Value::as_str)
            .unwrap_or("2026.08.19")
            .to_string(),
        ffmpeg_version: settings
            .get("ffmpegVersion")
            .and_then(Value::as_str)
            .unwrap_or("7.1")
            .to_string(),
        on_progress: None,
        platform: None,
        path_dirs: None,
    });
    // The limiter starts unlimited; honour the persisted global cap.
    let _ = engine.set_global_speed_limit(
        settings
            .get("globalSpeedLimit")
            .and_then(Value::as_u64),
    );
    let report = engine.start().await?;

    // Fresh connection for metadata reads.
    let metadata_db = Database::open(&db_path)?;

    // Media metadata service: its own connection (WAL allows it), artwork
    // stored under the app-data directory.
    let media_db = Database::open(&db_path)?;
    let artwork_base = if cfg!(windows) {
        // WebView2 only serves custom schemes through http://<scheme>.localhost.
        "http://moth-artwork.localhost/file/"
    } else {
        "moth-artwork://file/"
    };
    let media = Arc::new(MediaService::new(MediaServiceOptions {
        db: media_db,
        artwork_base: artwork_base.to_string(),
        artwork_dir: data_dir.join("artwork"),
        read_embedded_tags: settings
            .get("readEmbeddedTags")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        write_media_tags: settings
            .get("writeMediaTags")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }));

    Ok(AppState {
        engine,
        media,
        db: Mutex::new(metadata_db),
        settings: Mutex::new(settings),
        startup_recovery: Mutex::new(Some(report)),
    })
}

fn default_settings(download_dir: &Path, helper_dir: &Path) -> Value {
    json!({
        "downloadDirectory": download_dir.to_string_lossy(),
        "categoryFolders": {
            "video": "Video",
            "audio": "Music",
            "document": "Documents",
            "archive": "Archives",
            "executable": "Executables",
            "image": "Images",
            "installer": "Installers",
            "other": "Other"
        },
        "autoCategorize": true,
        "globalSpeedLimit": null,
        "maxConcurrentDownloads": 3,
        "defaultConnections": 8,
        "chunkSize": 2_097_152,
        "maxRetries": 5,
        "verifyChecksums": true,
        "autoStartDownloads": true,
        "minimizeToTray": true,
        "closeToTray": false,
        "notificationsEnabled": true,
        "notifyOnDownloadComplete": true,
        "theme": "graphite",
        "accentColor": null,
        "logLevel": "info",
        "confirmOnRemove": true,
        "maxSpeedHistoryPoints": 120,
        "browserIntegration": true,
        "huggingFaceIntegration": true,
        "ingestPort": 24678,
        "ingestToken": "",
        "watchDownloadFolder": false,
        "writeMediaTags": true,
        "readEmbeddedTags": true,
        "helperDir": helper_dir.to_string_lossy(),
        "ytDlpVersion": "2026.08.19",
        "ffmpegVersion": "7.1"
    })
}

/// Stored settings win per key, but every key the renderer expects exists.
fn merge_settings(stored: Option<Value>, defaults: Value) -> Value {
    match (stored, defaults) {
        (Some(Value::Object(stored)), Value::Object(mut base)) => {
            for (key, value) in stored {
                base.insert(key, value);
            }
            Value::Object(base)
        }
        (_, defaults) => defaults,
    }
}

fn transfer_settings(settings: &Value, download_dir: &Path) -> TransferSettings {
    let number = |key: &str| settings.get(key).and_then(Value::as_u64);
    TransferSettings {
        download_directory: download_dir.to_path_buf(),
        auto_categorize: settings
            .get("autoCategorize")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        category_folders: Default::default(),
        global_speed_limit: number("globalSpeedLimit"),
        max_concurrent_downloads: number("maxConcurrentDownloads").unwrap_or(3) as usize,
        default_connections: number("defaultConnections").unwrap_or(8) as u32,
        chunk_size: number("chunkSize").unwrap_or(2 * 1024 * 1024),
        max_retries: number("maxRetries").unwrap_or(5) as u32,
        verify_checksums: settings
            .get("verifyChecksums")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    }
}

// --- events -----------------------------------------------------------------

fn start_event_forwarder(app: &AppHandle) {
    let app_handle = app.clone();
    let state = app.state::<AppState>();
    let engine = state.engine.clone();
    let startup_recovery = state
        .startup_recovery
        .lock()
        .ok()
        .and_then(|mut report| report.take());

    // Speed samples for the renderer graph.
    let speed_app = app.clone();
    let speed_engine = engine.clone();
    tauri::async_runtime::spawn(async move {
        let mut samples: VecDeque<Value> = VecDeque::new();
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let stats = speed_engine.get_stats();
            samples.push_back(json!({
                "t": now_ms(),
                "bytesPerSecond": stats.total_speed
            }));
            while samples.len() > 120 {
                samples.pop_front();
            }
            let payload = json!({ "samples": samples.iter().cloned().collect::<Vec<_>>() });
            let _ = speed_app.emit(EVENT_SPEED_HISTORY, payload);
        }
    });

    tauri::async_runtime::spawn(async move {
        // The renderer subscribes on mount; give it a moment before replaying
        // the startup recovery summary.
        if let Some(report) = startup_recovery {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            let _ = app_handle.emit(EVENT_RECOVERY_REPORT, recovery_event_json(&report));
        }

        let mut events = engine.subscribe();
        loop {
            match events.recv().await {
                Ok(event) => forward_engine_event(&app_handle, &engine, event),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

fn forward_engine_event(app: &AppHandle, engine: &DownloadEngine, event: EngineEvent) {
    match event {
        EngineEvent::Progress(progress) => {
            let _ = app.emit(
                EVENT_DOWNLOAD_PROGRESS,
                json!({
                    "id": progress.id,
                    "downloadedBytes": progress.downloaded_bytes,
                    "fileSize": progress.file_size,
                    "speed": progress.speed,
                    "eta": progress.eta,
                    "chunksComplete": progress.chunks_complete,
                    "chunksTotal": progress.chunks_total,
                    "chunkBitmap": progress.chunk_bitmap,
                    "activeConnections": progress.active_connections
                }),
            );
            emit_stats(app, engine);
        }
        EngineEvent::Status { id, .. } => {
            if let Ok(Some(snapshot)) = engine.get_snapshot(&id) {
                emit_download(app, &snapshot.download);
            }
            emit_stats(app, engine);
        }
        EngineEvent::Finished { id, final_path } => {
            // Resolve metadata after completion. The service swallows every
            // failure, so this can never affect the download itself.
            if let Some(state) = app.try_state::<AppState>() {
                let media = state.media.clone();
                drop(state);
                let media_app = app.clone();
                let media_id = id.clone();
                let media_path = final_path.clone();
                tauri::async_runtime::spawn(async move {
                    if media
                        .resolve_after_download(&media_id, Path::new(&media_path), None)
                        .await
                        .is_some()
                    {
                        let _ = media_app.emit(EVENT_MEDIA_UPDATED, json!({ "id": media_id }));
                    }
                });
            }
            let snapshot = engine.get_snapshot(&id).ok().flatten();
            let (filename, size, checksum, duration_ms) = match snapshot {
                Some(snapshot) => {
                    let download = snapshot.download;
                    let duration = match (download.started_at, download.completed_at) {
                        (Some(started), Some(completed)) => (completed - started).max(0) as u64,
                        _ => 0,
                    };
                    let checksum = download.computed_checksum.map(|value| {
                        let algorithm = download
                            .expected_checksum
                            .map(|spec| serde_json::to_value(spec.algorithm).unwrap_or(Value::Null))
                            .unwrap_or_else(|| json!("sha256"));
                        json!({ "algorithm": algorithm, "value": value })
                    });
                    (
                        download.filename,
                        download.file_size,
                        checksum,
                        duration,
                    )
                }
                None => (String::new(), 0, None, 0),
            };
            let average_speed = if duration_ms > 0 {
                size.saturating_mul(1000) / duration_ms
            } else {
                0
            };
            let _ = app.emit(
                EVENT_DOWNLOAD_FINISHED,
                json!({
                    "id": id,
                    "filename": filename,
                    "finalPath": final_path,
                    "size": size,
                    "durationMs": duration_ms,
                    "averageSpeed": average_speed,
                    "checksum": checksum
                }),
            );
            emit_stats(app, engine);
        }
        EngineEvent::Failed { id, code, message } => {
            let _ = app.emit(
                EVENT_DOWNLOAD_FAILED,
                json!({
                    "id": id,
                    "code": code.as_str(),
                    "message": message,
                    "retryable": matches!(
                        code,
                        ErrorCode::Network
                            | ErrorCode::Timeout
                            | ErrorCode::HttpServerError
                            | ErrorCode::HttpTooManyRequests
                    )
                }),
            );
            emit_stats(app, engine);
        }
        EngineEvent::Removed { id } => {
            let _ = app.emit(EVENT_DOWNLOAD_REMOVED, json!({ "ids": [id] }));
            emit_stats(app, engine);
        }
        EngineEvent::QueueChanged => {
            if let Some(plans) = list_plans(app) {
                let _ = app.emit(EVENT_QUEUE_PLANS_CHANGED, plans);
            }
            emit_stats(app, engine);
        }
        EngineEvent::QueuePlansChanged(plans) => {
            if let Ok(value) = serde_json::to_value(plans) {
                let _ = app.emit(EVENT_QUEUE_PLANS_CHANGED, value);
            }
            emit_stats(app, engine);
        }
    }
}

fn emit_stats(app: &AppHandle, engine: &DownloadEngine) {
    if let Ok(value) = serde_json::to_value(engine.get_stats()) {
        let _ = app.emit(EVENT_ENGINE_STATS, value);
    }
}

fn emit_download(app: &AppHandle, download: &Download) {
    if let Ok(value) = serde_json::to_value(download) {
        let _ = app.emit(EVENT_DOWNLOAD_UPSERTED, value);
    }
}

fn list_plans(app: &AppHandle) -> Option<Value> {
    let state = app.try_state::<AppState>()?;
    let db = state.db.lock().ok()?;
    let plans = QueuePlanRepository::new(&db).list().ok()?;
    serde_json::to_value(plans).ok()
}

fn recovery_event_json(report: &RecoveryReport) -> Value {
    json!({
        "scanned": report.scanned,
        "repaired": report.repaired,
        "bytesRecovered": report.bytes_recovered,
        "durationMs": report.duration_ms,
        "details": report
            .details
            .iter()
            .map(|detail| json!({
                "id": detail.id,
                "action": match detail.action {
                    moth_engine::recovery::RecoveryActionKind::Resumable => "resumable",
                    moth_engine::recovery::RecoveryActionKind::Repaired => "repaired",
                    moth_engine::recovery::RecoveryActionKind::Replanned => "replanned",
                    moth_engine::recovery::RecoveryActionKind::Reset => "reset",
                    moth_engine::recovery::RecoveryActionKind::Orphaned => "orphaned",
                    moth_engine::recovery::RecoveryActionKind::Skipped => "skipped",
                },
                "bytes": detail.bytes_kept,
                "note": detail.note
            }))
            .collect::<Vec<_>>()
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

// --- generic dispatch -------------------------------------------------------

#[tauri::command]
async fn moth_dispatch(
    method: String,
    args: Option<Value>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Value, Value> {
    dispatch(&app, state.inner(), &method, args.unwrap_or(Value::Null)).await
}

async fn dispatch(
    app: &AppHandle,
    state: &AppState,
    method: &str,
    args: Value,
) -> Result<Value, Value> {
    match method {
        // Renderer crashes are invisible inside the webview; forward them to
        // the terminal so the bridge can be debugged from the dev log.
        "moth:diagnostic:renderer-error" => {
            eprintln!("[renderer] {args}");
            Ok(Value::Null)
        }

        // --- downloads: lifecycle ------------------------------------------
        "moth:download:list" => to_value(&state.engine.get_snapshots().map_err(engine_error)?),

        "moth:download:get" => {
            let id = arg_id(&args)?;
            match state.engine.get_snapshot(&id).map_err(engine_error)? {
                Some(snapshot) => to_value(&snapshot),
                None => Ok(Value::Null),
            }
        }

        "moth:download:add" | "moth:download:stage" => {
            // The renderer may send null for optional map fields; the Rust
            // request type wants an absent field or a real map.
            let mut args = args;
            if args.get("headers").is_some_and(Value::is_null) {
                if let Some(object) = args.as_object_mut() {
                    object.remove("headers");
                }
            }
            // A requested media shape (format/quality/audio/subtitles) routes
            // through the video pipeline; a plain URL keeps the direct path.
            let media = media_options_from(&args);
            let request: AddDownloadRequest = serde_json::from_value(args).map_err(|error| {
                invalid_argument(format!("Invalid addDownload request: {error}"))
            })?;
            let download = match media {
                Some(options) => state
                    .engine
                    .add_media(request, options)
                    .map_err(engine_error)?,
                None => state.engine.add(request).map_err(engine_error)?,
            };
            emit_download(app, &download);
            emit_stats(app, &state.engine);
            Ok(json!({
                "id": download.id,
                "filename": download.filename,
                "fileSize": download.file_size,
                "acceptRanges": download.accept_ranges
            }))
        }

        "moth:download:pause" => {
            let id = arg_id(&args)?;
            let download = state.engine.pause(&id).map_err(engine_error)?;
            emit_download(app, &download);
            emit_stats(app, &state.engine);
            to_value(&download)
        }

        "moth:download:resume" => {
            let id = arg_id(&args)?;
            let download = state.engine.resume(&id).map_err(engine_error)?;
            emit_download(app, &download);
            emit_stats(app, &state.engine);
            to_value(&download)
        }

        "moth:download:cancel" => {
            let id = arg_id(&args)?;
            let download = state.engine.cancel(&id).map_err(engine_error)?;
            emit_download(app, &download);
            emit_stats(app, &state.engine);
            to_value(&download)
        }

        "moth:download:retry" => {
            let id = arg_id(&args)?;
            let download = state.engine.retry(&id).map_err(engine_error)?;
            emit_download(app, &download);
            emit_stats(app, &state.engine);
            to_value(&download)
        }

        "moth:download:remove" => {
            let id = arg_id(&args)?;
            let delete_file = args
                .get("deleteFile")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            state
                .engine
                .remove(&id, delete_file)
                .await
                .map_err(engine_error)?;
            let _ = app.emit(EVENT_DOWNLOAD_REMOVED, json!({ "ids": [id] }));
            emit_stats(app, &state.engine);
            Ok(json!({ "removed": [id] }))
        }

        "moth:download:pauseAll" => {
            state.engine.pause_all();
            emit_stats(app, &state.engine);
            to_value(&state.engine.get_snapshots().map_err(engine_error)?)
        }

        "moth:download:resumeAll" => {
            state.engine.resume_all();
            emit_stats(app, &state.engine);
            to_value(&state.engine.get_snapshots().map_err(engine_error)?)
        }

        "moth:download:clearCompleted" => {
            let removed = state.engine.clear_completed().map_err(engine_error)?;
            let _ = app.emit(EVENT_DOWNLOAD_REMOVED, json!({ "ids": removed }));
            emit_stats(app, &state.engine);
            Ok(json!({ "removed": removed }))
        }

        "moth:download:setPriority" => {
            let id = arg_id(&args)?;
            let priority = args.get("priority").and_then(Value::as_i64).unwrap_or(0);
            let download = state.engine.set_priority(&id, priority).map_err(engine_error)?;
            emit_download(app, &download);
            to_value(&download)
        }

        "moth:download:setSpeedLimit" => {
            let id = arg_id(&args)?;
            let limit = args.get("speedLimit").and_then(Value::as_u64);
            let download = state.engine.set_speed_limit(&id, limit).map_err(engine_error)?;
            emit_download(app, &download);
            to_value(&download)
        }

        "moth:download:reorder" => {
            let ordered: Vec<String> = args
                .get("orderedIds")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default();
            state.engine.reorder(&ordered).map_err(engine_error)?;
            Ok(Value::Null)
        }

        "moth:engine:rescan" => {
            let id = args.get("id").and_then(Value::as_str);
            let report = state.engine.rescan(id).await.map_err(engine_error)?;
            let details: Vec<Value> = report
                .details
                .iter()
                .map(|action| {
                    json!({
                        "id": action.id,
                        "action": format!("{:?}", action.action).to_lowercase(),
                        "bytesKept": action.bytes_kept,
                        "chunksKept": action.chunks_kept,
                        "chunksReset": action.chunks_reset,
                        "note": action.note
                    })
                })
                .collect();
            Ok(json!({
                "scanned": report.scanned,
                "repaired": report.repaired,
                "bytesRecovered": report.bytes_recovered,
                "durationMs": report.duration_ms,
                "details": details
            }))
        }

        "moth:settings:set" => {
            // The renderer sends a partial AppSettings object. Shallow merge is
            // enough: every leaf the UI edits is a top-level key, and nested
            // objects (category folders) are sent whole.
            let merged = {
                let mut settings = state
                    .settings
                    .lock()
                    .map_err(|_| internal("Settings lock poisoned"))?;
                *settings = merge_settings(Some(args), settings.clone());
                settings.clone()
            };
            {
                let db = state
                    .db
                    .lock()
                    .map_err(|_| internal("Database lock poisoned"))?;
                SettingsRepository::new(&db)
                    .set_json(SETTINGS_KEY, &merged)
                    .map_err(db_error)?;
            }
            let download_dir = merged
                .get("downloadDirectory")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            state.engine.set_settings(transfer_settings(&merged, &download_dir));
            let _ = state
                .engine
                .set_global_speed_limit(merged.get("globalSpeedLimit").and_then(Value::as_u64));
            let _ = app.emit(EVENT_SETTINGS_CHANGED, merged.clone());
            Ok(merged)
        }

        // --- settings & engine --------------------------------------------
        "moth:settings:get" => state
            .settings
            .lock()
            .map(|settings| settings.clone())
            .map_err(|_| internal("Settings lock poisoned")),

        // --- media metadata -------------------------------------------------
        "moth:app:getMediaMetadata" => {
            let id = arg_id(&args)?;
            match state.media.get_view(&id) {
                Some(view) => to_value(&view),
                None => Ok(Value::Null),
            }
        }

        "moth:app:setMediaMetadata" => {
            let id = arg_id(&args)?;
            let patch: MediaMetadataPatch = serde_json::from_value(
                args.get("patch").cloned().unwrap_or_else(|| json!({})),
            )
            .map_err(|error| invalid_argument(format!("Invalid metadata patch: {error}")))?;
            match state.media.apply_manual_edit(&id, &patch) {
                Some(view) => {
                    let _ = app.emit(EVENT_MEDIA_UPDATED, json!({ "id": id }));
                    to_value(&view)
                }
                None => Ok(Value::Null),
            }
        }

        "moth:app:writeMediaTags" => {
            let id = arg_id(&args)?;
            let path = {
                let db = state
                    .db
                    .lock()
                    .map_err(|_| internal("Database lock poisoned"))?;
                let row = DownloadRepository::new(&db)
                    .get(&id)
                    .map_err(db_error)?
                    .ok_or_else(|| invalid_argument("Unknown download"))?;
                row.final_path.unwrap_or(row.temp_path)
            };
            let outcome = MediaWriteOutcome::from(state.media.write_to_file(&id, Path::new(&path)));
            let _ = app.emit(EVENT_MEDIA_UPDATED, json!({ "id": id }));
            to_value(&outcome)
        }

        "moth:engine:stats" => to_value(&state.engine.get_stats()),

        // --- Hugging Face ---------------------------------------------------
        // Metadata only: inspection never fetches file bytes and never accepts
        // a repository agreement on the user's behalf.
        "moth:huggingFace:inspect" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_argument("A Hugging Face url is required"))?;
            let fetcher = ReqwestJsonFetcher::new().map_err(engine_error)?;
            let inspection = inspect_hugging_face(&fetcher, url, None)
                .await
                .map_err(engine_error)?;
            to_value(&inspection)
        }

        // No OS-vault token store in the Rust rewrite yet. Report a
        // disconnected account so the panel can still browse public repos.
        "moth:huggingFace:status" => Ok(json!({
            "connected": false,
            "username": null,
            "tokenType": null,
            "validatedAt": null,
            "persisted": false,
            "message": null
        })),

        "moth:queuePlan:list" => {
            let plans = {
                let db = state.db.lock().map_err(|_| internal("Database lock poisoned"))?;
                QueuePlanRepository::new(&db).list().map_err(db_error)?
            };
            to_value(&plans)
        }

        "moth:engine:recover" => {
            let report = state.engine.rescan(None).await.map_err(engine_error)?;
            let payload = recovery_event_json(&report);
            let _ = app.emit(EVENT_RECOVERY_REPORT, payload.clone());
            Ok(payload)
        }

        _ => Err(not_implemented()),
    }
}

fn arg_id(args: &Value) -> Result<String, Value> {
    args.get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| invalid_argument("Missing or invalid argument: id"))
}

fn to_value<T: serde::Serialize>(value: &T) -> Result<Value, Value> {
    serde_json::to_value(value).map_err(|error| internal(error.to_string()))
}

fn engine_error(error: EngineError) -> Value {
    json!({
        "code": error.code.as_str(),
        "message": error.message,
        "retryable": error.retryable,
        "httpStatus": error.http_status
    })
}

/// Extracts the optional media shape from a renderer add request.
fn media_options_from(args: &Value) -> Option<MediaRequestOptions> {
    let format = args.get("format").and_then(Value::as_str)?;
    let format = if format == "audio" {
        VideoCaptureFormat::Audio
    } else {
        VideoCaptureFormat::Video
    };
    let video_quality = args.get("videoQuality").and_then(Value::as_u64).unwrap_or(720) as u32;
    let audio_format = match args.get("audioFormat").and_then(Value::as_str) {
        Some("mp3") => AudioOutputFormat::Mp3,
        _ => AudioOutputFormat::Source,
    };
    let subtitle_languages: Vec<String> = args
        .get("subtitleLanguages")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let header = |name: &str| {
        args.get("headers")
            .and_then(|headers| headers.get(name))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    Some(MediaRequestOptions {
        format,
        video_quality,
        audio_format,
        subtitle_languages,
        cookies: header("cookie"),
        user_agent: header("user-agent"),
        referer: header("referer"),
        requested_filename: args.get("filename").and_then(Value::as_str).map(str::to_owned),
    })
}

fn db_error(error: moth_db::DbError) -> Value {
    internal(error.to_string())
}

fn invalid_argument(message: impl Into<String>) -> Value {
    json!({
        "code": "PRECONDITION_FAILED",
        "message": message.into(),
        "retryable": false
    })
}

fn internal(message: impl Into<String>) -> Value {
    json!({
        "code": "INTERNAL",
        "message": message.into(),
        "retryable": false
    })
}

fn not_implemented() -> Value {
    json!({
        "code": "PRECONDITION_FAILED",
        "message": "Not implemented in the Rust rewrite yet",
        "retryable": false
    })
}
