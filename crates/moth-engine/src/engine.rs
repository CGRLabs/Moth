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
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use moth_core::backoff::{compute_backoff_delay, BackoffOptions};
use moth_core::if_range::select_if_range_validator;
use moth_core::planner::{PlanOptions, choose_chunk_size, plan_chunks};
use moth_core::rate_limiter::CompositeRateLimiter;
use moth_core::{
    AddDownloadRequest, ChecksumAlgorithm, ChecksumSpec, CreateQueuePlanRequest, Download,
    DownloadCategory, DownloadId, DownloadSnapshot, DownloadStatus, EngineError, EngineStats,
    ErrorCode, Preview, PreviewKind, QueuePlan, QueuePlanEndAction, QueuePlanMode, QueuePlanStatus,
    QueuePlanStrategy, TorrentFileView, TransferSettings,
};
use moth_db::{ChunkRepository, Database, DownloadPatch, DownloadRepository, QueuePlanRepository};
use moth_net::{CancelToken, ClientOptions, HeaderValue, HttpClient, ResponseHeaders};
use moth_torrent::{
    MAX_METAINFO_BYTES, TorrentEngine, TorrentHandle, parse_metainfo, validate_file_selection,
};
use sha2::{Digest, Sha256};
use moth_video::{
    AudioOutputFormat, EnsureHelpersOptions, HttpHelperSource, MediaSubtitleTrack,
    ProcessDownloadRunner, StdProcessRunner, VideoCaptureFormat,
};
use tokio::sync::{broadcast, mpsc};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{info, warn};

use crate::recovery::{run_recovery, verify_against_disk, RecoveryOptions, RecoveryReport};
use crate::task::{
    AuthHeaderProvider, category_for, filename_from_content_disposition, filename_from_url,
    sanitize_filename, DownloadTask, TaskContext, TaskEvent, TaskProgress,
};
use crate::torrent_task::{
    torrent_download_dir, torrent_metainfo_path, TorrentContext, TorrentControl,
};
use crate::video_task::{
    clear_video_work_directory, resolve_media_page, route_task_source, MediaPageResolution,
    MediaRequestOptions, TaskRoute, VideoContext, VideoControl, VideoTask,
};

#[path = "preview.rs"]
mod preview;

/// Events the UI or an agent observes.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    Progress(TaskProgress),
    Status { id: DownloadId, status: DownloadStatus },
    Finished { id: DownloadId, final_path: String },
    Failed { id: DownloadId, code: ErrorCode, message: String },
    Removed { id: DownloadId },
    /// A scheduled start time arrived and the download was queued.
    SchedulerFired { id: DownloadId, at: i64 },
    /// A human-readable log line belonging to one download.
    DownloadLog { id: DownloadId, line: String },
    QueueChanged,
    QueuePlansChanged(Vec<QueuePlan>),
}

struct RunningTask {
    cancel: CancelToken,
    handle: tokio::task::JoinHandle<()>,
    /// Present when the task is a BitTorrent transfer.
    torrent: Option<TorrentControl>,
    /// Present when the task is a media transfer.
    video: Option<VideoControl>,
}

/// Queue constraints derived from persisted plans for one pump decision.
#[derive(Default)]
struct PlanContext {
    /// Downloads owned by scheduled plans; the ordinary queue may not start them.
    reserved: HashSet<DownloadId>,
    /// Running focus plan: only these downloads may start.
    focus: Option<HashSet<DownloadId>>,
}

/// What the engine remembers about a media row between task runs.
#[derive(Clone)]
struct PendingMedia {
    request: MediaRequestOptions,
    /// Set once the page resolved to a direct stream; a resume must not
    /// re-resolve the already-direct URL.
    resolution: Option<MediaPageResolution>,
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
    /// Media choices for rows added through `add_media`, kept until the row
    /// completes or is removed so a resume/retry reuses them.
    media_requests: StdMutex<HashMap<DownloadId, PendingMedia>>,
    /// Per-download auth header providers, resolved at request time so
    /// credentials never enter the database row. In-memory only.
    auth_providers: StdMutex<HashMap<DownloadId, AuthHeaderProvider>>,
    /// In-flight review lookups, so `start_review_download` can wait for the
    /// probe the stage began. Removed by the lookup task itself when it ends.
    review_lookups: StdMutex<HashMap<DownloadId, tokio::task::JoinHandle<()>>>,
    /// yt-dlp/FFmpeg helper configuration; set by the desktop shell.
    video_options: StdMutex<Option<EnsureHelpersOptions>>,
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
            media_requests: StdMutex::new(HashMap::new()),
            auth_providers: StdMutex::new(HashMap::new()),
            review_lookups: StdMutex::new(HashMap::new()),
            video_options: StdMutex::new(None),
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
                    TaskEvent::Log { id, line } => EngineEvent::DownloadLog {
                        id: id.clone(),
                        line: line.clone(),
                    },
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
                    // Scheduled rows wait for `tick_scheduled_downloads`;
                    // enqueueing them here would start them early.
                    matches!(
                        download.status,
                        DownloadStatus::Queued
                            | DownloadStatus::Connecting
                            | DownloadStatus::Downloading
                    )
                })
                .map(|download| download.id)
                .collect()
        };
        for id in ids {
            self.enqueue(&id)?;
        }
        // Review rows never transfer, but their link lookup may never have
        // finished before the app closed. Re-run it: the row deliberately stays
        // in Review until the user starts or configures it.
        let review_ids: Vec<DownloadId> = {
            let db = self.lock_db()?;
            DownloadRepository::new(&db)
                .list()
                .map_err(db_error)?
                .into_iter()
                .filter(|download| download.status == DownloadStatus::Review)
                .map(|download| download.id)
                .collect()
        };
        for id in review_ids {
            self.spawn_review_lookup(&id);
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
        self.insert_download(request, None, None)
    }

    /// Adds a download with an auth header provider resolved per request.
    /// The provider is held in memory; credentials never enter the row.
    pub fn add_with_auth(
        &self,
        request: AddDownloadRequest,
        auth: AuthHeaderProvider,
    ) -> Result<Download, EngineError> {
        self.insert_download(request, None, Some(auth))
    }

    /// Attaches an auth header provider to an existing download. The desktop
    /// shell uses it to re-arm credentials on rows resumed after a restart.
    pub fn set_auth_provider(&self, id: &str, provider: AuthHeaderProvider) {
        if let Ok(mut providers) = self.inner.auth_providers.lock() {
            providers.insert(id.to_string(), provider);
        }
    }

    /// Adds a media-page request and queues it.
    ///
    /// `options` carries the media shape when the caller did not put it in the
    /// request; explicit request fields win. YouTube pages are owned by the
    /// yt-dlp task; other pages are resolved to a direct stream before the
    /// ordinary HTTP transfer starts.
    pub fn add_media(
        &self,
        request: AddDownloadRequest,
        options: MediaRequestOptions,
    ) -> Result<Download, EngineError> {
        self.insert_download(request, Some(options), None)
    }

    // --- review queue --------------------------------------------------------

    /// Adds a download that waits for review before any bytes move.
    ///
    /// The row is persisted with [`DownloadStatus::Review`] and is never
    /// enqueued; a background lookup fills in the server's metadata. For a
    /// torrent (or magnet) the `.torrent` sidecar is staged exactly like
    /// [`Self::add`], so starting the review later needs no re-import.
    pub fn stage_download(&self, request: AddDownloadRequest) -> Result<Download, EngineError> {
        validate_url(&request.url)?;
        let torrent = moth_core::torrent::is_torrent_source(&request.url);
        let imported_metainfo = match request.torrent_metainfo.as_deref() {
            Some(encoded) => Some(decode_torrent_metainfo(encoded)?),
            None => None,
        };
        if imported_metainfo.is_some() && !torrent {
            return Err(precondition(
                "Imported .torrent data requires a BitTorrent source URL",
            ));
        }
        if moth_core::torrent::is_imported_torrent_file_uri(&request.url)
            && imported_metainfo.is_none()
        {
            return Err(precondition(
                "The selected .torrent file data is missing; choose the file again",
            ));
        }
        if let Some(bytes) = &imported_metainfo
            && moth_core::torrent::is_imported_torrent_file_uri(&request.url)
        {
            let expected = request.url.rsplit(':').next().unwrap_or_default();
            let digest = hex::encode(Sha256::digest(bytes));
            if !expected.eq_ignore_ascii_case(&digest) {
                return Err(precondition(
                    "The selected .torrent file failed its integrity check; choose it again",
                ));
            }
        }
        let settings = self.settings();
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
            accept_ranges: false,
            etag: None,
            last_modified: None,
            content_type: None,
            category: request.category.unwrap_or(DownloadCategory::Other),
            status: DownloadStatus::Review,
            downloaded_bytes: 0,
            expected_checksum: request.expected_checksum.map(|value| ChecksumSpec {
                algorithm: request
                    .checksum_algorithm
                    .unwrap_or(ChecksumAlgorithm::Sha256),
                value,
            }),
            computed_checksum: None,
            priority,
            retry_count: 0,
            max_retries: settings.max_retries,
            error_code: None,
            error_message: None,
            speed_limit: request.speed_limit,
            upload_speed_limit: request.upload_speed_limit,
            torrent_files: request.torrent_files,
            quota_bytes: None,
            scheduled_start_at: request.scheduled_start_at,
            connections: request.connections,
            headers: request.headers,
            media_format: request.format,
            video_quality: request.video_quality,
            audio_format: request.audio_format,
            subtitle_languages: request.subtitle_languages,
            destination: request.destination,
            created_at: now,
            updated_at: now,
            started_at: None,
            completed_at: None,
        };
        if torrent {
            // Keep the sidecar directory staged, exactly like a queued
            // torrent, but never start the engine.
            download.temp_path = torrent_download_dir(&settings, &id)
                .to_string_lossy()
                .into_owned();
            download.content_type = Some("application/x-bittorrent".to_string());
            download.accept_ranges = false;
        }
        let metainfo_path = match &imported_metainfo {
            Some(bytes) => Some(stage_torrent_metainfo(&settings, &id, bytes)?),
            None => None,
        };
        {
            let db = self.lock_db()?;
            if let Err(error) = DownloadRepository::new(&db).insert(&download) {
                if let Some(path) = &metainfo_path {
                    let _ = std::fs::remove_file(path);
                }
                return Err(db_error(error));
            }
        }
        self.emit_status(&id, DownloadStatus::Review);
        self.spawn_review_lookup(&id);
        Ok(download)
    }

    /// Rebuilds the add request for a row awaiting review.
    ///
    /// The media shape and the requested destination are persisted on the row
    /// (migration v2), so they round-trip here. What still cannot be returned:
    /// `namingTemplate`/`embedMetadata` (not stored), `sourceKind` (the engine
    /// re-derives it) and the imported `.torrent` payload (the staged sidecar
    /// is authoritative). Callers re-apply their own defaults for those.
    pub fn get_review_request(&self, id: &str) -> Result<AddDownloadRequest, EngineError> {
        let download = self.require_download(id)?;
        if download.status != DownloadStatus::Review {
            return Err(precondition("This download is no longer awaiting review"));
        }
        let torrent = moth_core::torrent::is_torrent_source(&download.url);
        Ok(AddDownloadRequest {
            url: download.url,
            filename: (!download.filename.is_empty()).then_some(download.filename),
            category: Some(download.category),
            destination: download.destination,
            expected_checksum: download
                .expected_checksum
                .as_ref()
                .map(|spec| spec.value.clone()),
            checksum_algorithm: download.expected_checksum.as_ref().map(|spec| spec.algorithm),
            speed_limit: download.speed_limit,
            upload_speed_limit: download.upload_speed_limit,
            torrent_files: download.torrent_files,
            clear_torrent_selection: false,
            scheduled_start_at: download.scheduled_start_at,
            connections: if torrent { None } else { download.connections },
            headers: download.headers,
            format: download.media_format,
            video_quality: download.video_quality,
            audio_format: download.audio_format,
            subtitle_languages: download.subtitle_languages,
            torrent_metainfo: None,
        })
    }

    /// Updates a row that is still awaiting review. The source URL cannot
    /// change here: configure edits the request, it does not re-identify it.
    ///
    /// `torrent_metainfo` is rejected because an imported payload is staged by
    /// [`Self::stage_download`]. `torrent_files: None` means "keep the current
    /// selection"; set `clear_torrent_selection` to go back to all files.
    /// Media-shape fields are written as given: an omitted field clears it,
    /// exactly like `speed_limit`, so callers round-trip
    /// [`Self::get_review_request`] when they only mean to change one thing.
    pub fn configure_review(
        &self,
        id: &str,
        request: AddDownloadRequest,
    ) -> Result<Download, EngineError> {
        let current = self.require_download(id)?;
        if current.status != DownloadStatus::Review || request.url != current.url {
            return Err(precondition(
                "Only a download awaiting review can be configured, and its source link cannot be changed here",
            ));
        }
        let torrent = moth_core::torrent::is_torrent_source(&current.url);
        if request.torrent_metainfo.is_some() {
            return Err(precondition(
                "Imported .torrent data cannot be changed during review; stage the file again",
            ));
        }
        if torrent
            && (request.destination.is_some()
                || request.expected_checksum.is_some()
                || request.checksum_algorithm.is_some()
                || request.connections.is_some()
                || !request.headers.is_empty())
        {
            return Err(precondition(
                "Destinations, custom headers, checksums and connection counts are not supported for torrents",
            ));
        }
        let AddDownloadRequest {
            filename,
            category,
            expected_checksum,
            checksum_algorithm,
            speed_limit,
            upload_speed_limit,
            torrent_files,
            clear_torrent_selection,
            scheduled_start_at,
            connections,
            headers: request_headers_map,
            destination,
            format,
            video_quality,
            audio_format,
            subtitle_languages,
            ..
        } = request;
        let mut headers = current.headers.clone();
        headers.extend(request_headers_map);
        let expected_checksum = expected_checksum.map(|value| ChecksumSpec {
            algorithm: checksum_algorithm.unwrap_or(ChecksumAlgorithm::Sha256),
            value,
        });
        let mut patch = DownloadPatch::new()
            .category(category.unwrap_or(current.category))
            .expected_checksum(expected_checksum.as_ref())
            .speed_limit(speed_limit)
            .upload_speed_limit(upload_speed_limit)
            .scheduled_start_at(scheduled_start_at)
            .headers(&headers)
            .media_format(format.as_deref())
            .video_quality(video_quality)
            .audio_format(audio_format.as_deref())
            .subtitle_languages(Some(&subtitle_languages))
            .destination(if torrent {
                None
            } else {
                destination.as_deref()
            })
            .connections(if torrent {
                None
            } else {
                Some(
                    connections
                        .unwrap_or_else(|| self.settings().default_connections),
                )
            })
            .status(DownloadStatus::Review)
            .error(None, None);
        if let Some(filename) = filename.filter(|name| !name.is_empty()) {
            patch = patch.filename(&filename);
        }
        if clear_torrent_selection {
            patch = patch.clear_torrent_selection();
        } else if let Some(files) = torrent_files {
            patch = patch.torrent_files(Some(&files));
        }
        self.patch(id, &patch)?;
        let updated = self.require_download(id)?;
        self.emit_status(id, DownloadStatus::Review);
        Ok(updated)
    }

    /// Leaves review: waits for the lookup the stage began, then queues the
    /// row (or schedules it when its start time is in the future) and pumps.
    pub async fn start_review_download(&self, id: &str) -> Result<Download, EngineError> {
        let download = self.require_download(id)?;
        if download.status != DownloadStatus::Review {
            return Err(precondition("This download is no longer awaiting review"));
        }
        // Never hold the lookup map guard across the await.
        let lookup = self
            .inner
            .review_lookups
            .lock()
            .ok()
            .and_then(|mut lookups| lookups.remove(id));
        if let Some(lookup) = lookup {
            let _ = lookup.await;
        }
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return self.require_download(id);
        }
        let latest = self.require_download(id)?;
        if latest.status != DownloadStatus::Review {
            return Ok(latest);
        }
        // A successful lookup fills the size and range support, which makes
        // the transfer task skip its own probe - and that probe is what would
        // otherwise resolve the destination paths. Resolve them here (never
        // while holding a database guard) so starting from review cannot open
        // an empty path.
        if !moth_core::torrent::is_torrent_source(&latest.url) && latest.temp_path.is_empty() {
            let (final_path, temp_path) =
                crate::task::resolve_destination(&self.settings(), latest.category, &latest.filename)
                    .await?;
            self.patch(
                id,
                &DownloadPatch::new()
                    .final_path(Some(&final_path))
                    .temp_path(&temp_path),
            )?;
        }
        let status = if latest.scheduled_start_at.is_some_and(|at| at > now_ms()) {
            DownloadStatus::Scheduled
        } else {
            DownloadStatus::Queued
        };
        self.patch(id, &DownloadPatch::new().status(status).error(None, None))?;
        if status == DownloadStatus::Queued {
            self.enqueue(id)?;
            self.pump();
        }
        self.emit_status(id, status);
        self.require_download(id)
    }

    /// Runs (or waits for) the review lookup of one row. The row stays in
    /// Review whether the probe succeeded or failed; a failure is recorded in
    /// the row's error fields.
    pub async fn run_review_lookup(&self, id: &str) -> Result<(), EngineError> {
        let lookup = self
            .inner
            .review_lookups
            .lock()
            .ok()
            .and_then(|mut lookups| lookups.remove(id));
        if let Some(lookup) = lookup {
            let _ = lookup.await;
            return Ok(());
        }
        self.lookup_review_download(id).await
    }

    /// Configures where the yt-dlp/FFmpeg helpers live and which versions are
    /// pinned. The desktop shell calls this once at startup; without it a
    /// YouTube or media-page task fails with a clear precondition error.
    pub fn set_video_options(&self, options: EnsureHelpersOptions) {
        if let Ok(mut slot) = self.inner.video_options.lock() {
            *slot = Some(options);
        }
    }

    fn insert_download(
        &self,
        request: AddDownloadRequest,
        media: Option<MediaRequestOptions>,
        auth: Option<AuthHeaderProvider>,
    ) -> Result<Download, EngineError> {
        validate_url(&request.url)?;
        let requested_filename = request.filename.clone();
        let torrent = moth_core::torrent::is_torrent_source(&request.url);
        let imported_metainfo = match request.torrent_metainfo.as_deref() {
            Some(encoded) => Some(decode_torrent_metainfo(encoded)?),
            None => None,
        };
        if imported_metainfo.is_some() && !torrent {
            return Err(precondition(
                "Imported .torrent data requires a BitTorrent source URL",
            ));
        }
        if moth_core::torrent::is_imported_torrent_file_uri(&request.url)
            && imported_metainfo.is_none()
        {
            return Err(precondition(
                "The selected .torrent file data is missing; choose the file again",
            ));
        }
        if let Some(bytes) = &imported_metainfo
            && moth_core::torrent::is_imported_torrent_file_uri(&request.url)
        {
            let expected = request.url.rsplit(':').next().unwrap_or_default();
            let digest = hex::encode(Sha256::digest(bytes));
            if !expected.eq_ignore_ascii_case(&digest) {
                return Err(precondition(
                    "The selected .torrent file failed its integrity check; choose it again",
                ));
            }
        }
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
        let scheduled_start_at = request.scheduled_start_at;
        let id = uuid::Uuid::new_v4().to_string();
        let priority = self.next_priority()?;
        // `add_media` carries the media shape in MediaRequestOptions rather
        // than the request; persist whichever form the caller supplied.
        let media_shape = media.as_ref();
        let media_format = request
            .format
            .clone()
            .or_else(|| media_shape.map(|options| media_format_str(options.format).to_owned()));
        let video_quality = request
            .video_quality
            .or_else(|| media_shape.map(|options| options.video_quality));
        let audio_format = request.audio_format.clone().or_else(|| {
            media_shape.map(|options| audio_format_str(options.audio_format).to_owned())
        });
        let subtitle_languages = if request.subtitle_languages.is_empty() {
            media_shape
                .map(|options| options.subtitle_languages.clone())
                .unwrap_or_default()
        } else {
            request.subtitle_languages.clone()
        };
        let destination = request.destination.clone();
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
            status: if scheduled_start_at.is_some_and(|at| at > now) {
                DownloadStatus::Scheduled
            } else {
                DownloadStatus::Queued
            },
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
            scheduled_start_at,
            connections: request.connections,
            headers: request.headers,
            media_format,
            video_quality,
            audio_format,
            subtitle_languages,
            destination,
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
        let metainfo_path = match &imported_metainfo {
            Some(bytes) => Some(stage_torrent_metainfo(&self.settings(), &id, bytes)?),
            None => None,
        };
        {
            let db = self.lock_db()?;
            if let Err(error) = DownloadRepository::new(&db).insert(&download) {
                if let Some(path) = &metainfo_path {
                    let _ = std::fs::remove_file(path);
                }
                return Err(db_error(error));
            }
        }
        if let Some(mut media) = media {
            if media.requested_filename.is_none() {
                media.requested_filename = requested_filename;
            }
            if let Ok(mut pending) = self.inner.media_requests.lock() {
                pending.insert(
                    id.clone(),
                    PendingMedia {
                        request: media,
                        resolution: None,
                    },
                );
            }
        }
        // Attach the provider before the task can start so the very first
        // request already carries its headers.
        if let Some(provider) = auth {
            if let Ok(mut providers) = self.inner.auth_providers.lock() {
                providers.insert(id.clone(), provider);
            }
        }
        // A scheduled row waits for the scheduler tick instead of the queue.
        if download.status != DownloadStatus::Scheduled {
            self.enqueue(&id)?;
            self.pump();
        }
        Ok(download)
    }

    /// Pauses a running or queued download. Progress is kept.
    pub fn pause(&self, id: &str) -> Result<Download, EngineError> {
        if let Some(running) = self.running().get(id) {
            if let Some(torrent) = &running.torrent {
                torrent.pause();
            }
            if let Some(video) = &running.video {
                video.pause();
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
            if let Some(video) = &running.video {
                video.cancel();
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
            if let Some(video) = &running.video {
                video.cancel();
            }
            running.cancel.cancel();
            let _ = running.handle.await;
        }
        self.dequeue(id);
        if let Ok(mut pending) = self.inner.media_requests.lock() {
            pending.remove(id);
        }
        if let Ok(mut providers) = self.inner.auth_providers.lock() {
            providers.remove(id);
        }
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
            if let Err(error) = clear_video_work_directory(&download.temp_path).await {
                warn!(id, %error, "Could not delete the media work directory");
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
        let running: Vec<(CancelToken, Option<TorrentControl>, Option<VideoControl>)> = self
            .running()
            .values()
            .map(|task| (task.cancel.clone(), task.torrent.clone(), task.video.clone()))
            .collect();
        for (cancel, torrent, video) in running {
            if let Some(torrent) = torrent {
                torrent.pause();
            }
            if let Some(video) = video {
                video.pause();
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

    /// Sets or clears the per-download upload throttle for a torrent.
    ///
    /// Only torrents upload, so every other row is rejected, like the
    /// TypeScript engine. The value is persisted on the row and read when the
    /// torrent is added; a running torrent keeps the limit it was added with
    /// because the torrent session does not re-apply limits to a live torrent.
    pub fn set_upload_speed_limit(
        &self,
        id: &str,
        bytes_per_second: Option<u64>,
    ) -> Result<Download, EngineError> {
        let download = self.require_download(id)?;
        if !moth_core::torrent::is_torrent_source(&download.url) {
            return Err(EngineError::new(
                ErrorCode::PreconditionFailed,
                "Upload speed limits are only available for torrents",
            ));
        }
        self.patch(
            id,
            &DownloadPatch::new().upload_speed_limit(bytes_per_second),
        )?;
        self.require_download(id)
    }

    /// Sets or clears the byte quota for an HTTP download.
    ///
    /// Torrents and yt-dlp media transfers do not honor a quota, matching the
    /// TypeScript engine. The value is persisted on the row; the transfer task
    /// enforces it the next time it starts, so a running task keeps the quota
    /// it started with.
    pub fn set_download_quota(
        &self,
        id: &str,
        quota_bytes: Option<u64>,
    ) -> Result<Download, EngineError> {
        let download = self.require_download(id)?;
        if moth_core::torrent::is_torrent_source(&download.url) {
            return Err(EngineError::new(
                ErrorCode::PreconditionFailed,
                "Download quotas are not supported for torrents yet",
            ));
        }
        if moth_video::is_youtube_page(&download.url) {
            return Err(EngineError::new(
                ErrorCode::PreconditionFailed,
                "Download quotas are not supported for yt-dlp media transfers",
            ));
        }
        self.patch(id, &DownloadPatch::new().quota_bytes(quota_bytes))?;
        self.require_download(id)
    }

    /// Overwrites the persisted status of a download.
    ///
    /// Low-level escape hatch for the renderer/agent API, mirroring the
    /// TypeScript engine: it does not start or stop a task, touch the queue or
    /// emit an event. Prefer `pause`, `resume`, `cancel` or `retry` for
    /// lifecycle changes.
    pub fn set_status(
        &self,
        id: &str,
        status: DownloadStatus,
    ) -> Result<Download, EngineError> {
        self.patch(id, &DownloadPatch::new().status(status))?;
        self.require_download(id)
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

    // --- torrent files -------------------------------------------------------

    /// Lists the files of a torrent download from its staged metainfo.
    ///
    /// `wanted` follows the persisted `torrent_files` selection (`None` = all
    /// files). Per-file `downloaded` bytes come from librqbit's
    /// `TorrentStats::file_progress` (verified bytes per file, in engine file
    /// order) when a parked torrent is reachable. A live torrent's handle
    /// belongs to its task, so its files fall back to 0 (or, for a one-file
    /// torrent, the aggregate verified bytes) until it is parked again.
    ///
    /// Returns `Ok(None)` for non-torrent rows and before metainfo is staged
    /// (for example a magnet that has never resolved).
    pub fn get_torrent_files(&self, id: &str) -> Result<Option<Vec<TorrentFileView>>, EngineError> {
        let download = self.require_download(id)?;
        if !moth_core::torrent::is_torrent_source(&download.url) {
            return Ok(None);
        }
        let Some(metainfo) = self.load_torrent_metainfo(id)? else {
            return Ok(None);
        };
        let progress = self.parked_torrent_progress(id);
        let complete = download.status == DownloadStatus::Completed
            || progress.as_ref().is_some_and(|progress| progress.finished);
        let single_file = metainfo.files.len() == 1;
        let selected = download.torrent_files.as_deref();
        Ok(Some(
            metainfo
                .files
                .iter()
                .map(|file| {
                    let wanted = selected.is_none_or(|indexes| indexes.contains(&file.index));
                    let downloaded = if !wanted {
                        0
                    } else if complete {
                        file.length
                    } else if let Some(bytes) = progress
                        .as_ref()
                        .and_then(|progress| progress.file_progress.get(file.index))
                    {
                        (*bytes).min(file.length)
                    } else if single_file {
                        // For a one-file torrent the aggregate verified bytes
                        // are exactly this file's bytes.
                        progress
                            .as_ref()
                            .map_or(0, |progress| progress.downloaded.min(file.length))
                    } else {
                        0
                    };
                    TorrentFileView {
                        index: file.index,
                        name: file.path.clone(),
                        size: file.length,
                        downloaded,
                        wanted,
                        priority: u8::from(wanted),
                    }
                })
                .collect(),
        ))
    }

    /// Replaces a torrent's file selection.
    ///
    /// The selection is validated against the real file list from the staged
    /// metainfo (unique, in range, at least one byte) and persisted before it
    /// is applied. A parked (paused or failed) torrent is updated in place; a
    /// live torrent keeps running with its old selection and picks the new one
    /// up on the next start, because the running task owns the handle.
    pub fn set_torrent_files(&self, id: &str, indexes: &[usize]) -> Result<Download, EngineError> {
        let download = self.require_download(id)?;
        if !moth_core::torrent::is_torrent_source(&download.url) {
            return Err(precondition("File selection is only available for torrents"));
        }
        let metainfo = self.load_torrent_metainfo(id)?.ok_or_else(|| {
            precondition("Torrent metadata is not available yet; let the torrent start once")
        })?;
        validate_file_selection(&metainfo.files, indexes)
            .map_err(|error| EngineError::new(ErrorCode::PreconditionFailed, error.to_string()))?;
        self.patch(id, &DownloadPatch::new().torrent_files(Some(indexes)))?;

        // Apply to a parked torrent when one is reachable. `set_files` is
        // async, so the update runs in the background; the persisted selection
        // is authoritative and is re-applied when the torrent restarts.
        if !self.running().contains_key(id) {
            let parked = self
                .inner
                .parked
                .lock()
                .ok()
                .and_then(|parked| parked.get(id).cloned());
            if let Some(handle) = parked {
                let files = indexes.to_vec();
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(async move {
                        if let Err(error) = handle.set_files(&files).await {
                            warn!(error = %error, "Could not apply the torrent file selection");
                        }
                    });
                }
            }
        }
        self.require_download(id)
    }

    // --- URL refresh and preview --------------------------------------------

    /// Replaces an expired direct-download URL (the TypeScript
    /// `refreshDownloadUrl`).
    ///
    /// Progress survives only when the new response still describes the same
    /// bytes: the same size, range support, and the same strong
    /// ETag/Last-Modified validator. Otherwise the partial file and the chunk
    /// map are discarded *before* the row is repointed, so a crash can never
    /// leave the new URL paired with bytes or chunks from the old one. The
    /// download is re-queued afterwards.
    pub async fn refresh_download_url(
        &self,
        id: &str,
        raw_url: &str,
    ) -> Result<Download, EngineError> {
        let download = self.require_download(id)?;
        if moth_core::torrent::is_torrent_source(&download.url) {
            return Err(precondition(
                "Torrent downloads must be retried from their original magnet link",
            ));
        }
        if !matches!(
            download.status,
            DownloadStatus::Failed | DownloadStatus::Paused
        ) {
            return Err(precondition(
                "A download link can only be replaced while the download is paused or failed",
            ));
        }
        let has_media_request = self
            .inner
            .media_requests
            .lock()
            .map(|pending| pending.contains_key(id))
            .unwrap_or(false);
        if has_media_request || moth_video::is_youtube_page(&download.url) {
            return Err(precondition(
                "Media-page downloads refresh from their source page using Retry",
            ));
        }

        let mut next = url::Url::parse(raw_url.trim())
            .map_err(|_| precondition("Replacement URL is invalid"))?;
        if next.scheme() != "http" && next.scheme() != "https" {
            return Err(precondition("Replacement URL must use http or https"));
        }
        next.set_fragment(None);
        let next_url = next.to_string();

        let mut headers = download.headers.clone();
        let same_origin = url::Url::parse(&download.url)
            .map(|old| old.origin() == next.origin())
            .unwrap_or(false);
        if !same_origin {
            headers.retain(|name, _| !is_credential_header(name));
        }

        let metadata = self
            .inner
            .http
            .probe(
                &next_url,
                ClientOptions {
                    headers: request_headers(&headers),
                    ..ClientOptions::default()
                },
            )
            .await?;

        let old_validator = select_if_range_validator(
            download.etag.as_deref(),
            download.last_modified.as_deref(),
        )
        .value;
        let new_validator = select_if_range_validator(
            metadata.etag.as_deref(),
            metadata.last_modified.as_deref(),
        )
        .value;
        let kept_progress = download.file_size > 0
            && metadata.size == Some(download.file_size)
            && metadata.accept_ranges
            && old_validator.is_some()
            && old_validator == new_validator;

        if !kept_progress {
            // Discard the old bytes and map *before* the row can point at the
            // new URL; the reverse order would pair new metadata with old data.
            if !download.temp_path.is_empty() {
                match tokio::fs::remove_file(&download.temp_path).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => warn!(id, %error, "Could not delete the old partial file"),
                }
            }
            {
                let db = self.lock_db()?;
                ChunkRepository::new(&db)
                    .invalidate_all(id)
                    .map_err(db_error)?;
            }
        }

        self.patch(
            id,
            &DownloadPatch::new()
                .url(&next_url)
                .final_url(Some(&metadata.final_url))
                .file_size(metadata.size.unwrap_or(0))
                .accept_ranges(metadata.accept_ranges)
                .etag(metadata.etag.as_deref())
                .last_modified(metadata.last_modified.as_deref())
                .content_type(metadata.content_type.as_deref())
                .headers(&headers)
                .downloaded_bytes(if kept_progress {
                    download.downloaded_bytes
                } else {
                    0
                })
                .computed_checksum(if kept_progress {
                    download.computed_checksum.as_deref()
                } else {
                    None
                })
                .status(DownloadStatus::Paused)
                .retry_count(0)
                .error(None, None),
        )?;

        if !kept_progress {
            self.replan_chunks(
                id,
                metadata.size.unwrap_or(0),
                metadata.accept_ranges,
            )?;
        }

        self.retry(id)
    }

    /// Classifies a URL for the Add dialog and, for direct files, probes its
    /// metadata. Media pages are only classified: resolving a stream needs the
    /// media helpers and happens after Add.
    ///
    /// Only an invalid or non-http(s) URL is an error; a failed probe becomes
    /// an `undetermined` preview so the dialog can still queue the URL.
    pub async fn preview(&self, url: &str) -> Result<Preview, EngineError> {
        let trimmed = url.trim();
        let kind = preview::classify_url(trimmed);
        if kind == PreviewKind::Torrent {
            return Ok(preview::torrent_preview(trimmed, &preview::host_of(trimmed)));
        }
        let parsed = url::Url::parse(trimmed)
            .map_err(|_| precondition("Not a valid http(s) URL"))?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(precondition("Only http and https URLs are supported"));
        }
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        let options = ClientOptions::default().with_timeout(Duration::from_secs(10));
        if kind == PreviewKind::Page {
            // A known media host is a page by definition: never spend a request.
            if preview::is_known_page_host(&host) {
                return Ok(preview::page_preview(trimmed, &host));
            }
            // An extension-less URL is the ambiguous case URL text cannot
            // settle: `/download/pc/` may redirect to an installer. One ranged
            // request decides from the response the server actually sent.
            match self.inner.http.probe_range(trimmed, options).await {
                Ok(metadata)
                    if preview::classify_probed_response(&metadata)
                        == preview::ProbedSourceKind::DirectFile =>
                {
                    Ok(preview::direct_preview(&metadata, &host))
                }
                _ => Ok(preview::page_preview(trimmed, &host)),
            }
        } else {
            match self.inner.http.probe(trimmed, options).await {
                Ok(metadata) => Ok(preview::direct_preview(&metadata, &host)),
                Err(_) => Ok(preview::undetermined_preview(trimmed, &host, kind)),
            }
        }
    }

    // --- torrent files internals --------------------------------------------

    /// Parses the staged metainfo sidecar, if it exists.
    fn load_torrent_metainfo(
        &self,
        id: &str,
    ) -> Result<Option<moth_torrent::TorrentMetainfo>, EngineError> {
        let path = torrent_metainfo_path(&self.settings(), id);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        parse_metainfo(&bytes).map(Some).map_err(|error| {
            EngineError::new(
                ErrorCode::PreconditionFailed,
                format!("Staged torrent metainfo is invalid: {error}"),
            )
        })
    }

    /// Progress of a stopped torrent, when its handle is parked.
    fn parked_torrent_progress(&self, id: &str) -> Option<moth_torrent::TorrentProgress> {
        let parked = self.inner.parked.lock().ok()?;
        parked.get(id).map(TorrentHandle::progress)
    }

    /// Rebuilds the chunk map after a URL changed and old progress was lost.
    fn replan_chunks(
        &self,
        id: &str,
        file_size: u64,
        accept_ranges: bool,
    ) -> Result<(), EngineError> {
        if file_size == 0 {
            return Ok(());
        }
        let chunk_size = if accept_ranges {
            choose_chunk_size(file_size, Some(self.settings().chunk_size))
        } else {
            file_size
        };
        let chunks = plan_chunks(&PlanOptions {
            download_id: id.to_string(),
            file_size,
            desired_chunk_size: Some(chunk_size),
            max_chunks: None,
            now: None,
        })?;
        let db = self.lock_db()?;
        ChunkRepository::new(&db)
            .replace_all(id, &chunks)
            .map_err(db_error)?;
        Ok(())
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

    fn emit_status(&self, id: &str, status: DownloadStatus) {
        let _ = self.inner.events.send(EngineEvent::Status {
            id: id.to_string(),
            status,
        });
    }

    /// Spawns the background lookup for a staged row, at most one per row.
    fn spawn_review_lookup(&self, id: &str) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            // Called outside a runtime (for example a sync CLI helper): the
            // lookup waits for the next explicit `run_review_lookup`.
            return;
        };
        let Ok(mut lookups) = self.inner.review_lookups.lock() else {
            return;
        };
        if lookups.contains_key(id) {
            return;
        }
        let engine = self.clone();
        let task_id = id.to_string();
        let handle = runtime.spawn({
            let engine = engine.clone();
            let task_id = task_id.clone();
            async move {
                let _ = engine.lookup_review_download(&task_id).await;
                if let Ok(mut lookups) = engine.inner.review_lookups.lock() {
                    lookups.remove(&task_id);
                }
            }
        });
        lookups.insert(task_id, handle);
    }

    /// Probes a staged row and records what the server said.
    ///
    /// Classifies the row like the Add dialog: torrent sources
    /// are never probed; a page-shaped URL whose response is a document is a
    /// media page (an `other` category becomes Video); everything else is a
    /// direct file. The media shape stored on the row is not applied here, so
    /// a media page cannot be rerouted into the video pipeline from the
    /// lookup - the row stays in Review for the user to decide.
    async fn lookup_review_download(&self, id: &str) -> Result<(), EngineError> {
        let initial = match self.require_download(id) {
            Ok(download) => download,
            Err(_) => return Ok(()),
        };
        if initial.status != DownloadStatus::Review {
            return Ok(());
        }
        if moth_core::torrent::is_torrent_source(&initial.url) {
            // A torrent's metadata comes from its magnet/metainfo at start.
            return Ok(());
        }
        let options = ClientOptions {
            headers: request_headers(&initial.headers),
            timeout: Some(Duration::from_secs(10)),
            ..ClientOptions::default()
        };
        let result = self.inner.http.probe(&initial.url, options).await;
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return Ok(());
        }
        let current = match self.require_download(id) {
            Ok(download) => download,
            Err(_) => return Ok(()),
        };
        if current.status != DownloadStatus::Review {
            return Ok(());
        }
        match result {
            Ok(metadata) => {
                let url_derived = filename_from_url(&current.url);
                let probed_name = metadata
                    .content_disposition
                    .as_deref()
                    .and_then(filename_from_content_disposition)
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| filename_from_url(&metadata.final_url));
                let filename = if current.filename.is_empty() || current.filename == url_derived {
                    sanitize_filename(&probed_name)
                } else {
                    current.filename.clone()
                };
                let media_page = preview::classify_url(&current.url) == PreviewKind::Page
                    && preview::classify_probed_response(&metadata)
                        == preview::ProbedSourceKind::MediaPage;
                let category = if current.category != DownloadCategory::Other {
                    current.category
                } else if media_page {
                    DownloadCategory::Video
                } else {
                    category_for(&filename, metadata.content_type.as_deref())
                };
                self.patch(
                    id,
                    &DownloadPatch::new()
                        .final_url(Some(&metadata.final_url))
                        .filename(&filename)
                        .file_size(metadata.size.unwrap_or(0))
                        .accept_ranges(metadata.accept_ranges && !metadata.range_unsupported)
                        .etag(metadata.etag.as_deref())
                        .last_modified(metadata.last_modified.as_deref())
                        .content_type(metadata.content_type.as_deref())
                        .category(category)
                        .error(None, None),
                )?;
                self.emit_status(id, DownloadStatus::Review);
                Ok(())
            }
            Err(error) => {
                self.patch(
                    id,
                    &DownloadPatch::new().error(Some(error.code), Some(&error.message)),
                )?;
                self.emit_status(id, DownloadStatus::Review);
                Ok(())
            }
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
                            self.emit_scheduler_fired(id, now);
                            should_pump = true;
                        }
                    }
                    Ok(download) if download.status == DownloadStatus::Queued => {
                        if !self.queue_contains(id) {
                            let _ = self.enqueue(id);
                            self.emit_scheduler_fired(id, now);
                            should_pump = true;
                        }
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

    /// Starts downloads whose scheduled start time has arrived. Runs next to
    /// the queue-plan tick; a `Scheduled` row is otherwise never dequeued.
    fn tick_scheduled_downloads(&self) {
        let now = now_ms();
        let due: Vec<String> = match self
            .lock_db()
            .and_then(|db| DownloadRepository::new(&db).list().map_err(db_error))
        {
            Ok(rows) => rows
                .into_iter()
                .filter(|row| {
                    row.status == DownloadStatus::Scheduled
                        && row.scheduled_start_at.is_some_and(|at| at <= now)
                })
                .map(|row| row.id)
                .collect(),
            Err(_) => return,
        };
        let mut should_pump = false;
        for id in due {
            if self
                .patch(&id, &DownloadPatch::new().status(DownloadStatus::Queued))
                .is_ok()
            {
                let _ = self.enqueue(&id);
                self.emit_scheduler_fired(&id, now);
                should_pump = true;
            }
        }
        if should_pump {
            self.pump();
        }
    }

    fn emit_scheduler_fired(&self, id: &str, at: i64) {
        let _ = self.inner.events.send(EngineEvent::SchedulerFired {
            id: id.to_string(),
            at,
        });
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
                engine.tick_scheduled_downloads();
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

/// Rebuilds the media shape from a persisted row when the in-memory request
/// is gone (engine restart, review round-trip). Cookies and referer are never
/// persisted, so a rebuilt request has none.
fn media_request_from_download(download: &Download) -> Option<MediaRequestOptions> {
    if download.media_format.is_none()
        && download.video_quality.is_none()
        && download.audio_format.is_none()
    {
        return None;
    }
    let mut options = MediaRequestOptions::default();
    options.format = match download.media_format.as_deref() {
        Some("audio") => VideoCaptureFormat::Audio,
        _ => VideoCaptureFormat::Video,
    };
    if let Some(quality) = download.video_quality {
        options.video_quality = quality;
    }
    options.audio_format = match download.audio_format.as_deref() {
        Some("source") => AudioOutputFormat::Source,
        _ => AudioOutputFormat::Mp3,
    };
    options.subtitle_languages = download.subtitle_languages.clone();
    Some(options)
}

    fn spawn_task(&self, download: Download) {
        let id = download.id.clone();
        let cancel = CancelToken::new();
        let auth_headers = self
            .inner
            .auth_providers
            .lock()
            .ok()
            .and_then(|providers| providers.get(&id).cloned());
        let media = self
            .inner
            .media_requests
            .lock()
            .ok()
            .and_then(|pending| pending.get(&id).cloned());
        let media_request = media
            .as_ref()
            .map(|pending| pending.request.clone())
            // The in-memory request is gone after a restart. Rebuild it from
            // the row only when the URL actually looks like a page; a stored
            // shape on a direct file must not divert the transfer.
            .or_else(|| {
                if preview::classify_url(&download.url) == PreviewKind::Page {
                    Self::media_request_from_download(&download)
                } else {
                    None
                }
            });
        // A known media-page host is resolvable even when no format was sent:
        // the resolver picks its default shape. Unknown extensionless URLs
        // stay on the HTTP path because they are often direct files.
        let media_request = media_request.or_else(|| {
            preview::is_known_page_host(&preview::host_of(&download.url))
                .then(MediaRequestOptions::default)
        });
        let saved_resolution = media.as_ref().and_then(|pending| pending.resolution.clone());
        let route = route_task_source(&download.url, media_request.is_some());
        let torrent = (route == TaskRoute::Torrent).then(TorrentControl::new);
        let video = (route == TaskRoute::Video).then(VideoControl::new);
        let video_options = self
            .inner
            .video_options
            .lock()
            .ok()
            .and_then(|options| options.clone());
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
        let torrent_control = torrent.clone();
        let video_control = video.clone();
        let handle = tokio::spawn(async move {
            let result = match route {
                TaskRoute::Torrent => {
                    let ctx = TorrentContext {
                        db,
                        settings,
                        http,
                        engine: torrent_engine,
                        parked,
                        cancel: cancel_task,
                        emit,
                        control: torrent_control.expect("torrent control"),
                    };
                    let mut task = crate::torrent_task::TorrentTask::new(ctx, download);
                    task.run().await
                }
                TaskRoute::Video => match (video_options, HttpHelperSource::new()) {
                    (Some(helper_options), Ok(helper_source)) => {
                        let ctx = VideoContext {
                            db,
                            settings,
                            cancel: cancel_task,
                            control: video_control.expect("video control"),
                            emit,
                            process: StdProcessRunner::new(),
                            download_runner: ProcessDownloadRunner::new(StdProcessRunner::new()),
                            helper_source,
                            helper_options,
                            request: media_request.unwrap_or_default(),
                        };
                        let mut task = VideoTask::new(ctx, download);
                        task.run().await
                    }
                    (None, _) => Err(EngineError::new(
                        ErrorCode::PreconditionFailed,
                        "Media support is not configured; the shell must call DownloadEngine::set_video_options",
                    )),
                    (_, Err(error)) => Err(error),
                },
                TaskRoute::MediaPage => match (media_request, video_options, HttpHelperSource::new()) {
                    (Some(request), Some(helper_options), Ok(helper_source)) => {
                        let resolved = match saved_resolution {
                            Some(resolved) => Ok(resolved),
                            None => {
                                let process = StdProcessRunner::new();
                                resolve_media_page(
                                    &process,
                                    &helper_source,
                                    &helper_options,
                                    &request,
                                    &download.url,
                                    &cancel_task,
                                )
                                .await
                            }
                        };
                        match resolved {
                            Ok(resolved) => {
                                // Remember the stream so a pause/retry resumes the
                                // direct URL instead of re-resolving the page.
                                if let Ok(mut pending) = engine.inner.media_requests.lock() {
                                    if let Some(entry) = pending.get_mut(&task_id) {
                                        entry.resolution = Some(resolved.clone());
                                    }
                                }
                                let mut next = download;
                                match engine.apply_media_resolution(&mut next, &resolved) {
                                    Err(error) => Err(error),
                                    Ok(()) => {
                                        let ctx = TaskContext {
                                            db,
                                            settings,
                                            rate_limiter: limiter,
                                            http,
                                            cancel: cancel_task,
                                            emit,
                                            auth_headers,
                                        };
                                        let mut task = DownloadTask::new(ctx, next.clone());
                                        let outcome = task.run().await;
                                        if outcome.is_ok() && engine.is_completed(&task_id) {
                                            engine.add_subtitle_sidecars(
                                                &next,
                                                &resolved.subtitle_tracks,
                                            );
                                        }
                                        outcome
                                    }
                                }
                            }
                            Err(error) => Err(error),
                        }
                    }
                    (Some(_), None, _) => Err(EngineError::new(
                        ErrorCode::PreconditionFailed,
                        "Media support is not configured; the shell must call DownloadEngine::set_video_options",
                    )),
                    (_, _, Err(error)) => Err(error),
                    (None, _, _) => Err(EngineError::new(
                        ErrorCode::Internal,
                        "No media request is attached to this download",
                    )),
                },
                TaskRoute::Http => {
                    let ctx = TaskContext {
                        db,
                        settings,
                        rate_limiter: limiter,
                        http,
                        cancel: cancel_task,
                        emit,
                        auth_headers,
                    };
                    let mut task = DownloadTask::new(ctx, download);
                    task.run().await
                }
            };
            if let Err(error) = &result {
                engine.record_task_error(&task_id, error);
            }
            // A completed row no longer needs its media request. Paused,
            // failed and canceled rows keep it so a resume/retry uses the same
            // format and resolved stream.
            if engine.is_completed(&task_id) {
                if let Ok(mut pending) = engine.inner.media_requests.lock() {
                    pending.remove(&task_id);
                }
                if let Ok(mut providers) = engine.inner.auth_providers.lock() {
                    providers.remove(&task_id);
                }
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
                video,
            },
        );
    }

    /// Rewrites a media-page row with the resolved stream before the HTTP task
    /// plans it. The resolved URL is a direct file, not the page.
    fn apply_media_resolution(
        &self,
        download: &mut Download,
        resolved: &MediaPageResolution,
    ) -> Result<(), EngineError> {
        if resolved.url.is_empty() {
            return Err(EngineError::new(
                ErrorCode::PreconditionFailed,
                "The media resolver did not return a playable stream URL",
            ));
        }
        let mut headers = download.headers.clone();
        headers.extend(resolved.headers.clone());
        let filename = resolved
            .filename
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| download.filename.clone());
        self.patch(
            &download.id,
            &DownloadPatch::new()
                .url(&resolved.url)
                .final_url(Some(&resolved.url))
                .headers(&headers)
                .filename(&filename),
        )?;
        download.url = resolved.url.clone();
        download.final_url = Some(resolved.url.clone());
        download.headers = headers;
        download.filename = filename;
        info!(
            id = %download.id,
            audio = resolved.audio_url.is_some(),
            container = ?resolved.merge_container,
            "Media page resolved to a direct stream"
        );
        Ok(())
    }

    fn is_completed(&self, id: &str) -> bool {
        self.require_download(id)
            .map(|download| download.status == DownloadStatus::Completed)
            .unwrap_or(false)
    }

    /// Queues subtitle tracks as ordinary sidecar downloads.
    fn add_subtitle_sidecars(&self, parent: &Download, tracks: &[MediaSubtitleTrack]) {
        let stem = Path::new(&parent.filename)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "subtitle".to_string());
        for track in tracks {
            if track.url.is_empty() {
                continue;
            }
            let mut name = format!("{stem}.{}", track.language);
            if track.automatic {
                name.push_str(".auto");
            }
            name.push('.');
            name.push_str(if track.extension.is_empty() {
                "srt"
            } else {
                &track.extension
            });
            let mut headers = parent.headers.clone();
            headers.extend(track.headers.clone());
            let request = AddDownloadRequest {
                url: track.url.clone(),
                filename: Some(sanitize_filename(&name)),
                category: Some(parent.category),
                headers,
                ..AddDownloadRequest::default()
            };
            if let Err(error) = self.add(request) {
                warn!(id = %parent.id, %error, "Could not queue a subtitle sidecar");
            }
        }
    }

    /// Persists the terminal state of a task that returned without one.
    ///
    /// A retryable failure is re-queued automatically with backoff until the
    /// download's retry budget is spent; the user can still retry, pause or
    /// cancel while the retry is pending.
    fn record_task_error(&self, id: &str, error: &EngineError) {
        let current = match self.require_download(id) {
            Ok(download) => download,
            Err(_) => return,
        };
        if current.status == DownloadStatus::Completed || current.status == DownloadStatus::Canceled {
            return;
        }
        let canceled = moth_core::is_canceled(error);
        let retry_attempt = if !canceled
            && error.retryable
            && current.retry_count < current.max_retries
            && !self.inner.shutting_down.load(Ordering::SeqCst)
        {
            Some(current.retry_count + 1)
        } else {
            None
        };
        let status = if canceled {
            DownloadStatus::Paused
        } else {
            DownloadStatus::Failed
        };
        let mut patch = DownloadPatch::new().status(status);
        if !canceled {
            patch = patch.error(Some(error.code), Some(&error.message));
        }
        if let Some(attempt) = retry_attempt {
            patch = patch.retry_count(attempt);
        }
        if let Err(patch_error) = self.patch(id, &patch) {
            warn!(id, error = %patch_error, "Could not record task outcome");
        }
        let _ = self.inner.events.send(EngineEvent::Status {
            id: id.to_string(),
            status,
        });
        if let Some(attempt) = retry_attempt {
            self.schedule_auto_retry(id, attempt);
        }
    }

    /// Re-queues a failed download after a backoff delay. The retry is
    /// abandoned if the user retried, paused, canceled or removed it first.
    fn schedule_auto_retry(&self, id: &str, attempt: u32) {
        let engine = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(auto_retry_delay(attempt))).await;
            if engine.inner.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            let still_pending = engine
                .require_download(&id)
                .map(|download| {
                    download.status == DownloadStatus::Failed
                        && download.retry_count == attempt
                })
                .unwrap_or(false);
            if !still_pending {
                return;
            }
            if let Err(error) = engine.patch(
                &id,
                &DownloadPatch::new()
                    .status(DownloadStatus::Queued)
                    .error(None, None),
            ) {
                warn!(id, error = %error, "Could not re-queue an automatic retry");
                return;
            }
            if let Err(error) = engine.enqueue(&id) {
                warn!(id, error = %error, "Could not enqueue an automatic retry");
                return;
            }
            let _ = engine.inner.events.send(EngineEvent::Status {
                id: id.clone(),
                status: DownloadStatus::Queued,
            });
            engine.pump();
        });
    }
}

/// Backoff before an automatic retry of a failed download, in milliseconds.
fn auto_retry_delay(attempt: u32) -> u64 {
    compute_backoff_delay(
        attempt,
        &BackoffOptions {
            base_delay_ms: 2_000,
            max_delay_ms: 60_000,
            factor: 2.0,
            jitter_ratio: 0.5,
            ..BackoffOptions::default()
        },
    )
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

fn precondition(message: &str) -> EngineError {
    EngineError::new(ErrorCode::PreconditionFailed, message)
}

/// Decodes and validates the base64 `.torrent` payload of an add request.
///
/// The decoded size is bounded by [`MAX_METAINFO_BYTES`] and the bytes must be
/// valid metainfo. Rejecting non-canonical base64 keeps the imported file and
/// the digest in its URI describing exactly the same bytes.
fn decode_torrent_metainfo(encoded: &str) -> Result<Vec<u8>, EngineError> {
    let max_encoded = MAX_METAINFO_BYTES.div_ceil(3) * 4 + 4;
    if encoded.len() > max_encoded {
        return Err(precondition(
            "The selected .torrent file exceeds the 8 MiB size limit",
        ));
    }
    let engine = base64::engine::general_purpose::STANDARD;
    let bytes = engine
        .decode(encoded)
        .map_err(|_| precondition("The selected .torrent file data is malformed"))?;
    if bytes.is_empty() || bytes.len() > MAX_METAINFO_BYTES {
        return Err(precondition(
            "The selected .torrent file exceeds the 8 MiB size limit",
        ));
    }
    if engine.encode(&bytes) != encoded {
        return Err(precondition(
            "The selected .torrent file data is malformed",
        ));
    }
    parse_metainfo(&bytes).map_err(|error| {
        EngineError::new(
            ErrorCode::PreconditionFailed,
            format!("The selected .torrent file is invalid: {error}"),
        )
    })?;
    Ok(bytes)
}

/// Writes the managed metainfo sidecar the torrent task loads.
///
/// The write is atomic (temporary file then rename) so a crash cannot leave a
/// partial `.torrent` that a resume would parse as corrupt.
fn stage_torrent_metainfo(
    settings: &TransferSettings,
    id: &str,
    bytes: &[u8],
) -> Result<std::path::PathBuf, EngineError> {
    let path = torrent_metainfo_path(settings, id);
    let Some(parent) = path.parent() else {
        return Err(EngineError::new(
            ErrorCode::Internal,
            "Torrent metainfo path has no parent directory",
        ));
    };
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".{id}.torrent.tmp"));
    std::fs::write(&temporary, bytes)?;
    if let Err(error) = std::fs::rename(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(path)
}

/// Whether a header carries credentials or origin context that must not be
/// forwarded to a different origin.
fn is_credential_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization" | "cookie" | "proxy-authorization" | "referer" | "origin"
    )
}

/// Converts persisted headers into the HTTP client's map, skipping values that
/// are not valid header names/values.
fn request_headers(headers: &std::collections::BTreeMap<String, String>) -> ResponseHeaders {
    let mut map = ResponseHeaders::new();
    for (name, value) in headers {
        let Ok(header_name) = moth_net::Header::from_bytes(name.as_bytes()) else {
            warn!(header = %name, "Ignoring an invalid request header name");
            continue;
        };
        let Ok(header_value) = HeaderValue::from_str(value) else {
            warn!(header = %name, "Ignoring an invalid request header value");
            continue;
        };
        map.insert(header_name, header_value);
    }
    map
}

/// Persisted spelling of a media capture format.
fn media_format_str(format: VideoCaptureFormat) -> &'static str {
    match format {
        VideoCaptureFormat::Video => "video",
        VideoCaptureFormat::Audio => "audio",
    }
}

/// Persisted spelling of an audio output format.
fn audio_format_str(format: AudioOutputFormat) -> &'static str {
    match format {
        AudioOutputFormat::Mp3 => "mp3",
        AudioOutputFormat::Source => "source",
    }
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
