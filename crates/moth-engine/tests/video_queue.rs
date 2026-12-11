//! Media queue integration: the real `VideoTask` lifecycle against fake
//! process, helper and yt-dlp boundaries.
//!
//! No test here touches the network or a real yt-dlp/FFmpeg. The fakes record
//! the step order so the completion gate (resolve -> download -> normalize ->
//! full decode -> completed) is asserted, not assumed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use moth_core::{
    AddDownloadRequest, Download, DownloadCategory, DownloadStatus, EngineError, ErrorCode,
    TransferSettings,
};
use moth_db::DownloadRepository;
use moth_db::schema::migrate;
use moth_db::Database;
use moth_engine::DownloadEngine;
use moth_engine::task::{TaskEvent, TaskProgress};
use moth_engine::video_task::{
    MediaRequestOptions, TaskRoute, VideoContext, VideoControl, VideoTask, resolve_media_page,
    route_task_source,
};
use moth_net::{CancelToken, HttpClient};
use moth_video::{    AudioOutputFormat, EnsureHelpersOptions, HelperFetch, HelperPlatform, HelperSource,
    ProcessOutput, ProcessRequest, ProcessRunner, VIDEO_MAX_HEIGHT, VideoCaptureFormat,
    YtDlpDownloadRunner, YtDlpProgress, YtDlpRunRequest, ffmpeg_asset_for, yt_dlp_asset_for,
};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

// --- harness ----------------------------------------------------------------

/// Unique temp directory removed on drop. Declared before the database so the
/// SQLite handle drops first on Windows.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("moth-video-{tag}-{}", uuid::Uuid::new_v4()));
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
        max_concurrent_downloads: 1,
        ..TransferSettings::default()
    }
}

const YT_DLP_VERSION: &str = "test-1.0";
const FFMPEG_VERSION: &str = "test-7.1";

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Fake HTTP boundary for helper downloads: serves the yt-dlp binary and its
/// vendor checksum file.
struct FakeHelperSource {
    files: BTreeMap<String, Vec<u8>>,
}

impl FakeHelperSource {
    fn new() -> Self {
        let binary = b"fake yt-dlp binary".to_vec();
        let asset = yt_dlp_asset_for(HelperPlatform::current(), YT_DLP_VERSION);
        let checksum_url = asset
            .vendor_checksum
            .as_ref()
            .expect("test version has a vendor checksum")
            .url
            .clone();
        let checksum = format!("{}  {}\n", sha256_hex(&binary), asset.file_name);
        Self {
            files: BTreeMap::from([
                (asset.url, binary),
                (checksum_url, checksum.into_bytes()),
            ]),
        }
    }
}

impl HelperSource for FakeHelperSource {
    async fn fetch(&self, request: HelperFetch<'_>) -> Result<Vec<u8>, EngineError> {
        self.files.get(request.url).cloned().ok_or_else(|| {
            EngineError::new(
                ErrorCode::Network,
                format!("No fixture for helper URL {}", request.url),
            )
        })
    }
}

/// Scripted subprocess boundary: resolves, probes, normalizes and validates.
struct FakeProcess {
    steps: Arc<Mutex<Vec<String>>>,
    decode_ok: bool,
}

impl FakeProcess {
    fn new(steps: Arc<Mutex<Vec<String>>>, decode_ok: bool) -> Self {
        Self { steps, decode_ok }
    }

    fn step(&self, step: &str) {
        self.steps.lock().unwrap().push(step.to_string());
    }
}

fn success() -> ProcessOutput {
    ProcessOutput {
        code: Some(0),
        stdout: String::new(),
        stderr: String::new(),
    }
}

impl ProcessRunner for FakeProcess {
    async fn run(&self, request: ProcessRequest) -> Result<ProcessOutput, EngineError> {
        let args = &request.args;
        let has = |needle: &str| args.iter().any(|arg| arg == needle);

        if has("-version") {
            self.step("ffmpeg-version");
            return Ok(success());
        }
        if has("-J") {
            self.step("resolve");
            return Ok(ProcessOutput {
                code: Some(0),
                stdout: r#"{"id":"abc","title":"Clip","extractor_key":"Youtube"}"#.into(),
                stderr: String::new(),
            });
        }
        if has("libx264") {
            // Normalization: the staged output must exist and be non-empty.
            self.step("normalize");
            let staged = args.last().expect("staged output path");
            std::fs::write(staged, b"normalized-video").expect("write normalized fixture");
            return Ok(success());
        }
        if has("-f") && has("null") {
            self.step("validate");
            return Ok(if self.decode_ok {
                success()
            } else {
                ProcessOutput {
                    code: Some(1),
                    stdout: String::new(),
                    stderr: "Invalid NAL unit size".into(),
                }
            });
        }
        if has("-hide_banner") && has("-i") {
            self.step("probe");
            return Ok(ProcessOutput {
                code: Some(1),
                stdout: String::new(),
                stderr: "Stream #0:0: Video: vp9 (Profile 0), yuv420p, 1280x720, 30 fps\n\
                         Stream #0:1: Audio: opus, 48000 Hz, stereo\n"
                    .into(),
            });
        }
        Ok(success())
    }
}

enum DownloadBehavior {
    Produce(Vec<u8>),
    WaitForever,
}

/// Fake yt-dlp transfer boundary.
struct FakeDownload {
    steps: Arc<Mutex<Vec<String>>>,
    behavior: DownloadBehavior,
}

impl FakeDownload {
    fn producing(steps: Arc<Mutex<Vec<String>>>, bytes: &[u8]) -> Self {
        Self {
            steps,
            behavior: DownloadBehavior::Produce(bytes.to_vec()),
        }
    }

    fn waiting(steps: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            steps,
            behavior: DownloadBehavior::WaitForever,
        }
    }
}

impl YtDlpDownloadRunner for FakeDownload {
    async fn run(&self, request: YtDlpRunRequest) -> Result<String, EngineError> {
        self.steps.lock().unwrap().push("download".to_string());
        match &self.behavior {
            DownloadBehavior::Produce(bytes) => {
                if let Some(callback) = &request.on_progress {
                    callback(YtDlpProgress {
                        filename: Some("media.f137.mp4".into()),
                        downloaded_bytes: 40,
                        total_bytes: Some(100),
                        speed: 12.0,
                        eta: Some(5),
                    });
                    callback(YtDlpProgress {
                        filename: Some("media.f137.mp4".into()),
                        downloaded_bytes: 100,
                        total_bytes: Some(100),
                        speed: 10.0,
                        eta: Some(0),
                    });
                }
                let path = request.work_dir.join("media.webm");
                tokio::fs::write(&path, bytes)
                    .await
                    .map_err(EngineError::from)?;
                Ok(path.to_string_lossy().into_owned())
            }
            DownloadBehavior::WaitForever => {
                std::future::pending::<()>().await;
                unreachable!("pending never resolves")
            }
        }
    }
}

fn helper_options(dir: &Path, tools: &Path) -> EnsureHelpersOptions {
    EnsureHelpersOptions {
        user_data_dir: dir.join("user-data"),
        helper_dir: None,
        yt_dlp_version: YT_DLP_VERSION.to_string(),
        ffmpeg_version: FFMPEG_VERSION.to_string(),
        on_progress: None,
        platform: Some(HelperPlatform::current()),
        path_dirs: Some(vec![tools.to_path_buf()]),
    }
}

/// A fake system FFmpeg on the injected PATH, so no archive is fetched.
fn fake_ffmpeg(dir: &Path) -> PathBuf {
    let tools = dir.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let binary = ffmpeg_asset_for(HelperPlatform::current(), FFMPEG_VERSION).binary_name;
    std::fs::write(tools.join(binary), b"fake ffmpeg").unwrap();
    tools
}

fn sample_download() -> Download {    Download {
        id: "dl-video".to_string(),
        url: "https://www.youtube.com/watch?v=abc".to_string(),
        final_url: None,
        filename: "watch".to_string(),
        temp_path: String::new(),
        final_path: None,
        file_size: 0,
        accept_ranges: false,
        etag: None,
        last_modified: None,
        content_type: None,
        category: DownloadCategory::Video,
        status: DownloadStatus::Queued,
        downloaded_bytes: 0,
        expected_checksum: None,
        computed_checksum: None,
        priority: 0,
        retry_count: 0,
        max_retries: 0,
        error_code: None,
        error_message: None,
        speed_limit: None,
        upload_speed_limit: None,
        torrent_files: None,
        quota_bytes: None,
        scheduled_start_at: None,
        connections: None,
        headers: BTreeMap::new(),
        media_format: None,
        video_quality: None,
        audio_format: None,
        subtitle_languages: Vec::new(),
        destination: None,
        created_at: 0,
        updated_at: 0,
        started_at: None,
        completed_at: None,
    }
}

fn insert_sample(db: &Arc<Mutex<Database>>) {
    let db = db.lock().unwrap();
    DownloadRepository::new(&db)
        .insert(&sample_download())
        .unwrap();
}

fn media_request() -> MediaRequestOptions {
    MediaRequestOptions {
        format: VideoCaptureFormat::Video,
        video_quality: VIDEO_MAX_HEIGHT,
        audio_format: AudioOutputFormat::Mp3,
        ..MediaRequestOptions::default()
    }
}

fn position(steps: &[String], step: &str) -> usize {
    steps
        .iter()
        .position(|candidate| candidate == step)
        .unwrap_or_else(|| panic!("missing step {step:?} in {steps:?}"))
}

fn last_position(steps: &[String], step: &str) -> usize {
    steps
        .iter()
        .rposition(|candidate| candidate == step)
        .unwrap_or_else(|| panic!("missing step {step:?} in {steps:?}"))
}

// --- routing ---------------------------------------------------------------

#[test]
fn routing_sends_a_youtube_page_to_the_video_task_and_a_file_to_http() {
    assert_eq!(
        route_task_source("https://www.youtube.com/watch?v=abc", false),
        TaskRoute::Video
    );
    assert_eq!(
        route_task_source("https://example.com/files/archive.zip", false),
        TaskRoute::Http
    );
    assert_eq!(
        route_task_source("https://example.com/watch", true),
        TaskRoute::MediaPage
    );
    assert_eq!(
        route_task_source(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            true
        ),
        TaskRoute::Torrent
    );
}

/// End-to-end routing: a YouTube row reaches the video task (which fails fast
/// with a clear precondition message because no helper options are configured),
/// never the HTTP transfer path, and without touching the network.
#[tokio::test]
async fn engine_routes_a_youtube_page_to_the_video_task() {
    let dir = TempDir::new("engine-route");
    let engine = DownloadEngine::new(
        test_db(&dir.0),
        settings(&dir.0),
        HttpClient::new().expect("http client"),
    )
    .expect("engine");
    let download = engine
        .add(AddDownloadRequest {
            url: "https://www.youtube.com/watch?v=abc".into(),
            ..AddDownloadRequest::default()
        })
        .expect("add youtube page");
    assert!(
        engine.wait_until_idle(Duration::from_secs(10)).await,
        "the routed task finished"
    );
    let snapshot = engine
        .get_snapshot(&download.id)
        .expect("snapshot")
        .expect("row");
    assert_eq!(snapshot.download.status, DownloadStatus::Failed);
    assert!(
        snapshot
            .download
            .error_message
            .unwrap_or_default()
            .contains("Media support is not configured")
    );
}

// --- media-page resolution -------------------------------------------------
#[tokio::test]
async fn media_page_resolution_returns_the_direct_stream_headers_and_subtitles() {
    struct ResolverProcess;

    impl ProcessRunner for ResolverProcess {
        async fn run(&self, request: ProcessRequest) -> Result<ProcessOutput, EngineError> {
            assert!(request.args.iter().any(|arg| arg == "-J"));
            Ok(ProcessOutput {
                code: Some(0),
                stdout: r#"{
                    "id": "abc",
                    "title": "Example Clip",
                    "extractor_key": "Generic",
                    "http_headers": {"Referer": "https://example.com/watch"},
                    "formats": [{
                        "url": "https://cdn.example.test/clip.mp4",
                        "ext": "mp4",
                        "vcodec": "h264",
                        "acodec": "aac",
                        "height": 720,
                        "format_id": "22"
                    }],
                    "subtitles": {
                        "en": [{"url": "https://cdn.example.test/clip.en.vtt", "ext": "vtt"}]
                    }
                }"#
                .into(),
                stderr: String::new(),
            })
        }
    }

    let dir = TempDir::new("resolve");
    let tools = fake_ffmpeg(&dir.0);
    let request = MediaRequestOptions {
        subtitle_languages: vec!["en".to_string()],
        ..media_request()
    };
    let resolved = resolve_media_page(
        &ResolverProcess,
        &FakeHelperSource::new(),
        &helper_options(&dir.0, &tools),
        &request,
        "https://example.com/watch",
        &CancelToken::new(),
    )
    .await
    .expect("resolve media page");

    assert_eq!(resolved.url, "https://cdn.example.test/clip.mp4");
    assert_eq!(resolved.headers.get("Referer").map(String::as_str), Some("https://example.com/watch"));
    assert_eq!(resolved.subtitle_tracks.len(), 1);
    assert_eq!(resolved.subtitle_tracks[0].language, "en");
    assert_eq!(resolved.subtitle_tracks[0].extension, "vtt");
}

// --- VideoTask lifecycle ---------------------------------------------------

#[tokio::test]
async fn youtube_task_resolves_downloads_normalizes_validates_then_completes() {
    let dir = TempDir::new("success");
    let db = Arc::new(Mutex::new(test_db(&dir.0)));
    insert_sample(&db);
    let tools = fake_ffmpeg(&dir.0);
    let steps = Arc::new(Mutex::new(Vec::new()));
    let (emit, mut events) = mpsc::unbounded_channel();
    let cancel = CancelToken::new();

    let context = VideoContext {
        db: db.clone(),
        settings: settings(&dir.0),
        cancel,
        control: VideoControl::new(),
        emit,
        process: FakeProcess::new(steps.clone(), true),
        download_runner: FakeDownload::producing(steps.clone(), b"downloaded-media"),
        helper_source: FakeHelperSource::new(),
        helper_options: helper_options(&dir.0, &tools),
        request: media_request(),
    };
    let mut task = VideoTask::new(context, sample_download());
    task.run().await.expect("video task completes");

    let row = {
        let db = db.lock().unwrap();
        DownloadRepository::new(&db)
            .get("dl-video")
            .unwrap()
            .expect("row")
    };
    assert_eq!(row.status, DownloadStatus::Completed);
    let final_path = row.final_path.clone().expect("final path");
    assert_eq!(
        tokio::fs::read(&final_path).await.unwrap(),
        b"normalized-video"
    );
    assert!(row.computed_checksum.is_some(), "the final digest is stored");

    let steps = steps.lock().unwrap().clone();
    assert!(position(&steps, "resolve") < position(&steps, "download"));
    assert!(position(&steps, "download") < position(&steps, "normalize"));
    assert!(
        position(&steps, "normalize") < last_position(&steps, "validate"),
        "the full decode runs after normalization: {steps:?}"
    );

    let mut progress = None;
    while let Ok(event) = events.try_recv() {
        if let TaskEvent::Progress(TaskProgress {
            downloaded_bytes, ..
        }) = event
        {
            progress = Some(downloaded_bytes);
        }
    }
    assert_eq!(progress, Some(100), "yt-dlp progress maps into TaskEvent::Progress");
}

#[tokio::test]
async fn failed_full_decode_marks_the_row_failed_and_keeps_no_output() {
    let dir = TempDir::new("decode-failure");
    let db = Arc::new(Mutex::new(test_db(&dir.0)));
    insert_sample(&db);
    let tools = fake_ffmpeg(&dir.0);
    let steps = Arc::new(Mutex::new(Vec::new()));
    let (emit, _events) = mpsc::unbounded_channel();

    let context = VideoContext {
        db: db.clone(),
        settings: settings(&dir.0),
        cancel: CancelToken::new(),
        control: VideoControl::new(),
        emit,
        process: FakeProcess::new(steps, false),
        download_runner: FakeDownload::producing(Arc::new(Mutex::new(Vec::new())), b"bad-media"),
        helper_source: FakeHelperSource::new(),
        helper_options: helper_options(&dir.0, &tools),
        request: media_request(),
    };
    let mut task = VideoTask::new(context, sample_download());
    let error = task.run().await.expect_err("decode failure propagates");
    assert!(
        error.message.contains("decode"),
        "clear decode error: {}",
        error.message
    );

    let row = {
        let db = db.lock().unwrap();
        DownloadRepository::new(&db)
            .get("dl-video")
            .unwrap()
            .expect("row")
    };
    assert_eq!(row.status, DownloadStatus::Failed);
    assert!(row.error_message.is_some());
    let final_path = row.final_path.clone().expect("destination was planned");
    assert!(!Path::new(&final_path).exists(), "a failed file is never promoted");
    let work_dir = moth_video::yt_dlp_work_directory(Path::new(&row.temp_path)).unwrap();
    assert!(!work_dir.exists(), "staged output is deleted after a failed check");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_stops_the_transfer_without_completing() {
    let dir = TempDir::new("cancel");
    let db = Arc::new(Mutex::new(test_db(&dir.0)));
    insert_sample(&db);
    let tools = fake_ffmpeg(&dir.0);
    let steps = Arc::new(Mutex::new(Vec::new()));
    let (emit, _events) = mpsc::unbounded_channel();
    let cancel = CancelToken::new();
    let control = VideoControl::new();

    let context = VideoContext {
        db: db.clone(),
        settings: settings(&dir.0),
        cancel: cancel.clone(),
        control: control.clone(),
        emit,
        process: FakeProcess::new(steps.clone(), true),
        download_runner: FakeDownload::waiting(steps.clone()),
        helper_source: FakeHelperSource::new(),
        helper_options: helper_options(&dir.0, &tools),
        request: media_request(),
    };
    let mut task = VideoTask::new(context, sample_download());
    let handle = tokio::spawn(async move { task.run().await });

    let deadline = Instant::now() + Duration::from_secs(10);
    while !steps.lock().unwrap().iter().any(|step| step == "download") {
        assert!(Instant::now() < deadline, "the transfer never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    control.cancel();
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("the task stops promptly")
        .expect("join");
    assert!(result.is_err(), "a stopped transfer is not a success");

    let row = {
        let db = db.lock().unwrap();
        DownloadRepository::new(&db)
            .get("dl-video")
            .unwrap()
            .expect("row")
    };
    assert_eq!(row.status, DownloadStatus::Canceled);
}

