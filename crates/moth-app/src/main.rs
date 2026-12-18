//! Moth entry point.
//!
//! The first milestone exposes a headless download command so the transfer
//! core can be proven from the binary before any UI exists:
//!
//!   moth download <url> --output <file> [--sha256 <hex>] [--connections N]
//!
//! State lives in `<data-dir>/moth.db` (default `./.moth`), so running the
//! same command again resumes the interrupted transfer instead of starting
//! over. It drives the same `DownloadEngine` the desktop app will use.

use std::path::{Path, PathBuf};
use std::time::Duration;

use moth_core::{
    AddDownloadRequest, ChecksumAlgorithm, DownloadStatus, EngineError, ErrorCode,
    TransferSettings,
};
use moth_db::schema::migrate;
use moth_db::Database;
use moth_engine::{DownloadEngine, EngineEvent};
use moth_ingest::{ensure_token, start_ingest_server, IngestConfig, DEFAULT_INGEST_PORT};
use moth_net::HttpClient;
use tokio::sync::broadcast;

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
        Some("download") | Some("dl") => download(&args[1..]).await,
        Some("serve") => serve(&args[1..]).await,
        Some("hf") => hf(&args[1..]).await,
        Some("import") => import_legacy(&args[1..]).await,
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
    println!("  moth download <url> --output <file> [options]   (alias: moth dl)");
    println!("  moth serve [--data-dir <dir>] [--port <port>] [--download-dir <dir>]");
    println!("  moth hf <huggingface-url>");
    println!("  moth import <legacy-moth.db> [--data-dir <dir>]");
    println!();
    println!("Options:");
    println!("  --output, -o <file>   Final path for the downloaded file");
    println!("  --data-dir <dir>     Where moth.db lives (default ./.moth)");
    println!("  --sha256 <hex>       Expected SHA-256 digest");
    println!("  --connections <n>    Parallel range connections");
    println!("  --port <port>        Ingest port for `serve` (default {DEFAULT_INGEST_PORT})");
    println!("  --download-dir <dir> Where served downloads are saved");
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

    let settings = TransferSettings {
        download_directory: parent,
        auto_categorize: false,
        ..TransferSettings::default()
    };
    let engine = DownloadEngine::new(db, settings, HttpClient::new()?)?;

    // Resuming the row for this URL keeps its verified chunk map.
    let existing = engine
        .get_snapshots()?
        .into_iter()
        .find(|row| {
            row.download.url == url
                && row.download.status != DownloadStatus::Completed
                && row.download.status != DownloadStatus::Canceled
        })
        .map(|row| row.download.id);

    let id = match existing {
        Some(id) => {
            engine.resume(&id)?;
            id
        }
        None => {
            let algorithm = sha256.as_ref().map(|_| ChecksumAlgorithm::Sha256);
            engine
                .add(AddDownloadRequest {
                    url,
                    filename: Some(filename),
                    connections,
                    expected_checksum: sha256,
                    checksum_algorithm: algorithm,
                    ..AddDownloadRequest::default()
                })?
                .id
        }
    };

    let mut events = engine.subscribe();
    let printer = tokio::spawn(async move { print_events(&mut events).await });
    let idle = engine.wait_until_idle(Duration::from_secs(24 * 60 * 60)).await;
    printer.abort();

    let snapshot = engine.get_snapshot(&id)?;
    engine.shutdown().await;
    let Some(snapshot) = snapshot else {
        return Err(EngineError::new(ErrorCode::Internal, "Download disappeared from the engine"));
    };
    match snapshot.download.status {
        DownloadStatus::Completed => {
            println!("\r100.0%  done");
            if let Some(path) = snapshot.download.final_path {
                println!("saved {path}");
            }
            Ok(())
        }
        DownloadStatus::Failed => Err(EngineError::new(
            snapshot
                .download
                .error_code
                .unwrap_or(ErrorCode::Internal),
            snapshot
                .download
                .error_message
                .unwrap_or_else(|| "Download failed".to_string()),
        )),
        status if !idle => Err(EngineError::new(
            ErrorCode::Timeout,
            format!("Download is still {status:?} after waiting"),
        )),
        status => Err(EngineError::new(
            ErrorCode::PreconditionFailed,
            format!("Download stopped with status {status:?}"),
        )),
    }
}

/// Runs the local agent/browser endpoint over the engine until Ctrl+C.
async fn serve(args: &[String]) -> Result<(), EngineError> {
    let mut data_dir = PathBuf::from(".moth");
    let mut port = DEFAULT_INGEST_PORT;
    let mut download_dir: Option<PathBuf> = None;
    let mut extension_id: Option<String> = None;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--data-dir" => {
                if let Some(value) = args.get(index + 1) {
                    data_dir = PathBuf::from(value);
                }
                index += 2;
            }
            "--port" => {
                if let Some(value) = args.get(index + 1).and_then(|value| value.parse().ok()) {
                    port = value;
                }
                index += 2;
            }
            "--download-dir" => {
                download_dir = args.get(index + 1).map(PathBuf::from);
                index += 2;
            }
            "--extension-id" => {
                extension_id = args.get(index + 1).cloned();
                index += 2;
            }
            other => {
                return Err(EngineError::new(
                    ErrorCode::PreconditionFailed,
                    format!("Unknown argument: {other}"),
                ));
            }
        }
    }

    std::fs::create_dir_all(&data_dir).map_err(EngineError::from)?;
    let download_directory = download_dir.unwrap_or_else(|| data_dir.join("downloads"));
    std::fs::create_dir_all(&download_directory).map_err(EngineError::from)?;
    let db = Database::open(data_dir.join("moth.db")).map_err(db_error)?;
    migrate(&db).map_err(db_error)?;

    let engine = DownloadEngine::new(
        db,
        TransferSettings {
            download_directory,
            ..TransferSettings::default()
        },
        HttpClient::new()?,
    )?;
    let report = engine.start().await?;
    if report.repaired > 0 {
        println!("recovered {} download(s)", report.repaired);
    }

    // The token is persisted beside the database and never printed: a terminal
    // scrollback is not a safe place for a shared secret.
    let token_path = data_dir.join("ingest-token");
    let existing = std::fs::read_to_string(&token_path).unwrap_or_default();
    let token = ensure_token(existing.trim());
    std::fs::write(&token_path, &token).map_err(EngineError::from)?;

    let handle = start_ingest_server(IngestConfig {
        port,
        token,
        extension_id,
        engine: engine.clone(),
        logs_path: Some(data_dir.join("logs").join("moth.log")),
        on_port: None,
    })
    .await?;
    println!("moth listening on http://127.0.0.1:{}", handle.port);
    println!("pairing token: {}", token_path.display());
    println!("press Ctrl+C to stop");

    tokio::signal::ctrl_c()
        .await
        .map_err(|error| EngineError::new(ErrorCode::Internal, error.to_string()))?;
    handle.close().await;
    engine.shutdown().await;
    Ok(())
}

/// Prints the metadata Hugging Face returns for a repo URL. Metadata only:
/// this never fetches file bytes.
async fn hf(args: &[String]) -> Result<(), EngineError> {
    let url = args
        .first()
        .filter(|value| !value.starts_with('-'))
        .ok_or_else(|| {
            EngineError::new(
                ErrorCode::PreconditionFailed,
                "Usage: moth hf <huggingface-url>",
            )
        })?;
    let fetcher = moth_huggingface::ReqwestJsonFetcher::new()?;
    let inspection = moth_huggingface::inspect(&fetcher, url, None).await?;
    println!("{}", inspection.title);
    println!(
        "kind {:?} · revision {} · gated {} · {} files in {} folders · {}",
        inspection.repo_ref.kind,
        inspection.repo_ref.revision,
        inspection.gated,
        inspection.files.len(),
        inspection.folders.len(),
        format_bytes(inspection.total_size)
    );
    if inspection.truncated {
        println!("(listing truncated)");
    }
    for file in inspection.files.iter().take(10) {
        println!("  {:<52} {:>10}  {:?}", file.path, format_bytes(file.size), file.storage);
    }
    if inspection.files.len() > 10 {
        println!("  … {} more", inspection.files.len() - 10);
    }
    Ok(())
}

/// Copies an existing TypeScript Moth database into this profile's database.
/// The source file is opened read-only and never modified.
async fn import_legacy(args: &[String]) -> Result<(), EngineError> {
    let mut legacy: Option<PathBuf> = None;
    let mut data_dir = PathBuf::from(".moth");
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--data-dir" => {
                if let Some(value) = args.get(index + 1) {
                    data_dir = PathBuf::from(value);
                }
                index += 2;
            }
            value if !value.starts_with('-') => {
                legacy = Some(PathBuf::from(value));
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
    let legacy = legacy.ok_or_else(|| {
        EngineError::new(
            ErrorCode::PreconditionFailed,
            "Usage: moth import <legacy-moth.db> [--data-dir <dir>]",
        )
    })?;
    std::fs::create_dir_all(&data_dir).map_err(EngineError::from)?;
    let db = Database::open(data_dir.join("moth.db")).map_err(db_error)?;
    migrate(&db).map_err(db_error)?;
    let report = moth_db::import::import_legacy_database(&legacy, &db).map_err(db_error)?;
    println!("{}", report.summary());
    Ok(())
}

async fn print_events(events: &mut broadcast::Receiver<EngineEvent>) {
    let mut last_line = String::new();
    let mut announced_verifying = std::collections::HashSet::new();
    loop {
        match events.recv().await {
            Ok(EngineEvent::Progress(progress)) => {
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
                    use std::io::Write;
                    let _ = std::io::stdout().flush();
                    last_line = line;
                }
            }
            Ok(EngineEvent::Status { id, status }) if status == DownloadStatus::Verifying => {
                if announced_verifying.insert(id) {
                    println!("\nverifying…");
                }
            }
            Ok(EngineEvent::Failed { message, .. }) => println!("\rfailed: {message}"),
            Ok(_) => {}
            // A slow consumer may lag; snapshots are the source of truth.
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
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
