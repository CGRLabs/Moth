//! Moth desktop shell: Tauri v2 host for the React renderer.
//!
//! The renderer talks to exactly one generic command, [`moth_dispatch`], using
//! the IPC channel names from the original Electron preload contract. Engine
//! broadcasts are re-emitted as Tauri events with the same `moth:event:*`
//! names the renderer already subscribes to.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use moth_core::job_spec::{self, JobSpecEntry, SpecOptions};
use moth_core::{
    AddDownloadRequest, ChecksumAlgorithm, CreateQueuePlanRequest, Download, DownloadStatus,
    EngineError, ErrorCode, QueuePlanEndAction, QueuePlanMode, QueuePlanStrategy,
    TransferSettings,
};
use moth_db::schema::migrate;
use moth_db::{
    Database, DownloadPatch, DownloadRepository, QueuePlanRepository, SettingsRepository,
};
use moth_engine::checksum::{digest_matches, hash_bytes, hash_file};
use moth_engine::{
    AuthHeaderProvider, DownloadEngine, EngineEvent, MediaRequestOptions, RecoveryReport,
};
use moth_huggingface::{
    hf_download_command_to_job_spec, hugging_face_download_requests,
    inspect as inspect_hugging_face, parse_repo_url, repo_url, HuggingFaceAuthStore, Inspection,
    KeyringSecretStore, ReqwestJsonFetcher,
};
use moth_ingest::extension_install::{
    BrowserId, ExtensionEnv, RegExeWriter, extension_source_dir, extension_status,
    install_extension, prepare_extension_setup, read_extension_identity,
};
use moth_ingest::{
    DEFAULT_INGEST_PORT, IngestConfig, IngestHandle, ensure_token, generate_token,
    start_ingest_server,
};
use moth_ingest::watcher::{DetectedDownload, FolderWatcher, FolderWatcherConfig};
use moth_media_service::{
    MediaMetadataPatch, MediaService, MediaServiceOptions, MediaWriteOutcome,
};
use moth_net::{ClientOptions, FileRequest, Header, HeaderValue, HttpClient};
use moth_torrent::MAX_METAINFO_BYTES;
use moth_video::{
    AudioOutputFormat, EnsureHelpersOptions, HttpHelperSource, PlaylistPreviewOptions,
    StdProcessRunner, VideoCaptureFormat, ensure_yt_dlp_helper, resolve_playlist,
};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;

mod deeplink;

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
const EVENT_DOWNLOAD_LOG: &str = "moth:event:download:log";
const EVENT_LOG_LINE: &str = "moth:event:log:line";
const EVENT_SCHEDULER_FIRED: &str = "moth:event:scheduler:fired";
const EVENT_THEME_CHANGED: &str = "moth:event:theme:changed";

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
    /// Hugging Face token holder backed by the OS credential vault.
    hf_auth: HuggingFaceAuthStore<KeyringSecretStore>,
    /// Shared HTTP client for shell-level probes (thumbnails, HF preflight).
    http: HttpClient,
    paths: AppPaths,
    started_at: u64,
    pending_diagnostic: Mutex<Option<PendingDiagnostic>>,
    /// Loopback ingest endpoint owned by the shell, plus the token it was
    /// started with so a token change restarts it.
    ingest: Mutex<IngestSlot>,
    /// Helper options (yt-dlp/FFmpeg locations and pinned versions), kept so
    /// shell-level resolvers such as playlist preview use the same binaries.
    video_options: EnsureHelpersOptions,
}

#[derive(Default)]
struct IngestSlot {
    handle: Option<IngestHandle>,
    token: Option<String>,
    /// Folder watcher for browser downloads, owned alongside the endpoint.
    watcher: Option<FolderWatcher>,
}

#[derive(Clone)]
struct AppPaths {
    user_data: PathBuf,
    downloads: PathBuf,
    logs: PathBuf,
    database: PathBuf,
    /// Where packaged resources (including the browser extension) live.
    resources: PathBuf,
}

struct PendingDiagnostic {
    id: String,
    content: String,
}

pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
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
            if let Err(error) =
                tauri::async_runtime::block_on(sync_ingest(app.state::<AppState>().inner()))
            {
                eprintln!("Moth: could not sync browser integration: {error}");
            }
            maybe_auto_install_extension(app.state::<AppState>().inner());
            start_event_forwarder(&handle);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![moth_dispatch])
        .build(tauri::generate_context!())
        .expect("error while building Moth");
    app.run(|app_handle, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            // Dropping the handle signals shutdown and aborts the server task.
            if let Some(state) = app_handle.try_state::<AppState>() {
                if let Ok(mut slot) = state.ingest.lock() {
                    slot.handle.take();
                    slot.token = None;
                    // Dropping the watcher stops its worker thread.
                    slot.watcher = None;
                }
            }
        }
    });
}

async fn init_state(
    app: &AppHandle,
) -> Result<AppState, Box<dyn std::error::Error>> {
    // Portable mode: a `portable` marker next to the executable keeps the
    // database, artwork and logs inside that folder instead of AppData, so the
    // whole app can live on a USB stick.
    let executable_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let portable_dir = executable_dir
        .as_ref()
        .filter(|dir| dir.join("portable").exists())
        .map(|dir| dir.join("data"));
    let data_dir = match portable_dir {
        Some(dir) => dir,
        None => app.path().app_data_dir()?,
    };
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
    let video_options = EnsureHelpersOptions {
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
    };
    engine.set_video_options(video_options.clone());
    // The limiter starts unlimited; honour the persisted global cap.
    let _ = engine.set_global_speed_limit(
        settings
            .get("globalSpeedLimit")
            .and_then(Value::as_u64),
    );

    // Fresh connection for metadata reads.
    let metadata_db = Database::open(&db_path)?;

    // Restore the Hugging Face token from the OS vault. An unavailable vault
    // is not fatal: the store simply stays memory-only. Re-attach it to
    // unfinished rows before start() resumes them - the provider lives in
    // memory only, and a gated repo rejects anonymous requests.
    let hf_auth = HuggingFaceAuthStore::new(KeyringSecretStore::new());
    let _ = hf_auth.load();
    if hf_auth.get_token().is_some() {
        let provider = hugging_face_auth_provider(hf_auth.get_token());
        if let Ok(rows) = DownloadRepository::new(&metadata_db).list() {
            for row in rows {
                if row.url.starts_with("https://huggingface.co/")
                    && !matches!(
                        row.status,
                        DownloadStatus::Completed | DownloadStatus::Canceled
                    )
                {
                    engine.set_auth_provider(&row.id, provider.clone());
                }
            }
        }
    }

    let report = engine.start().await?;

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

    // Restore the Hugging Face token from the OS vault is done before
    // `engine.start()` so resumed rows already carry their auth provider.

    let logs_dir = app
        .path()
        .app_log_dir()
        .unwrap_or_else(|_| data_dir.join("logs"));
    // Packaged resources carry the browser extension; in a dev build this is
    // the executable directory, where no extension assets exist yet, so fall
    // back to the checkout (extension_install also probes extension-resources).
    let mut resources_dir = app
        .path()
        .resource_dir()
        .unwrap_or_else(|_| data_dir.clone());
    if !resources_dir.join("browser-extension").is_dir() {
        let dev_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        if dev_root
            .join("extension-resources")
            .join("chrome")
            .join("manifest.json")
            .is_file()
        {
            resources_dir = dev_root;
        }
    }
    let http = HttpClient::new()?;

    Ok(AppState {
        engine,
        media,
        db: Mutex::new(metadata_db),
        settings: Mutex::new(settings),
        startup_recovery: Mutex::new(Some(report)),
        hf_auth,
        http,
        paths: AppPaths {
            user_data: data_dir,
            downloads: download_dir,
            logs: logs_dir,
            database: db_path,
            resources: resources_dir,
        },
        started_at: now_ms(),
        pending_diagnostic: Mutex::new(None),
        ingest: Mutex::new(IngestSlot::default()),
        video_options,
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
        "layout": "moth",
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

fn persist_settings(state: &AppState, settings: &Value) -> Result<(), Value> {
    let db = state
        .db
        .lock()
        .map_err(|_| internal("Database lock poisoned"))?;
    SettingsRepository::new(&db)
        .set_json(SETTINGS_KEY, settings)
        .map_err(db_error)
}

/// Merges one key into the in-memory settings and persists the result.
fn update_settings(state: &AppState, key: &str, value: Value) -> Result<Value, Value> {
    let updated = {
        let mut settings = state
            .settings
            .lock()
            .map_err(|_| internal("Settings lock poisoned"))?;
        if let Some(object) = settings.as_object_mut() {
            object.insert(key.to_string(), value);
        }
        settings.clone()
    };
    persist_settings(state, &updated)?;
    Ok(updated)
}

fn extension_env(state: &AppState) -> ExtensionEnv {
    ExtensionEnv {
        app_data_dir: state.paths.user_data.clone(),
        resources_dir: state.paths.resources.clone(),
        local_app_data: moth_ingest::extension_install::default_local_app_data(),
    }
}

/// Reconciles the loopback ingest server with the persisted settings.
///
/// Starts it when browser integration is enabled, restarts it when the port
/// or token changed, and stops it when disabled. A failed start disables the
/// setting rather than leaving the UI claiming a server that is not running.
async fn sync_ingest(state: &AppState) -> Result<(), Value> {
    // The folder watcher is independent of the HTTP endpoint: it is its own
    // opt-in setting and keeps working when browser integration is off.
    sync_watcher(state)?;
    let settings = state
        .settings
        .lock()
        .map_err(|_| internal("Settings lock poisoned"))?
        .clone();
    let enabled = settings
        .get("browserIntegration")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let requested_port = settings
        .get("ingestPort")
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok())
        .unwrap_or(DEFAULT_INGEST_PORT);
    let stored_token = settings
        .get("ingestToken")
        .and_then(Value::as_str)
        .unwrap_or("");
    let token = ensure_token(stored_token);
    if token != stored_token {
        update_settings(state, "ingestToken", json!(token))?;
    }

    if !enabled {
        let handle = {
            let mut slot = state
                .ingest
                .lock()
                .map_err(|_| internal("Ingest lock poisoned"))?;
            slot.token = None;
            slot.handle.take()
        };
        if let Some(handle) = handle {
            handle.close().await;
        }
        return Ok(());
    }

    let matches_running = {
        let slot = state
            .ingest
            .lock()
            .map_err(|_| internal("Ingest lock poisoned"))?;
        slot.handle.as_ref().map(|handle| handle.port) == Some(requested_port)
            && slot.token.as_deref() == Some(token.as_str())
    };
    if matches_running {
        return Ok(());
    }

    let previous = {
        let mut slot = state
            .ingest
            .lock()
            .map_err(|_| internal("Ingest lock poisoned"))?;
        slot.token = None;
        slot.handle.take()
    };
    if let Some(handle) = previous {
        handle.close().await;
    }

    let extension_id = read_extension_identity(&state.paths.resources)
        .ok()
        .flatten()
        .map(|identity| identity.id);
    match start_ingest_server(IngestConfig {
        port: requested_port,
        token: token.clone(),
        extension_id,
        engine: state.engine.clone(),
        logs_path: Some(state.paths.logs.join("moth.log")),
        on_port: None,
    })
    .await
    {
        Ok(handle) => {
            let actual_port = handle.port;
            {
                let mut slot = state
                    .ingest
                    .lock()
                    .map_err(|_| internal("Ingest lock poisoned"))?;
                slot.handle = Some(handle);
                slot.token = Some(token);
            }
            if actual_port != requested_port {
                // Persist the port actually bound so the UI shows the truth.
                update_settings(state, "ingestPort", json!(actual_port))?;
            }
            Ok(())
        }
        Err(error) => {
            // The token is a secret: log only the engine's message.
            eprintln!("Moth: ingest server could not start: {}", error.message);
            update_settings(state, "browserIntegration", json!(false))?;
            Ok(())
        }
    }
}

/// Reconciles the download-folder watcher with `watchDownloadFolder`.
///
/// Watching is independent of the HTTP endpoint: it is its own opt-in setting
/// and keeps working when browser integration is off.
fn sync_watcher(state: &AppState) -> Result<(), Value> {
    let settings = state
        .settings
        .lock()
        .map_err(|_| internal("Settings lock poisoned"))?
        .clone();
    let enabled = settings
        .get("watchDownloadFolder")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let download_dir = settings
        .get("downloadDirectory")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let desired: Vec<PathBuf> = if enabled {
        download_dir.into_iter().collect()
    } else {
        Vec::new()
    };

    let mut slot = state
        .ingest
        .lock()
        .map_err(|_| internal("Ingest lock poisoned"))?;
    if slot
        .watcher
        .as_ref()
        .is_some_and(|watcher| watcher.folders() == desired.as_slice())
    {
        return Ok(());
    }
    // Dropping stops the worker thread.
    slot.watcher = None;
    if desired.is_empty() {
        return Ok(());
    }
    let engine = state.engine.clone();
    let callback: moth_ingest::watcher::DetectCallback = Arc::new(move |detected| {
        adopt_watched_download(&engine, detected);
    });
    slot.watcher = Some(FolderWatcher::start(
        FolderWatcherConfig {
            enabled: true,
            folders: desired,
            ..FolderWatcherConfig::default()
        },
        callback,
    ));
    Ok(())
}

/// A finished browser download has no recoverable source URL: that lives only
/// in the browser's history database. A `.torrent` file is the one artefact the
/// engine can genuinely adopt, by importing it as a BitTorrent source; for
/// anything else, fabricating a URL would lie about what was downloaded.
fn adopt_watched_download(engine: &DownloadEngine, detected: DetectedDownload) {
    let is_torrent = detected
        .path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("torrent"));
    if !is_torrent {
        eprintln!(
            "Moth: browser download finished at {} ({} bytes); its source URL is only in the browser's history",
            detected.path.display(),
            detected.size
        );
        return;
    }
    let outcome = (|| -> Result<Download, EngineError> {
        let bytes = std::fs::read(&detected.path).map_err(|error| {
            EngineError::new(
                ErrorCode::Internal,
                format!("Could not read {}: {error}", detected.path.display()),
            )
        })?;
        let digest = hash_bytes(&bytes, ChecksumAlgorithm::Sha256);
        engine.add(AddDownloadRequest {
            url: format!("moth-torrent-file:{digest}"),
            torrent_metainfo: Some(base64::engine::general_purpose::STANDARD.encode(&bytes)),
            ..AddDownloadRequest::default()
        })
    })();
    match outcome {
        Ok(download) => eprintln!(
            "Moth: adopted the browser's .torrent download {} as {}",
            detected.path.display(),
            download.id
        ),
        Err(error) => eprintln!(
            "Moth: could not adopt the browser's .torrent download {}: {error}",
            detected.path.display()
        ),
    }
}

/// First-run convenience: register the packaged extension with every detected
/// Chromium browser once, so the user does not have to find the button. The
/// marker records the identity that was registered; a new extension version or
/// ID re-runs it, and no detected browser leaves it armed for the next launch.
fn maybe_auto_install_extension(state: &AppState) {
    let enabled = state
        .settings
        .lock()
        .map(|settings| {
            settings
                .get("browserIntegration")
                .and_then(Value::as_bool)
                .unwrap_or(true)
        })
        .unwrap_or(true);
    if !enabled {
        return;
    }
    let env = extension_env(state);
    let Ok(Some(identity)) = read_extension_identity(&env.resources_dir) else {
        return;
    };
    let marker_path = state.paths.user_data.join("extension-auto-install.json");
    let marker = std::fs::read_to_string(&marker_path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let already = marker.as_ref().is_some_and(|marker| {
        marker.get("extensionId").and_then(Value::as_str) == Some(identity.id.as_str())
            && marker.get("version").and_then(Value::as_str) == Some(identity.version.as_str())
    });
    if already {
        return;
    }
    let mut writer = RegExeWriter::new();
    match install_extension(&env, &[], &mut writer, &|path| path.exists()) {
        Ok(result) => {
            let registered = result.results.iter().filter(|entry| entry.ok).count();
            if registered > 0 {
                let marker = json!({
                    "extensionId": identity.id,
                    "version": identity.version,
                    "registeredAt": now_ms()
                });
                let _ = std::fs::write(&marker_path, marker.to_string());
                eprintln!("Moth: registered the browser extension with {registered} browser(s)");
            }
        }
        Err(error) => eprintln!("Moth: automatic extension registration failed: {error}"),
    }
}

fn transfer_settings(settings: &Value, download_dir: &Path) -> TransferSettings {    let number = |key: &str| settings.get(key).and_then(Value::as_u64);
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
        EngineEvent::SchedulerFired { id, at } => {
            let _ = app.emit(EVENT_SCHEDULER_FIRED, json!({ "id": id, "at": at }));
            emit_log_line(
                app,
                "info",
                "scheduler",
                format!("Scheduled start fired for {id}"),
                Some(json!({ "id": id, "at": at })),
            );
        }
        EngineEvent::DownloadLog { id, line } => {
            let _ = app.emit(EVENT_DOWNLOAD_LOG, json!({ "id": id, "line": line }));
            emit_log_line(
                app,
                "warn",
                "download",
                line,
                Some(json!({ "id": id })),
            );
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

/// Pushes one line to the renderer's log stream. `scope` names the producer
/// ("scheduler", "settings", "download"); `data` carries structured context.
fn emit_log_line(
    app: &AppHandle,
    level: &str,
    scope: &str,
    message: impl Into<String>,
    data: Option<Value>,
) {
    let mut payload = json!({
        "timestamp": now_ms(),
        "level": level,
        "scope": scope,
        "message": message.into(),
    });
    if let Some(data) = data {
        payload["data"] = data;
    }
    let _ = app.emit(EVENT_LOG_LINE, payload);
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

        "moth:download:add" => {
            // A requested media shape (format/quality/audio/subtitles) routes
            // through the video pipeline; a plain URL keeps the direct path.
            let media = media_options_from(&args);
            let request = add_request_from(args)?;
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

        "moth:download:stage" => {
            let request = add_request_from(args)?;
            let download = state.engine.stage_download(request).map_err(engine_error)?;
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

        "moth:download:setUploadSpeedLimit" => {
            let id = arg_id(&args)?;
            let limit = args.get("speedLimit").and_then(Value::as_u64);
            let download = state
                .engine
                .set_upload_speed_limit(&id, limit)
                .map_err(engine_error)?;
            emit_download(app, &download);
            to_value(&download)
        }

        "moth:download:setQuota" => {
            let id = arg_id(&args)?;
            let quota = args.get("quotaBytes").and_then(Value::as_u64);
            let download = state
                .engine
                .set_download_quota(&id, quota)
                .map_err(engine_error)?;
            emit_download(app, &download);
            to_value(&download)
        }

        "moth:download:setStatus" => {
            let id = arg_id(&args)?;
            let status: DownloadStatus = serde_json::from_value(
                args.get("status").cloned().unwrap_or(Value::Null),
            )
            .map_err(|error| invalid_argument(format!("Invalid download status: {error}")))?;
            let download = state.engine.set_status(&id, status).map_err(engine_error)?;
            emit_download(app, &download);
            to_value(&download)
        }

        // --- torrent file views ---------------------------------------------
        // The engine exposes no live file-selection API, so the file list is
        // read from the staged metainfo and a selection change is persisted for
        // the next start of a paused torrent.
        "moth:torrent:getFiles" | "moth:torrent:listFiles" => {
            torrent_files(state, &args).await
        }

        "moth:torrent:setFiles" => torrent_set_files(state, &args).await,

        "moth:torrent:selectFile" => {
            let picked = pick_file(
                app,
                "Choose a .torrent file",
                "BitTorrent files",
                &["torrent"],
            )
            .await?;
            let Some(path) = picked else {
                return Ok(Value::Null);
            };
            let metadata = tokio::fs::metadata(&path)
                .await
                .map_err(|error| invalid_argument(format!("Could not read the .torrent file: {error}")))?;
            if !metadata.is_file()
                || metadata.len() == 0
                || metadata.len() > MAX_METAINFO_BYTES as u64
            {
                return Err(invalid_argument(
                    "The selected .torrent file must be between 1 byte and 8 MiB.",
                ));
            }
            let bytes = tokio::fs::read(&path)
                .await
                .map_err(|error| invalid_argument(format!("Could not read the .torrent file: {error}")))?;
            if bytes.is_empty() || bytes.len() > MAX_METAINFO_BYTES {
                return Err(invalid_argument(
                    "The selected .torrent file must be between 1 byte and 8 MiB.",
                ));
            }
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("download.torrent")
                .to_string();
            let sha256 = hash_bytes(&bytes, ChecksumAlgorithm::Sha256);
            Ok(json!({
                "fileName": file_name,
                "metainfo": base64::engine::general_purpose::STANDARD.encode(&bytes),
                "sha256": sha256
            }))
        }

        // --- download helpers -----------------------------------------------
        "moth:download:verify" => verify_download(state, &args).await,

        "moth:download:moveUp" | "moth:download:moveDown" => {
            let id = arg_id(&args)?;
            let direction = if method.ends_with("moveUp") { -1 } else { 1 };
            move_in_queue(state, &id, direction)
        }

        "moth:download:revealFile" => {
            let id = arg_id(&args)?;
            reveal_download(state, &id, RevealMode::Select)
        }

        "moth:download:openFolder" => {
            let id = arg_id(&args)?;
            reveal_download(state, &id, RevealMode::Folder)
        }

        "moth:download:openFile" => {
            let id = arg_id(&args)?;
            let row = download_row(state, &id)?;
            let Some(row) = row else {
                return Ok(json!(false));
            };
            if row.status != DownloadStatus::Completed {
                return Ok(json!(false));
            }
            let Some(path) = row.final_path.filter(|path| !path.is_empty()) else {
                return Ok(json!(false));
            };
            if !Path::new(&path).exists() {
                return Ok(json!(false));
            }
            open_target(Path::new(&path))?;
            Ok(json!(true))
        }

        // Tauri has no cross-platform file-icon extraction API; the renderer
        // treats `null` as "no icon" and falls back to its extension glyph.
        "moth:download:fileIcon" => {
            let _id = arg_id(&args)?;
            Ok(Value::Null)
        }

        "moth:download:refreshUrl" => {
            let id = arg_id(&args)?;
            let url = arg_str(&args, "url")?;
            let download = state
                .engine
                .refresh_download_url(&id, &url)
                .await
                .map_err(engine_error)?;
            emit_download(app, &download);
            emit_stats(app, &state.engine);
            // The engine does not report its internal decision; retained
            // bytes are the observable evidence that progress was kept.
            let kept_progress = download.downloaded_bytes > 0;
            Ok(json!({
                "download": to_value(&download)?,
                "keptProgress": kept_progress
            }))
        }

        "moth:download:startReview" => {
            let id = arg_id(&args)?;
            let download = state
                .engine
                .start_review_download(&id)
                .await
                .map_err(engine_error)?;
            emit_download(app, &download);
            emit_stats(app, &state.engine);
            to_value(&download)
        }

        "moth:download:reviewRequest" => {
            let id = arg_id(&args)?;
            to_value(&state.engine.get_review_request(&id).map_err(engine_error)?)
        }

        "moth:download:configureReview" => {
            let id = arg_id(&args)?;
            let request = add_request_from(args.get("request").cloned().unwrap_or(Value::Null))?;
            let download = state
                .engine
                .configure_review(&id, request)
                .map_err(engine_error)?;
            emit_download(app, &download);
            to_value(&download)
        }

        "moth:download:preview" => {
            let url = arg_str(&args, "url")?;
            to_value(&state.engine.preview(&url).await.map_err(engine_error)?)
        }

        // --- media previews --------------------------------------------------
        "moth:media:playlistPreview" => {
            let url = arg_str(&args, "url")?;
            let runner = StdProcessRunner::new();
            let helper_source = HttpHelperSource::new().map_err(engine_error)?;
            let helper = ensure_yt_dlp_helper(&helper_source, &runner, &state.video_options)
                .await
                .map_err(engine_error)?;
            let preview = resolve_playlist(
                &runner,
                &helper.yt_dlp_path,
                &url,
                &PlaylistPreviewOptions::default(),
            )
            .await
            .map_err(engine_error)?;
            // Mark entries already present in the download history so the
            // dialog can preselect only new items.
            let known = {
                let db = state
                    .db
                    .lock()
                    .map_err(|_| internal("Database lock poisoned"))?;
                DownloadRepository::new(&db).list().map_err(db_error)?
            };
            let entries: Vec<Value> = preview
                .entries
                .iter()
                .map(|entry| {
                    let already_downloaded = known.iter().any(|row| {
                        row.url == entry.url
                            || row.final_url.as_deref() == Some(entry.url.as_str())
                    });
                    json!({
                        "id": entry.id,
                        "sourceKey": entry.source_key,
                        "title": entry.title,
                        "url": entry.url,
                        "thumbnailUrl": entry.thumbnail_url,
                        "durationSeconds": entry.duration_seconds,
                        "alreadyDownloaded": already_downloaded,
                    })
                })
                .collect();
            Ok(json!({
                "title": preview.title,
                "entries": entries,
                "truncated": preview.truncated,
            }))
        },

        "moth:media:checkDuplicate" => {
            // Media history is not persisted by the Rust rewrite yet; match
            // against existing download rows for the same source URL instead.
            // Advisory only: the caller still lets the user download again.
            let url = arg_str(&args, "url")?;
            let rows = {
                let db = state
                    .db
                    .lock()
                    .map_err(|_| internal("Database lock poisoned"))?;
                DownloadRepository::new(&db).list().map_err(db_error)?
            };
            let needle = url.trim();
            Ok(match rows.iter().find(|row| {
                row.url == needle || row.final_url.as_deref() == Some(needle)
            }) {
                Some(row) => json!({
                    "duplicate": true,
                    "title": row.filename,
                    "filename": row.filename
                }),
                None => json!({ "duplicate": false, "title": null, "filename": null }),
            })
        }

        "moth:media:playlistThumbnail" | "moth:app:getPlaylistThumbnail" => {
            let url = arg_str(&args, "url")?;
            playlist_thumbnail(state, &url).await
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
            let previous_theme = state
                .settings
                .lock()
                .ok()
                .and_then(|settings| {
                    settings
                        .get("theme")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            let merged = {
                let mut settings = state
                    .settings
                    .lock()
                    .map_err(|_| internal("Settings lock poisoned"))?;
                *settings = merge_settings(Some(args), settings.clone());
                settings.clone()
            };
            let merged_theme = merged.get("theme").and_then(Value::as_str);
            if previous_theme.as_deref() != merged_theme
                && let Some(theme) = merged_theme
            {
                let _ = app.emit(EVENT_THEME_CHANGED, json!({ "theme": theme }));
                emit_log_line(app, "info", "settings", format!("Theme changed to {theme}"), None);
            }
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
            sync_ingest(state).await?;
            // A failed ingest start may have disabled the integration.
            let merged = state
                .settings
                .lock()
                .map(|settings| settings.clone())
                .map_err(|_| internal("Settings lock poisoned"))?;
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
            let url = arg_str(&args, "url")?;
            let token = state.hf_auth.get_token();
            let fetcher = ReqwestJsonFetcher::new().map_err(engine_error)?;
            let inspection = inspect_hugging_face(&fetcher, &url, token.as_deref())
                .await
                .map_err(engine_error)?;
            to_value(&inspection)
        }

        "moth:huggingFace:status" => to_value(&state.hf_auth.status()),

        "moth:huggingFace:connect" => {
            let token = arg_str(&args, "token")?;
            let fetcher = ReqwestJsonFetcher::new().map_err(engine_error)?;
            let status = state
                .hf_auth
                .connect(&token, &fetcher)
                .await
                .map_err(engine_error)?;
            to_value(&status)
        }

        "moth:huggingFace:disconnect" => to_value(&state.hf_auth.disconnect()),

        "moth:huggingFace:checkAccess" => {
            let url = arg_str(&args, "url")?;
            if !hugging_face_enabled(state) {
                return Ok(json!({
                    "allowed": false,
                    "message": "Hugging Face integration is disabled in settings"
                }));
            }
            let fetcher = ReqwestJsonFetcher::new().map_err(engine_error)?;
            to_value(&state.hf_auth.check_access(&url, &fetcher).await)
        }

        "moth:huggingFace:download" => {
            let url = arg_str(&args, "url")?;
            let paths = arg_string_array(&args, "paths")?;
            if paths.is_empty() {
                return Err(invalid_argument("Select at least one Hugging Face file"));
            }
            if !hugging_face_enabled(state) {
                return Err(invalid_argument("Hugging Face integration is disabled in settings"));
            }
            let plan = args.get("plan").filter(|value| !value.is_null()).cloned();
            let token = state.hf_auth.get_token();
            let fetcher = ReqwestJsonFetcher::new().map_err(engine_error)?;
            let inspection =
                inspect_hugging_face(&fetcher, &url, token.as_deref())
                    .await
                    .map_err(engine_error)?;
            // A selection may span folders (whole-repo snapshot), so resolve
            // every missing path's folder before building the requests.
            let inspection = complete_inspection(&fetcher, inspection, &paths, token.as_deref()).await?;
            let requests =
                hugging_face_download_requests(&inspection, &paths).map_err(engine_error)?;
            if let Some(first) = requests.first() {
                preflight_hugging_face_file(&state.http, &first.url, token.as_deref()).await?;
            }
            let mut downloads = Vec::with_capacity(requests.len());
            let mut download_ids = Vec::with_capacity(requests.len());
            for request in requests {
                let download = state
                    .engine
                    .add_with_auth(request, hugging_face_auth_provider(token.clone()))
                    .map_err(engine_error)?;
                emit_download(app, &download);
                download_ids.push(download.id.clone());
                downloads.push(json!({
                    "id": download.id,
                    "filename": download.filename,
                    "fileSize": download.file_size,
                    "acceptRanges": download.accept_ranges
                }));
            }
            let plans = match plan {
                Some(mut plan) => {
                    let object = plan.as_object_mut().ok_or_else(|| {
                        invalid_argument("Invalid queue plan request: expected an object")
                    })?;
                    object.insert("downloadIds".to_string(), json!(download_ids));
                    let request: CreateQueuePlanRequest =
                        serde_json::from_value(plan).map_err(|error| {
                            invalid_argument(format!("Invalid queue plan request: {error}"))
                        })?;
                    state.engine.create_queue_plan(request).map_err(engine_error)?
                }
                None => Vec::new(),
            };
            emit_stats(app, &state.engine);
            Ok(json!({ "downloads": downloads, "plans": plans }))
        }

        "moth:huggingFace:openTokenPage" => {
            open_external("https://huggingface.co/settings/tokens")?;
            Ok(Value::Null)
        }

        "moth:huggingFace:openRepo" => {
            let url = arg_str(&args, "url")?;
            let reference = parse_repo_url(&url)
                .ok_or_else(|| invalid_argument("Not a Hugging Face repository URL"))?;
            open_external(&reference.source_url)?;
            Ok(Value::Null)
        }

        // --- AI job specs ---------------------------------------------------
        // An LLM writes a JSON spec; Moth resolves it against the real tree
        // and only then creates the downloads. Nothing pasted executes blind.
        "moth:spec:primer" => Ok(json!(job_spec::ai_primer())),

        "moth:spec:resolve" => {
            let text = arg_str(&args, "spec")?;
            let fetcher = ReqwestJsonFetcher::new().map_err(engine_error)?;
            resolve_job_spec(state, &fetcher, &text).await
        }

        "moth:spec:execute" => {
            let text = arg_str(&args, "spec")?;
            let fetcher = ReqwestJsonFetcher::new().map_err(engine_error)?;
            execute_job_spec(app, state, &fetcher, &text).await
        }


        "moth:queuePlan:list" => {
            let plans = {
                let db = state.db.lock().map_err(|_| internal("Database lock poisoned"))?;
                QueuePlanRepository::new(&db).list().map_err(db_error)?
            };
            to_value(&plans)
        }

        "moth:queuePlan:create" => {
            let request: CreateQueuePlanRequest = serde_json::from_value(args)
                .map_err(|error| invalid_argument(format!("Invalid queue plan request: {error}")))?;
            to_value(&state.engine.create_queue_plan(request).map_err(engine_error)?)
        }

        "moth:queuePlan:cancel" => {
            let id = arg_id(&args)?;
            to_value(&state.engine.cancel_queue_plan(&id).map_err(engine_error)?)
        }

        "moth:queuePlan:remove" => {
            let id = arg_id(&args)?;
            to_value(&state.engine.remove_queue_plan(&id).map_err(engine_error)?)
        }

        // --- window & app ----------------------------------------------------
        "moth:window:action" => {
            let action = arg_str(&args, "action")?;
            let window = app
                .get_webview_window("main")
                .ok_or_else(|| internal("The main window is not available"))?;
            let result = match action.as_str() {
                "minimize" => window.minimize(),
                "maximize" => {
                    if window.is_maximized().unwrap_or(false) {
                        window.unmaximize()
                    } else {
                        window.maximize()
                    }
                }
                "restore" => window.unminimize().and_then(|_| window.set_focus()),
                "hide" => window.hide(),
                "close" => window.close(),
                other => return Err(invalid_argument(format!("Unknown window action: {other}"))),
            };
            result.map_err(|error| internal(format!("Window action failed: {error}")))?;
            Ok(json!(true))
        }

        "moth:app:quit" => {
            app.exit(0);
            Ok(Value::Null)
        }

        "moth:dialog:selectDirectory" => {
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Choose a download folder")
                .to_string();
            let picked = pick_folder(app, &title).await?;
            Ok(picked
                .map(|path| json!(path.to_string_lossy()))
                .unwrap_or(Value::Null))
        }

        "moth:app:paths" => Ok(paths_json(state)),

        "moth:app:info" => Ok(json!({
            "version": app.package_info().version.to_string(),
            "electron": "n/a",
            "chrome": "n/a",
            "node": "n/a",
            "platform": platform_name(),
            "arch": arch_name(),
            "startedAt": state.started_at
        })),

        "moth:app:diskUsage" => Ok(match disk_usage(&state.paths.downloads) {
            Some((total, free)) => json!({ "totalBytes": total, "freeBytes": free }),
            None => Value::Null,
        }),

        "moth:app:ingestInfo" => Ok(ingest_info(state)),

        "moth:app:openLogs" => {
            let logs = state.paths.logs.clone();
            let _ = std::fs::create_dir_all(&logs);
            open_target(&logs)?;
            Ok(json!(true))
        },

        "moth:app:openExtension" => match extension_source_dir(&state.paths.resources) {
            Some(path) => {
                open_target(&path)?;
                Ok(json!(true))
            }
            None => Ok(json!(false)),
        },

        "moth:app:extensionStatus" => {
            let env = extension_env(state);
            tauri::async_runtime::spawn_blocking(move || {
                let mut writer = RegExeWriter::new();
                serde_json::to_value(extension_status(&env, &mut writer, &|path| path.exists()))
            })
            .await
            .map_err(|error| internal(format!("Extension status task failed: {error}")))?
            .map_err(|error| internal(error.to_string()))
        }

        "moth:app:installExtension" => {
            let requested: Vec<BrowserId> = match args.get("browsers") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| {
                        item.as_str().and_then(BrowserId::parse).ok_or_else(|| {
                            invalid_argument("Unknown browser in the extension install request")
                        })
                    })
                    .collect::<Result<_, _>>()?,
                Some(_) => {
                    return Err(invalid_argument("browsers must be an array"));
                }
            };
            let env = extension_env(state);
            let result = tauri::async_runtime::spawn_blocking(move || {
                let mut writer = RegExeWriter::new();
                install_extension(&env, &requested, &mut writer, &|path| path.exists())
            })
            .await
            .map_err(|error| internal(format!("Extension install task failed: {error}")))?;
            match result {
                Ok(result) => to_value(&result),
                Err(error) => Err(invalid_argument(error.to_string())),
            }
        }

        "moth:app:prepareExtensionSetup" => {
            let desktop = app.path().desktop_dir().map_err(|error| {
                internal(format!("Could not locate the Desktop folder: {error}"))
            })?;
            let resources = state.paths.resources.clone();
            let folder = tauri::async_runtime::spawn_blocking(move || {
                prepare_extension_setup(&desktop, &resources)
            })
            .await
            .map_err(|error| internal(format!("Extension setup task failed: {error}")))?
            .map_err(|error| invalid_argument(error.to_string()))?;
            open_target(&folder.join("INSTALL.html"))?;
            Ok(json!(folder.to_string_lossy()))
        }

        "moth:app:regenerateToken" => {
            let running = state
                .ingest
                .lock()
                .map(|slot| slot.handle.is_some())
                .unwrap_or(false);
            if !running {
                return Err(unavailable("Browser integration is not running"));
            }
            // A fresh token invalidates any extension already paired.
            update_settings(state, "ingestToken", json!(generate_token()))?;
            sync_ingest(state).await?;
            Ok(ingest_info(state))
        }

        "moth:deeplink:status" => {
            let exe = std::env::current_exe()
                .map_err(|error| internal(format!("Could not locate the executable: {error}")))?;
            let mut registry = deeplink::RegExeRegistry::new();
            let registered = deeplink::is_registered(&mut registry, &exe)
                .map_err(|error| internal(error))?;
            Ok(json!({ "registered": registered }))
        }

        "moth:deeplink:register" => {
            let exe = std::env::current_exe()
                .map_err(|error| internal(format!("Could not locate the executable: {error}")))?;
            let mut registry = deeplink::RegExeRegistry::new();
            deeplink::register(&mut registry, &exe).map_err(|error| internal(error))?;
            let registered = deeplink::is_registered(&mut registry, &exe)
                .map_err(|error| internal(error))?;
            if registered {
                emit_log_line(
                    app,
                    "info",
                    "deeplink",
                    format!("Registered the {}:// protocol", deeplink::PROTOCOL),
                    None,
                );
            }
            Ok(json!({ "registered": registered }))
        },

        "moth:app:prepareDiagnosticReport" => prepare_diagnostic(state),
        "moth:app:discardDiagnosticReport" => discard_diagnostic(state, &args),
        "moth:app:saveDiagnosticReport" => save_diagnostic(app, state, &args).await,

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

fn arg_str(args: &Value, key: &str) -> Result<String, Value> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| invalid_argument(format!("Missing or invalid argument: {key}")))
}

fn arg_string_array(args: &Value, key: &str) -> Result<Vec<String>, Value> {
    let items = args
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_argument(format!("Missing or invalid argument: {key}")))?;
    items
        .iter()
        .map(|item| {
            item.as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    invalid_argument(format!(
                        "Invalid entry in {key}: expected a non-empty string"
                    ))
                })
        })
        .collect()
}

fn arg_usize_array(args: &Value, key: &str) -> Result<Vec<usize>, Value> {
    let items = args
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_argument(format!("Missing or invalid argument: {key}")))?;
    items
        .iter()
        .map(|item| {
            item.as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| {
                    invalid_argument(format!("Invalid entry in {key}: expected a file index"))
                })
        })
        .collect()
}

/// Parses a renderer add request. The renderer may send null for optional map
/// fields; the Rust request type wants an absent field or a real map.
fn add_request_from(mut args: Value) -> Result<AddDownloadRequest, Value> {
    if args.get("headers").is_some_and(Value::is_null)
        && let Some(object) = args.as_object_mut()
    {
        object.remove("headers");
    }
    serde_json::from_value(args)
        .map_err(|error| invalid_argument(format!("Invalid addDownload request: {error}")))
}

fn hugging_face_enabled(state: &AppState) -> bool {
    state
        .settings
        .lock()
        .map(|settings| {
            settings
                .get("huggingFaceIntegration")
                .and_then(Value::as_bool)
                .unwrap_or(true)
        })
        .unwrap_or(true)
}

/// Resolves every selected path that the first folder listing did not contain
/// by inspecting its parent folder (a selection may span the whole repo).
/// Auth headers for Hugging Face requests. The token is resolved per request
/// and never persisted in the download row or its headers.
fn hugging_face_auth_provider(token: Option<String>) -> AuthHeaderProvider {
    Arc::new(move |url: &str| {
        let mut headers = BTreeMap::new();
        if let Some(token) = &token
            && (url.starts_with("https://huggingface.co/")
                || url.starts_with("http://huggingface.co/"))
        {
            headers.insert("Authorization".to_string(), format!("Bearer {token}"));
        }
        headers
    })
}

async fn complete_inspection(
    fetcher: &ReqwestJsonFetcher,
    mut inspection: Inspection,
    paths: &[String],
    token: Option<&str>,
) -> Result<Inspection, Value> {
    let known = inspection
        .files
        .iter()
        .map(|file| file.path.clone())
        .collect::<HashSet<_>>();
    let missing = paths
        .iter()
        .filter(|path| !known.contains(path.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(inspection);
    }
    let mut folders = HashSet::new();
    for path in missing {
        let folder = path
            .rsplit_once('/')
            .map(|(dir, _)| dir)
            .unwrap_or("")
            .to_string();
        if !folders.insert(folder.clone()) {
            continue;
        }
        if folders.len() > 64 {
            return Err(invalid_argument(
                "Too many Hugging Face folders to resolve for this selection",
            ));
        }
        let mut reference = inspection.repo_ref.clone();
        reference.tree_path = folder;
        let target = repo_url(&reference);
        let listing = inspect_hugging_face(fetcher, &target, token)
            .await
            .map_err(engine_error)?;
        for file in listing.files {
            if !inspection
                .files
                .iter()
                .any(|known| known.path == file.path)
            {
                inspection.files.push(file);
            }
        }
    }
    Ok(inspection)
}

// --- AI job specs -----------------------------------------------------------

/// Resolves a pasted Moth job spec against reality: Hugging Face trees are
/// re-inspected so the preview shows exactly which files will be fetched.
async fn resolve_job_spec(
    state: &AppState,
    fetcher: &ReqwestJsonFetcher,
    text: &str,
) -> Result<Value, Value> {
    let (spec, warnings) = spec_input_to_job_spec(text)?;
    let token = state.hf_auth.get_token();
    let mut jobs = Vec::with_capacity(spec.jobs.len());
    for job in &spec.jobs {
        jobs.push(resolve_spec_job(fetcher, job, token.as_deref()).await?);
    }
    Ok(json!({ "jobs": jobs, "warnings": warnings }))
}

/// The Add dialog accepts two paste shapes: a JSON job spec or a Hugging Face
/// CLI line (`hf download ...` / `huggingface-cli download ...`).
fn spec_input_to_job_spec(text: &str) -> Result<(job_spec::JobSpec, Vec<String>), Value> {
    match hf_download_command_to_job_spec(text).map_err(engine_error)? {
        Some(conversion) => Ok((conversion.spec, conversion.warnings)),
        None => Ok((
            job_spec::parse_job_spec(text).map_err(engine_error)?,
            Vec::new(),
        )),
    }
}

async fn resolve_spec_job(
    fetcher: &ReqwestJsonFetcher,
    job: &JobSpecEntry,
    token: Option<&str>,
) -> Result<Value, Value> {
    let mut warnings = Vec::new();
    let plan_name = job.plan.as_ref().map(|plan| plan.name.clone());

    if parse_repo_url(&job.source).is_some() {
        let inspection = inspect_hugging_face(fetcher, &job.source, token)
            .await
            .map_err(engine_error)?;
        let paths: Vec<String> = inspection
            .files
            .iter()
            .map(|file| file.path.clone())
            .collect();
        let selection = job_spec::select_paths(&paths, &job.select);
        let chosen: HashSet<&str> = selection.selected.iter().map(String::as_str).collect();
        let total_bytes: u64 = inspection
            .files
            .iter()
            .filter(|file| chosen.contains(file.path.as_str()))
            .map(|file| file.size)
            .sum();
        if inspection.truncated {
            warnings.push(
                "The repository listing was truncated; point the source at a folder to narrow it."
                    .to_string(),
            );
        }
        if !inspection.folders.is_empty() && !selection.unmatched_include.is_empty() {
            warnings.push(
                "Nested folders are not listed here; a subfolder URL may match more files."
                    .to_string(),
            );
        }
        for pattern in &selection.unmatched_include {
            warnings.push(format!("include pattern matched nothing: {pattern}"));
        }
        for pattern in &selection.unmatched_focus {
            warnings.push(format!("focus pattern matched nothing: {pattern}"));
        }
        let selected_count = selection.selected.len();
        let mut selected = selection.selected;
        let truncated = selected_count > 500;
        selected.truncate(500);
        return Ok(json!({
            "source": job.source,
            "title": inspection.title,
            "repoUrl": repo_url(&inspection.repo_ref),
            "selected": selected,
            "selectedCount": selected_count,
            "totalBytes": total_bytes,
            "unmatchedInclude": selection.unmatched_include,
            "unmatchedFocus": selection.unmatched_focus,
            "excludedCount": selection.excluded.len(),
            "truncated": truncated || inspection.truncated,
            "planName": plan_name,
            "warnings": warnings,
        }));
    }

    if !job.select.include.is_empty()
        || !job.select.exclude.is_empty()
        || !job.select.focus.is_empty()
    {
        warnings.push(
            "Selection patterns only apply to Hugging Face repositories; the URL is added as one file."
                .to_string(),
        );
    }
    if job.source.starts_with("https://huggingface.co/")
        || job.source.starts_with("http://huggingface.co/")
    {
        warnings.push(
            "This Hugging Face URL is not a model or dataset repository (spaces are not supported yet); it is added as one file."
                .to_string(),
        );
    }
    Ok(json!({
        "source": job.source,
        "title": null,
        "repoUrl": null,
        "selected": [job.source],
        "selectedCount": 1,
        "totalBytes": 0,
        "unmatchedInclude": [],
        "unmatchedFocus": [],
        "excludedCount": 0,
        "truncated": false,
        "planName": plan_name,
        "warnings": warnings,
    }))
}

/// Executes a Moth job spec: resolves every job, creates the downloads and,
/// when the job carries one, its queue plan.
async fn execute_job_spec(
    app: &AppHandle,
    state: &AppState,
    fetcher: &ReqwestJsonFetcher,
    text: &str,
) -> Result<Value, Value> {
    let (spec, _warnings) = spec_input_to_job_spec(text)?;
    let token = state.hf_auth.get_token();
    let mut downloads = Vec::new();
    let mut plans = Vec::new();

    for job in spec.jobs {
        let mut download_ids = Vec::new();
        if parse_repo_url(&job.source).is_some() {
            let inspection = inspect_hugging_face(fetcher, &job.source, token.as_deref())
                .await
                .map_err(engine_error)?;
            let paths: Vec<String> = inspection
                .files
                .iter()
                .map(|file| file.path.clone())
                .collect();
            let selected = job_spec::select_paths(&paths, &job.select).selected;
            if selected.is_empty() {
                return Err(invalid_argument(format!(
                    "The spec selects no files from {}",
                    job.source
                )));
            }
            let inspection =
                complete_inspection(fetcher, inspection, &selected, token.as_deref()).await?;
            let requests =
                hugging_face_download_requests(&inspection, &selected).map_err(engine_error)?;
            if let Some(first) = requests.first() {
                preflight_hugging_face_file(&state.http, &first.url, token.as_deref()).await?;
            }
            for mut request in requests {
                apply_spec_options(&mut request, &job.options);
                let download = state
                    .engine
                    .add_with_auth(request, hugging_face_auth_provider(token.clone()))
                    .map_err(engine_error)?;
                emit_download(app, &download);
                download_ids.push(download.id.clone());
                downloads.push(json!({
                    "id": download.id,
                    "filename": download.filename,
                    "fileSize": download.file_size,
                    "acceptRanges": download.accept_ranges
                }));
            }
        } else {
            let mut request = AddDownloadRequest {
                url: job.source.clone(),
                ..AddDownloadRequest::default()
            };
            apply_spec_options(&mut request, &job.options);
            let download = state.engine.add(request).map_err(engine_error)?;
            emit_download(app, &download);
            download_ids.push(download.id.clone());
            downloads.push(json!({
                "id": download.id,
                "filename": download.filename,
                "fileSize": download.file_size,
                "acceptRanges": download.accept_ranges
            }));
        }

        if let Some(plan) = job.plan {
            let request = CreateQueuePlanRequest {
                name: plan.name,
                download_ids,
                starts_at: plan.starts_at.unwrap_or_else(|| now_ms() as i64),
                duration_minutes: plan.duration_minutes.unwrap_or(60),
                mode: match plan.mode.as_deref() {
                    Some("focus") => QueuePlanMode::Focus,
                    _ => QueuePlanMode::Window,
                },
                strategy: match plan.strategy.as_deref() {
                    Some("smallestFirst") => QueuePlanStrategy::SmallestFirst,
                    _ => QueuePlanStrategy::QueueOrder,
                },
                end_action: match plan.end_action.as_deref() {
                    Some("continue") => QueuePlanEndAction::Continue,
                    _ => QueuePlanEndAction::Pause,
                },
            };
            plans.extend(state.engine.create_queue_plan(request).map_err(engine_error)?);
        }
    }

    emit_stats(app, &state.engine);
    Ok(json!({ "downloads": downloads, "plans": plans }))
}

/// Copies the spec's optional fields onto an add request. The engine still
/// owns containment checks for the destination.
fn apply_spec_options(request: &mut AddDownloadRequest, options: &SpecOptions) {
    if let Some(destination) = &options.destination {
        request.destination = Some(destination.clone());
    }
    if let Some(category) = options.category {
        request.category = Some(category);
    }
    if let Some(connections) = options.connections {
        request.connections = Some(connections);
    }
    if let Some(speed_limit) = options.speed_limit {
        request.speed_limit = Some(speed_limit);
    }
    if let Some(scheduled_start_at) = options.scheduled_start_at {
        request.scheduled_start_at = Some(scheduled_start_at);
    }
}

/// One ranged request for the first selected file, so a permission failure is
/// reported before a batch of doomed download rows is created.
async fn preflight_hugging_face_file(
    http: &HttpClient,
    url: &str,
    token: Option<&str>,
) -> Result<(), Value> {
    let mut options = ClientOptions::new()
        .with_header(Header::from_static("accept"), HeaderValue::from_static("*/*"))
        .with_header(
            Header::from_static("user-agent"),
            HeaderValue::from_static("MothDownloadManager/1.0"),
        )
        .with_timeout(Duration::from_secs(15));
    if let Some(token) = token {
        let value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| invalid_argument("The Hugging Face token contains invalid characters"))?;
        options = options.with_header(Header::from_static("authorization"), value);
    }
    match http.probe_range(url, options).await {
        Ok(_) => Ok(()),
        Err(error) => match error.http_status {
            Some(401 | 403) => Err(invalid_argument(if token.is_some() {
                "Hugging Face denied access. Accept this repository on the website with the same account, then recheck."
            } else {
                "This Hugging Face repository is gated or private. Connect an account that has accepted access."
            })),
            Some(404) => Err(invalid_argument("Hugging Face file not found")),
            _ => Err(engine_error(error)),
        },
    }
}

/// Read-only torrent file list from the staged metainfo.
///
/// The engine exposes no live file view, so per-file `downloaded` is measured
/// from disk and `priority` is always 0. `null` means metadata is not staged
/// yet (magnet links resolve it in the engine's own sidecar, which Moth does
/// not write).
async fn torrent_files(state: &AppState, args: &Value) -> Result<Value, Value> {
    let id = arg_id(args)?;
    let snapshot = state
        .engine
        .get_snapshot(&id)
        .map_err(engine_error)?
        .ok_or_else(|| invalid_argument("Unknown download"))?;
    if !moth_core::torrent::is_torrent_source(&snapshot.download.url) {
        return Err(invalid_argument("Not a BitTorrent download"));
    }
    match state.engine.get_torrent_files(&id).map_err(engine_error)? {
        Some(files) => to_value(&files),
        None => Ok(Value::Null),
    }
}

/// Persists a new file selection. Only a paused torrent accepts one from the
/// UI: the running task keeps the selection it was started with, and the next
/// start reads the saved one.
async fn torrent_set_files(state: &AppState, args: &Value) -> Result<Value, Value> {
    let id = arg_id(args)?;
    let indexes = arg_usize_array(args, "indexes")?;
    if indexes.is_empty() {
        return Err(invalid_argument("Select at least one torrent file"));
    }
    let snapshot = state
        .engine
        .get_snapshot(&id)
        .map_err(engine_error)?
        .ok_or_else(|| invalid_argument("Unknown download"))?;
    let download = snapshot.download;
    if !moth_core::torrent::is_torrent_source(&download.url) {
        return Err(invalid_argument("Not a BitTorrent download"));
    }
    if download.status != DownloadStatus::Paused || state.engine.is_active(&id) {
        return Err(invalid_argument(
            "Pause the torrent before changing its file selection; a running torrent keeps the selection it started with",
        ));
    }
    let updated = state
        .engine
        .set_torrent_files(&id, &indexes)
        .map_err(engine_error)?;
    to_value(&updated)
}

fn download_row(state: &AppState, id: &str) -> Result<Option<Download>, Value> {
    let db = state
        .db
        .lock()
        .map_err(|_| internal("Database lock poisoned"))?;
    DownloadRepository::new(&db).get(id).map_err(db_error)
}

async fn verify_download(state: &AppState, args: &Value) -> Result<Value, Value> {
    let id = arg_id(args)?;
    let Some(row) = download_row(state, &id)? else {
        return Ok(json!({ "outcome": "unavailable" }));
    };
    if row.status != DownloadStatus::Completed
        || moth_core::torrent::is_torrent_source(&row.url)
    {
        return Ok(json!({ "outcome": "unavailable" }));
    }
    let Some(final_path) = row.final_path.clone().filter(|path| !path.is_empty()) else {
        return Ok(json!({ "outcome": "unavailable" }));
    };
    let path = PathBuf::from(final_path);
    if !tokio::fs::metadata(&path)
        .await
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
    {
        return Ok(json!({ "outcome": "unavailable" }));
    }
    let algorithm = row
        .expected_checksum
        .as_ref()
        .map(|spec| spec.algorithm)
        .unwrap_or(ChecksumAlgorithm::Sha256);
    let actual = hash_file(&path, algorithm).await.map_err(engine_error)?;
    let algorithm = serde_json::to_value(algorithm).unwrap_or_else(|_| json!("sha256"));
    Ok(match &row.expected_checksum {
        Some(spec) => json!({
            "outcome": if digest_matches(&actual, &spec.value) { "verified" } else { "mismatch" },
            "algorithm": algorithm,
            "actual": actual,
            "expected": spec.value
        }),
        None => json!({
            "outcome": "unverified",
            "algorithm": algorithm,
            "actual": actual,
            "expected": null
        }),
    })
}

/// Swaps one row with its neighbour, renumbers priorities densely and applies
/// the same order to the engine's queue.
fn move_in_queue(state: &AppState, id: &str, direction: i64) -> Result<Value, Value> {
    let rows = {
        let db = state
            .db
            .lock()
            .map_err(|_| internal("Database lock poisoned"))?;
        DownloadRepository::new(&db).list().map_err(db_error)?
    };
    let Some(index) = rows.iter().position(|row| row.id == id) else {
        return to_value(&rows);
    };
    let target = index as i64 + direction;
    if target < 0 || target as usize >= rows.len() {
        return to_value(&rows);
    }
    let mut ordered = rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>();
    ordered.swap(index, target as usize);
    {
        let db = state
            .db
            .lock()
            .map_err(|_| internal("Database lock poisoned"))?;
        let repository = DownloadRepository::new(&db);
        for (priority, download_id) in ordered.iter().enumerate() {
            repository
                .update(
                    download_id,
                    &DownloadPatch::new().priority(priority as i64),
                )
                .map_err(db_error)?;
        }
    }
    state.engine.reorder(&ordered).map_err(engine_error)?;
    let rows = {
        let db = state
            .db
            .lock()
            .map_err(|_| internal("Database lock poisoned"))?;
        DownloadRepository::new(&db).list().map_err(db_error)?
    };
    to_value(&rows)
}

enum RevealMode {
    Select,
    Folder,
}

fn reveal_download(state: &AppState, id: &str, mode: RevealMode) -> Result<Value, Value> {
    let Some(row) = download_row(state, id)? else {
        return Ok(json!(false));
    };
    let output = row
        .final_path
        .clone()
        .or_else(|| Some(row.temp_path.clone()))
        .unwrap_or_default();
    if output.is_empty() {
        return Ok(json!(false));
    }
    let path = PathBuf::from(&output);
    let torrent = moth_core::torrent::is_torrent_source(&row.url);
    match mode {
        RevealMode::Select => {
            if !path.exists() {
                return Ok(json!(false));
            }
            reveal_target(&path)?;
        }
        RevealMode::Folder => {
            let target = if torrent {
                path
            } else {
                path.parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."))
            };
            open_target(&target)?;
        }
    }
    Ok(json!(true))
}

fn reveal_target(path: &Path) -> Result<(), Value> {
    #[cfg(target_os = "windows")]
    {
        let mut command = std::process::Command::new("explorer.exe");
        command.arg(format!("/select,{}", path.display()));
        command
            .spawn()
            .map(|_| ())
            .map_err(|error| internal(format!("Could not reveal the file: {error}")))
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|error| internal(format!("Could not reveal the file: {error}")))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = path.parent().unwrap_or(path);
        open_target(target)
    }
}

fn open_target(target: &Path) -> Result<(), Value> {
    let mut commands = open::commands(target);
    let Some(command) = commands.first_mut() else {
        return Err(internal("No system opener is available"));
    };
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| internal(format!("Could not open {}: {error}", target.display())))
}

fn open_external(url: &str) -> Result<(), Value> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(invalid_argument("Only http(s) links can be opened"));
    }
    open_target(Path::new(url))
}

async fn pick_file(
    app: &AppHandle,
    title: &str,
    filter_name: &str,
    extensions: &[&str],
) -> Result<Option<PathBuf>, Value> {
    let app = app.clone();
    let title = title.to_string();
    let filter_name = filter_name.to_string();
    let extensions = extensions
        .iter()
        .map(|value| (*value).to_string())
        .collect::<Vec<_>>();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        let extensions = extensions.iter().map(String::as_str).collect::<Vec<_>>();
        app.dialog()
            .file()
            .set_title(title)
            .add_filter(filter_name, &extensions)
            .blocking_pick_file()
    })
    .await
    .map_err(|error| internal(format!("File dialog failed: {error}")))?;
    file_path(picked)
}

async fn pick_folder(app: &AppHandle, title: &str) -> Result<Option<PathBuf>, Value> {
    let app = app.clone();
    let title = title.to_string();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title(title)
            .blocking_pick_folder()
    })
    .await
    .map_err(|error| internal(format!("Folder dialog failed: {error}")))?;
    file_path(picked)
}

fn file_path(
    picked: Option<tauri_plugin_dialog::FilePath>,
) -> Result<Option<PathBuf>, Value> {
    picked
        .map(|path| {
            path.into_path()
                .map_err(|error| invalid_argument(error.to_string()))
        })
        .transpose()
}

/// Fetches a small image URL and inlines it as a data URL. Any failure is
/// `null`: a thumbnail must never block playlist selection.
async fn playlist_thumbnail(state: &AppState, url: &str) -> Result<Value, Value> {
    const MAX_BYTES: usize = 256 * 1024;
    let options = ClientOptions::new()
        .with_header(
            Header::from_static("accept"),
            HeaderValue::from_static("image/avif,image/webp,image/png,image/jpeg"),
        )
        .with_timeout(Duration::from_secs(5));
    let mut response = match state
        .http
        .open_file(FileRequest::new(url).with_options(options))
        .await
    {
        Ok(response) => response,
        Err(_) => return Ok(Value::Null),
    };
    let mime = response
        .headers
        .get(Header::from_static("content-type"))
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(
        mime.as_str(),
        "image/avif" | "image/webp" | "image/png" | "image/jpeg"
    ) || response.content_length > MAX_BYTES as u64
    {
        return Ok(Value::Null);
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.body.next_chunk().await {
        let Ok(chunk) = chunk else {
            return Ok(Value::Null);
        };
        if data.len() + chunk.len() > MAX_BYTES {
            return Ok(Value::Null);
        }
        data.extend_from_slice(&chunk);
    }
    if data.is_empty() {
        return Ok(Value::Null);
    }
    Ok(json!(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&data)
    )))
}

fn paths_json(state: &AppState) -> Value {
    json!({
        "userData": state.paths.user_data.to_string_lossy(),
        "downloads": state.paths.downloads.to_string_lossy(),
        "logs": state.paths.logs.to_string_lossy(),
        "database": state.paths.database.to_string_lossy()
    })
}

fn platform_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

fn arch_name() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
}

/// Free/total bytes on the volume holding `path`. Only Windows is implemented;
/// the contract allows `null` where the information is unavailable.
#[cfg(target_os = "windows")]
fn disk_usage(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory_name: *const u16,
            free_bytes_available: *mut u64,
            total_bytes: *mut u64,
            total_free_bytes: *mut u64,
        ) -> i32;
    }

    let wide = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<u16>>();
    let mut free = 0u64;
    let mut total = 0u64;
    let mut total_free = 0u64;
    let result =
        unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) };
    (result != 0).then_some((total, free))
}

#[cfg(not(target_os = "windows"))]
fn disk_usage(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// Live view of the ingest server for the settings page. The token is part of
/// the renderer contract but is never logged.
fn ingest_info(state: &AppState) -> Value {
    let settings = state
        .settings
        .lock()
        .map(|settings| settings.clone())
        .unwrap_or(Value::Null);
    let slot = state.ingest.lock().ok();
    let running_port = slot
        .as_ref()
        .and_then(|slot| slot.handle.as_ref().map(|handle| handle.port));
    let token = slot
        .as_ref()
        .and_then(|slot| slot.token.clone())
        .or_else(|| {
            settings
                .get("ingestToken")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    json!({
        "enabled": settings.get("browserIntegration").and_then(Value::as_bool).unwrap_or(false),
        "running": running_port.is_some(),
        "port": running_port.unwrap_or_else(|| {
            settings
                .get("ingestPort")
                .and_then(Value::as_u64)
                .and_then(|value| u16::try_from(value).ok())
                .unwrap_or(DEFAULT_INGEST_PORT)
        }),
        "token": token,
        "extensionPath": extension_source_dir(&state.paths.resources)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
        "watchedFolders": slot
            .as_ref()
            .and_then(|slot| slot.watcher.as_ref())
            .map(|watcher| {
                watcher
                    .folders()
                    .iter()
                    .map(|folder| folder.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    })
}

fn prepare_diagnostic(state: &AppState) -> Result<Value, Value> {
    let downloads = {
        let db = state
            .db
            .lock()
            .map_err(|_| internal("Database lock poisoned"))?;
        DownloadRepository::new(&db).list().map_err(db_error)?
    };
    let settings = state
        .settings
        .lock()
        .map(|settings| settings.clone())
        .map_err(|_| internal("Settings lock poisoned"))?;
    let report = json!({
        "generatedAt": now_ms(),
        "app": {
            "version": env!("CARGO_PKG_VERSION"),
            "platform": platform_name(),
            "architecture": arch_name()
        },
        "settings": {
            "maxConcurrentDownloads": settings.get("maxConcurrentDownloads"),
            "defaultConnections": settings.get("defaultConnections"),
            "chunkSize": settings.get("chunkSize"),
            "maxRetries": settings.get("maxRetries"),
            "logLevel": settings.get("logLevel")
        },
        "downloads": downloads
            .iter()
            .map(|download| json!({
                "status": download.status,
                "errorCode": download.error_code.map(|code| code.as_str())
            }))
            .collect::<Vec<_>>()
    });
    let preview = format!(
        "{}\n",
        serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string())
    );
    let id = format!("diagnostic-{}", now_ms());
    {
        let mut pending = state
            .pending_diagnostic
            .lock()
            .map_err(|_| internal("Diagnostic lock poisoned"))?;
        *pending = Some(PendingDiagnostic {
            id: id.clone(),
            content: preview.clone(),
        });
    }
    Ok(json!({ "id": id, "preview": preview }))
}

fn discard_diagnostic(state: &AppState, args: &Value) -> Result<Value, Value> {
    let id = arg_str(args, "id")?;
    let mut pending = state
        .pending_diagnostic
        .lock()
        .map_err(|_| internal("Diagnostic lock poisoned"))?;
    if pending.as_ref().is_some_and(|report| report.id == id) {
        *pending = None;
    }
    Ok(Value::Null)
}

async fn save_diagnostic(
    app: &AppHandle,
    state: &AppState,
    args: &Value,
) -> Result<Value, Value> {
    let id = arg_str(args, "id")?;
    let content = {
        let pending = state
            .pending_diagnostic
            .lock()
            .map_err(|_| internal("Diagnostic lock poisoned"))?;
        match pending.as_ref() {
            Some(report) if report.id == id => report.content.clone(),
            _ => {
                return Err(invalid_argument(
                    "The diagnostic report preview has expired. Generate a new preview before saving.",
                ));
            }
        }
    };
    let app = app.clone();
    let default_name = format!("moth-diagnostics-{}.json", now_ms());
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title("Save Moth diagnostic report")
            .set_file_name(default_name)
            .add_filter("JSON report", &["json"])
            .blocking_save_file()
    })
    .await
    .map_err(|error| internal(format!("Save dialog failed: {error}")))?;
    let Some(path) = file_path(picked)? else {
        return Ok(Value::Null);
    };
    tokio::fs::write(&path, content)
        .await
        .map_err(|error| internal(format!("Could not write the diagnostic report: {error}")))?;
    {
        let mut pending = state
            .pending_diagnostic
            .lock()
            .map_err(|_| internal("Diagnostic lock poisoned"))?;
        if pending.as_ref().is_some_and(|report| report.id == id) {
            *pending = None;
        }
    }
    Ok(json!(path.to_string_lossy()))
}

fn unavailable(message: impl Into<String>) -> Value {
    json!({
        "code": "PRECONDITION_FAILED",
        "message": message.into(),
        "retryable": false
    })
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
        "message": "Not implemented yet",
        "retryable": false
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use moth_ingest::extension_install::RegistryWriter;

    /// Never touches the machine's registry: no writes, no reads.
    struct NoRegistry;

    impl RegistryWriter for NoRegistry {
        fn write_value(&mut self, _key: &str, _name: &str, _value: &str) -> Result<(), String> {
            Err("tests never write to the registry".to_string())
        }

        fn read_value(&mut self, _key: &str, _name: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
    }

    #[test]
    fn packaged_extension_assets_are_discoverable_from_the_checkout() {
        let desktop_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let env = ExtensionEnv {
            app_data_dir: std::env::temp_dir().join("moth-desktop-extension-test"),
            resources_dir: desktop_root.clone(),
            local_app_data: std::env::temp_dir(),
        };
        let identity = read_extension_identity(&env.resources_dir)
            .expect("read extension identity")
            .expect("the checkout ships a packed extension");
        let recorded =
            std::fs::read_to_string(desktop_root.join("extension-resources").join("extension-id.txt"))
                .expect("extension-id.txt");
        assert_eq!(identity.id, recorded.trim());

        let status = extension_status(&env, &mut NoRegistry, &|_: &Path| false);
        assert!(status.supported);
        assert!(status.packaged, "status must report the packaged assets");
        assert_eq!(status.extension_id.as_deref(), Some(identity.id.as_str()));
        assert!(extension_source_dir(&env.resources_dir)
            .is_some_and(|dir| dir.join("manifest.json").is_file()));
    }

    #[test]
    fn spec_options_land_on_the_add_request() {
        let mut request = AddDownloadRequest::default();
        let options = SpecOptions {
            destination: Some("models/example".to_string()),
            category: Some(moth_core::DownloadCategory::Video),
            connections: Some(4),
            speed_limit: Some(1024),
            scheduled_start_at: Some(42),
        };
        apply_spec_options(&mut request, &options);
        assert_eq!(request.destination.as_deref(), Some("models/example"));
        assert_eq!(request.category, Some(moth_core::DownloadCategory::Video));
        assert_eq!(request.connections, Some(4));
        assert_eq!(request.speed_limit, Some(1024));
        assert_eq!(request.scheduled_start_at, Some(42));

        // Absent options never clear what the caller already set.
        let mut existing = AddDownloadRequest {
            destination: Some("keep".to_string()),
            ..AddDownloadRequest::default()
        };
        apply_spec_options(&mut existing, &SpecOptions::default());
        assert_eq!(existing.destination.as_deref(), Some("keep"));
    }
}
