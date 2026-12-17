//! Integration tests for persistent queue plans: real SQLite database, real
//! `DownloadEngine`, and a real local HTTP server where transfer order matters.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{header::RANGE, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use moth_core::{
    AddDownloadRequest, CreateQueuePlanRequest, Download, DownloadCategory, DownloadStatus,
    QueuePlan, QueuePlanEndAction, QueuePlanMode, QueuePlanStatus, QueuePlanStrategy,
    TransferSettings,
};
use moth_db::{schema::migrate, Database, DownloadRepository, QueuePlanRepository};
use moth_engine::{DownloadEngine, EngineEvent};
use moth_net::HttpClient;

// --- harness ----------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("moth-plans-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn db_path(&self) -> PathBuf {
        self.0.join("moth.db")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn test_db(dir: &TempDir) -> Database {
    let db = Database::open(dir.db_path()).expect("open test database");
    migrate(&db).expect("migrate test database");
    db
}

fn reopen_db(dir: &TempDir) -> Database {
    Database::open(dir.db_path()).expect("reopen test database")
}

fn settings(dir: &Path, max_concurrent: usize) -> TransferSettings {
    TransferSettings {
        download_directory: dir.to_path_buf(),
        auto_categorize: false,
        max_concurrent_downloads: max_concurrent,
        max_retries: 0,
        default_connections: 1,
        ..TransferSettings::default()
    }
}

fn make_engine(dir: &TempDir, db: Database, max_concurrent: usize) -> DownloadEngine {
    DownloadEngine::new(
        db,
        settings(&dir.0, max_concurrent),
        HttpClient::new().expect("http client"),
    )
    .expect("engine")
}

fn download_row(
    dir: &Path,
    id: &str,
    url: &str,
    file_size: u64,
    status: DownloadStatus,
    priority: i64,
) -> Download {
    let now = now_ms();
    Download {
        id: id.to_owned(),
        url: url.to_owned(),
        final_url: None,
        filename: format!("{id}.bin"),
        temp_path: dir
            .join(format!("{id}.bin.mothpart"))
            .to_string_lossy()
            .into_owned(),
        final_path: Some(
            dir.join(format!("{id}.bin"))
                .to_string_lossy()
                .into_owned(),
        ),
        file_size,
        accept_ranges: true,
        etag: None,
        last_modified: None,
        content_type: Some("application/octet-stream".to_owned()),
        category: DownloadCategory::Other,
        status,
        downloaded_bytes: 0,
        expected_checksum: None,
        computed_checksum: None,
        priority,
        retry_count: 0,
        max_retries: 0,
        error_code: None,
        error_message: None,
        speed_limit: None,
        upload_speed_limit: None,
        torrent_files: None,
        quota_bytes: None,
        scheduled_start_at: None,
        connections: Some(1),
        headers: Default::default(),
        media_format: None,
        video_quality: None,
        audio_format: None,
        subtitle_languages: Vec::new(),
        destination: None,
        created_at: now,
        updated_at: now,
        started_at: None,
        completed_at: None,
    }
}

fn insert_download(db: &Database, row: Download) {
    DownloadRepository::new(db)
        .insert(&row)
        .expect("insert download");
}

fn insert_downloads(db: &Database, rows: Vec<Download>) {
    for row in rows {
        insert_download(db, row);
    }
}

fn plan_row(
    id: &str,
    download_ids: &[&str],
    starts_at: i64,
    duration_minutes: i64,
    mode: QueuePlanMode,
    strategy: QueuePlanStrategy,
    end_action: QueuePlanEndAction,
    status: QueuePlanStatus,
) -> QueuePlan {
    QueuePlan {
        id: id.to_owned(),
        name: format!("plan {id}"),
        download_ids: download_ids.iter().map(|id| (*id).to_owned()).collect(),
        starts_at,
        duration_minutes,
        mode,
        strategy,
        end_action,
        status,
        created_at: starts_at,
        ended_at: None,
    }
}

fn plan_request(
    name: &str,
    download_ids: &[&str],
    starts_at: i64,
    duration_minutes: i64,
    mode: QueuePlanMode,
    strategy: QueuePlanStrategy,
    end_action: QueuePlanEndAction,
) -> CreateQueuePlanRequest {
    CreateQueuePlanRequest {
        name: name.to_owned(),
        download_ids: download_ids.iter().map(|id| (*id).to_owned()).collect(),
        starts_at,
        duration_minutes,
        mode,
        strategy,
        end_action,
    }
}

fn status(engine: &DownloadEngine, id: &str) -> DownloadStatus {
    engine
        .get_snapshot(id)
        .expect("snapshot")
        .expect("download row")
        .download
        .status
}

fn plan_status(engine: &DownloadEngine, id: &str) -> QueuePlanStatus {
    engine
        .list_queue_plans()
        .expect("list plans")
        .into_iter()
        .find(|plan| plan.id == id)
        .expect("plan row")
        .status
}

async fn wait_for<F: FnMut() -> bool>(mut predicate: F, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    predicate()
}

// --- real local HTTP server -------------------------------------------------

#[derive(Clone)]
struct FileServer {
    files: Arc<HashMap<String, (Vec<u8>, u64)>>,
}

/// Serves each path with optional per-path delay. Returns the base URL.
async fn serve(files: HashMap<String, (Vec<u8>, u64)>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let app = Router::new()
        .route("/{*path}", get(handle_file))
        .with_state(FileServer {
            files: Arc::new(files),
        });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (format!("http://{address}"), server)
}

async fn handle_file(State(state): State<FileServer>, uri: Uri, headers: HeaderMap) -> Response {
    let Some((stored, delay_ms)) = state.files.get(uri.path()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let body = stored.clone();
    let delay = *delay_ms;
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let requested = headers
        .get(RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("bytes="))
        .and_then(|value| value.split_once('-'))
        .and_then(|(start, end)| {
            let start: usize = start.parse().ok()?;
            let end: usize = end.parse().unwrap_or(body.len().saturating_sub(1));
            Some((start, end.min(body.len().saturating_sub(1))))
        });
    match requested {
        Some((start, end)) if start <= end && start < body.len() => {
            let mut response_headers = HeaderMap::new();
            response_headers.insert(
                axum::http::header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{}", body.len())
                    .parse()
                    .expect("content range"),
            );
            (
                StatusCode::PARTIAL_CONTENT,
                response_headers,
                body[start..=end].to_vec(),
            )
                .into_response()
        }
        _ => (StatusCode::OK, body).into_response(),
    }
}

// --- tests ------------------------------------------------------------------

#[tokio::test]
async fn creates_lists_and_removes_plans() {
    let dir = TempDir::new("create");
    let db = test_db(&dir);
    insert_downloads(
        &db,
        vec![
            download_row(&dir.0, "a", "http://127.0.0.1:9/a.bin", 1024, DownloadStatus::Queued, 0),
            download_row(&dir.0, "b", "http://127.0.0.1:9/b.bin", 2048, DownloadStatus::Paused, 1),
        ],
    );
    let engine = make_engine(&dir, db, 2);
    let starts_at = now_ms() + 60_000;

    let plans = engine
        .create_queue_plan(plan_request(
            "Night run",
            &["a", "b"],
            starts_at,
            30,
            QueuePlanMode::Window,
            QueuePlanStrategy::QueueOrder,
            QueuePlanEndAction::Continue,
        ))
        .expect("create plan");

    assert_eq!(plans.len(), 1);
    let plan = plans[0].clone();
    assert_eq!(plan.name, "Night run");
    assert_eq!(plan.download_ids, vec!["a".to_owned(), "b".to_owned()]);
    assert_eq!(plan.starts_at, starts_at);
    assert_eq!(plan.duration_minutes, 30);
    assert_eq!(plan.mode, QueuePlanMode::Window);
    assert_eq!(plan.strategy, QueuePlanStrategy::QueueOrder);
    assert_eq!(plan.end_action, QueuePlanEndAction::Continue);
    assert_eq!(plan.status, QueuePlanStatus::Scheduled);
    assert_eq!(plan.ended_at, None);
    assert!(plan.created_at > 0);
    assert_eq!(plan.ends_at(), starts_at + 30 * 60_000);
    assert_eq!(engine.list_queue_plans().expect("list"), plans);

    // Active plans cannot be removed; cancel releases them for removal.
    assert!(engine.remove_queue_plan(&plan.id).is_err());
    engine.cancel_queue_plan(&plan.id).expect("cancel");
    engine.remove_queue_plan(&plan.id).expect("remove");
    assert!(engine.list_queue_plans().expect("list").is_empty());

    engine.shutdown().await;
}

#[tokio::test]
async fn overlapping_window_plans_with_disjoint_downloads_are_allowed() {
    let dir = TempDir::new("window-overlap");
    let db = test_db(&dir);
    insert_downloads(
        &db,
        vec![
            download_row(&dir.0, "a", "http://127.0.0.1:9/a.bin", 1024, DownloadStatus::Queued, 0),
            download_row(&dir.0, "b", "http://127.0.0.1:9/b.bin", 1024, DownloadStatus::Queued, 1),
        ],
    );
    let engine = make_engine(&dir, db, 2);
    let starts_at = now_ms() + 60_000;

    engine
        .create_queue_plan(plan_request(
            "A",
            &["a"],
            starts_at,
            60,
            QueuePlanMode::Window,
            QueuePlanStrategy::QueueOrder,
            QueuePlanEndAction::Continue,
        ))
        .expect("first window plan");
    let plans = engine
        .create_queue_plan(plan_request(
            "B",
            &["b"],
            starts_at + 60_000,
            60,
            QueuePlanMode::Window,
            QueuePlanStrategy::QueueOrder,
            QueuePlanEndAction::Continue,
        ))
        .expect("disjoint overlap is allowed");
    assert_eq!(plans.len(), 2);

    engine.shutdown().await;
}

#[tokio::test]
async fn focus_plan_rejects_any_time_overlap() {
    let dir = TempDir::new("focus-overlap");
    let db = test_db(&dir);
    insert_downloads(
        &db,
        vec![
            download_row(&dir.0, "a", "http://127.0.0.1:9/a.bin", 1024, DownloadStatus::Queued, 0),
            download_row(&dir.0, "b", "http://127.0.0.1:9/b.bin", 1024, DownloadStatus::Queued, 1),
            download_row(&dir.0, "c", "http://127.0.0.1:9/c.bin", 1024, DownloadStatus::Queued, 2),
        ],
    );
    let engine = make_engine(&dir, db, 2);
    let starts_at = now_ms() + 60_000;

    engine
        .create_queue_plan(plan_request(
            "Window",
            &["a"],
            starts_at,
            60,
            QueuePlanMode::Window,
            QueuePlanStrategy::QueueOrder,
            QueuePlanEndAction::Continue,
        ))
        .expect("window plan");

    // A focus plan owns the whole queue, even with a disjoint download set.
    let error = engine
        .create_queue_plan(plan_request(
            "Focus",
            &["b"],
            starts_at + 60_000,
            60,
            QueuePlanMode::Focus,
            QueuePlanStrategy::QueueOrder,
            QueuePlanEndAction::Continue,
        ))
        .expect_err("focus overlap must be rejected");
    assert!(error.message.contains("conflicts"), "{}", error.message);

    // Sharing a download is rejected for window plans too (the reservation
    // check reports it before the overlap check).
    let error = engine
        .create_queue_plan(plan_request(
            "Shared",
            &["a"],
            starts_at + 60_000,
            60,
            QueuePlanMode::Window,
            QueuePlanStrategy::QueueOrder,
            QueuePlanEndAction::Continue,
        ))
        .expect_err("shared download must be rejected");
    assert!(error.message.contains("reserved"), "{}", error.message);

    // A non-overlapping focus plan is fine.
    engine
        .create_queue_plan(plan_request(
            "Later focus",
            &["c"],
            starts_at + 2 * 60 * 60_000,
            60,
            QueuePlanMode::Focus,
            QueuePlanStrategy::QueueOrder,
            QueuePlanEndAction::Continue,
        ))
        .expect("non-overlapping focus plan");

    engine.shutdown().await;
}

#[tokio::test]
async fn scheduled_plan_reserves_its_downloads_from_the_ordinary_queue() {
    let dir = TempDir::new("reserve");
    let db = test_db(&dir);
    insert_downloads(
        &db,
        vec![
            download_row(&dir.0, "reserved", "http://127.0.0.1:9/reserved.bin", 1024, DownloadStatus::Paused, 0),
            download_row(&dir.0, "ordinary", "http://127.0.0.1:9/ordinary.bin", 1024, DownloadStatus::Paused, 1),
        ],
    );
    let engine = make_engine(&dir, db, 1);
    let plan = engine
        .create_queue_plan(plan_request(
            "Later",
            &["reserved"],
            now_ms() + 60_000,
            60,
            QueuePlanMode::Window,
            QueuePlanStrategy::QueueOrder,
            QueuePlanEndAction::Continue,
        ))
        .expect("plan")[0]
        .clone();

    engine.start().await.expect("start");
    engine.resume("reserved").expect("resume reserved");
    engine.resume("ordinary").expect("resume ordinary");

    assert!(
        wait_for(
            || status(&engine, "ordinary") == DownloadStatus::Failed,
            Duration::from_secs(20)
        )
        .await,
        "the ordinary download should be attempted and fail against the closed port"
    );
    assert_eq!(
        status(&engine, "reserved"),
        DownloadStatus::Queued,
        "a scheduled plan must keep its download out of the ordinary queue"
    );
    assert_eq!(plan_status(&engine, &plan.id), QueuePlanStatus::Scheduled);

    engine.shutdown().await;
}

#[tokio::test]
async fn cancel_releases_reserved_downloads() {
    let dir = TempDir::new("cancel-release");
    let db = test_db(&dir);
    insert_download(
        &db,
        download_row(&dir.0, "a", "http://127.0.0.1:9/a.bin", 1024, DownloadStatus::Paused, 0),
    );
    let engine = make_engine(&dir, db, 1);
    let plan = engine
        .create_queue_plan(plan_request(
            "Later",
            &["a"],
            now_ms() + 60_000,
            60,
            QueuePlanMode::Window,
            QueuePlanStrategy::QueueOrder,
            QueuePlanEndAction::Continue,
        ))
        .expect("plan")[0]
        .clone();

    engine.start().await.expect("start");
    engine.resume("a").expect("resume");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        status(&engine, "a"),
        DownloadStatus::Queued,
        "the reservation must hold the download back"
    );

    let plans = engine.cancel_queue_plan(&plan.id).expect("cancel");
    assert_eq!(plans[0].status, QueuePlanStatus::Canceled);
    assert!(
        wait_for(
            || status(&engine, "a") == DownloadStatus::Failed,
            Duration::from_secs(20)
        )
        .await,
        "canceling the plan should release the download to the ordinary queue"
    );

    engine.shutdown().await;
}

async fn finished_order(tag: &str, strategy: QueuePlanStrategy) -> Vec<String> {
    let dir = TempDir::new(tag);
    let (base, server) = serve(HashMap::from([
        ("/small.bin".to_owned(), (vec![0x31; 24 * 1024], 0)),
        ("/large.bin".to_owned(), (vec![0x72; 192 * 1024], 300)),
    ]))
    .await;
    let db = test_db(&dir);
    // The large download has the better priority; smallest-first must ignore it.
    insert_downloads(
        &db,
        vec![
            download_row(&dir.0, "small", &format!("{base}/small.bin"), 24 * 1024, DownloadStatus::Queued, 5),
            download_row(&dir.0, "large", &format!("{base}/large.bin"), 192 * 1024, DownloadStatus::Queued, 0),
        ],
    );
    let engine = make_engine(&dir, db, 1);
    let mut events = engine.subscribe();
    engine
        .create_queue_plan(plan_request(
            "Run",
            &["large", "small"],
            now_ms() - 1_000,
            60,
            QueuePlanMode::Window,
            strategy,
            QueuePlanEndAction::Continue,
        ))
        .expect("plan");
    engine.start().await.expect("start");

    let mut order = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while order.len() < 2 && Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Ok(EngineEvent::Finished { id, .. })) => order.push(id),
            Ok(Ok(_)) | Ok(Err(_)) | Err(_) => {}
        }
    }

    engine.shutdown().await;
    server.abort();
    order
}

#[tokio::test]
async fn smallest_first_strategy_orders_by_known_file_size() {
    let order = finished_order("strategy-smallest", QueuePlanStrategy::SmallestFirst).await;
    assert_eq!(order, vec!["small".to_owned(), "large".to_owned()]);
}

#[tokio::test]
async fn queue_order_strategy_keeps_priority_order() {
    let order = finished_order("strategy-priority", QueuePlanStrategy::QueueOrder).await;
    assert_eq!(order, vec!["large".to_owned(), "small".to_owned()]);
}

#[tokio::test]
async fn expired_plan_applies_pause_end_action() {
    let dir = TempDir::new("end-pause");
    let db = test_db(&dir);
    insert_download(
        &db,
        download_row(&dir.0, "a", "http://127.0.0.1:9/a.bin", 16 * 1024, DownloadStatus::Queued, 0),
    );
    let now = now_ms();
    QueuePlanRepository::new(&db)
        .insert(&plan_row(
            "expired",
            &["a"],
            now - 120_000,
            1,
            QueuePlanMode::Window,
            QueuePlanStrategy::QueueOrder,
            QueuePlanEndAction::Pause,
            QueuePlanStatus::Running,
        ))
        .expect("insert plan");
    let engine = make_engine(&dir, db, 1);

    engine.start().await.expect("start");

    assert!(
        wait_for(
            || status(&engine, "a") == DownloadStatus::Paused,
            Duration::from_secs(10)
        )
        .await,
        "an expired plan with endAction=pause must pause its member"
    );
    assert!(
        wait_for(
            || plan_status(&engine, "expired") == QueuePlanStatus::Completed,
            Duration::from_secs(10)
        )
        .await,
        "the expired plan must be marked completed"
    );

    engine.shutdown().await;
}

#[tokio::test]
async fn expired_plan_applies_continue_end_action() {
    let dir = TempDir::new("end-continue");
    let (base, server) = serve(HashMap::from([(
        "/file.bin".to_owned(),
        (vec![0x5c; 16 * 1024], 0),
    )]))
    .await;
    let db = test_db(&dir);
    insert_download(
        &db,
        download_row(
            &dir.0,
            "a",
            &format!("{base}/file.bin"),
            16 * 1024,
            DownloadStatus::Queued,
            0,
        ),
    );
    let now = now_ms();
    QueuePlanRepository::new(&db)
        .insert(&plan_row(
            "expired",
            &["a"],
            now - 120_000,
            1,
            QueuePlanMode::Window,
            QueuePlanStrategy::QueueOrder,
            QueuePlanEndAction::Continue,
            QueuePlanStatus::Running,
        ))
        .expect("insert plan");
    let engine = make_engine(&dir, db, 1);

    engine.start().await.expect("start");

    assert!(
        wait_for(
            || status(&engine, "a") == DownloadStatus::Completed,
            Duration::from_secs(20)
        )
        .await,
        "an expired plan with endAction=continue must release its member to the queue"
    );
    assert!(
        wait_for(
            || plan_status(&engine, "expired") == QueuePlanStatus::Completed,
            Duration::from_secs(10)
        )
        .await,
        "the expired plan must be marked completed"
    );

    engine.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn running_plan_is_restored_after_reopen() {
    let dir = TempDir::new("restore");
    let (base, server) = serve(HashMap::from([(
        "/file.bin".to_owned(),
        (vec![0x77; 16 * 1024], 0),
    )]))
    .await;
    let db = test_db(&dir);
    insert_download(
        &db,
        download_row(
            &dir.0,
            "a",
            &format!("{base}/file.bin"),
            16 * 1024,
            DownloadStatus::Paused,
            0,
        ),
    );
    let engine = make_engine(&dir, db, 1);
    let plan = engine
        .create_queue_plan(plan_request(
            "Persisted",
            &["a"],
            now_ms() - 1_000,
            60,
            QueuePlanMode::Window,
            QueuePlanStrategy::QueueOrder,
            QueuePlanEndAction::Continue,
        ))
        .expect("plan")[0]
        .clone();
    engine.shutdown().await;
    drop(engine);

    // Simulate a crash while the plan was active.
    let db = reopen_db(&dir);
    QueuePlanRepository::new(&db)
        .update_status(&plan.id, QueuePlanStatus::Running, None)
        .expect("mark running");

    let engine = make_engine(&dir, db, 1);
    engine.start().await.expect("start");

    assert!(
        wait_for(
            || status(&engine, "a") == DownloadStatus::Completed,
            Duration::from_secs(20)
        )
        .await,
        "a running plan must requeue its selected download on startup"
    );
    assert!(
        wait_for(
            || plan_status(&engine, &plan.id) == QueuePlanStatus::Completed,
            Duration::from_secs(10)
        )
        .await,
        "the restored plan must complete with its member"
    );

    engine.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn scheduled_download_fires_when_its_time_arrives() {
    let dir = TempDir::new("scheduled-start");
    let db = test_db(&dir);
    let engine = make_engine(&dir, db, 1);
    let mut events = engine.subscribe();
    let at = now_ms() + 1_200;
    let download = engine
        .add(AddDownloadRequest {
            url: "http://127.0.0.1:9/scheduled.bin".to_owned(),
            scheduled_start_at: Some(at),
            ..AddDownloadRequest::default()
        })
        .expect("add scheduled download");
    assert_eq!(download.status, DownloadStatus::Scheduled);

    engine.start().await.expect("start");

    let fired_at = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match events.recv().await {
                Ok(EngineEvent::SchedulerFired { id, at }) if id == download.id => break at,
                Ok(_) | Err(_) => continue,
            }
        }
    })
    .await
    .expect("scheduler:fired must fire when the start time arrives");
    assert!(fired_at >= at, "the event carries the tick time");

    assert!(
        wait_for(
            || status(&engine, &download.id) == DownloadStatus::Failed,
            Duration::from_secs(20)
        )
        .await,
        "the scheduled row must be attempted after firing (closed port -> Failed)"
    );

    engine.shutdown().await;
}
