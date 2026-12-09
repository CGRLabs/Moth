//! Moth entry point.
//!
//! The first milestone exposes a headless download command so the transfer
//! core can be proven from the binary before any UI exists:
//!
//!   moth download <url> --output <file> [--sha256 <hex>] [--connections N]
//!
//! State lives in `<data-dir>/moth.db` (default `./.moth`), so running the
//! same command again resumes the interrupted transfer instead of starting
//! over.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use moth_core::rate_limiter::CompositeRateLimiter;
use moth_core::{
    ChecksumAlgorithm, ChecksumSpec, Download, DownloadCategory, DownloadStatus, EngineError,
    ErrorCode, TransferSettings,
};
use moth_db::schema::migrate;
use moth_db::{Database, DownloadPatch, DownloadRepository};
use moth_engine::{DownloadTask, TaskContext, TaskEvent};
use moth_net::{CancelToken, HttpClient};
use tokio::sync::mpsc;
use uuid::Uuid;

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("moth: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), EngineError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("download") => download(&args[1..]).await,
        Some("help") | Some("--help") | Some("-h") | None => {
            print_help();
            Ok(())
        }
        Some(other) => Err(EngineError::new(
            ErrorCode::PreconditionFailed,
            format!("Unknown command: {other} (try `moth help`)"),
        )),
    }
}

fn print_help() {
    println!("moth {}", env!("CARGO_PKG_VERSION"));
    println!();
    println!("Usage:");
    println!("  moth download <url> --output <file> [options]");
    println!();
    println!("Options:");
    println!("  --output, -o <file>   Final path for the downloaded file");
    println!("  --data-dir <dir>     Where moth.db lives (default ./.moth)");
    println!("  --sha256 <hex>       Expected SHA-256 digest");
    println!("  --connections <n>    Parallel range connections");
}

async fn download(args: &[String]) -> Result<(), EngineError> {
    let mut url: Option<String> = None;
    let mut output: Option<PathBuf> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut sha256: Option<String> = None;
    let mut connections: Option<u32> = None;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--output" | "-o" => {
                output = args.get(index + 1).map(PathBuf::from);
                index += 2;
            }
            "--data-dir" => {
                data_dir = args.get(index + 1).map(PathBuf::from);
                index += 2;
            }
            "--sha256" => {
                sha256 = args.get(index + 1).cloned();
                index += 2;
            }
            "--connections" => {
                connections = args.get(index + 1).and_then(|value| value.parse().ok());
                index += 2;
            }
            value if !value.starts_with('-') => {
                url = Some(value.to_string());
                index += 1;
            }
            other => {
                return Err(EngineError::new(
                    ErrorCode::PreconditionFailed,
                    format!("Unknown argument: {other}"),
                ));
            }
        }
    }

    let url = url.ok_or_else(|| EngineError::new(ErrorCode::PreconditionFailed, "A URL is required"))?;
    let output =
        output.ok_or_else(|| EngineError::new(ErrorCode::PreconditionFailed, "--output is required"))?;
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let filename = output
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| EngineError::new(ErrorCode::PreconditionFailed, "Invalid output path"))?;

    let data_dir = data_dir.unwrap_or_else(|| PathBuf::from(".moth"));
    std::fs::create_dir_all(&data_dir).map_err(EngineError::from)?;
    let db = Database::open(data_dir.join("moth.db")).map_err(db_error)?;
    migrate(&db).map_err(db_error)?;

    // Reuse an unfinished row for the same URL so a second invocation resumes
    // the existing chunk map instead of planning a new transfer.
    let existing = {
        let repo = DownloadRepository::new(&db);
        repo.list()
            .map_err(db_error)?
            .into_iter()
            .find(|row| {
                row.url == url
                    && row.status != DownloadStatus::Completed
                    && row.status != DownloadStatus::Canceled
            })
    };

    let download = match existing {
        Some(mut row) => {
            row.status = DownloadStatus::Queued;
            DownloadRepository::new(&db)
                .update(
                    &row.id,
                    &DownloadPatch::new()
                        .status(DownloadStatus::Queued)
                        .error(None, None),
                )
                .map_err(db_error)?;
            row
        }
        None => {
            let now = now_ms();
            let row = Download {
                id: Uuid::new_v4().to_string(),
                url,
                final_url: None,
                filename,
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
                expected_checksum: sha256.map(|value| ChecksumSpec {
                    algorithm: ChecksumAlgorithm::Sha256,
                    value,
                }),
                computed_checksum: None,
                priority: 0,
                retry_count: 0,
                max_retries: 5,
                error_code: None,
                error_message: None,
                speed_limit: None,
                upload_speed_limit: None,
                torrent_files: None,
                quota_bytes: None,
                scheduled_start_at: None,
                connections,
                headers: BTreeMap::new(),
                created_at: now,
                updated_at: now,
                started_at: None,
                completed_at: None,
            };
            DownloadRepository::new(&db).insert(&row).map_err(db_error)?;
            row
        }
    };

    let (emit, mut events) = mpsc::unbounded_channel();
    let context = TaskContext {
        db: Arc::new(Mutex::new(db)),
        settings: TransferSettings {
            download_directory: parent,
            auto_categorize: false,
            ..TransferSettings::default()
        },
        rate_limiter: Arc::new(Mutex::new(CompositeRateLimiter::new(0.0))),
        http: Arc::new(HttpClient::new()?),
        cancel: CancelToken::new(),
        emit,
        auth_headers: None,
    };

    let printer = tokio::spawn(async move {
        let mut last_line = String::new();
        while let Some(event) = events.recv().await {
            match event {
                TaskEvent::Progress(progress) => {
                    let percent = if progress.file_size > 0 {
                        progress.downloaded_bytes as f64 / progress.file_size as f64 * 100.0
                    } else {
                        0.0
                    };
                    let line = format!(
                        "{percent:5.1}%  {:>9}  {:>8}  chunks {}/{}",
                        format_bytes(progress.downloaded_bytes),
                        format_rate(progress.speed),
                        progress.chunks_complete,
                        progress.chunks_total
                    );
                    if line != last_line {
                        print!("\r{line}");
                        // Flush so the carriage return actually redraws.
                        use std::io::Write;
                        let _ = std::io::stdout().flush();
                        last_line = line;
                    }
                }
                TaskEvent::Status { status, .. } => {
                    if status == DownloadStatus::Verifying {
                        println!("\nverifying…");
                    }
                }
                TaskEvent::Finished { final_path, size, .. } => {
                    println!("\r100.0%  {:>9}  done", format_bytes(size));
                    println!("saved {final_path}");
                }
                TaskEvent::Failed { error, .. } => {
                    println!("\rfailed: {error}");
                }
                TaskEvent::Removed { .. } => {}
            }
        }
    });

    let mut task = DownloadTask::new(context, download);
    let result = task.run().await;
    drop(task);
    let _ = printer.await;
    result
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn format_rate(bytes_per_second: u64) -> String {
    if bytes_per_second == 0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", format_bytes(bytes_per_second))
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
