//! BitTorrent downloads: one task wrapping one [`TorrentHandle`].
//!
//! Torrent jobs are deliberately separate from the HTTP transfer path. They
//! never touch the chunk map, the global rate limiter or quotas: librqbit
//! verifies pieces and enforces per-torrent caps, and the row's progress is
//! derived from the engine's wanted/verified byte counters.
//!
//! Metainfo is untrusted input. A remote `.torrent` is fetched through
//! [`moth_net::open_file`] bounded to 8 MiB, then staged in the managed
//! sidecar (`<download root>/.moth-torrents/<id>.torrent`) so a retry does not
//! depend on the origin. Imported `.torrent` files arrive through the same
//! sidecar and are checked against the SHA-256 digest embedded in their
//! `moth-torrent-file:` URI.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use moth_core::torrent::{
    MagnetInfo, is_imported_torrent_file_uri, is_torrent_file_url, parse_magnet_uri,
};
use moth_core::{
    Download, DownloadId, DownloadStatus, EngineError, ErrorCode, TransferSettings,
};
use moth_db::{Database, DownloadPatch, DownloadRepository};
use moth_net::{CancelToken, ClientOptions, FileRequest, HttpClient};
use moth_torrent::{
    AddTorrentOptions, MAX_METAINFO_BYTES, TorrentEngine, TorrentEngineConfig, TorrentError,
    TorrentHandle, TorrentProgress, TorrentSource, TorrentStatus,
};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::Mutex as AsyncMutex;
use tracing::debug;

use crate::task::{TaskEvent, TaskProgress, sanitize_filename};

/// Folder under the download root that holds torrent data and metainfo.
pub const METAINFO_DIR: &str = ".moth-torrents";

/// How often a running torrent is sampled, matching the TypeScript task.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

const INTENT_NONE: u8 = 0;
const INTENT_PAUSE: u8 = 1;
const INTENT_CANCEL: u8 = 2;

/// What the engine user asked to do with a running torrent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TorrentIntent {
    /// Keep running (a plain shutdown cancel also lands here).
    None,
    Pause,
    Cancel,
}

/// Shared, atomic intent for one running torrent task.
///
/// The engine's `pause`/`cancel`/`remove` only cancel a [`CancelToken`]; this
/// side-channel tells the task whether to pause, stop or delete the torrent.
#[derive(Clone, Debug)]
pub struct TorrentControl {
    intent: Arc<AtomicU8>,
    delete_data: Arc<AtomicBool>,
}

impl TorrentControl {
    pub fn new() -> Self {
        Self {
            intent: Arc::new(AtomicU8::new(INTENT_NONE)),
            delete_data: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn pause(&self) {
        self.intent.store(INTENT_PAUSE, Ordering::SeqCst);
    }

    /// Cancel the transfer; `delete_data` also removes the downloaded files.
    pub fn cancel(&self, delete_data: bool) {
        self.delete_data.store(delete_data, Ordering::SeqCst);
        self.intent.store(INTENT_CANCEL, Ordering::SeqCst);
    }

    pub fn intent(&self) -> TorrentIntent {
        match self.intent.load(Ordering::SeqCst) {
            INTENT_PAUSE => TorrentIntent::Pause,
            INTENT_CANCEL => TorrentIntent::Cancel,
            _ => TorrentIntent::None,
        }
    }

    pub fn delete_data(&self) -> bool {
        self.delete_data.load(Ordering::SeqCst)
    }
}

impl Default for TorrentControl {
    fn default() -> Self {
        Self::new()
    }
}

/// Everything a torrent task needs from the engine. Cloned per task.
#[derive(Clone)]
pub struct TorrentContext {
    pub db: Arc<StdMutex<Database>>,
    pub settings: TransferSettings,
    pub http: Arc<HttpClient>,
    /// Lazily created torrent engine, shared by every torrent task.
    pub engine: Arc<AsyncMutex<Option<TorrentEngine>>>,
    /// Torrents stopped by a pause or a failure, kept so a later `remove` can
    /// release their file handles and delete their data.
    pub parked: Arc<StdMutex<HashMap<DownloadId, TorrentHandle>>>,
    pub cancel: CancelToken,
    pub emit: UnboundedSender<TaskEvent>,
    pub control: TorrentControl,
}

/// Where a torrent's data lives: the per-download directory.
pub fn torrent_download_dir(settings: &TransferSettings, id: &str) -> PathBuf {
    settings.download_directory.join(METAINFO_DIR).join(id)
}

/// Where a torrent's staged metainfo lives.
pub fn torrent_metainfo_path(settings: &TransferSettings, id: &str) -> PathBuf {
    settings
        .download_directory
        .join(METAINFO_DIR)
        .join(format!("{id}.torrent"))
}

/// Start (once) and return the shared BitTorrent engine.
///
/// The session listens on an ephemeral TCP port and keeps its DHT state in
/// memory. Per-torrent limits are applied when each torrent is added, so the
/// session itself stays unlimited.
pub async fn ensure_torrent_engine(
    slot: &AsyncMutex<Option<TorrentEngine>>,
    settings: &TransferSettings,
) -> Result<TorrentEngine, EngineError> {
    let mut guard = slot.lock().await;
    if let Some(engine) = guard.as_ref() {
        return Ok(engine.clone());
    }
    let root = &settings.download_directory;
    if root.as_os_str().is_empty() {
        return Err(EngineError::new(
            ErrorCode::PreconditionFailed,
            "The download directory is not configured; cannot start the torrent engine",
        ));
    }
    let mut config = TorrentEngineConfig::new(root);
    config.metainfo_dir = Some(root.join(METAINFO_DIR));
    config.listen_port = Some(0);
    let engine = TorrentEngine::new(config).await.map_err(torrent_error)?;
    *guard = Some(engine.clone());
    Ok(engine)
}

/// Converts a torrent engine failure into the application's stable error shape.
pub fn torrent_error(error: TorrentError) -> EngineError {
    let code = error.error_code();
    let retryable = error.retryable();
    EngineError::new(code, error.to_string()).retryable(retryable)
}

/// How a monitored torrent stopped.
enum MonitorEnd {
    Completed(TorrentProgress),
    Paused,
    Canceled,
}

/// One BitTorrent transfer for a persisted download row.
pub struct TorrentTask {
    ctx: TorrentContext,
    download: Download,
    running: bool,
}

impl TorrentTask {
    pub fn new(ctx: TorrentContext, download: Download) -> Self {
        Self {
            ctx,
            download,
            running: false,
        }
    }

    pub fn id(&self) -> &str {
        &self.download.id
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Runs the torrent until it completes, pauses, fails or is canceled.
    ///
    /// A completion stops the torrent immediately: Moth never seeds.
    pub async fn run(&mut self) -> Result<(), EngineError> {
        if self.running {
            return Err(EngineError::new(
                ErrorCode::Internal,
                "Torrent task is already running",
            ));
        }
        self.running = true;
        let outcome = self.run_inner().await;
        self.running = false;
        outcome
    }

    async fn run_inner(&mut self) -> Result<(), EngineError> {
        let id = self.download.id.clone();
        let magnet = parse_magnet_uri(&self.download.url);
        if magnet.is_none()
            && !is_torrent_file_url(&self.download.url)
            && !is_imported_torrent_file_uri(&self.download.url)
        {
            return Err(precondition(
                "Invalid BitTorrent magnet or .torrent source",
            ));
        }

        let directory = self.torrent_directory();
        tokio::fs::create_dir_all(&directory).await?;
        let engine = ensure_torrent_engine(&self.ctx.engine, &self.ctx.settings).await?;
        let source = self.resolve_source(&engine, magnet).await?;
        let options = AddTorrentOptions {
            download_id: Some(id.clone()),
            // The engine validates the saved selection against the real file
            // list and rejects a mismatch instead of silently changing it.
            files: self.download.torrent_files.clone(),
            download_limit: self.download.speed_limit,
            upload_limit: self.download.upload_speed_limit,
            paused: true,
            sub_folder: Some(format!("{METAINFO_DIR}/{id}")),
            // Resuming a torrent reuses the files already on disk.
            overwrite: true,
            peer_limit: None,
        };
        let handle = engine.add(source, options).await.map_err(torrent_error)?;
        // The running task owns the handle now; any parked copy is stale.
        self.take_parked();

        self.mark_started()?;
        handle.resume().await.map_err(torrent_error)?;

        match self.monitor(&handle).await {
            Ok(MonitorEnd::Completed(progress)) => {
                handle.stop().await.map_err(torrent_error)?;
                self.complete(&progress)?;
                // Detach from the session so its file handles cannot block a
                // later delete; the downloaded data stays on disk.
                if let Err(error) = handle.remove(false).await {
                    debug!(id = %self.download.id, error = %error, "Could not detach completed torrent");
                }
                Ok(())
            }
            Ok(MonitorEnd::Paused) => {
                handle.pause().await.map_err(torrent_error)?;
                self.park(&handle);
                if self.ctx.control.intent() == TorrentIntent::Pause {
                    self.set_status(DownloadStatus::Paused)?;
                    Ok(())
                } else {
                    // Shutdown / pause-all: leave the row paused for the
                    // engine's terminal-state handler.
                    Err(EngineError::paused())
                }
            }
            Ok(MonitorEnd::Canceled) => {
                let delete_data = self.ctx.control.delete_data();
                let result = handle.remove(delete_data).await;
                self.take_parked();
                result.map_err(torrent_error)?;
                Err(EngineError::canceled())
            }
            Err(error) => {
                // Keep verified pieces for a retry; just stop the transfer.
                let _ = handle.stop().await;
                self.park(&handle);
                Err(error)
            }
        }
    }

    /// Keeps a stopped handle so `remove` can release its file handles.
    fn park(&self, handle: &TorrentHandle) {
        if let Ok(mut parked) = self.ctx.parked.lock() {
            parked.insert(self.download.id.clone(), handle.clone());
        }
    }

    fn take_parked(&self) -> Option<TorrentHandle> {
        self.ctx
            .parked
            .lock()
            .ok()
            .and_then(|mut parked| parked.remove(&self.download.id))
    }

    /// Loads (or fetches and stages) the metainfo for this download.
    async fn resolve_source(
        &self,
        engine: &TorrentEngine,
        magnet: Option<MagnetInfo>,
    ) -> Result<TorrentSource, EngineError> {
        if let Some(magnet) = magnet {
            // The engine rejects v2-only magnets itself; hybrid magnets work.
            return Ok(TorrentSource::Magnet(magnet.uri));
        }

        let sidecar = engine.metainfo_path(&self.download.id).map_err(torrent_error)?;
        let bytes = if is_imported_torrent_file_uri(&self.download.url) {
            let path = sidecar.ok_or_else(|| {
                precondition("The selected .torrent file is not staged; choose the file again")
            })?;
            let bytes = tokio::fs::read(&path).await.map_err(|_| {
                precondition("The selected .torrent file data is missing; choose the file again")
            })?;
            verify_imported_metainfo(&self.download.url, &bytes)?;
            bytes
        } else if let Some(path) = sidecar.filter(|path| path.exists()) {
            tokio::fs::read(&path).await?
        } else {
            let bytes = fetch_metainfo(&self.ctx.http, &self.download.url, &self.ctx.cancel).await?;
            engine
                .store_metainfo(&self.download.id, &bytes)
                .map_err(torrent_error)?;
            bytes
        };
        Ok(TorrentSource::TorrentFileBytes(bytes))
    }

    async fn monitor(&self, handle: &TorrentHandle) -> Result<MonitorEnd, EngineError> {
        let mut last_status: Option<DownloadStatus> = None;
        loop {
            if self.ctx.cancel.is_cancelled() {
                return Ok(match self.ctx.control.intent() {
                    TorrentIntent::Cancel => MonitorEnd::Canceled,
                    _ => MonitorEnd::Paused,
                });
            }
            let progress = handle.progress();
            match progress.status {
                TorrentStatus::Error => {
                    return Err(EngineError::new(
                        ErrorCode::Internal,
                        format!(
                            "Torrent failed: {}",
                            progress.error.unwrap_or_else(|| "unknown error".into())
                        ),
                    ));
                }
                TorrentStatus::Completed => return Ok(MonitorEnd::Completed(progress)),
                TorrentStatus::Paused if progress.is_complete() => {
                    return Ok(MonitorEnd::Completed(progress));
                }
                TorrentStatus::Paused => {
                    return Err(precondition(
                        "The torrent stopped before it completed",
                    ));
                }
                TorrentStatus::Checking | TorrentStatus::Downloading => {}
            }
            let status = match progress.status {
                TorrentStatus::Checking => DownloadStatus::Connecting,
                _ => DownloadStatus::Downloading,
            };
            self.persist_progress(&progress, status, last_status != Some(status))?;
            last_status = Some(status);
            tokio::select! {
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
                _ = self.ctx.cancel.cancelled() => {}
            }
        }
    }

    fn mark_started(&self) -> Result<(), EngineError> {
        let started_at = self.download.started_at.unwrap_or_else(now_ms);
        self.patch(
            &DownloadPatch::new()
                .status(DownloadStatus::Connecting)
                .error(None, None)
                .started_at(Some(started_at)),
        )?;
        self.emit_status(DownloadStatus::Connecting);
        Ok(())
    }

    /// Persists progress and emits the same events the HTTP task uses.
    ///
    /// `wanted_size` is the torrent's file size and `downloaded` its verified
    /// wanted bytes, so a partial file selection reports a coherent total.
    fn persist_progress(
        &self,
        progress: &TorrentProgress,
        status: DownloadStatus,
        status_changed: bool,
    ) -> Result<(), EngineError> {
        let total = progress.wanted_size;
        let downloaded = progress.downloaded.min(total);
        self.patch(
            &DownloadPatch::new()
                .status(status)
                .file_size(total)
                .downloaded_bytes(downloaded)
                .filename(&self.display_name(progress)),
        )?;
        if status_changed {
            self.emit_status(status);
        }
        let _ = self.ctx.emit.send(TaskEvent::Progress(TaskProgress {
            id: self.download.id.clone(),
            downloaded_bytes: downloaded,
            file_size: total,
            speed: progress.download_rate,
            eta: None,
            chunks_complete: 0,
            chunks_total: 0,
            chunk_bitmap: Vec::new(),
            active_connections: u32::try_from(progress.peers).unwrap_or(u32::MAX),
        }));
        Ok(())
    }

    /// Marks the row completed. The per-download directory is the final path,
    /// mirroring the TypeScript `resolveWithin(download.tempPath, '.')`.
    fn complete(&self, progress: &TorrentProgress) -> Result<(), EngineError> {
        let final_path = self.download.temp_path.clone();
        let total = progress.wanted_size;
        let started_at = self.download.started_at.unwrap_or_else(now_ms);
        self.patch(
            &DownloadPatch::new()
                .status(DownloadStatus::Completed)
                .filename(&self.display_name(progress))
                .file_size(total)
                .downloaded_bytes(total)
                .final_path(Some(&final_path))
                .computed_checksum(None)
                .completed_at(Some(now_ms()))
                .error(None, None),
        )?;
        self.emit_status(DownloadStatus::Completed);
        let _ = self.ctx.emit.send(TaskEvent::Finished {
            id: self.download.id.clone(),
            final_path,
            size: total,
            duration_ms: now_ms().saturating_sub(started_at).max(0) as u64,
            average_speed: 0,
            checksum: None,
        });
        Ok(())
    }

    fn set_status(&self, status: DownloadStatus) -> Result<(), EngineError> {
        self.patch(&DownloadPatch::new().status(status))?;
        self.emit_status(status);
        Ok(())
    }

    fn emit_status(&self, status: DownloadStatus) {
        let _ = self
            .ctx
            .emit
            .send(TaskEvent::Status {
                id: self.download.id.clone(),
                status,
            });
    }

    fn display_name(&self, progress: &TorrentProgress) -> String {
        if progress.name.is_empty() {
            self.download.filename.clone()
        } else {
            sanitize_filename(&progress.name)
        }
    }

    fn torrent_directory(&self) -> PathBuf {
        if !self.download.temp_path.is_empty() {
            return PathBuf::from(&self.download.temp_path);
        }
        torrent_download_dir(&self.ctx.settings, &self.download.id)
    }

    fn patch(&self, patch: &DownloadPatch) -> Result<(), EngineError> {
        let db = self.ctx.db.lock().map_err(|_| {
            EngineError::new(ErrorCode::Internal, "Database lock poisoned")
        })?;
        DownloadRepository::new(&db)
            .update(&self.download.id, patch)
            .map_err(|error| EngineError::new(ErrorCode::Internal, error.to_string()))
    }
}

/// Fetch a remote `.torrent` through the app's redirect-safe client.
///
/// The body is bounded while streaming, so a hostile server cannot make Moth
/// buffer an unbounded response even when it lies about its length.
async fn fetch_metainfo(
    http: &HttpClient,
    url: &str,
    cancel: &CancelToken,
) -> Result<Vec<u8>, EngineError> {
    let options = ClientOptions {
        cancel: Some(cancel.clone()),
        ..ClientOptions::default()
    };
    let response = http
        .open_file(FileRequest::new(url).with_options(options))
        .await?;
    if response.content_length > MAX_METAINFO_BYTES as u64 {
        return Err(precondition(
            "The remote .torrent file exceeds the 8 MiB size limit",
        ));
    }
    let expected = response.content_length;
    let mut body = response.body;
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = body.next_chunk().await {
        let chunk = chunk?;
        if bytes.len().saturating_add(chunk.len()) > MAX_METAINFO_BYTES {
            return Err(precondition(
                "The remote .torrent file exceeds the 8 MiB size limit",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() || (expected > 0 && bytes.len() as u64 != expected) {
        return Err(EngineError::new(
            ErrorCode::Network,
            "The remote .torrent file was empty or incomplete",
        )
        .retryable(true));
    }
    Ok(bytes)
}

/// Check imported metainfo against the digest embedded in its URI.
fn verify_imported_metainfo(uri: &str, bytes: &[u8]) -> Result<(), EngineError> {
    let expected = uri.rsplit(':').next().unwrap_or_default();
    let digest = hex::encode(Sha256::digest(bytes));
    if bytes.is_empty() || !expected.eq_ignore_ascii_case(&digest) {
        debug!(expected, digest, "Imported torrent metainfo digest mismatch");
        return Err(precondition(
            "The selected .torrent file failed its integrity check; choose it again",
        ));
    }
    Ok(())
}

fn precondition(message: &str) -> EngineError {
    EngineError::new(ErrorCode::PreconditionFailed, message)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}
