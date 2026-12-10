//! Media downloads: YouTube transfers through yt-dlp, and media-page
//! resolution into the ordinary HTTP task.
//!
//! Two lifecycles live here, mirroring the TypeScript router:
//!
//! - A YouTube page is owned by [`VideoTask`]: ensure the pinned yt-dlp helper,
//!   resolve the page, transfer fragments with [`download_with_yt_dlp`],
//!   normalise to H.264/AAC, and only then run the FULL decode check
//!   ([`validate_video_file`]). The row is never marked completed before that
//!   check passes.
//! - Any other page requested with an explicit format is first resolved by
//!   [`resolve_media_page`] into a direct stream URL plus safe headers; the
//!   engine then updates the row and hands it to the normal `DownloadTask`.
//!   Subtitles returned by the resolver become sidecar downloads afterwards.
//!
//! Processes are injected ([`ProcessRunner`], [`YtDlpDownloadRunner`],
//! [`HelperSource`]) so no test needs a live yt-dlp, FFmpeg or network.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use moth_core::{
    ChecksumAlgorithm, ChecksumSpec, Download, DownloadStatus, EngineError, ErrorCode,
    TransferSettings,
};
use moth_db::{Database, DownloadPatch, DownloadRepository};
use moth_net::CancelToken;
use moth_video::{
    AudioOutputFormat, EnsureHelpersOptions, HelperPlatform, HelperSource, MediaHint,
    MediaSubtitleTrack, MergeContainer, ProcessRunner, ProgressCallback, ResolveVideoOptions,
    VIDEO_MAX_HEIGHT, VideoCaptureFormat, VideoHint, VideoValidationOptions, YtDlpDownloadOptions,
    YtDlpDownloadRunner, YtDlpProgress, clear_yt_dlp_work_directory, download_with_yt_dlp,
    ensure_ffmpeg_helper, ensure_yt_dlp_helper, ffmpeg_asset_for, is_youtube_page,
    normalize_video_to_mp4, resolve_bin_dir, resolve_video, validate_video_file,
    with_mp3_extension, with_video_extension, yt_dlp_work_directory,
};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};

use crate::task::{TaskEvent, TaskProgress, resolve_destination};

// ---------------------------------------------------------------------------
// Routing
// ---------------------------------------------------------------------------

/// Which task owns a download row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskRoute {
    /// The ordinary chunked HTTP transfer.
    Http,
    /// A non-YouTube page that must be resolved to a direct stream first.
    MediaPage,
    /// A YouTube page, transferred by yt-dlp and validated by FFmpeg.
    Video,
    /// The isolated BitTorrent engine.
    Torrent,
}

/// Deterministic source routing, mirroring `core/router.ts`.
///
/// YouTube wins over the generic media-page route because yt-dlp owns its
/// transfer end to end; `has_media_request` means the caller supplied a
/// format/quality for a page (the Rust `AddDownloadRequest` has no `format`
/// field, so the engine's media add path carries it separately).
pub fn route_task_source(url: &str, has_media_request: bool) -> TaskRoute {
    if moth_core::torrent::is_torrent_source(url) {
        TaskRoute::Torrent
    } else if is_youtube_page(url) {
        TaskRoute::Video
    } else if has_media_request {
        TaskRoute::MediaPage
    } else {
        TaskRoute::Http
    }
}

// ---------------------------------------------------------------------------
// Media request options
// ---------------------------------------------------------------------------

/// The media choices the shell attaches to an add request.
///
/// The TypeScript `AddDownloadRequest` carries `format`, `videoQuality`,
/// `audioFormat`, `subtitleLanguages` and credential headers inline. The Rust
/// contract does not, so they travel in this struct through
/// `DownloadEngine::add_media` instead of changing `moth-core`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaRequestOptions {
    pub format: VideoCaptureFormat,
    /// Height cap for video selection.
    pub video_quality: u32,
    pub audio_format: AudioOutputFormat,
    /// Subtitle languages to save as sidecar files after the main download.
    pub subtitle_languages: Vec<String>,
    /// Extension-forwarded `Cookie` value; never a browser profile.
    pub cookies: Option<String>,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    /// A filename the user typed. When set, resolver titles never override it.
    pub requested_filename: Option<String>,
}

impl Default for MediaRequestOptions {
    fn default() -> Self {
        Self {
            format: VideoCaptureFormat::Video,
            video_quality: VIDEO_MAX_HEIGHT,
            audio_format: AudioOutputFormat::Mp3,
            subtitle_languages: Vec::new(),
            cookies: None,
            user_agent: None,
            referer: None,
            requested_filename: None,
        }
    }
}

impl MediaRequestOptions {
    fn resolve_options(&self, transfer_with_yt_dlp: bool) -> ResolveVideoOptions {
        ResolveVideoOptions {
            cookies: self.cookies.clone(),
            user_agent: self.user_agent.clone(),
            referer: self.referer.clone(),
            timeout: None,
            video_quality: Some(self.video_quality),
            audio_format: Some(self.audio_format),
            subtitle_languages: self.subtitle_languages.clone(),
            transfer_with_yt_dlp,
        }
    }
}

// ---------------------------------------------------------------------------
// Control (pause vs cancel intent)
// ---------------------------------------------------------------------------

const VIDEO_INTENT_NONE: u8 = 0;
const VIDEO_INTENT_PAUSE: u8 = 1;
const VIDEO_INTENT_CANCEL: u8 = 2;

/// What the engine user asked to do with a running media task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoIntent {
    /// Keep running (a plain shutdown cancel also lands here).
    None,
    Pause,
    Cancel,
}

/// Shared, atomic intent for one running media task.
///
/// The engine's `pause`/`cancel` only cancel a [`CancelToken`]; this
/// side-channel tells the task whether to keep its fragments (pause) or
/// discard them (cancel), exactly like [`crate::torrent_task::TorrentControl`].
#[derive(Clone, Debug)]
pub struct VideoControl {
    intent: Arc<AtomicU8>,
}

impl VideoControl {
    pub fn new() -> Self {
        Self {
            intent: Arc::new(AtomicU8::new(VIDEO_INTENT_NONE)),
        }
    }

    pub fn pause(&self) {
        self.intent.store(VIDEO_INTENT_PAUSE, Ordering::SeqCst);
    }

    pub fn cancel(&self) {
        self.intent.store(VIDEO_INTENT_CANCEL, Ordering::SeqCst);
    }

    pub fn intent(&self) -> VideoIntent {
        match self.intent.load(Ordering::SeqCst) {
            VIDEO_INTENT_PAUSE => VideoIntent::Pause,
            VIDEO_INTENT_CANCEL => VideoIntent::Cancel,
            _ => VideoIntent::None,
        }
    }
}

impl Default for VideoControl {
    fn default() -> Self {
        Self::new()
    }
}

fn stop_error(control: &VideoControl) -> EngineError {
    match control.intent() {
        VideoIntent::Cancel => EngineError::canceled(),
        _ => EngineError::paused(),
    }
}

// ---------------------------------------------------------------------------
// Media-page resolution
// ---------------------------------------------------------------------------

/// What resolving a media page produced for the HTTP task.
#[derive(Debug, Clone, Default)]
pub struct MediaPageResolution {
    /// Direct stream URL for the chunk engine.
    pub url: String,
    pub filename: Option<String>,
    /// Safe request headers supplied by yt-dlp for the selected stream.
    pub headers: BTreeMap<String, String>,
    /// Subtitle tracks to download as sidecars after the main transfer.
    pub subtitle_tracks: Vec<MediaSubtitleTrack>,
    /// Separate audio stream, when the resolver split video and audio.
    pub audio_url: Option<String>,
    pub merge_container: Option<MergeContainer>,
    pub hint: Option<VideoHint>,
    pub media_hint: Option<MediaHint>,
}

/// Resolves a media page to a direct stream (never yt-dlp's own transfer).
///
/// Ensures the yt-dlp helper first, then runs the resolver. Cancellation drops
/// the in-flight helper fetch or resolver process future.
pub async fn resolve_media_page<R: ProcessRunner, S: HelperSource>(
    process: &R,
    helper_source: &S,
    helper_options: &EnsureHelpersOptions,
    request: &MediaRequestOptions,
    page_url: &str,
    cancel: &CancelToken,
) -> Result<MediaPageResolution, EngineError> {
    let helper = select_cancel(
        cancel,
        EngineError::canceled(),
        ensure_yt_dlp_helper(helper_source, process, helper_options),
    )
    .await?;
    let options = request.resolve_options(false);
    let resolved = select_cancel(
        cancel,
        EngineError::canceled(),
        resolve_video(
            process,
            &helper.yt_dlp_path,
            page_url,
            request.format,
            &options,
        ),
    )
    .await?;
    Ok(MediaPageResolution {
        url: resolved.url,
        filename: resolved.filename,
        headers: resolved.headers,
        subtitle_tracks: resolved.subtitle_tracks,
        audio_url: resolved.audio_url,
        merge_container: resolved.merge_container,
        hint: resolved.hint,
        media_hint: resolved.media_hint,
    })
}

/// Removes a media task's fragment directory next to its temp file.
pub async fn clear_video_work_directory(temp_path: &str) -> Result<(), EngineError> {
    if temp_path.is_empty() {
        return Ok(());
    }
    clear_yt_dlp_work_directory(Path::new(temp_path)).await
}

async fn select_cancel<T>(
    cancel: &CancelToken,
    stop: EngineError,
    future: impl Future<Output = Result<T, EngineError>>,
) -> Result<T, EngineError> {
    if cancel.is_cancelled() {
        return Err(stop);
    }
    tokio::select! {
        result = future => result,
        _ = cancel.cancelled() => Err(stop),
    }
}

// ---------------------------------------------------------------------------
// Video task
// ---------------------------------------------------------------------------

/// Everything a media task needs from the engine. Built per task.
pub struct VideoContext<R: ProcessRunner, Y: YtDlpDownloadRunner, S: HelperSource> {
    pub db: Arc<StdMutex<Database>>,
    pub settings: TransferSettings,
    /// Cancelled by the engine on shutdown or by the user on pause/cancel.
    pub cancel: CancelToken,
    pub control: VideoControl,
    pub emit: UnboundedSender<TaskEvent>,
    /// Runs the resolver, helper smoke checks and FFmpeg.
    pub process: R,
    /// Runs the yt-dlp transfer.
    pub download_runner: Y,
    /// Fetches helper binaries on first use.
    pub helper_source: S,
    /// Helper directory and pinned versions.
    pub helper_options: EnsureHelpersOptions,
    /// Format, quality, subtitles and forwarded credentials.
    pub request: MediaRequestOptions,
}

/// One yt-dlp/FFmpeg transfer for a persisted download row.
pub struct VideoTask<R: ProcessRunner, Y: YtDlpDownloadRunner, S: HelperSource> {
    ctx: VideoContext<R, Y, S>,
    download: Download,
    running: bool,
    started_at: Instant,
}

impl<R: ProcessRunner, Y: YtDlpDownloadRunner, S: HelperSource> VideoTask<R, Y, S> {
    pub fn new(ctx: VideoContext<R, Y, S>, download: Download) -> Self {
        Self {
            ctx,
            download,
            running: false,
            started_at: Instant::now(),
        }
    }

    pub fn id(&self) -> &str {
        &self.download.id
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn download(&self) -> &Download {
        &self.download
    }

    /// Runs the media task until it completes, pauses, fails or is canceled.
    pub async fn run(&mut self) -> Result<(), EngineError> {
        if self.running {
            return Err(EngineError::new(
                ErrorCode::Internal,
                "Media task is already running",
            ));
        }
        self.running = true;
        let outcome = self.run_inner().await;
        self.running = false;
        outcome
    }

    async fn run_inner(&mut self) -> Result<(), EngineError> {
        self.patch_status(DownloadStatus::Connecting)?;
        match self.transfer_and_verify().await {
            Ok(()) => Ok(()),
            Err(error) => {
                self.settle_after(&error).await?;
                Err(error)
            }
        }
    }

    /// Resolve, transfer, normalize, validate, then promote. Every step after
    /// the transfer is a completion gate: the row is only marked completed by
    /// [`Self::finish`], after the full decode check returned Ok.
    async fn transfer_and_verify(&mut self) -> Result<(), EngineError> {
        let request = self.ctx.request.clone();

        let yt_dlp = self
            .cancellable(ensure_yt_dlp_helper(
                &self.ctx.helper_source,
                &self.ctx.process,
                &self.ctx.helper_options,
            ))
            .await?;

        let resolve_options = request.resolve_options(true);
        let resolved = self
            .cancellable(resolve_video(
                &self.ctx.process,
                &yt_dlp.yt_dlp_path,
                &self.download.url,
                request.format,
                &resolve_options,
            ))
            .await?;

        if request.requested_filename.is_none() {
            if let Some(title) = resolved.filename {
                self.download.filename = match (request.format, request.audio_format) {
                    (VideoCaptureFormat::Audio, AudioOutputFormat::Mp3) => {
                        with_mp3_extension(&title)
                    }
                    _ => title,
                };
            }
        }
        self.prepare_destination().await?;

        let needs_ffmpeg = request.format == VideoCaptureFormat::Video
            || (request.format == VideoCaptureFormat::Audio
                && request.audio_format == AudioOutputFormat::Mp3);
        let ffmpeg_path = if needs_ffmpeg {
            self.cancellable(ensure_ffmpeg_helper(
                &self.ctx.helper_source,
                &self.ctx.process,
                &self.ctx.helper_options,
            ))
            .await?
            .ffmpeg_path
        } else {
            // Audio passthrough needs no FFmpeg, but yt-dlp still gets a
            // location for the (unused) post-processing step.
            expected_ffmpeg_path(&self.ctx.helper_options)?
        };

        let work_dir = yt_dlp_work_directory(Path::new(&self.download.temp_path))?;
        let speed_limit = match (
            self.ctx.settings.global_speed_limit,
            self.download.speed_limit,
        ) {
            (Some(global), Some(local)) => Some(global.min(local)),
            (global, local) => local.or(global),
        };
        let options = YtDlpDownloadOptions {
            binary_path: yt_dlp.yt_dlp_path,
            ffmpeg_path: ffmpeg_path.clone(),
            page_url: self.download.url.clone(),
            format: request.format,
            video_quality: request.video_quality,
            audio_format: request.audio_format,
            headers: self.download.headers.clone(),
            work_dir,
            speed_limit,
            yt_dlp_version: self.ctx.helper_options.yt_dlp_version.clone(),
        };

        self.patch_status(DownloadStatus::Downloading)?;
        let progress: ProgressCallback = {
            let sink = Arc::new(VideoProgressSink {
                id: self.download.id.clone(),
                emit: self.ctx.emit.clone(),
                db: self.ctx.db.clone(),
                files: StdMutex::new(HashMap::new()),
            });
            Arc::new(move |progress: YtDlpProgress| sink.update(progress))
        };
        let transferred = self
            .cancellable(download_with_yt_dlp(
                &self.ctx.download_runner,
                &options,
                Some(progress),
            ))
            .await?;

        self.patch_status(DownloadStatus::Verifying)?;
        let mut working_path = transferred.output_path;
        if request.format == VideoCaptureFormat::Video {
            match self.normalize_and_validate(&mut working_path, &ffmpeg_path).await {
                Ok(streams) => {
                    info!(
                        id = %self.download.id,
                        width = ?streams.width,
                        height = ?streams.height,
                        video_codec = ?streams.video_codec,
                        audio_codec = ?streams.audio_codec,
                        "Media file passed its full decode check"
                    );
                }
                Err(error) => {
                    // A file that failed normalization or its decode check is
                    // never kept. Pause/cancel keeps fragments for a resume.
                    if !moth_core::is_canceled(&error) {
                        let _ = tokio::fs::remove_file(&working_path).await;
                        let _ = clear_video_work_directory(&self.download.temp_path).await;
                    }
                    return Err(error);
                }
            }
        }

        let size = tokio::fs::metadata(&working_path)
            .await
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if size == 0 {
            return Err(EngineError::new(
                ErrorCode::FileIo,
                "yt-dlp finished without creating a media file",
            )
            .retryable(true));
        }
        self.finish(&working_path).await
    }

    /// Normalizes to H.264/AAC when needed, then runs the FULL decode check.
    async fn normalize_and_validate(
        &self,
        working_path: &mut PathBuf,
        ffmpeg_path: &Path,
    ) -> Result<moth_video::VideoStreamInfo, EngineError> {
        let normalized = self
            .cancellable(normalize_video_to_mp4(
                &self.ctx.process,
                working_path,
                ffmpeg_path,
                None,
            ))
            .await?;
        if normalized {
            let extension = working_path
                .extension()
                .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if extension != "mp4" {
                let mp4_path = working_path.with_extension("mp4");
                tokio::fs::rename(&*working_path, &mp4_path)
                    .await
                    .map_err(EngineError::from)?;
                *working_path = mp4_path;
            }
        }
        self.cancellable(validate_video_file(
            &self.ctx.process,
            ffmpeg_path,
            working_path,
            &VideoValidationOptions {
                timeout: None,
                require_audio: Some(true),
            },
        ))
        .await
    }

    /// Computes and persists the final/temp destination once, before bytes move.
    async fn prepare_destination(&mut self) -> Result<(), EngineError> {
        if !self.download.temp_path.is_empty()
            && self
                .download
                .final_path
                .as_deref()
                .is_some_and(|path| !path.is_empty())
        {
            return Ok(());
        }
        let (final_path, temp_path) = resolve_destination(
            &self.ctx.settings,
            self.download.category,
            &self.download.filename,
        )
        .await?;
        self.download.final_path = Some(final_path.clone());
        self.download.temp_path = temp_path.clone();
        self.patch(
            &DownloadPatch::new()
                .filename(&self.download.filename)
                .final_path(Some(&final_path))
                .temp_path(&temp_path),
        )
    }

    /// Moves the validated output into place and records completion.
    async fn finish(&mut self, working_path: &Path) -> Result<(), EngineError> {
        let extension = working_path
            .extension()
            .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let valid_extension = !extension.is_empty()
            && extension.len() <= 8
            && extension.bytes().all(|byte| byte.is_ascii_alphanumeric());
        if !valid_extension {
            let _ = tokio::fs::remove_file(working_path).await;
            let _ = clear_video_work_directory(&self.download.temp_path).await;
            return Err(EngineError::new(
                ErrorCode::FileIo,
                "yt-dlp produced a file with an invalid extension",
            ));
        }
        let filename = match (self.ctx.request.format, self.ctx.request.audio_format) {
            (VideoCaptureFormat::Audio, AudioOutputFormat::Mp3) => {
                with_mp3_extension(&self.download.filename)
            }
            _ => with_video_extension(&self.download.filename, &extension),
        };
        let final_path = match self.download.final_path.as_deref() {
            Some(path) if !path.is_empty() => PathBuf::from(path),
            _ => {
                let (final_path, temp_path) = resolve_destination(
                    &self.ctx.settings,
                    self.download.category,
                    &filename,
                )
                .await?;
                self.download.final_path = Some(final_path.clone());
                self.download.temp_path = temp_path;
                PathBuf::from(final_path)
            }
        };
        let temp_path = PathBuf::from(&self.download.temp_path);
        if working_path != temp_path {
            // A leftover partial from a crashed attempt must not block the
            // rename on Windows.
            if tokio::fs::try_exists(&temp_path).await.unwrap_or(false) {
                let _ = tokio::fs::remove_file(&temp_path).await;
            }
            tokio::fs::rename(working_path, &temp_path)
                .await
                .map_err(EngineError::from)?;
        }
        if temp_path != final_path {
            tokio::fs::rename(&temp_path, &final_path)
                .await
                .map_err(EngineError::from)?;
        }

        let size = tokio::fs::metadata(&final_path)
            .await
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let digest = crate::checksum::hash_file(&final_path, ChecksumAlgorithm::Sha256)
            .await
            .ok();
        let duration_ms = self.started_at.elapsed().as_millis() as u64;
        let average_speed = if duration_ms > 0 {
            size.saturating_mul(1000) / duration_ms
        } else {
            0
        };
        let final_path_text = final_path.to_string_lossy().into_owned();
        {
            let db = self.lock_db()?;
            DownloadRepository::new(&db)
                .update(
                    &self.download.id,
                    &DownloadPatch::new()
                        .status(DownloadStatus::Completed)
                        .filename(&filename)
                        .final_path(Some(&final_path_text))
                        .file_size(size)
                        .downloaded_bytes(size)
                        .computed_checksum(digest.as_deref())
                        .completed_at(Some(now_ms()))
                        .error(None, None),
                )
                .map_err(db_error)?;
        }
        self.download.status = DownloadStatus::Completed;
        self.download.filename = filename;
        self.download.final_path = Some(final_path_text.clone());
        self.download.file_size = size;
        self.download.downloaded_bytes = size;
        self.emit_status(DownloadStatus::Completed);
        let _ = self.ctx.emit.send(TaskEvent::Finished {
            id: self.download.id.clone(),
            final_path: final_path_text,
            size,
            duration_ms,
            average_speed,
            checksum: digest.map(|value| ChecksumSpec {
                algorithm: ChecksumAlgorithm::Sha256,
                value,
            }),
        });
        if let Err(error) = clear_video_work_directory(&self.download.temp_path).await {
            warn!(id = %self.download.id, %error, "Could not clean the media work directory");
        }
        Ok(())
    }

    /// Persists the outcome of a stopped run.
    async fn settle_after(&self, error: &EngineError) -> Result<(), EngineError> {
        match error.code {
            ErrorCode::Paused => self.patch_status(DownloadStatus::Paused),
            ErrorCode::Canceled => {
                // A cancel discards fragments; a pause keeps them for resume.
                let _ = clear_video_work_directory(&self.download.temp_path).await;
                self.patch_status(DownloadStatus::Canceled)
            }
            _ => {
                self.patch(
                    &DownloadPatch::new()
                        .status(DownloadStatus::Failed)
                        .error(Some(error.code), Some(&error.message)),
                )?;
                self.emit_status(DownloadStatus::Failed);
                Ok(())
            }
        }
    }

    /// Races one pipeline step against the engine's cancel token.
    ///
    /// Dropping the losing future drops the spawned child (the real runner
    /// sets `kill_on_drop`), so pause/cancel stops yt-dlp and FFmpeg.
    async fn cancellable<T>(
        &self,
        future: impl Future<Output = Result<T, EngineError>>,
    ) -> Result<T, EngineError> {
        if self.ctx.cancel.is_cancelled() {
            return Err(stop_error(&self.ctx.control));
        }
        tokio::select! {
            result = future => result,
            _ = self.ctx.cancel.cancelled() => Err(stop_error(&self.ctx.control)),
        }
    }

    fn patch_status(&self, status: DownloadStatus) -> Result<(), EngineError> {
        self.patch(&DownloadPatch::new().status(status))?;
        self.emit_status(status);
        Ok(())
    }

    fn emit_status(&self, status: DownloadStatus) {
        let _ = self.ctx.emit.send(TaskEvent::Status {
            id: self.download.id.clone(),
            status,
        });
    }

    fn patch(&self, patch: &DownloadPatch) -> Result<(), EngineError> {
        let db = self.lock_db()?;
        DownloadRepository::new(&db)
            .update(&self.download.id, patch)
            .map_err(db_error)
    }

    fn lock_db(&self) -> Result<std::sync::MutexGuard<'_, Database>, EngineError> {
        self.ctx
            .db
            .lock()
            .map_err(|_| EngineError::new(ErrorCode::Internal, "Database lock poisoned"))
    }
}

/// Where FFmpeg would live without fetching it (audio passthrough needs none).
fn expected_ffmpeg_path(options: &EnsureHelpersOptions) -> Result<PathBuf, EngineError> {
    let bin_dir = resolve_bin_dir(&options.user_data_dir, options.helper_dir.as_deref())?;
    let platform = options.platform.unwrap_or(HelperPlatform::current());
    Ok(bin_dir.join(ffmpeg_asset_for(platform, &options.ffmpeg_version).binary_name))
}

/// Accumulates yt-dlp's per-file progress (video, then audio) into one count.
struct VideoProgressSink {
    id: String,
    emit: UnboundedSender<TaskEvent>,
    db: Arc<StdMutex<Database>>,
    files: StdMutex<HashMap<String, (u64, Option<u64>)>>,
}

impl VideoProgressSink {
    fn update(&self, progress: YtDlpProgress) {
        let (downloaded, total) = {
            let Ok(mut files) = self.files.lock() else {
                return;
            };
            let key = progress.filename.unwrap_or_else(|| "media".to_string());
            files.insert(key, (progress.downloaded_bytes, progress.total_bytes));
            let downloaded: u64 = files.values().map(|(downloaded, _)| *downloaded).sum();
            let total: u64 = files.values().filter_map(|(_, total)| *total).sum();
            (downloaded, total)
        };
        if let Ok(db) = self.db.lock() {
            let _ = DownloadRepository::new(&db).update(
                &self.id,
                &DownloadPatch::new()
                    .downloaded_bytes(downloaded)
                    .file_size(total),
            );
        }
        let _ = self.emit.send(TaskEvent::Progress(TaskProgress {
            id: self.id.clone(),
            downloaded_bytes: downloaded,
            file_size: total,
            speed: progress.speed.max(0.0) as u64,
            eta: progress.eta,
            chunks_complete: 0,
            chunks_total: 0,
            chunk_bitmap: Vec::new(),
            active_connections: 0,
        }));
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
