//! The download engine: queue, concurrency, lifecycle and events.
//!
//! One `DownloadTask` runs per active transfer. The engine owns the queue and
//! the concurrency slots; a task owns its own bytes and never touches another
//! task's state. `pump` is the only place that starts work, and it is
//! re-entrancy guarded because it is called from several places (add, resume,
//! retry, task completion, shutdown).
//!
//! Event flow: each task emits `TaskEvent`s into one channel; a forwarder turns
//! them into `EngineEvent`s on a broadcast channel for the UI/CLI, updates live
//! speed, and pumps the queue when a slot frees up.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use moth_core::rate_limiter::CompositeRateLimiter;
use moth_core::{
    AddDownloadRequest, Download, DownloadCategory, DownloadId, DownloadSnapshot, DownloadStatus,
    EngineError, EngineStats, ErrorCode, TransferSettings,
};
use moth_db::{Database, DownloadPatch, DownloadRepository};
use moth_net::{CancelToken, HttpClient};
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

use crate::recovery::{run_recovery, verify_against_disk, RecoveryOptions, RecoveryReport};
use crate::task::{filename_from_url, DownloadTask, TaskContext, TaskEvent, TaskProgress};

/// Events the UI or an agent observes.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    Progress(TaskProgress),
    Status { id: DownloadId, status: DownloadStatus },
    Finished { id: DownloadId, final_path: String },
    Failed { id: DownloadId, code: ErrorCode, message: String },
    Removed { id: DownloadId },
    QueueChanged,
}

struct RunningTask {
    cancel: CancelToken,
    handle: tokio::task::JoinHandle<()>,
}

struct EngineInner {
    db: Arc<StdMutex<Database>>,
    settings: StdMutex<TransferSettings>,
    limiter: Arc<StdMutex<CompositeRateLimiter>>,
    http: Arc<HttpClient>,
    queue: StdMutex<VecDeque<DownloadId>>,
    running: StdMutex<HashMap<DownloadId, RunningTask>>,
    events: broadcast::Sender<EngineEvent>,
    task_tx: mpsc::UnboundedSender<TaskEvent>,
    pumping: AtomicBool,
    total_speed: AtomicU64,
    session_bytes: AtomicU64,
    started_at: Instant,
}

/// Handle to the running engine. Cloneable; all clones share one engine.
#[derive(Clone)]
pub struct DownloadEngine {
    inner: Arc<EngineInner>,
}

impl DownloadEngine {
    /// Creates the engine and starts its event forwarder. Must be called from
    /// within a tokio runtime.
    pub fn new(
        db: Database,
        settings: TransferSettings,
        http: HttpClient,
    ) -> Result<Self, EngineError> {
        let (events, _) = broadcast::channel(512);
        let (task_tx, mut task_rx) = mpsc::unbounded_channel::<TaskEvent>();
        let inner = Arc::new(EngineInner {
            db: Arc::new(StdMutex::new(db)),
            settings: StdMutex::new(settings),
            limiter: Arc::new(StdMutex::new(CompositeRateLimiter::new(0.0))),
            http: Arc::new(http),
            queue: StdMutex::new(VecDeque::new()),
            running: StdMutex::new(HashMap::new()),
            events,
            task_tx,
            pumping: AtomicBool::new(false),
            total_speed: AtomicU64::new(0),
            session_bytes: AtomicU64::new(0),
            started_at: Instant::now(),
        });

        // Forward task events to subscribers and keep live counters current.
        let forwarder = inner.clone();
        tokio::spawn(async move {
            while let Some(event) = task_rx.recv().await {
                if let TaskEvent::Progress(progress) = &event {
                    forwarder.total_speed.store(progress.speed, Ordering::SeqCst);
                }
                let mapped = match &event {
                    TaskEvent::Progress(progress) => EngineEvent::Progress(progress.clone()),
                    TaskEvent::Status { id, status } => {
                        EngineEvent::Status { id: id.clone(), status: *status }
                    }
                    TaskEvent::Finished { id, final_path, .. } => EngineEvent::Finished {
                        id: id.clone(),
                        final_path: final_path.clone(),
                    },
                    TaskEvent::Failed { id, error } => EngineEvent::Failed {
                        id: id.clone(),
                        code: error.code,
                        message: error.message.clone(),
                    },
                    TaskEvent::Removed { id } => EngineEvent::Removed { id: id.clone() },
                };
                let _ = forwarder.events.send(mapped);
            }
        });

        Ok(Self { inner })
    }

    /// Subscribes to engine events. A slow subscriber may lag and miss events;
    /// it can always re-read snapshots from the database.
    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.inner.events.subscribe()
    }

    /// Runs crash recovery, then resumes interrupted work. Call once at startup.
    pub async fn start(&self) -> Result<RecoveryReport, EngineError> {
        let report = {
            let db = self.lock_db()?;
            run_recovery(&db, RecoveryOptions::default()).await?
        };
        {
            let db = self.lock_db()?;
            let repo = DownloadRepository::new(&db);
            for download in repo.list().map_err(db_error)? {
                if matches!(
                    download.status,
                    DownloadStatus::Queued
                        | DownloadStatus::Connecting
                        | DownloadStatus::Downloading
                        | DownloadStatus::Scheduled
                ) {
                    self.enqueue(&download.id)?;
                }
            }
        }
        self.pump();
        info!(repaired = report.repaired, "Engine started");
        Ok(report)
    }

    /// Adds a download and queues it.
    pub fn add(&self, request: AddDownloadRequest) -> Result<Download, EngineError> {
        validate_url(&request.url)?;
        let filename = request
            .filename
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| filename_from_url(&request.url));
        let now = now_ms();
        let id = uuid::Uuid::new_v4().to_string();
        let priority = self.next_priority()?;
        let download = Download {
            id: id.clone(),
            url: request.url,
            final_url: None,
            filename,
            temp_path: String::new(),
            final_path: None,
            file_size: 0,
            accept_ranges: true,
            etag: None,
            last_modified: None,
            content_type: None,
            category: request.category.unwrap_or(DownloadCategory::Other),
            status: DownloadStatus::Queued,
            downloaded_bytes: 0,
            expected_checksum: request.expected_checksum.map(|value| moth_core::ChecksumSpec {
                algorithm: request
                    .checksum_algorithm
                    .unwrap_or(moth_core::ChecksumAlgorithm::Sha256),
                value,
            }),
            computed_checksum: None,
            priority,
            retry_count: 0,
            max_retries: self.settings().max_retries,
            error_code: None,
            error_message: None,
            speed_limit: request.speed_limit,
            upload_speed_limit: request.upload_speed_limit,
            torrent_files: request.torrent_files,
            quota_bytes: None,
            scheduled_start_at: request.scheduled_start_at,
            connections: request.connections,
            headers: request.headers,
            created_at: now,
            updated_at: now,
            started_at: None,
            completed_at: None,
        };
        {
            let db = self.lock_db()?;
            DownloadRepository::new(&db).insert(&download).map_err(db_error)?;
        }
        self.enqueue(&id)?;
        self.pump();
        Ok(download)
    }

    /// Pauses a running or queued download. Progress is kept.
    pub fn pause(&self, id: &str) -> Result<Download, EngineError> {
        if let Some(running) = self.running().get(id) {
            running.cancel.cancel();
        } else {
            self.dequeue(id);
            self.patch(id, &DownloadPatch::new().status(DownloadStatus::Paused))?;
        }
        self.notify_queue_changed();
        self.require_download(id)
    }

    /// Re-queues a paused or failed download.
    pub fn resume(&self, id: &str) -> Result<Download, EngineError> {
        let download = self.require_download(id)?;
        if matches!(download.status, DownloadStatus::Completed | DownloadStatus::Canceled) {
            return Err(EngineError::new(
                ErrorCode::PreconditionFailed,
                "A finished download cannot be resumed; retry or add it again",
            ));
        }
        self.patch(
            id,
            &DownloadPatch::new()
                .status(DownloadStatus::Queued)
                .error(None, None),
        )?;
        self.enqueue(id)?;
        self.pump();
        self.require_download(id)
    }

    /// Stops a download and marks it canceled. Files are left for `remove`.
    pub fn cancel(&self, id: &str) -> Result<Download, EngineError> {
        if let Some(running) = self.running().get(id) {
            running.cancel.cancel();
        }
        self.dequeue(id);
        self.patch(id, &DownloadPatch::new().status(DownloadStatus::Canceled))?;
        self.notify_queue_changed();
        self.require_download(id)
    }

    /// Re-queues a failed download, keeping its verified chunks.
    pub fn retry(&self, id: &str) -> Result<Download, EngineError> {
        let download = self.require_download(id)?;
        if download.status == DownloadStatus::Downloading {
            return Err(EngineError::new(
                ErrorCode::PreconditionFailed,
                "The download is already running",
            ));
        }
        self.patch(
            id,
            &DownloadPatch::new()
                .status(DownloadStatus::Queued)
                .retry_count(0)
                .error(None, None),
        )?;
        self.enqueue(id)?;
        self.pump();
        self.require_download(id)
    }

    /// Removes a download, optionally deleting its partial/final files.
    pub async fn remove(&self, id: &str, delete_files: bool) -> Result<(), EngineError> {
        let running = self.running().remove(id);
        if let Some(running) = running {
            running.cancel.cancel();
            let _ = running.handle.await;
        }
        self.dequeue(id);
        let download = self.require_download(id)?;
        if delete_files {
            for path in [Some(download.temp_path.clone()), download.final_path.clone()]
                .into_iter()
                .flatten()
            {
                if path.is_empty() {
                    continue;
                }
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        warn!(path, error = %error, "Could not delete download file");
                    }
                }
            }
        }
        {
            let db = self.lock_db()?;
            DownloadRepository::new(&db).remove(id).map_err(db_error)?;
        }
        let _ = self.inner.events.send(EngineEvent::Removed { id: id.to_string() });
        self.notify_queue_changed();
        Ok(())
    }

    pub fn pause_all(&self) {
        let running: Vec<(String, CancelToken)> = self
            .running()
            .iter()
            .map(|(id, task)| (id.clone(), task.cancel.clone()))
            .collect();
        for (_, cancel) in running {
            cancel.cancel();
        }
        let queued: Vec<String> = self.queue().drain(..).collect();
        for id in queued {
            let _ = self.patch(&id, &DownloadPatch::new().status(DownloadStatus::Paused));
        }
        self.notify_queue_changed();
    }

    pub fn resume_all(&self) {
        let ids: Vec<String> = {
            let db = match self.lock_db() {
                Ok(db) => db,
                Err(_) => return,
            };
            match DownloadRepository::new(&db).list() {
                Ok(rows) => rows
                    .into_iter()
                    .filter(|row| row.status == DownloadStatus::Paused)
                    .map(|row| row.id)
                    .collect(),
                Err(_) => return,
            }
        };
        for id in ids {
            let _ = self.resume(&id);
        }
    }

    pub fn reorder(&self, ordered_ids: &[DownloadId]) -> Result<(), EngineError> {
        {
            let mut queue = self
                .inner
                .queue
                .lock()
                .map_err(|_| EngineError::new(ErrorCode::Internal, "Queue lock poisoned"))?;
            let mut ordered: Vec<DownloadId> = queue.drain(..).collect();
            ordered.sort_by_key(|id| {
                ordered_ids
                    .iter()
                    .position(|ordered| ordered == id)
                    .unwrap_or(usize::MAX)
            });
            queue.extend(ordered);
        }
        self.notify_queue_changed();
        Ok(())
    }

    pub fn set_priority(&self, id: &str, priority: i64) -> Result<Download, EngineError> {
        self.patch(id, &DownloadPatch::new().priority(priority))?;
        self.sort_queue();
        self.pump();
        self.require_download(id)
    }

    pub fn set_speed_limit(&self, id: &str, bytes_per_second: Option<u64>) -> Result<Download, EngineError> {
        self.patch(id, &DownloadPatch::new().speed_limit(bytes_per_second))?;
        Ok(self.require_download(id)?)
    }

    pub fn set_global_speed_limit(&self, bytes_per_second: Option<u64>) -> Result<(), EngineError> {
        let mut limiter = self
            .inner
            .limiter
            .lock()
            .map_err(|_| EngineError::new(ErrorCode::Internal, "Rate limiter lock poisoned"))?;
        limiter.set_global_rate(bytes_per_second.unwrap_or(0) as f64);
        Ok(())
    }

    pub fn settings(&self) -> TransferSettings {
        self.inner
            .settings
            .lock()
            .map(|settings| settings.clone())
            .unwrap_or_default()
    }

    pub fn set_settings(&self, settings: TransferSettings) {
        if let Ok(mut current) = self.inner.settings.lock() {
            *current = settings;
        }
        self.pump();
    }

    pub fn get_stats(&self) -> EngineStats {
        let marker = |statuses: &[DownloadStatus]| -> u64 {
            self.lock_db()
                .ok()
                .and_then(|db| DownloadRepository::new(&db).count_by_status(statuses).ok())
                .unwrap_or(0)
        };
        EngineStats {
            active_downloads: self.running().len(),
            queued_downloads: self.queue().len(),
            completed_downloads: marker(&[DownloadStatus::Completed]) as usize,
            failed_downloads: marker(&[DownloadStatus::Failed]) as usize,
            total_speed: self.inner.total_speed.load(Ordering::SeqCst),
            session_bytes: self.inner.session_bytes.load(Ordering::SeqCst),
            global_speed_limit: self.settings().global_speed_limit,
            uptime_ms: self.inner.started_at.elapsed().as_millis() as u64,
        }
    }

    pub fn get_snapshots(&self) -> Result<Vec<DownloadSnapshot>, EngineError> {
        let downloads = {
            let db = self.lock_db()?;
            DownloadRepository::new(&db).list().map_err(db_error)?
        };
        Ok(downloads.iter().map(snapshot_for).collect())
    }

    pub fn get_snapshot(&self, id: &str) -> Result<Option<DownloadSnapshot>, EngineError> {
        let download = {
            let db = self.lock_db()?;
            DownloadRepository::new(&db).get(id).map_err(db_error)?
        };
        Ok(download.as_ref().map(snapshot_for))
    }

    pub fn is_active(&self, id: &str) -> bool {
        self.running().contains_key(id)
    }

    /// Stops every task and waits for them to finish.
    pub async fn shutdown(&self) {
        let running: Vec<RunningTask> = {
            let mut map = match self.inner.running.lock() {
                Ok(map) => map,
                Err(_) => return,
            };
            map.drain().map(|(_, task)| task).collect()
        };
        for task in &running {
            task.cancel.cancel();
        }
        for task in running {
            let _ = task.handle.await;
        }
        info!("Engine stopped");
    }

    /// Waits until no task is running and the queue is empty.
    /// Returns false on timeout. Intended for tests and the headless CLI.
    pub async fn wait_until_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.running().is_empty() && self.queue().is_empty() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        self.running().is_empty() && self.queue().is_empty()
    }

    /// Re-reconciles one download (or the whole library) against the disk.
    /// This is the "Rescan disk" action.
    ///
    /// Recovery is async I/O but the SQLite handle is a plain mutex, so the
    /// work runs on a blocking thread with its own current-thread runtime:
    /// the guard never crosses an await in *this* future, which keeps the
    /// returned future `Send` and usable from an async HTTP handler.
    pub async fn rescan(&self, id: Option<&str>) -> Result<RecoveryReport, EngineError> {
        let inner = self.inner.clone();
        let id = id.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| {
                    EngineError::new(
                        ErrorCode::Internal,
                        format!("Could not start the recovery runtime: {error}"),
                    )
                })?;
            runtime.block_on(async move {
                let db = inner.db.lock().map_err(|_| {
                    EngineError::new(ErrorCode::Internal, "Database lock poisoned")
                })?;
                match id.as_deref() {
                    Some(id) => verify_against_disk(&db, id, RecoveryOptions::default()).await,
                    None => run_recovery(&db, RecoveryOptions::default()).await,
                }
            })
        })
        .await
        .map_err(|error| {
            EngineError::new(ErrorCode::Internal, format!("Recovery task failed: {error}"))
        })?
    }

    // --- internals -----------------------------------------------------------

    fn lock_db(&self) -> Result<std::sync::MutexGuard<'_, Database>, EngineError> {
        self.inner
            .db
            .lock()
            .map_err(|_| EngineError::new(ErrorCode::Internal, "Database lock poisoned"))
    }

    fn running(&self) -> std::sync::MutexGuard<'_, HashMap<DownloadId, RunningTask>> {
        self.inner.running.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, VecDeque<DownloadId>> {
        self.inner.queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn require_download(&self, id: &str) -> Result<Download, EngineError> {
        let db = self.lock_db()?;
        DownloadRepository::new(&db)
            .get(id)
            .map_err(db_error)?
            .ok_or_else(|| EngineError::new(ErrorCode::Internal, format!("Unknown download: {id}")))
    }

    fn patch(&self, id: &str, patch: &DownloadPatch) -> Result<(), EngineError> {
        let db = self.lock_db()?;
        DownloadRepository::new(&db).update(id, patch).map_err(db_error)
    }

    fn next_priority(&self) -> Result<i64, EngineError> {
        let db = self.lock_db()?;
        let rows = DownloadRepository::new(&db).list().map_err(db_error)?;
        Ok(rows.iter().map(|row| row.priority).max().unwrap_or(-1) + 1)
    }

    fn enqueue(&self, id: &str) -> Result<(), EngineError> {
        {
            let mut queue = self.queue();
            if !queue.iter().any(|queued| queued == id) {
                queue.push_back(id.to_string());
            }
        }
        self.sort_queue();
        self.notify_queue_changed();
        Ok(())
    }

    fn dequeue(&self, id: &str) {
        self.queue().retain(|queued| queued != id);
        self.notify_queue_changed();
    }

    fn sort_queue(&self) {
        let priorities: HashMap<String, (i64, i64)> = self
            .lock_db()
            .ok()
            .and_then(|db| DownloadRepository::new(&db).list().ok())
            .map(|rows| {
                rows.into_iter()
                    .map(|row| (row.id, (row.priority, row.created_at)))
                    .collect()
            })
            .unwrap_or_default();
        if let Ok(mut queue) = self.inner.queue.lock() {
            let mut sorted: Vec<DownloadId> = queue.drain(..).collect();
            sorted.sort_by_key(|id| priorities.get(id).copied().unwrap_or((i64::MAX, i64::MAX)));
            queue.extend(sorted);
        }
    }

    fn notify_queue_changed(&self) {
        let _ = self.inner.events.send(EngineEvent::QueueChanged);
    }

    /// Starts queued downloads while slots are free. Re-entrancy guarded.
    fn pump(&self) {
        if self.inner.pumping.swap(true, Ordering::SeqCst) {
            return;
        }
        loop {
            let max_concurrent = self.settings().max_concurrent_downloads.max(1);
            if self.running().len() >= max_concurrent {
                break;
            }
            let next = self.queue().pop_front();
            let Some(id) = next else {
                break;
            };
            let download = match self.require_download(&id) {
                Ok(download) => download,
                Err(_) => continue,
            };
            if matches!(
                download.status,
                DownloadStatus::Completed | DownloadStatus::Canceled | DownloadStatus::Paused
            ) {
                continue;
            }
            self.spawn_task(download);
        }
        self.inner.pumping.store(false, Ordering::SeqCst);
    }

    fn spawn_task(&self, download: Download) {
        let id = download.id.clone();
        let cancel = CancelToken::new();
        let ctx = TaskContext {
            db: self.inner.db.clone(),
            settings: self.settings(),
            rate_limiter: self.inner.limiter.clone(),
            http: self.inner.http.clone(),
            cancel: cancel.clone(),
            emit: self.inner.task_tx.clone(),
            auth_headers: None,
        };
        let engine = self.clone();
        let task_id = id.clone();
        let handle = tokio::spawn(async move {
            let mut task = DownloadTask::new(ctx, download);
            let result = task.run().await;
            if let Err(error) = &result {
                engine.record_task_error(&task_id, error);
            }
            let _ = engine.running().remove(&task_id);
            engine.pump();
        });
        self.running().insert(id, RunningTask { cancel, handle });
    }

    /// Persists the terminal state of a task that returned without one.
    fn record_task_error(&self, id: &str, error: &EngineError) {
        let current = match self.require_download(id) {
            Ok(download) => download.status,
            Err(_) => return,
        };
        if current == DownloadStatus::Completed || current == DownloadStatus::Canceled {
            return;
        }
        let patch = if moth_core::is_canceled(error) {
            DownloadPatch::new().status(DownloadStatus::Paused)
        } else {
            DownloadPatch::new()
                .status(DownloadStatus::Failed)
                .error(Some(error.code), Some(&error.message))
        };
        if let Err(patch_error) = self.patch(id, &patch) {
            warn!(id, error = %patch_error, "Could not record task outcome");
        }
        let _ = self.inner.events.send(EngineEvent::Status {
            id: id.to_string(),
            status: if moth_core::is_canceled(error) {
                DownloadStatus::Paused
            } else {
                DownloadStatus::Failed
            },
        });
    }
}

fn snapshot_for(download: &Download) -> DownloadSnapshot {
    DownloadSnapshot {
        download: download.clone(),
        speed: 0,
        eta: None,
        chunks_complete: 0,
        chunks_total: 0,
        chunk_bitmap: Vec::new(),
    }
}

fn validate_url(url: &str) -> Result<(), EngineError> {
    let parsed = url::Url::parse(url).map_err(|_| {
        EngineError::new(ErrorCode::PreconditionFailed, format!("Not a valid URL: {url}"))
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(EngineError::new(
            ErrorCode::PreconditionFailed,
            format!("Refusing {} - only http and https are supported", parsed.scheme()),
        ));
    }
    Ok(())
}

fn db_error(error: moth_db::DbError) -> EngineError {
    EngineError::new(ErrorCode::Internal, error.to_string())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::{header::RANGE, HeaderMap as AxumHeaders, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use axum::Router;
    use moth_db::schema::migrate;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("moth-engine-{tag}-{}", uuid::Uuid::new_v4()));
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

    fn payload(length: usize) -> Vec<u8> {
        (0..length).map(|index| (index % 251) as u8).collect()
    }

    struct ServerState {
        bytes: Vec<u8>,
        delay_ms: u64,
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
    }

    async fn serve(bytes: Vec<u8>, delay_ms: u64) -> (String, Arc<ServerState>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("addr");
        let state = Arc::new(ServerState {
            bytes,
            delay_ms,
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
        });
        let app = Router::new().route("/file.bin", get(handle)).with_state(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        (format!("http://{address}/file.bin"), state, server)
    }

    async fn handle(State(state): State<Arc<ServerState>>, headers: AxumHeaders) -> Response {
        let current = state.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        state.max_in_flight.fetch_max(current, Ordering::SeqCst);
        if state.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(state.delay_ms)).await;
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
        let response = match requested {
            Some((start, end)) if start <= end && start < state.bytes.len() => {
                let mut response_headers = AxumHeaders::new();
                response_headers.insert(
                    axum::http::header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{}", state.bytes.len()).parse().expect("range"),
                );
                (StatusCode::PARTIAL_CONTENT, response_headers, state.bytes[start..=end].to_vec())
                    .into_response()
            }
            _ => (StatusCode::OK, state.bytes.clone()).into_response(),
        };
        state.in_flight.fetch_sub(1, Ordering::SeqCst);
        response
    }

    #[tokio::test]
    async fn adds_and_completes_a_download() {
        let dir = TempDir::new("add");
        let bytes = payload(128 * 1024);
        let (url, _server, _handle) = serve(bytes.clone(), 0).await;
        let engine = DownloadEngine::new(
            test_db(&dir.0),
            settings(&dir.0),
            HttpClient::new().expect("client"),
        )
        .expect("engine");

        let download = engine
            .add(AddDownloadRequest { url, ..AddDownloadRequest::default() })
            .expect("add");
        assert!(engine.wait_until_idle(Duration::from_secs(10)).await);

        let snapshot = engine.get_snapshot(&download.id).expect("snapshot").expect("row");
        assert_eq!(snapshot.download.status, DownloadStatus::Completed);
        let final_path = snapshot.download.final_path.expect("final path");
        assert_eq!(tokio::fs::read(final_path).await.expect("read"), bytes);
    }

    #[tokio::test]
    async fn respects_the_concurrency_limit() {
        let dir = TempDir::new("limit");
        let bytes = payload(64 * 1024);
        let (url, server, _handle) = serve(bytes, 40).await;
        let mut config = settings(&dir.0);
        config.max_concurrent_downloads = 1;
        let engine = DownloadEngine::new(
            test_db(&dir.0),
            config,
            HttpClient::new().expect("client"),
        )
        .expect("engine");

        for _ in 0..3 {
            engine
                .add(AddDownloadRequest {
                    url: url.clone(),
                    connections: Some(1),
                    ..AddDownloadRequest::default()
                })
                .expect("add");
        }
        assert!(engine.wait_until_idle(Duration::from_secs(20)).await);
        assert_eq!(
            server.max_in_flight.load(Ordering::SeqCst),
            1,
            "only one download may hold a slot at a time"
        );
    }

    #[tokio::test]
    async fn pause_then_resume_completes() {
        let dir = TempDir::new("pause");
        let bytes = payload(2 * 1024 * 1024);
        let (url, _server, _handle) = serve(bytes.clone(), 20).await;
        let mut config = settings(&dir.0);
        config.chunk_size = 64 * 1024;
        let engine = DownloadEngine::new(
            test_db(&dir.0),
            config,
            HttpClient::new().expect("client"),
        )
        .expect("engine");

        let download = engine
            .add(AddDownloadRequest {
                url,
                connections: Some(2),
                ..AddDownloadRequest::default()
            })
            .expect("add");
        tokio::time::sleep(Duration::from_millis(120)).await;
        engine.pause(&download.id).expect("pause");
        assert!(engine.wait_until_idle(Duration::from_secs(10)).await);
        let paused = engine.get_snapshot(&download.id).expect("snapshot").expect("row");
        assert_eq!(paused.download.status, DownloadStatus::Paused);

        engine.resume(&download.id).expect("resume");
        assert!(engine.wait_until_idle(Duration::from_secs(20)).await);
        let done = engine.get_snapshot(&download.id).expect("snapshot").expect("row");
        assert_eq!(done.download.status, DownloadStatus::Completed);
        let final_path = done.download.final_path.expect("final path");
        assert_eq!(tokio::fs::read(final_path).await.expect("read"), bytes);
    }
}
