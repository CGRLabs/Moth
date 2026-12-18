//! A single download: probe, plan, transfer with N parallel range workers,
//! verify, and finalise.
//!
//! Durability contract (the reason this file is so careful):
//!
//!   A chunk is only marked `complete` in SQLite *after* its bytes have been
//!   fsync'd to disk. Because the database runs in WAL mode with
//!   `synchronous=FULL`, a committed `complete` row guarantees the bytes are
//!   really on the platter. That single ordering rule is what makes
//!   "resume never restarts from zero" true rather than merely likely.
//!
//!   For in-progress chunks a checkpoint is recorded only after an fsync too,
//!   and on resume the range is rewound by `REWIND_SAFETY_BYTES`. Bytes past a
//!   checkpoint are never trusted, so a torn write cannot leave a hole in the
//!   middle of the file, and re-downloaded data is bounded to ~1 MiB per chunk.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use moth_core::backoff::{compute_backoff_delay, BackoffOptions};
use moth_core::if_range::select_if_range_validator;
use moth_core::planner::{
    choose_chunk_size, choose_connections, completed_bytes, plan_chunks, to_bitmap,
    validate_chunk_map, ConnectionOptions, PlanOptions,
};
use moth_core::rate_limiter::CompositeRateLimiter;
use moth_core::{
    Chunk, ChunkStatus, Download, DownloadCategory, DownloadId, DownloadStatus, EngineError,
    ErrorCode, RemoteMetadata, TransferSettings,
};
use moth_db::{
    ChunkProgressUpdate, ChunkRepository, Database, DownloadPatch, DownloadRepository,
};
use moth_net::{
    CancelToken, ClientOptions, FileRequest, Header, HeaderValue, HttpClient, RangeRequest,
};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::checksum;
use crate::writer::SparseFileWriter;

/// Bytes re-downloaded after a resume to guarantee a clean boundary.
const REWIND_SAFETY_BYTES: u64 = 1024 * 1024;
/// How often in-flight chunk progress is flushed to the database.
const CHECKPOINT_INTERVAL_MS: u64 = 1000;
/// How often speed telemetry is sampled for the UI.
const TELEMETRY_INTERVAL_MS: u64 = 500;

pub type AuthHeaderProvider = Arc<dyn Fn(&str) -> BTreeMap<String, String> + Send + Sync>;

/// Everything a task needs from the engine. Cloned per task.
#[derive(Clone)]
pub struct TaskContext {
    pub db: Arc<StdMutex<Database>>,
    pub settings: TransferSettings,
    pub rate_limiter: Arc<StdMutex<CompositeRateLimiter>>,
    pub http: Arc<HttpClient>,
    /// Cancelled by the engine on shutdown or by the user on pause/cancel.
    pub cancel: CancelToken,
    pub emit: UnboundedSender<TaskEvent>,
    /// Resolves credentials at request time so tokens never enter the row.
    pub auth_headers: Option<AuthHeaderProvider>,
}

#[derive(Debug)]
pub enum TaskEvent {
    Progress(TaskProgress),
    Status { id: DownloadId, status: DownloadStatus },
    Finished {
        id: DownloadId,
        final_path: String,
        size: u64,
        duration_ms: u64,
        average_speed: u64,
        checksum: Option<moth_core::ChecksumSpec>,
    },
    Failed { id: DownloadId, error: EngineError },
    Removed { id: DownloadId },
    /// A line for the per-download log, mirrored to the UI.
    Log { id: DownloadId, line: String },
}

/// Live progress for one active download.
#[derive(Debug, Clone)]
pub struct TaskProgress {
    pub id: DownloadId,
    pub downloaded_bytes: u64,
    pub file_size: u64,
    pub speed: u64,
    pub eta: Option<u64>,
    pub chunks_complete: usize,
    pub chunks_total: usize,
    pub chunk_bitmap: Vec<u8>,
    pub active_connections: u32,
}

/// Exponentially smoothed transfer rate.
struct SpeedMeter {
    last_bytes: u64,
    last_at: Instant,
    rate: f64,
}

impl SpeedMeter {
    fn new() -> Self {
        Self { last_bytes: 0, last_at: Instant::now(), rate: 0.0 }
    }

    fn rebase(&mut self, bytes: u64) {
        self.last_bytes = bytes;
        self.last_at = Instant::now();
    }

    fn update(&mut self, bytes: u64) -> u64 {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_at).as_secs_f64();
        let delta = bytes.saturating_sub(self.last_bytes);
        if elapsed > 0.0 {
            let instant = delta as f64 / elapsed;
            // 0.35 keeps the number responsive without making it jitter.
            self.rate = if self.rate == 0.0 { instant } else { self.rate * 0.65 + instant * 0.35 };
        }
        self.last_bytes = bytes;
        self.last_at = now;
        self.rate.max(0.0) as u64
    }
}

pub struct DownloadTask {
    ctx: TaskContext,
    id: DownloadId,
    download: Download,
    chunks: Vec<Chunk>,
    writer: Option<Arc<AsyncMutex<SparseFileWriter>>>,
    meter: SpeedMeter,
    file_size: u64,
    downloaded_bytes: u64,
    paused: bool,
    quota_reached: bool,
    running: bool,
    /// The server disclosed no size, so the body is written sequentially.
    streaming: bool,
    /// The stream ended at EOF (as opposed to pause, cancel or quota).
    stream_complete: bool,
    started_at: Instant,
}

impl DownloadTask {
    pub fn new(ctx: TaskContext, download: Download) -> Self {
        let id = download.id.clone();
        let file_size = download.file_size;
        let downloaded_bytes = download.downloaded_bytes;
        let mut meter = SpeedMeter::new();
        meter.rebase(downloaded_bytes);
        Self {
            ctx,
            id,
            download,
            chunks: Vec::new(),
            writer: None,
            meter,
            file_size,
            downloaded_bytes,
            paused: false,
            quota_reached: false,
            running: false,
            streaming: false,
            stream_complete: false,
            started_at: Instant::now(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn download(&self) -> &Download {
        &self.download
    }

    /// Graceful pause: workers stop and chunk state is checkpointed and kept.
    pub fn pause(&mut self) {
        if self.paused {
            return;
        }
        self.paused = true;
        self.ctx.cancel.cancel();
    }

    /// Hard cancel: abort and mark for removal.
    pub fn cancel(&mut self) {
        self.paused = true;
        self.ctx.cancel.cancel();
    }

    pub fn destroy(&mut self) {
        self.ctx.cancel.cancel();
    }

    /// Runs the download to completion (or until paused/failed).
    pub async fn run(&mut self) -> Result<(), EngineError> {
        if self.running {
            return Err(EngineError::new(ErrorCode::Internal, "Task is already running"));
        }
        self.running = true;
        {
            let mut limiter = self.lock_limiter()?;
            limiter.set_per_download(&self.id, self.download.speed_limit.map(|value| value as f64));
        }

        let outcome = self.run_inner().await;

        // Closing syncs. Only when that sync succeeds may checkpoint state be
        // persisted; otherwise the last unsynced cursors are deliberately lost.
        let close_synced = match self.writer.clone() {
            Some(writer) => writer.lock().await.close().await,
            None => true,
        };
        self.writer = None;
        if !close_synced {
            warn!("Final writer sync failed for {}; unsynced checkpoints were not persisted", self.id);
        }
        self.running = false;
        outcome
    }

    async fn run_inner(&mut self) -> Result<(), EngineError> {
        self.prepare().await?;
        if self.streaming {
            return self.run_stream().await;
        }
        if self.has_reached_quota() {
            self.stop_for_quota();
            self.set_status(
                DownloadStatus::Paused,
                Some("Download quota reached. Increase or clear the quota to continue."),
            );
        } else {
            self.transfer().await?;
            if self.is_complete() {
                self.finalise().await?;
            } else if self.paused || self.quota_reached || self.ctx.cancel.is_cancelled() {
                self.set_status(
                    DownloadStatus::Paused,
                    self.quota_reached.then_some(
                        "Download quota reached. Increase or clear the quota to continue.",
                    ),
                );
            }
        }
        Ok(())
    }

    // --- preparation ---------------------------------------------------------

    /// Sequential fallback for servers that disclose no size: write the body
    /// straight to the temp file until EOF, then promote it like any download.
    async fn run_stream(&mut self) -> Result<(), EngineError> {
        self.set_status(DownloadStatus::Downloading, None);
        self.stream_transfer().await?;
        if self.stream_complete {
            // The real size is only known now.
            self.file_size = self.downloaded_bytes;
            self.finalise().await
        } else {
            self.set_status(
                DownloadStatus::Paused,
                self.quota_reached.then_some(
                    "Download quota reached. Increase or clear the quota to continue.",
                ),
            );
            Ok(())
        }
    }

    /// Streams the full body into the temp file, honouring the rate limiter,
    /// quota and cancellation. No chunk rows exist for this transfer.
    async fn stream_transfer(&mut self) -> Result<(), EngineError> {
        let request =
            FileRequest::new(self.download.url.clone()).with_options(self.client_options());
        let mut response = self.ctx.http.open_file(request).await?;
        let mut file = tokio::fs::File::create(&self.download.temp_path).await?;
        let mut written = 0_u64;
        let mut last_tick = Instant::now();
        self.stream_complete = false;
        loop {
            let chunk = match response.body.next_chunk().await {
                Some(Ok(chunk)) => chunk,
                Some(Err(error)) => {
                    if self.ctx.cancel.is_cancelled() {
                        break;
                    }
                    return Err(error);
                }
                None => {
                    self.stream_complete = true;
                    break;
                }
            };
            if self.ctx.cancel.is_cancelled() {
                break;
            }
            let mut take = chunk.len() as u64;
            if let Some(quota) = self.download.quota_bytes {
                let remaining = quota.saturating_sub(written);
                if remaining == 0 {
                    self.quota_reached = true;
                    break;
                }
                if take > remaining {
                    take = remaining;
                    self.quota_reached = true;
                }
            }
            if take > 0 {
                let wait = self.lock_limiter()?.reserve(&self.id, take);
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                file.write_all(&chunk[..take as usize]).await?;
                written += take;
                self.downloaded_bytes = written;
            }
            if last_tick.elapsed() >= Duration::from_millis(TELEMETRY_INTERVAL_MS) {
                let speed = self.meter.update(written);
                let _ = self.ctx.emit.send(TaskEvent::Progress(TaskProgress {
                    id: self.id.clone(),
                    downloaded_bytes: written,
                    file_size: 0,
                    speed,
                    eta: None,
                    chunks_complete: 0,
                    chunks_total: 0,
                    chunk_bitmap: Vec::new(),
                    active_connections: 1,
                }));
                last_tick = Instant::now();
            }
            if self.quota_reached {
                break;
            }
        }
        file.sync_all().await?;
        drop(file);
        Ok(())
    }

    async fn prepare(&mut self) -> Result<(), EngineError> {
        let mut stored_chunks = {
            let db = self.lock_db()?;
            ChunkRepository::new(&db)
                .list_by_download(&self.id)
                .map_err(db_error)?
        };
        let has_saved_progress = self.download.downloaded_bytes > 0
            || stored_chunks
                .iter()
                .any(|chunk| chunk.status == ChunkStatus::Complete || chunk.bytes_written > 0);
        let needs_probe =
            self.download.file_size == 0 || !self.download.accept_ranges || has_saved_progress;

        if needs_probe {
            let previous_size = self.download.file_size;
            let previous_accept_ranges = self.download.accept_ranges;
            let previous_validator = select_if_range_validator(
                self.download.etag.as_deref(),
                self.download.last_modified.as_deref(),
            )
            .value;
            self.set_status(DownloadStatus::Connecting, None);
            let metadata = self.probe_with_retry().await?;
            let next_accept_ranges = metadata.accept_ranges;
            let next_validator =
                select_if_range_validator(metadata.etag.as_deref(), metadata.last_modified.as_deref())
                    .value;
            let source_identity_changed = previous_size > 0
                && (metadata.size != Some(previous_size)
                    || next_accept_ranges != previous_accept_ranges
                    || next_validator != previous_validator);
            self.apply_metadata(&metadata).await?;
            if source_identity_changed {
                warn!(id = %self.id, "Remote file identity changed; discarding saved chunk progress");
                let _ = self.ctx.emit.send(TaskEvent::Log {
                    id: self.id.clone(),
                    line: "Remote file identity changed; saved chunk progress discarded"
                        .to_string(),
                });
                self.replan().await?;
                stored_chunks = {
                    let db = self.lock_db()?;
                    ChunkRepository::new(&db)
                        .list_by_download(&self.id)
                        .map_err(db_error)?
                };
            }
        } else if self.download.file_size > 0 {
            self.file_size = self.download.file_size;
        }

        if self.file_size == 0 {
            // A server that discloses no size (chunked responses, generated
            // zips) cannot be range-planned. Stream it sequentially instead:
            // no chunk map and no resume - a retry starts at byte zero, and
            // the row's stale progress is discarded.
            self.streaming = true;
            self.downloaded_bytes = 0;
            {
                let db = self.lock_db()?;
                ChunkRepository::new(&db)
                    .replace_all(&self.id, &[])
                    .map_err(db_error)?;
                DownloadRepository::new(&db)
                    .update(
                        &self.id,
                        &DownloadPatch::new().downloaded_bytes(0).file_size(0),
                    )
                    .map_err(db_error)?;
            }
            self.meter.rebase(0);
            info!(id = %self.id, "Server disclosed no size; using a sequential stream");
            return Ok(());
        }

        // Load or build the chunk map.
        if !stored_chunks.is_empty() {
            let validation = validate_chunk_map(&stored_chunks, self.file_size);
            let single_stream_map = self.download.accept_ranges
                || (stored_chunks.len() == 1
                    && stored_chunks[0].start == 0
                    && stored_chunks[0].end == self.file_size - 1);
            let has_validator = select_if_range_validator(
                self.download.etag.as_deref(),
                self.download.last_modified.as_deref(),
            )
            .value
            .is_some();
            let unverifiable_progress = self.download.accept_ranges
                && !has_validator
                && stored_chunks
                    .iter()
                    .any(|chunk| chunk.status == ChunkStatus::Complete || chunk.bytes_written > 0);
            if validation.valid && single_stream_map && !unverifiable_progress {
                self.downloaded_bytes = completed_bytes(&stored_chunks);
                self.chunks = stored_chunks;
                info!(id = %self.id, chunks = self.chunks.len(), "Reusing chunk map on resume");
            } else {
                warn!(
                    id = %self.id,
                    reason = validation.reason.as_deref().unwrap_or("unverifiable progress"),
                    "Discarding unsafe or invalid chunk map; re-planning"
                );
                self.replan().await?;
            }
        } else {
            self.replan().await?;
        }

        self.meter.rebase(self.downloaded_bytes);

        let mut writer = SparseFileWriter::open(&self.download.temp_path, self.file_size).await?;
        let mut resumed_bytes = 0_u64;
        for chunk in &self.chunks {
            if chunk.status == ChunkStatus::Complete || chunk.bytes_written == 0 {
                continue;
            }
            let resume_at = chunk.bytes_written.saturating_sub(REWIND_SAFETY_BYTES);
            writer.set_cursor(&chunk.id, resume_at);
            resumed_bytes = resumed_bytes.saturating_add(resume_at);
        }
        self.writer = Some(Arc::new(AsyncMutex::new(writer)));
        // Retained resume cursors count as progress: they are bytes already on
        // disk that will not be requested again.
        self.downloaded_bytes = self.downloaded_bytes.saturating_add(resumed_bytes);
        self.meter.rebase(self.downloaded_bytes);

        self.set_status(DownloadStatus::Downloading, None);
        self.persist_progress();
        Ok(())
    }

    async fn probe_with_retry(&self) -> Result<RemoteMetadata, EngineError> {
        let options = self.client_options();
        let mut attempt = 0_u32;
        loop {
            attempt += 1;
            match self.ctx.http.probe(&self.download.url, options.clone()).await {
                Ok(metadata) => return Ok(metadata),
                Err(error) => {
                    if !error.retryable || attempt >= 3 {
                        return Err(error);
                    }
                    let delay = compute_backoff_delay(attempt, &BackoffOptions::default());
                    warn!(attempt, delay, error = %error, "Probe retrying");
                    let _ = self.ctx.emit.send(TaskEvent::Log {
                        id: self.id.clone(),
                        line: format!("Probe retry {attempt} in {delay} ms: {error}"),
                    });
                    self.sleep_cancelable(Duration::from_millis(delay)).await?;
                }
            }
        }
    }

    async fn apply_metadata(&mut self, metadata: &RemoteMetadata) -> Result<(), EngineError> {
        let size = metadata.size.unwrap_or(0);
        self.file_size = size;

        // A name that is only the URL's last segment was never a real name:
        // a redirect from `/download/pc/` to `installer.exe` must keep the
        // extension the operating system needs.
        let derived_from_url = filename_from_url(&self.download.url);
        let filename = if self.download.filename.is_empty()
            || self.download.filename == "download"
            || self.download.filename == derived_from_url
        {
            metadata
                .content_disposition
                .as_deref()
                .and_then(filename_from_content_disposition)
                .or_else(|| Some(filename_from_url(&metadata.final_url)))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| self.download.filename.clone())
        } else {
            self.download.filename.clone()
        };

        let category = category_for(&filename, metadata.content_type.as_deref());
        let (final_path, temp_path) = resolve_destination(
            &self.ctx.settings,
            category,
            &filename,
        )
        .await?;

        let patch = DownloadPatch::new()
            .final_url(Some(&metadata.final_url))
            .file_size(size)
            .accept_ranges(metadata.accept_ranges)
            .etag(metadata.etag.as_deref())
            .last_modified(metadata.last_modified.as_deref())
            .content_type(metadata.content_type.as_deref())
            .filename(&filename)
            .category(category)
            .final_path(Some(&final_path))
            .temp_path(&temp_path);
        {
            let db = self.lock_db()?;
            DownloadRepository::new(&db)
                .update(&self.id, &patch)
                .map_err(db_error)?;
        }
        self.download.final_url = Some(metadata.final_url.clone());
        self.download.file_size = size;
        self.download.accept_ranges = metadata.accept_ranges;
        self.download.etag = metadata.etag.clone();
        self.download.last_modified = metadata.last_modified.clone();
        self.download.content_type = metadata.content_type.clone();
        self.download.filename = filename;
        self.download.category = category;
        self.download.final_path = Some(final_path);
        self.download.temp_path = temp_path;
        info!(id = %self.id, size, accept_ranges = metadata.accept_ranges, "Applied remote metadata");
        Ok(())
    }

    async fn replan(&mut self) -> Result<(), EngineError> {
        let chunk_size = if self.download.accept_ranges {
            choose_chunk_size(self.file_size, Some(self.ctx.settings.chunk_size))
        } else {
            self.file_size
        };
        let chunks = plan_chunks(&PlanOptions {
            download_id: self.id.clone(),
            file_size: self.file_size,
            desired_chunk_size: Some(chunk_size),
            max_chunks: None,
            now: None,
        })?;
        {
            let db = self.lock_db()?;
            ChunkRepository::new(&db)
                .replace_all(&self.id, &chunks)
                .map_err(db_error)?;
        }
        self.chunks = chunks;
        self.downloaded_bytes = 0;
        info!(id = %self.id, chunks = self.chunks.len(), chunk_size, "Planned chunk map");
        Ok(())
    }

    // --- transfer ------------------------------------------------------------

    async fn transfer(&mut self) -> Result<(), EngineError> {
        let max_concurrent = self
            .download
            .connections
            .unwrap_or(self.ctx.settings.default_connections);
        let queue: Vec<Chunk> = self
            .chunks
            .iter()
            .filter(|chunk| chunk.status != ChunkStatus::Complete)
            .cloned()
            .collect();
        if queue.is_empty() {
            return Ok(());
        }

        let quota_active = self
            .download
            .quota_bytes
            .is_some_and(|quota| quota < self.file_size);
        let worker_count = if quota_active {
            1
        } else {
            queue
                .len()
                .min(choose_connections(ConnectionOptions {
                    file_size: self.file_size,
                    desired: max_concurrent,
                    chunk_size: self.chunks.first().map(|chunk| chunk.size).unwrap_or(self.ctx.settings.chunk_size),
                    max: None,
                }) as usize)
        };

        let shared = Arc::new(SharedTransfer {
            id: self.id.clone(),
            emit: self.ctx.emit.clone(),
            url: self.download.url.clone(),
            final_url: self.download.final_url.clone(),
            temp_path: self.download.temp_path.clone(),
            file_size: self.file_size,
            accept_ranges: self.download.accept_ranges,
            etag: self.download.etag.clone(),
            last_modified: self.download.last_modified.clone(),
            headers: self.download.headers.clone(),
            auth_headers: self.ctx.auth_headers.clone(),
            http: self.ctx.http.clone(),
            user_cancel: self.ctx.cancel.clone(),
            abort: CancelToken::new(),
            writer: self.writer.clone().expect("writer is open before transfer"),
            db: self.ctx.db.clone(),
            limiter: self.ctx.rate_limiter.clone(),
            downloaded_bytes: AtomicU64::new(self.downloaded_bytes),
            active_connections: AtomicU32::new(0),
            pending_checkpoints: StdMutex::new(HashMap::new()),
            last_checkpoint_ms: AtomicU64::new(now_ms()),
            checkpoint_lock: AsyncMutex::new(()),
            quota_bytes: self.download.quota_bytes,
            max_retries: self.download.max_retries,
            quota_reached: AtomicBool::new(false),
            chunks: StdMutex::new(self.chunks.clone()),
        });
        let queue = Arc::new(StdMutex::new(VecDeque::from(queue)));

        let mut set = JoinSet::new();
        for _ in 0..worker_count.max(1) {
            let shared = shared.clone();
            let queue = queue.clone();
            set.spawn(async move { worker_loop(shared, queue).await });
        }

        let mut ticker = tokio::time::interval(Duration::from_millis(TELEMETRY_INTERVAL_MS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut first_error: Option<EngineError> = None;
        loop {
            tokio::select! {
                _ = ticker.tick() => self.on_telemetry(&shared),
                joined = set.join_next() => {
                    match joined {
                        None => break,
                        Some(Ok(Ok(()))) => continue,
                        Some(Ok(Err(error))) => {
                            shared.abort.cancel();
                            first_error.get_or_insert(error);
                        }
                        Some(Err(join_error)) => {
                            shared.abort.cancel();
                            first_error.get_or_insert_with(|| {
                                EngineError::new(ErrorCode::Internal, format!("Worker panicked: {join_error}"))
                            });
                        }
                    }
                }
            }
        }
        set.abort_all();
        while set.join_next().await.is_some() {}

        self.chunks = shared.chunks.lock().map(|chunks| chunks.clone()).unwrap_or_default();
        self.downloaded_bytes = shared.downloaded_bytes.load(Ordering::SeqCst);
        self.quota_reached |= shared.quota_reached.load(Ordering::SeqCst);

        // A final checkpoint while the writer is still open: sync, then record.
        checkpoint(&shared).await?;
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(())
    }

    fn on_telemetry(&mut self, shared: &SharedTransfer) {
        let bytes = shared.downloaded_bytes.load(Ordering::SeqCst);
        let speed = self.meter.update(bytes);
        let remaining = self.file_size.saturating_sub(bytes);
        let eta = if speed > 0 { Some(remaining.div_ceil(speed)) } else { None };
        let (chunks_complete, chunks_total, bitmap) = shared
            .chunks
            .lock()
            .map(|chunks| {
                (
                    chunks.iter().filter(|chunk| chunk.status == ChunkStatus::Complete).count(),
                    chunks.len(),
                    to_bitmap(&chunks),
                )
            })
            .unwrap_or((0, 0, Vec::new()));
        let _ = self.ctx.emit.send(TaskEvent::Progress(TaskProgress {
            id: self.id.clone(),
            downloaded_bytes: bytes,
            file_size: self.file_size,
            speed,
            eta,
            chunks_complete,
            chunks_total,
            chunk_bitmap: bitmap,
            active_connections: shared.active_connections.load(Ordering::SeqCst),
        }));
    }

    // --- finalisation --------------------------------------------------------

    fn is_complete(&self) -> bool {
        !self.chunks.is_empty() && self.chunks.iter().all(|chunk| chunk.status == ChunkStatus::Complete)
    }

    async fn finalise(&mut self) -> Result<(), EngineError> {
        let final_path = self
            .download
            .final_path
            .clone()
            .unwrap_or_else(|| self.download.temp_path.trim_end_matches(".mothpart").to_string());

        if self.ctx.settings.verify_checksums {
            let expected = self.download.expected_checksum.clone();
            if let Some(spec) = &expected {
                self.set_status(DownloadStatus::Verifying, None);
                let result = checksum::verify_file(&self.download.temp_path, spec).await?;
                if !result.ok {
                    return Err(EngineError::new(
                        ErrorCode::ChecksumMismatch,
                        format!(
                            "Downloaded file failed checksum verification: expected {}, got {}. Retry the download to fetch a fresh copy.",
                            result.expected, result.actual
                        ),
                    ));
                }
                self.record_computed_checksum(&result.actual)?;
            } else {
                match checksum::hash_file(&self.download.temp_path, moth_core::ChecksumAlgorithm::Sha256).await
                {
                    Ok(digest) => self.record_computed_checksum(&digest)?,
                    Err(error) => debug!(id = %self.id, error = %error, "Final digest failed (non-fatal)"),
                }
            }
        }

        self.set_status(DownloadStatus::Verifying, None);
        if let Some(writer) = &self.writer {
            let mut writer = writer.lock().await;
            writer.sync().await?;
            writer.close().await;
        }
        self.writer = None;

        if self.download.temp_path != final_path {
            tokio::fs::rename(&self.download.temp_path, &final_path)
                .await
                .map_err(EngineError::from)?;
        }

        // Durability commit BEFORE anything unbounded. The crash window between
        // the move and this write is what used to orphan a fully downloaded
        // file; recovery now recognises that window, but recording first is
        // still the correct order.
        let duration_ms = self.started_at.elapsed().as_millis() as u64;
        let average_speed = if duration_ms > 0 {
            self.file_size.saturating_mul(1000) / duration_ms
        } else {
            0
        };
        {
            let db = self.lock_db()?;
            DownloadRepository::new(&db)
                .update(
                    &self.id,
                    &DownloadPatch::new()
                        .status(DownloadStatus::Completed)
                        .final_path(Some(&final_path))
                        .completed_at(Some(now_ms() as i64))
                        .file_size(self.file_size)
                        .downloaded_bytes(self.file_size)
                        .error(None, None),
                )
                .map_err(db_error)?;
        }
        self.download.status = DownloadStatus::Completed;
        self.download.final_path = Some(final_path.clone());
        self.emit_status(DownloadStatus::Completed);
        let _ = self.ctx.emit.send(TaskEvent::Finished {
            id: self.id.clone(),
            final_path,
            size: self.file_size,
            duration_ms,
            average_speed,
            checksum: self.download.expected_checksum.clone(),
        });
        Ok(())
    }

    fn record_computed_checksum(&self, digest: &str) -> Result<(), EngineError> {
        let db = self.lock_db()?;
        DownloadRepository::new(&db)
            .update(&self.id, &DownloadPatch::new().computed_checksum(Some(digest)))
            .map_err(db_error)
    }

    // --- shared helpers ------------------------------------------------------

    fn lock_db(&self) -> Result<std::sync::MutexGuard<'_, Database>, EngineError> {
        self.ctx
            .db
            .lock()
            .map_err(|_| EngineError::new(ErrorCode::Internal, "Database lock poisoned"))
    }

    fn lock_limiter(&self) -> Result<std::sync::MutexGuard<'_, CompositeRateLimiter>, EngineError> {
        self.ctx
            .rate_limiter
            .lock()
            .map_err(|_| EngineError::new(ErrorCode::Internal, "Rate limiter lock poisoned"))
    }

    fn request_headers(&self) -> BTreeMap<String, String> {
        let mut headers = self.download.headers.clone();
        if let Some(provider) = &self.ctx.auth_headers {
            headers.extend(provider(&self.download.url));
        }
        headers
    }

    fn client_options(&self) -> ClientOptions {
        let mut options = ClientOptions::default();
        options.cancel = Some(self.ctx.cancel.clone());
        for (name, value) in self.request_headers() {
            if let (Ok(name), Ok(value)) = (
                Header::from_bytes(name.as_bytes()),
                HeaderValue::from_str(&value),
            ) {
                options.headers.insert(name, value);
            }
        }
        options
    }

    async fn sleep_cancelable(&self, duration: Duration) -> Result<(), EngineError> {
        if duration.is_zero() {
            return Ok(());
        }
        tokio::select! {
            _ = tokio::time::sleep(duration) => Ok(()),
            _ = self.ctx.cancel.cancelled() => Err(EngineError::paused()),
        }
    }

    fn has_reached_quota(&self) -> bool {
        self.download
            .quota_bytes
            .is_some_and(|quota| self.file_size > 0 && quota < self.file_size && self.downloaded_bytes >= quota)
    }

    fn stop_for_quota(&mut self) {
        if self.quota_reached {
            return;
        }
        self.quota_reached = true;
        self.paused = true;
        self.ctx.cancel.cancel();
    }

    fn persist_progress(&self) {
        let result = (|| -> Result<(), EngineError> {
            let db = self.lock_db()?;
            DownloadRepository::new(&db)
                .update(
                    &self.id,
                    &DownloadPatch::new()
                        .status(DownloadStatus::Downloading)
                        .file_size(self.file_size)
                        .downloaded_bytes(self.downloaded_bytes),
                )
                .map_err(db_error)
        })();
        if let Err(error) = result {
            warn!(id = %self.id, error = %error, "Failed to persist progress");
        }
    }

    fn set_status(&mut self, status: DownloadStatus, error_message: Option<&str>) {
        let mut patch = DownloadPatch::new().status(status);
        if let Some(message) = error_message {
            patch = patch.error(Some(ErrorCode::Paused), Some(message));
        }
        if let Ok(db) = self.lock_db() {
            if let Err(error) = DownloadRepository::new(&db).update(&self.id, &patch) {
                warn!(id = %self.id, error = %error, "Failed to persist status");
            }
        }
        self.download.status = status;
        self.emit_status(status);
    }

    fn emit_status(&self, status: DownloadStatus) {
        let _ = self.ctx.emit.send(TaskEvent::Status { id: self.id.clone(), status });
    }
}

/// Transfer state shared by the worker tasks.
struct SharedTransfer {
    id: DownloadId,
    /// Task-event channel, so worker retries reach the per-download log.
    emit: UnboundedSender<TaskEvent>,
    url: String,
    final_url: Option<String>,
    temp_path: String,
    file_size: u64,
    accept_ranges: bool,
    etag: Option<String>,
    last_modified: Option<String>,
    headers: BTreeMap<String, String>,
    auth_headers: Option<AuthHeaderProvider>,
    http: Arc<HttpClient>,
    user_cancel: CancelToken,
    /// Internal stop for sibling workers after one fails.
    abort: CancelToken,
    writer: Arc<AsyncMutex<SparseFileWriter>>,
    db: Arc<StdMutex<Database>>,
    limiter: Arc<StdMutex<CompositeRateLimiter>>,
    downloaded_bytes: AtomicU64,
    active_connections: AtomicU32,
    pending_checkpoints: StdMutex<HashMap<String, u64>>,
    last_checkpoint_ms: AtomicU64,
    checkpoint_lock: AsyncMutex<()>,
    quota_bytes: Option<u64>,
    max_retries: u32,
    quota_reached: AtomicBool,
    chunks: StdMutex<Vec<Chunk>>,
}

impl SharedTransfer {
    fn stop_requested(&self) -> bool {
        self.user_cancel.is_cancelled() || self.abort.is_cancelled()
    }

    fn lock_db(&self) -> Result<std::sync::MutexGuard<'_, Database>, EngineError> {
        self.db
            .lock()
            .map_err(|_| EngineError::new(ErrorCode::Internal, "Database lock poisoned"))
    }

    fn lock_limiter(&self) -> Result<std::sync::MutexGuard<'_, CompositeRateLimiter>, EngineError> {
        self.limiter
            .lock()
            .map_err(|_| EngineError::new(ErrorCode::Internal, "Rate limiter lock poisoned"))
    }

    fn request_headers(&self) -> BTreeMap<String, String> {
        let mut headers = self.headers.clone();
        if let Some(provider) = &self.auth_headers {
            headers.extend(provider(&self.url));
        }
        headers
    }

    fn client_options(&self) -> ClientOptions {
        let mut options = ClientOptions::default();
        options.cancel = Some(self.user_cancel.clone());
        for (name, value) in self.request_headers() {
            if let (Ok(name), Ok(value)) = (
                Header::from_bytes(name.as_bytes()),
                HeaderValue::from_str(&value),
            ) {
                options.headers.insert(name, value);
            }
        }
        options
    }

    fn validator(&self) -> Option<String> {
        select_if_range_validator(self.etag.as_deref(), self.last_modified.as_deref()).value
    }

    fn record_chunk(&self, chunk: &Chunk) {
        if let Ok(mut chunks) = self.chunks.lock() {
            if let Some(slot) = chunks.iter_mut().find(|slot| slot.id == chunk.id) {
                *slot = chunk.clone();
            }
        }
    }
}

async fn worker_loop(
    shared: Arc<SharedTransfer>,
    queue: Arc<StdMutex<VecDeque<Chunk>>>,
) -> Result<(), EngineError> {
    loop {
        if shared.stop_requested() {
            return Ok(());
        }
        let chunk = {
            let mut queue = queue
                .lock()
                .map_err(|_| EngineError::new(ErrorCode::Internal, "Chunk queue lock poisoned"))?;
            queue.pop_front()
        };
        let Some(chunk) = chunk else {
            return Ok(());
        };
        shared.active_connections.fetch_add(1, Ordering::SeqCst);
        let result = download_chunk(&shared, chunk).await;
        shared.active_connections.fetch_sub(1, Ordering::SeqCst);
        match result {
            Ok(()) => {}
            Err(error) if moth_core::is_canceled(&error) => return Ok(()),
            Err(error) => {
                shared.abort.cancel();
                return Err(error);
            }
        }
    }
}

/// Downloads one chunk to completion, with its own retry policy.
async fn download_chunk(shared: &Arc<SharedTransfer>, mut chunk: Chunk) -> Result<(), EngineError> {
    if !shared.accept_ranges {
        let cursor = shared.writer.lock().await.get_cursor(&chunk.id);
        if chunk.bytes_written > 0 || cursor > 0 {
            reset_chunk(shared, &mut chunk).await?;
        }
    }

    let max_attempts = if shared.accept_ranges && shared.validator().is_none() {
        // A resumed range cannot be proven to belong to the same remote file.
        1
    } else {
        shared.max_retries.max(1)
    };

    let mut attempt = 0_u32;
    loop {
        attempt += 1;
        match attempt_chunk(shared, &chunk).await {
            Ok(true) => return complete_chunk(shared, &mut chunk).await,
            Ok(false) => return Ok(()),
            Err(error) => {
                if !error.retryable || attempt >= max_attempts {
                    return Err(error);
                }
                {
                    let db = shared.lock_db()?;
                    ChunkRepository::new(&db)
                        .mark_failed(&chunk.id, &error.message)
                        .map_err(db_error)?;
                }
                let delay = compute_backoff_delay(attempt, &BackoffOptions::default());
                warn!(chunk = chunk.index, attempt, delay, error = %error, "Chunk retry");
                let _ = shared.emit.send(TaskEvent::Log {
                    id: shared.id.clone(),
                    line: format!(
                        "Chunk {} retry {attempt} in {delay} ms: {error}",
                        chunk.index
                    ),
                });
                sleep_cancelable(shared, Duration::from_millis(delay)).await?;
                if !shared.accept_ranges {
                    reset_chunk(shared, &mut chunk).await?;
                }
            }
        }
    }
}

/// Requests the remaining part of a chunk and pumps it to disk.
/// `Ok(true)` means the whole requested range arrived.
async fn attempt_chunk(shared: &Arc<SharedTransfer>, chunk: &Chunk) -> Result<bool, EngineError> {
    let resume_at = shared.writer.lock().await.get_cursor(&chunk.id);
    let remaining = chunk.size.saturating_sub(resume_at);
    if remaining == 0 {
        return Ok(true);
    }
    {
        let db = shared.lock_db()?;
        ChunkRepository::new(&db)
            .mark_active(&chunk.id, resume_at)
            .map_err(db_error)?;
    }

    // Failed-open revalidation: bytes exist from an earlier run but the server
    // offers no usable If-Range validator, so a resumed range could splice a
    // different version of the file. Re-downloading is always safe.
    if resume_at > 0 && shared.validator().is_none() {
        warn!(chunk = chunk.index, "Discarding unverifiable chunk progress; no usable If-Range validator");
        reset_chunk(shared, &mut { chunk.clone() }).await?;
    }
    let resume_at = shared.writer.lock().await.get_cursor(&chunk.id);
    let request_start = chunk.start + resume_at;
    let request_size = chunk.end - request_start + 1;
    if request_size == 0 {
        return Ok(true);
    }

    let options = shared.client_options();
    let response = if shared.accept_ranges {
        shared
            .http
            .open_range(RangeRequest {
                url: shared.url.clone(),
                start: request_start,
                end: chunk.end,
                etag: shared.etag.clone(),
                last_modified: shared.last_modified.clone(),
                options,
            })
            .await?
    } else {
        shared
            .http
            .open_file(FileRequest {
                url: shared.final_url.clone().unwrap_or_else(|| shared.url.clone()),
                options,
            })
            .await?
    };

    if response.range_not_satisfiable {
        return Err(EngineError::new(
            ErrorCode::PreconditionFailed,
            format!(
                "Server returned 416 for bytes {request_start}-{}; file likely changed",
                chunk.end
            ),
        ));
    }
    if let Some(total) = response.total_size {
        if total != shared.file_size {
            {
                let db = shared.lock_db()?;
                DownloadRepository::new(&db)
                    .update(
                        &shared.id,
                        &DownloadPatch::new().file_size(total),
                    )
                    .map_err(db_error)?;
                ChunkRepository::new(&db).invalidate_all(&shared.id).map_err(db_error)?;
            }
            return Err(EngineError::new(
                ErrorCode::PreconditionFailed,
                "Remote file size changed; progress invalidated",
            ));
        }
    }

    pump_body(shared, chunk, response.body, request_start, request_size).await
}

async fn pump_body(
    shared: &Arc<SharedTransfer>,
    chunk: &Chunk,
    mut body: moth_net::BodyStream,
    request_start: u64,
    request_size: u64,
) -> Result<bool, EngineError> {
    let mut position = request_start - chunk.start;
    let mut received = 0_u64;

    while let Some(next) = body.next_chunk().await {
        let buffer = next?;
        if shared.stop_requested() {
            return Err(EngineError::paused());
        }
        if buffer.len() as u64 > request_size - received {
            return Err(EngineError::new(
                ErrorCode::Network,
                format!("Server sent more bytes than requested for chunk {}", chunk.index),
            )
            .retryable(true));
        }

        let remaining_quota = match shared.quota_bytes {
            Some(quota) if quota < shared.file_size => {
                quota.saturating_sub(shared.downloaded_bytes.load(Ordering::SeqCst))
            }
            _ => u64::MAX,
        };
        if remaining_quota == 0 {
            shared.quota_reached.store(true, Ordering::SeqCst);
            shared.abort.cancel();
            return Ok(false);
        }
        let accepted = (buffer.len() as u64).min(remaining_quota) as usize;

        // Rate limit: reserve first (advances the GCRA timeline), then sleep.
        let wait = shared.lock_limiter()?.reserve(&shared.id, accepted as u64);
        if !wait.is_zero() {
            sleep_cancelable(shared, wait).await?;
        }

        let write_result = shared
            .writer
            .lock()
            .await
            .write_chunk(&chunk.id, chunk.start, position, &buffer[..accepted])
            .await?;
        position += accepted as u64;
        received += accepted as u64;
        shared.downloaded_bytes.fetch_add(accepted as u64, Ordering::SeqCst);
        if let Ok(mut pending) = shared.pending_checkpoints.lock() {
            pending.insert(chunk.id.clone(), write_result.bytes_written);
        }

        let now = now_ms();
        if now.saturating_sub(shared.last_checkpoint_ms.load(Ordering::SeqCst))
            >= CHECKPOINT_INTERVAL_MS
        {
            checkpoint(shared).await?;
            shared.last_checkpoint_ms.store(now, Ordering::SeqCst);
        }

        if accepted < buffer.len() || (remaining_quota != u64::MAX && received.min(remaining_quota) >= remaining_quota) {
            shared.quota_reached.store(true, Ordering::SeqCst);
            shared.abort.cancel();
            return Ok(false);
        }
        if position >= chunk.size {
            break;
        }
    }

    if received != request_size {
        return Err(EngineError::new(
            ErrorCode::Network,
            format!(
                "Incomplete read for chunk {}: expected {request_size}, got {received}",
                chunk.index
            ),
        )
        .retryable(true));
    }
    Ok(true)
}

/// Durability barrier: fsync the bytes, digest them, then commit the row.
async fn complete_chunk(shared: &Arc<SharedTransfer>, chunk: &mut Chunk) -> Result<(), EngineError> {
    {
        let mut writer = shared.writer.lock().await;
        writer.sync().await?;
    }
    let checksum = checksum::hash_range(
        &shared.temp_path,
        chunk.start,
        chunk.end,
        moth_core::ChecksumAlgorithm::Sha256,
    )
    .await
    .ok();
    {
        let db = shared.lock_db()?;
        ChunkRepository::new(&db)
            .mark_complete(&chunk.id, checksum.as_deref())
            .map_err(db_error)?;
    }
    chunk.status = ChunkStatus::Complete;
    chunk.bytes_written = chunk.size;
    shared.record_chunk(chunk);
    if let Ok(mut pending) = shared.pending_checkpoints.lock() {
        pending.remove(&chunk.id);
    }
    shared.writer.lock().await.clear_cursor(&chunk.id);
    Ok(())
}

/// fsync, then persist every pending chunk cursor. The pending map is only
/// drained after the sync succeeded.
async fn checkpoint(shared: &Arc<SharedTransfer>) -> Result<(), EngineError> {
    let _guard = shared.checkpoint_lock.lock().await;
    {
        let mut writer = shared.writer.lock().await;
        writer.sync().await?;
    }
    let entries: Vec<ChunkProgressUpdate> = match shared.pending_checkpoints.lock() {
        Ok(mut pending) if !pending.is_empty() => pending
            .drain()
            .map(|(id, bytes)| ChunkProgressUpdate::new(id, bytes))
            .collect(),
        _ => Vec::new(),
    };
    if entries.is_empty() {
        return Ok(());
    }
    let db = shared.lock_db()?;
    ChunkRepository::new(&db)
        .update_progress_batch(&entries)
        .map_err(db_error)
}

async fn reset_chunk(shared: &Arc<SharedTransfer>, chunk: &mut Chunk) -> Result<(), EngineError> {
    shared.writer.lock().await.set_cursor(&chunk.id, 0);
    chunk.bytes_written = 0;
    {
        let db = shared.lock_db()?;
        ChunkRepository::new(&db)
            .update_progress(&chunk.id, 0)
            .map_err(db_error)?;
    }
    shared.downloaded_bytes.store(0, Ordering::SeqCst);
    if let Ok(mut pending) = shared.pending_checkpoints.lock() {
        pending.remove(&chunk.id);
    }
    shared.record_chunk(chunk);
    Ok(())
}

async fn sleep_cancelable(shared: &Arc<SharedTransfer>, duration: Duration) -> Result<(), EngineError> {
    if duration.is_zero() {
        return Ok(());
    }
    tokio::select! {
        _ = tokio::time::sleep(duration) => Ok(()),
        _ = shared.user_cancel.cancelled() => Err(EngineError::paused()),
        _ = shared.abort.cancelled() => Err(EngineError::canceled()),
    }
}

fn db_error(error: moth_db::DbError) -> EngineError {
    EngineError::new(ErrorCode::Internal, error.to_string())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

// --- naming and destination -------------------------------------------------

const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "webm", "avi", "mov", "m4v", "ogv"];
const AUDIO_EXTENSIONS: &[&str] = &["mp3", "flac", "ogg", "oga", "wav", "m4a", "aac", "opus"];
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "ico"];
const ARCHIVE_EXTENSIONS: &[&str] = &["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst"];
const INSTALLER_EXTENSIONS: &[&str] = &["msi", "msix", "appx", "pkg", "deb", "rpm", "dmg"];
const EXECUTABLE_EXTENSIONS: &[&str] = &["exe", "dll", "so", "dylib", "bin", "sh", "bat", "cmd", "ps1"];
const DOCUMENT_EXTENSIONS: &[&str] = &[
    "pdf", "doc", "docx", "txt", "md", "json", "xml", "csv", "tsv", "yaml", "yml", "html", "htm",
];

fn extension_of(filename: &str) -> String {
    filename
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Extension first, content type only as a fallback. Mirrors the TypeScript
/// categoriser at the level the transfer core needs; the full categoriser
/// parity is tracked in STATUS.md.
pub fn category_for(filename: &str, content_type: Option<&str>) -> DownloadCategory {
    let extension = extension_of(filename);
    if !extension.is_empty() {
        if VIDEO_EXTENSIONS.contains(&extension.as_str()) {
            return DownloadCategory::Video;
        }
        if AUDIO_EXTENSIONS.contains(&extension.as_str()) {
            return DownloadCategory::Audio;
        }
        if IMAGE_EXTENSIONS.contains(&extension.as_str()) {
            return DownloadCategory::Image;
        }
        if ARCHIVE_EXTENSIONS.contains(&extension.as_str()) {
            return DownloadCategory::Archive;
        }
        if INSTALLER_EXTENSIONS.contains(&extension.as_str()) {
            return DownloadCategory::Installer;
        }
        if EXECUTABLE_EXTENSIONS.contains(&extension.as_str()) {
            return DownloadCategory::Executable;
        }
        if DOCUMENT_EXTENSIONS.contains(&extension.as_str()) {
            return DownloadCategory::Document;
        }
    }
    match content_type.unwrap_or("").to_ascii_lowercase() {
        value if value.starts_with("video/") => DownloadCategory::Video,
        value if value.starts_with("audio/") => DownloadCategory::Audio,
        value if value.starts_with("image/") => DownloadCategory::Image,
        value if value.starts_with("text/") || value.contains("json") || value.contains("pdf") => {
            DownloadCategory::Document
        }
        value if value.contains("zip") || value.contains("tar") => DownloadCategory::Archive,
        _ => DownloadCategory::Other,
    }
}

fn default_category_folder(category: DownloadCategory) -> &'static str {
    match category {
        DownloadCategory::Video => "Video",
        DownloadCategory::Audio => "Music",
        DownloadCategory::Document => "Documents",
        DownloadCategory::Archive => "Archives",
        DownloadCategory::Executable => "Executables",
        DownloadCategory::Image => "Images",
        DownloadCategory::Installer => "Installers",
        DownloadCategory::Other => "Other",
    }
}

/// Last path segment, decoded and stripped of query/fragment.
pub fn filename_from_url(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let tail = without_query.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    percent_decode(tail)
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(decoded) = u8::from_str_radix(&value[index + 1..index + 3], 16) {
                output.push(decoded);
                index += 3;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

pub fn filename_from_content_disposition(value: &str) -> Option<String> {
    // Prefer RFC 5987 filename*, then the plain filename parameter.
    for part in value.split(';') {
        let trimmed = part.trim();
        if let Some(rest) = trimmed.strip_prefix("filename*=") {
            let rest = rest.trim_matches('"');
            if let Some((_charset, encoded)) = rest.split_once("''") {
                return Some(percent_decode(encoded));
            }
            return Some(percent_decode(rest));
        }
    }
    for part in value.split(';') {
        let trimmed = part.trim();
        if let Some(rest) = trimmed.strip_prefix("filename=") {
            return Some(rest.trim().trim_matches('"').to_string());
        }
    }
    None
}

/// Strips path separators, control characters and Windows-reserved names.
pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|character| {
            if character.is_control() || matches!(character, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                character
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').to_string();
    if trimmed.is_empty() {
        return "download".to_string();
    }
    let stem = trimmed.split('.').next().unwrap_or(&trimmed).to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        return format!("_{trimmed}");
    }
    trimmed
}

fn partial_path_for(final_path: &Path) -> PathBuf {
    let mut name = final_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_string());
    name.push_str(".mothpart");
    final_path.with_file_name(name)
}

async fn unique_path(target: PathBuf) -> PathBuf {
    if tokio::fs::metadata(&target).await.is_err() {
        return target;
    }
    let stem = target
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_string());
    let extension = target
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    let parent = target.parent().map(Path::to_path_buf).unwrap_or_default();
    for counter in 1..10_000 {
        let candidate = parent.join(format!("{stem} ({counter}){extension}"));
        if tokio::fs::metadata(&candidate).await.is_err() {
            return candidate;
        }
    }
    target
}

/// Resolves the final and in-flight paths inside the configured download root.
pub async fn resolve_destination(
    settings: &TransferSettings,
    category: DownloadCategory,
    filename: &str,
) -> Result<(String, String), EngineError> {
    let root = &settings.download_directory;
    let directory = if settings.auto_categorize {
        match settings.category_folders.get(&category) {
            Some(folder) if Path::new(folder).is_absolute() => PathBuf::from(folder),
            Some(folder) => root.join(folder),
            None => root.join(default_category_folder(category)),
        }
    } else {
        root.clone()
    };
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(EngineError::from)?;
    let final_path = unique_path(directory.join(sanitize_filename(filename))).await;
    // Containment: a crafted name must not escape the download root.
    if !path_within(root, &final_path) {
        return Err(EngineError::new(
            ErrorCode::PreconditionFailed,
            "Refusing a destination outside the download directory",
        ));
    }
    let temp_path = partial_path_for(&final_path);
    Ok((
        final_path.to_string_lossy().into_owned(),
        temp_path.to_string_lossy().into_owned(),
    ))
}

fn path_within(root: &Path, candidate: &Path) -> bool {
    let normalize = |path: &Path| -> Vec<std::ffi::OsString> {
        let mut parts = Vec::new();
        for component in path.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    parts.pop();
                }
                other => parts.push(other.as_os_str().to_os_string()),
            }
        }
        parts
    };
    let root = normalize(root);
    let candidate = normalize(candidate);
    candidate.len() > root.len() && candidate.starts_with(&root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::{header::RANGE, HeaderMap as AxumHeaders, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use axum::Router;
    use moth_core::{ChecksumAlgorithm, ChecksumSpec};
    use moth_db::schema::migrate;
    use tokio::sync::mpsc;

    /// Unique temp directory removed on drop. Bound before the Database so the
    /// connection drops first (Windows refuses to delete an open database).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("moth-task-{tag}-{}", uuid::Uuid::new_v4()));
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

    fn context(
        dir: &Path,
        db: Database,
        cancel: CancelToken
    ) -> (TaskContext, mpsc::UnboundedReceiver<TaskEvent>) {
        let (emit, events) = mpsc::unbounded_channel();
        (
            TaskContext {
                db: Arc::new(StdMutex::new(db)),
                settings: TransferSettings {
                    download_directory: dir.to_path_buf(),
                    auto_categorize: false,
                    ..TransferSettings::default()
                },
                rate_limiter: Arc::new(StdMutex::new(CompositeRateLimiter::new(0.0))),
                http: Arc::new(HttpClient::new().expect("http client")),
                cancel,
                emit,
                auth_headers: None
            },
            events
        )
    }

    fn sample_download(id: &str, url: &str) -> Download {
        Download {
            id: id.to_owned(),
            url: url.to_owned(),
            final_url: None,
            filename: "file.bin".to_owned(),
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
            max_retries: 3,
            error_code: None,
            error_message: None,
            speed_limit: None,
            upload_speed_limit: None,
            torrent_files: None,
            quota_bytes: None,
            scheduled_start_at: None,
            connections: Some(2),
            headers: BTreeMap::new(),
            media_format: None,
            video_quality: None,
            audio_format: None,
            subtitle_languages: Vec::new(),
            destination: None,
            created_at: 1,
            updated_at: 1,
            started_at: None,
            completed_at: None,
        }
    }

    struct TestServer {
        bytes: Vec<u8>,
        ranges: bool,
        etag: Option<String>,
        requests: StdMutex<Vec<(u64, u64)>>,
    }

    async fn serve(
        bytes: Vec<u8>,
        ranges: bool,
        etag: Option<&str>
    ) -> (String, Arc<TestServer>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let address = listener.local_addr().expect("addr");
        let state = Arc::new(TestServer {
            bytes,
            ranges,
            etag: etag.map(str::to_owned),
            requests: StdMutex::new(Vec::new()),
        });
        let app = Router::new()
            .route("/file.bin", get(handle_file))
            .with_state(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        (format!("http://{address}/file.bin"), state, server)
    }

    async fn handle_file(State(state): State<Arc<TestServer>>, headers: AxumHeaders) -> Response {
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
        if let Some(etag) = &state.etag {
            response_headers.insert(axum::http::header::ETAG, etag.parse().expect("etag"));
        }

        if let (true, Some((start, end))) = (state.ranges, requested) {
            if start <= end && start < state.bytes.len() {
                state.requests.lock().expect("requests").push((start as u64, end as u64));
                response_headers.insert(
                    axum::http::header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{}", state.bytes.len())
                        .parse()
                        .expect("content-range"),
                );
                return (StatusCode::PARTIAL_CONTENT, response_headers, state.bytes[start..=end].to_vec())
                    .into_response();
            }
        }

        state
            .requests
            .lock()
            .expect("requests")
            .push((0, state.bytes.len().saturating_sub(1) as u64));
        (StatusCode::OK, response_headers, state.bytes.clone()).into_response()
    }

    fn payload(length: usize) -> Vec<u8> {
        (0..length).map(|index| (index % 251) as u8).collect()
    }

    #[tokio::test]
    async fn downloads_a_range_file_end_to_end() {
        let dir = TempDir::new("ranges");
        let bytes = payload(262_144);
        let (url, _server, _handle) = serve(bytes.clone(), true, None).await;
        let db = test_db(&dir.0);
        let download = sample_download("dl-ranges", &url);
        DownloadRepository::new(&db).insert(&download).expect("insert download");

        let (ctx, _events) = context(&dir.0, db, CancelToken::new());
        let mut task = DownloadTask::new(ctx, download);
        task.run().await.expect("download completes");

        let final_path = task.download().final_path.clone().expect("final path");
        assert_eq!(tokio::fs::read(&final_path).await.expect("read final"), bytes);
        assert_eq!(task.download().status, DownloadStatus::Completed);

        let db = Database::open(dir.0.join("moth.db")).expect("reopen");
        let chunks = ChunkRepository::new(&db).list_by_download("dl-ranges").expect("chunks");
        assert!(!chunks.is_empty());
        assert!(chunks.iter().all(|chunk| chunk.status == ChunkStatus::Complete));
    }

    #[tokio::test]
    async fn falls_back_to_a_single_stream_without_range_support() {
        let dir = TempDir::new("no-ranges");
        let bytes = payload(96_000);
        let (url, _server, _handle) = serve(bytes.clone(), false, None).await;
        let db = test_db(&dir.0);
        let download = sample_download("dl-single", &url);
        DownloadRepository::new(&db).insert(&download).expect("insert download");

        let (ctx, _events) = context(&dir.0, db, CancelToken::new());
        let mut task = DownloadTask::new(ctx, download);
        task.run().await.expect("single-stream download completes");

        let final_path = task.download().final_path.clone().expect("final path");
        assert_eq!(tokio::fs::read(&final_path).await.expect("read final"), bytes);
    }

    #[tokio::test]
    async fn a_checksum_mismatch_fails_without_promoting_the_file() {
        let dir = TempDir::new("checksum");
        let bytes = payload(64_000);
        let (url, _server, _handle) = serve(bytes, true, None).await;
        let db = test_db(&dir.0);
        let mut download = sample_download("dl-checksum", &url);
        download.expected_checksum = Some(ChecksumSpec {
            algorithm: ChecksumAlgorithm::Sha256,
            value: "00".repeat(32),
        });
        DownloadRepository::new(&db).insert(&download).expect("insert download");

        let (ctx, _events) = context(&dir.0, db, CancelToken::new());
        let mut task = DownloadTask::new(ctx, download);
        let error = task.run().await.expect_err("must fail verification");
        assert_eq!(error.code, ErrorCode::ChecksumMismatch);

        let final_path = task.download().final_path.clone().expect("final path");
        assert!(!Path::new(&final_path).exists(), "a failed file must never be promoted");
    }

    #[tokio::test]
    async fn resumes_without_re_requesting_verified_chunks() {
        let dir = TempDir::new("resume");
        let bytes = payload(262_144);
        let half = (bytes.len() / 2) as u64;
        let etag = "\"strong-validator\"";
        let (url, server, _handle) = serve(bytes.clone(), true, Some(etag)).await;
        let db = test_db(&dir.0);

        let mut download = sample_download("dl-resume", &url);
        download.etag = Some(etag.to_owned());
        download.file_size = bytes.len() as u64;
        download.temp_path = dir.0.join("file.bin.mothpart").to_string_lossy().into_owned();
        DownloadRepository::new(&db).insert(&download).expect("insert download");

        // Seed a partial file and a chunk map with the first half already done.
        tokio::fs::write(&download.temp_path, &bytes[..half as usize]).await.expect("seed partial");
        let chunks: Vec<Chunk> = plan_chunks(&PlanOptions {
            download_id: download.id.clone(),
            file_size: download.file_size,
            desired_chunk_size: Some(65_536),
            max_chunks: None,
            now: None,
        })
        .expect("plan")
        .into_iter()
        .map(|mut chunk| {
            if chunk.end < half {
                chunk.status = ChunkStatus::Complete;
                chunk.bytes_written = chunk.size;
            }
            chunk
        })
        .collect();
        ChunkRepository::new(&db).replace_all(&download.id, &chunks).expect("seed chunks");

        let (ctx, _events) = context(&dir.0, db, CancelToken::new());
        let mut task = DownloadTask::new(ctx, download);
        task.run().await.expect("resumed download completes");

        let final_path = task.download().final_path.clone().expect("final path");
        assert_eq!(tokio::fs::read(&final_path).await.expect("read final"), bytes);

        let requests = server.requests.lock().expect("requests").clone();
        let re_requested = requests
            .iter()
            .any(|(start, end)| end.saturating_sub(*start) > 0 && *end < half);
        assert!(!re_requested, "a verified chunk was downloaded again: {requests:?}");
    }
}
