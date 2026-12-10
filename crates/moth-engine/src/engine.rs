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

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use moth_core::rate_limiter::CompositeRateLimiter;
use moth_core::{
    AddDownloadRequest, CreateQueuePlanRequest, Download, DownloadCategory, DownloadId,
    DownloadSnapshot, DownloadStatus, EngineError, EngineStats, ErrorCode, QueuePlan,
    QueuePlanEndAction, QueuePlanMode, QueuePlanStatus, QueuePlanStrategy, TransferSettings,
};
use moth_db::{Database, DownloadPatch, DownloadRepository, QueuePlanRepository};
use moth_net::{CancelToken, HttpClient};
use moth_torrent::{TorrentEngine, TorrentHandle};
use tokio::sync::{broadcast, mpsc};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{info, warn};

use crate::recovery::{run_recovery, verify_against_disk, RecoveryOptions, RecoveryReport};
use crate::task::{
    filename_from_url, sanitize_filename, DownloadTask, TaskContext, TaskEvent, TaskProgress,
};
use crate::torrent_task::{
    torrent_download_dir, torrent_metainfo_path, TorrentContext, TorrentControl,
};

/// Events the UI or an agent observes.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    Progress(TaskProgress),
    Status { id: DownloadId, status: DownloadStatus },
    Finished { id: DownloadId, final_path: String },
    Failed { id: DownloadId, code: ErrorCode, message: String },
    Removed { id: DownloadId },
    QueueChanged,
    QueuePlansChanged(Vec<QueuePlan>),
}

struct RunningTask {
    cancel: CancelToken,
    handle: tokio::task::JoinHandle<()>,
    /// Present when the task is a BitTorrent transfer.
    torrent: Option<TorrentControl>,
}

/// Queue constraints derived from persisted plans for one pump decision.
#[derive(Default)]
struct PlanContext {
    /// Downloads owned by scheduled plans; the ordinary queue may not start them.
    reserved: HashSet<DownloadId>,
    /// Running focus plan: only these downloads may start.
    focus: Option<HashSet<DownloadId>>,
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
    /// One-second plan scheduler; absent until `start` and after `shutdown`.
    scheduler: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    shutting_down: AtomicBool,
    /// BitTorrent session, created on the first torrent job. Torrent tasks do
    /// not share the HTTP limiter, quotas or range recovery.
    torrent: Arc<AsyncMutex<Option<TorrentEngine>>>,
    /// Torrent handles stopped by a pause or failure. Kept until the download
    /// is removed (or resumed), so their file handles can be released.
    parked: Arc<StdMutex<HashMap<DownloadId, TorrentHandle>>>,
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
            scheduler: StdMutex::new(None),
            shutting_down: AtomicBool::new(false),
            torrent: Arc::new(AsyncMutex::new(None)),
            parked: Arc::new(StdMutex::new(HashMap::new())),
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

    /// Runs crash recovery, restores persisted queue plans, then resumes
    /// interrupted work. Call once at startup.
    pub async fn start(&self) -> Result<RecoveryReport, EngineError> {
        let report = {
            let db = self.lock_db()?;
            run_recovery(&db, RecoveryOptions::default()).await?
        };
        // A running plan owns its selected rows: recovery may have paused them,
        // so restore them before the ordinary resume pass.
        self.restore_running_queue_plans();
        let ids: Vec<DownloadId> = {
            let db = self.lock_db()?;
            DownloadRepository::new(&db)
                .list()
                .map_err(db_error)?
                .into_iter()
                .filter(|download| {
                    matches!(
                        download.status,
                        DownloadStatus::Queued
                            | DownloadStatus::Connecting
                            | DownloadStatus::Downloading
                            | DownloadStatus::Scheduled
                    )
                })
                .map(|download| download.id)
                .collect()
        };
        for id in ids {
            self.enqueue(&id)?;
        }
        // Apply transitions that came due while the app was closed before the
        // periodic ticker takes over.
        self.tick_queue_plans();
        self.start_scheduler();
        self.pump();
        info!(repaired = report.repaired, "Engine started");
        Ok(report)
    }

    /// Adds a download and queues it.
    pub fn add(&self, request: AddDownloadRequest) -> Result<Download, EngineError> {
        validate_url(&request.url)?;
        let torrent = moth_core::torrent::is_torrent_source(&request.url);
        let filename = request
            .filename
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| {
                if torrent {
                    torrent_filename(&request.url)
                } else {
                    filename_from_url(&request.url)
                }
            });
        let now = now_ms();
        let id = uuid::Uuid::new_v4().to_string();
        let priority = self.next_priority()?;
        let mut download = Download {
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
        if torrent {
            // Torrents live in their own per-download directory under the
            // managed sidecar root, like the TypeScript app.
            download.temp_path = torrent_download_dir(&self.settings(), &id)
                .to_string_lossy()
                .into_owned();
            download.content_type = Some("application/x-bittorrent".to_string());
            download.accept_ranges = false;
        }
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
            if let Some(torrent) = &running.torrent {
                torrent.pause();
            }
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
            if let Some(torrent) = &running.torrent {
                torrent.cancel(false);
            }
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
            if let Some(torrent) = &running.torrent {
                torrent.cancel(delete_files);
            }
            running.cancel.cancel();
            let _ = running.handle.await;
        }
        self.dequeue(id);
        let download = self.require_download(id)?;
        let parked = self
            .inner
            .parked
            .lock()
            .ok()
            .and_then(|mut parked| parked.remove(id));
        if let Some(handle) = parked {
            if let Err(error) = handle.remove(delete_files).await {
                warn!(id, error = %error, "Could not remove a parked torrent");
            }
        }
        if delete_files {
            for path in [Some(download.temp_path.clone()), download.final_path.clone()]
                .into_iter()
                .flatten()
            {
                if path.is_empty() {
                    continue;
                }
                match remove_path(&path).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        warn!(path, error = %error, "Could not delete download file");
                    }
                }
            }
        }
        if moth_core::torrent::is_torrent_source(&download.url) {
            let path = torrent_metainfo_path(&self.settings(), id);
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    warn!(path = %path.display(), error = %error, "Could not delete torrent metainfo");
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
        let running: Vec<(CancelToken, Option<TorrentControl>)> = self
            .running()
            .values()
            .map(|task| (task.cancel.clone(), task.torrent.clone()))
            .collect();
        for (cancel, torrent) in running {
            if let Some(torrent) = torrent {
                torrent.pause();
            }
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

    /// Removes completed rows from the library (files stay on disk).
    pub fn clear_completed(&self) -> Result<Vec<DownloadId>, EngineError> {
        let ids: Vec<DownloadId> = {
            let db = self.lock_db()?;
            DownloadRepository::new(&db)
                .list_by_status(&[DownloadStatus::Completed])
                .map_err(db_error)?
                .into_iter()
                .map(|row| row.id)
                .collect()
        };
        if ids.is_empty() {
            return Ok(ids);
        }
        {
            let db = self.lock_db()?;
            for id in &ids {
                DownloadRepository::new(&db).remove(id).map_err(db_error)?;
            }
        }
        for id in &ids {
            let _ = self.inner.events.send(EngineEvent::Removed { id: id.clone() });
        }
        self.notify_queue_changed();
        Ok(ids)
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

    // --- queue plans ---------------------------------------------------------

    /// Every persisted plan, newest start first (the repository's order).
    pub fn list_queue_plans(&self) -> Result<Vec<QueuePlan>, EngineError> {
        let db = self.lock_db()?;
        QueuePlanRepository::new(&db).list().map_err(db_error)
    }

    /// Validates and persists a new scheduled plan, returning the full list.
    pub fn create_queue_plan(
        &self,
        request: CreateQueuePlanRequest,
    ) -> Result<Vec<QueuePlan>, EngineError> {
        let end = request
            .duration_minutes
            .checked_mul(moth_core::queue_plan::MINUTE_MS)
            .and_then(|duration| request.starts_at.checked_add(duration))
            .ok_or_else(|| {
                EngineError::new(ErrorCode::PreconditionFailed, "Plan end time is out of range")
            })?;
        {
            let db = self.lock_db()?;
            let existing_plans = QueuePlanRepository::new(&db).list().map_err(db_error)?;
            let downloads = DownloadRepository::new(&db);
            let mut seen = HashSet::with_capacity(request.download_ids.len());
            for id in &request.download_ids {
                if !seen.insert(id.clone()) {
                    return Err(EngineError::new(
                        ErrorCode::PreconditionFailed,
                        "A selected download appears more than once in the plan",
                    ));
                }
                let download = downloads.get(id).map_err(db_error)?.ok_or_else(|| {
                    EngineError::new(
                        ErrorCode::PreconditionFailed,
                        "A selected download no longer exists",
                    )
                })?;
                if !matches!(
                    download.status,
                    DownloadStatus::Queued | DownloadStatus::Paused
                ) {
                    return Err(EngineError::new(
                        ErrorCode::PreconditionFailed,
                        format!(
                            "{} must be queued or paused to add it to a plan",
                            download.filename
                        ),
                    ));
                }
                if existing_plans
                    .iter()
                    .any(|plan| plan.is_active() && plan.download_ids.contains(id))
                {
                    return Err(EngineError::new(
                        ErrorCode::PreconditionFailed,
                        format!("{} is already reserved by another plan", download.filename),
                    ));
                }
            }
            let selected: HashSet<&str> =
                request.download_ids.iter().map(String::as_str).collect();
            for plan in &existing_plans {
                if !plan.is_active() {
                    continue;
                }
                if !(request.starts_at < plan.ends_at() && plan.starts_at < end) {
                    continue;
                }
                let shares_downloads = plan
                    .download_ids
                    .iter()
                    .any(|id| selected.contains(id.as_str()));
                if plan.mode == QueuePlanMode::Focus
                    || request.mode == QueuePlanMode::Focus
                    || shares_downloads
                {
                    return Err(EngineError::new(
                        ErrorCode::PreconditionFailed,
                        format!(
                            "This plan conflicts with \"{}\". Overlapping window plans must use different downloads; only one focus plan can own the queue at a time.",
                            plan.name
                        ),
                    ));
                }
            }
            let plan = QueuePlan {
                id: uuid::Uuid::new_v4().to_string(),
                name: request.name,
                download_ids: request.download_ids,
                starts_at: request.starts_at,
                duration_minutes: request.duration_minutes,
                mode: request.mode,
                strategy: request.strategy,
                end_action: request.end_action,
                status: QueuePlanStatus::Scheduled,
                created_at: now_ms(),
                ended_at: None,
            };
            QueuePlanRepository::new(&db)
                .insert(&plan)
                .map_err(db_error)?;
        }
        self.sort_queue();
        self.emit_queue_plans_changed();
        self.pump();
        self.list_queue_plans()
    }

    /// Cancels a scheduled/running plan, releasing its reservation.
    pub fn cancel_queue_plan(&self, id: &str) -> Result<Vec<QueuePlan>, EngineError> {
        let plan = self.require_queue_plan(id)?;
        if plan.is_active() {
            {
                let db = self.lock_db()?;
                QueuePlanRepository::new(&db)
                    .update_status(&plan.id, QueuePlanStatus::Canceled, Some(now_ms()))
                    .map_err(db_error)?;
            }
            self.sort_queue();
            self.emit_queue_plans_changed();
            self.pump();
        }
        self.list_queue_plans()
    }

    /// Deletes a finished plan. Active plans must be canceled first.
    pub fn remove_queue_plan(&self, id: &str) -> Result<Vec<QueuePlan>, EngineError> {
        let plan = self.require_queue_plan(id)?;
        if plan.is_active() {
            return Err(EngineError::new(
                ErrorCode::PreconditionFailed,
                "Cancel a scheduled or running plan before removing it",
            ));
        }
        {
            let db = self.lock_db()?;
            QueuePlanRepository::new(&db).remove(id).map_err(db_error)?;
        }
        self.emit_queue_plans_changed();
        self.list_queue_plans()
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
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        if let Ok(mut slot) = self.inner.scheduler.lock() {
            if let Some(handle) = slot.take() {
                handle.abort();
            }
        }
        let running: Vec<RunningTask> = {
            let mut map = match self.inner.running.lock() {
                Ok(map) => map,
                Err(_) => return,
            };
            map.drain().map(|(_, task)| task).collect()
        };
        for task in &running {
            if let Some(torrent) = &task.torrent {
                torrent.pause();
            }
            task.cancel.cancel();
        }
        for task in running {
            let _ = task.handle.await;
        }
        let torrent = { self.inner.torrent.lock().await.take() };
        if let Some(torrent) = torrent {
            torrent.shutdown().await;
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

    fn require_queue_plan(&self, id: &str) -> Result<QueuePlan, EngineError> {
        let db = self.lock_db()?;
        QueuePlanRepository::new(&db)
            .get(id)
            .map_err(db_error)?
            .ok_or_else(|| {
                EngineError::new(ErrorCode::PreconditionFailed, "Queue plan not found")
            })
    }

    fn emit_queue_plans_changed(&self) {
        if let Ok(plans) = self.list_queue_plans() {
            let _ = self.inner.events.send(EngineEvent::QueuePlansChanged(plans));
        }
    }

    /// Recovery pauses interrupted rows; an active persisted plan owns its
    /// selected items, so put them back in the queue.
    fn restore_running_queue_plans(&self) {
        let plans = match self.list_queue_plans() {
            Ok(plans) => plans,
            Err(error) => {
                warn!(error = %error, "Could not restore queue plans");
                return;
            }
        };
        for plan in plans
            .into_iter()
            .filter(|plan| plan.status == QueuePlanStatus::Running)
        {
            for id in plan.download_ids {
                let paused = self
                    .require_download(&id)
                    .map(|download| download.status == DownloadStatus::Paused)
                    .unwrap_or(false);
                if paused {
                    if let Err(error) = self.patch(
                        &id,
                        &DownloadPatch::new()
                            .status(DownloadStatus::Queued)
                            .error(None, None),
                    ) {
                        warn!(id, error = %error, "Could not requeue a planned download");
                    }
                }
            }
        }
    }

    fn finish_queue_plan(&self, plan: &QueuePlan, pause_remaining: bool) {
        if pause_remaining {
            for id in &plan.download_ids {
                let Ok(download) = self.require_download(id) else {
                    continue;
                };
                if matches!(
                    download.status,
                    DownloadStatus::Completed | DownloadStatus::Failed | DownloadStatus::Canceled
                ) {
                    continue;
                }
                if matches!(
                    download.status,
                    DownloadStatus::Downloading | DownloadStatus::Connecting
                ) {
                    let _ = self.pause(id);
                } else if download.status == DownloadStatus::Queued {
                    self.dequeue(id);
                    let _ =
                        self.patch(id, &DownloadPatch::new().status(DownloadStatus::Paused));
                }
            }
        }
        {
            let Ok(db) = self.lock_db() else {
                return;
            };
            if let Err(error) = QueuePlanRepository::new(&db).update_status(
                &plan.id,
                QueuePlanStatus::Completed,
                Some(now_ms()),
            ) {
                warn!(id = %plan.id, error = %error, "Could not complete queue plan");
            }
        }
        self.sort_queue();
        self.emit_queue_plans_changed();
        self.pump();
    }

    /// Advances plan state: starts due plans, keeps running members queued and
    /// closes finished or expired windows. The scheduler calls this each second.
    fn tick_queue_plans(&self) {
        let now = now_ms();
        let plans = match self.list_queue_plans() {
            Ok(plans) => plans,
            Err(error) => {
                warn!(error = %error, "Could not evaluate queue plans");
                return;
            }
        };
        let mut should_pump = false;

        for plan in &plans {
            if plan.status != QueuePlanStatus::Scheduled || plan.starts_at > now {
                continue;
            }
            {
                let Ok(db) = self.lock_db() else {
                    return;
                };
                if let Err(error) =
                    QueuePlanRepository::new(&db).update_status(
                        &plan.id,
                        QueuePlanStatus::Running,
                        None,
                    )
                {
                    warn!(id = %plan.id, error = %error, "Could not start queue plan");
                    continue;
                }
            }
            for id in &plan.download_ids {
                match self.require_download(id) {
                    Ok(download) if download.status == DownloadStatus::Paused => {
                        if self
                            .patch(
                                id,
                                &DownloadPatch::new()
                                    .status(DownloadStatus::Queued)
                                    .error(None, None),
                            )
                            .is_ok()
                        {
                            let _ = self.enqueue(id);
                            should_pump = true;
                        }
                    }
                    Ok(download) if download.status == DownloadStatus::Queued => {
                        let _ = self.enqueue(id);
                        should_pump = true;
                    }
                    _ => {}
                }
            }
            info!(
                id = %plan.id,
                mode = plan.mode.as_str(),
                strategy = plan.strategy.as_str(),
                "Queue plan started"
            );
            self.emit_queue_plans_changed();
            self.sort_queue();
        }

        // Re-read: the first pass changed statuses.
        let plans = self.list_queue_plans().unwrap_or_default();
        for plan in &plans {
            if plan.status != QueuePlanStatus::Running {
                continue;
            }
            for id in &plan.download_ids {
                if let Ok(download) = self.require_download(id) {
                    if download.status == DownloadStatus::Queued && !self.queue_contains(id) {
                        let _ = self.enqueue(id);
                        should_pump = true;
                    }
                }
            }
            let all_finished = plan.download_ids.iter().all(|id| {
                match self.require_download(id) {
                    Ok(download) => matches!(
                        download.status,
                        DownloadStatus::Completed
                            | DownloadStatus::Failed
                            | DownloadStatus::Canceled
                    ),
                    Err(_) => true,
                }
            });
            if all_finished {
                self.finish_queue_plan(plan, false);
            } else if plan.ends_at() <= now {
                self.finish_queue_plan(plan, plan.end_action == QueuePlanEndAction::Pause);
            }
        }
        if should_pump {
            self.pump();
        }
    }

    /// What persisted plans allow the pump to start right now.
    fn plan_context(&self) -> PlanContext {
        let plans = self.list_queue_plans().unwrap_or_default();
        let mut context = PlanContext::default();
        for plan in plans {
            match plan.status {
                QueuePlanStatus::Scheduled => context.reserved.extend(plan.download_ids),
                QueuePlanStatus::Running
                    if plan.mode == QueuePlanMode::Focus && context.focus.is_none() =>
                {
                    context.focus = Some(plan.download_ids.into_iter().collect());
                }
                _ => {}
            }
        }
        context
    }

    fn start_scheduler(&self) {
        let Ok(mut slot) = self.inner.scheduler.lock() else {
            return;
        };
        if slot.is_some() {
            return;
        }
        let engine = self.clone();
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                if engine.inner.shutting_down.load(Ordering::SeqCst) {
                    break;
                }
                engine.tick_queue_plans();
            }
        });
        *slot = Some(handle);
    }

    fn queue_contains(&self, id: &str) -> bool {
        self.queue().iter().any(|queued| queued == id)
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

    /// Orders the queue by the running plan (selected first, then the plan's
    /// strategy), then by priority and age.
    fn sort_queue(&self) {
        struct SortRow {
            priority: i64,
            created_at: i64,
            file_size: u64,
        }
        let default_row = SortRow {
            priority: i64::MAX,
            created_at: i64::MAX,
            file_size: 0,
        };
        let (plans, rows): (Vec<QueuePlan>, HashMap<String, SortRow>) = match self.lock_db() {
            Ok(db) => {
                let plans = QueuePlanRepository::new(&db).list().unwrap_or_default();
                let rows = DownloadRepository::new(&db)
                    .list()
                    .map(|downloads| {
                        downloads
                            .into_iter()
                            .map(|download| {
                                (
                                    download.id,
                                    SortRow {
                                        priority: download.priority,
                                        created_at: download.created_at,
                                        file_size: download.file_size,
                                    },
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (plans, rows)
            }
            Err(_) => (Vec::new(), HashMap::new()),
        };
        let active_plan = plans
            .into_iter()
            .find(|plan| plan.status == QueuePlanStatus::Running);
        let active_ids: HashSet<String> = active_plan
            .as_ref()
            .map(|plan| plan.download_ids.iter().cloned().collect())
            .unwrap_or_default();
        let active_order: HashMap<String, usize> = active_plan
            .as_ref()
            .map(|plan| {
                plan.download_ids
                    .iter()
                    .enumerate()
                    .map(|(index, id)| (id.clone(), index))
                    .collect()
            })
            .unwrap_or_default();
        let smallest_first = active_plan
            .as_ref()
            .is_some_and(|plan| plan.strategy == QueuePlanStrategy::SmallestFirst);

        if let Ok(mut queue) = self.inner.queue.lock() {
            let mut sorted: Vec<DownloadId> = queue.drain(..).collect();
            sorted.sort_by(|a, b| {
                let left = rows.get(a).unwrap_or(&default_row);
                let right = rows.get(b).unwrap_or(&default_row);
                let left_active = active_ids.contains(a);
                let right_active = active_ids.contains(b);
                if left_active != right_active {
                    return if left_active {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    };
                }
                if left_active && right_active && smallest_first {
                    let left_size = if left.file_size > 0 {
                        left.file_size
                    } else {
                        u64::MAX
                    };
                    let right_size = if right.file_size > 0 {
                        right.file_size
                    } else {
                        u64::MAX
                    };
                    if left_size != right_size {
                        return left_size.cmp(&right_size);
                    }
                }
                if left.priority != right.priority {
                    return left.priority.cmp(&right.priority);
                }
                if left_active && right_active {
                    let left_index = active_order.get(a).copied().unwrap_or(0);
                    let right_index = active_order.get(b).copied().unwrap_or(0);
                    return left_index.cmp(&right_index);
                }
                left.created_at.cmp(&right.created_at)
            });
            queue.extend(sorted);
        }
    }

    fn notify_queue_changed(&self) {
        let _ = self.inner.events.send(EngineEvent::QueueChanged);
    }

    /// Starts queued downloads while slots are free. Re-entrancy guarded.
    ///
    /// A scheduled plan reserves its downloads, and a running focus plan
    /// restricts new starts to its selected set. Running transfers are never
    /// disturbed here.
    fn pump(&self) {
        if self.inner.pumping.swap(true, Ordering::SeqCst) {
            return;
        }
        loop {
            let max_concurrent = self.settings().max_concurrent_downloads.max(1);
            if self.running().len() >= max_concurrent {
                break;
            }
            let context = self.plan_context();
            let next = {
                let running = self.running();
                let mut queue = self.queue();
                let position = queue.iter().position(|id| {
                    !running.contains_key(id)
                        && !context.reserved.contains(id)
                        && context
                            .focus
                            .as_ref()
                            .is_none_or(|focus| focus.contains(id))
                });
                position.and_then(|index| queue.remove(index))
            };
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
        let torrent = moth_core::torrent::is_torrent_source(&download.url)
            .then(TorrentControl::new);
        let engine = self.clone();
        let task_id = id.clone();
        let settings = self.settings();
        let db = self.inner.db.clone();
        let http = self.inner.http.clone();
        let emit = self.inner.task_tx.clone();
        let limiter = self.inner.limiter.clone();
        let torrent_engine = self.inner.torrent.clone();
        let parked = self.inner.parked.clone();
        let cancel_task = cancel.clone();
        let control = torrent.clone();
        let handle = tokio::spawn(async move {
            let result = if let Some(control) = control {
                let ctx = TorrentContext {
                    db,
                    settings,
                    http,
                    engine: torrent_engine,
                    parked,
                    cancel: cancel_task,
                    emit,
                    control,
                };
                let mut task = crate::torrent_task::TorrentTask::new(ctx, download);
                task.run().await
            } else {
                let ctx = TaskContext {
                    db,
                    settings,
                    rate_limiter: limiter,
                    http,
                    cancel: cancel_task,
                    emit,
                    auth_headers: None,
                };
                let mut task = DownloadTask::new(ctx, download);
                task.run().await
            };
            if let Err(error) = &result {
                engine.record_task_error(&task_id, error);
            }
            let _ = engine.running().remove(&task_id);
            engine.pump();
        });
        self.running().insert(
            id,
            RunningTask {
                cancel,
                handle,
                torrent,
            },
        );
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
    // BitTorrent sources (magnet, remote .torrent, imported .torrent) are not
    // HTTP transfers and are routed to the torrent task.
    if moth_core::torrent::is_torrent_source(url) {
        return Ok(());
    }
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

/// Default display name for a torrent row.
fn torrent_filename(url: &str) -> String {
    let name = if let Some(magnet) = moth_core::torrent::parse_magnet_uri(url) {
        magnet
            .display_name
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "torrent".to_string())
    } else if moth_core::torrent::is_imported_torrent_file_uri(url) {
        let tail = &url[url.len().saturating_sub(8)..];
        format!("Torrent {tail}")
    } else {
        filename_from_url(url)
    };
    sanitize_filename(&name)
}

/// Deletes a file, or a whole directory for torrent downloads.
async fn remove_path(path: &str) -> std::io::Result<()> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_dir() => tokio::fs::remove_dir_all(path).await,
        Ok(_) => tokio::fs::remove_file(path).await,
        Err(error) => Err(error),
    }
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
