//! Watches a download folder for finished browser downloads.
//!
//! Why this exists: the browser extension is the *reliable* way to hand a URL
//! to Moth, but a user may install Moth after already starting a download, or
//! may decline the extension. Browsers write their in-progress files with a
//! recognisable temporary suffix, so watching for the final file is the
//! standard "adopt what the browser already started" technique used by
//! commercial download managers.
//!
//! Scope, stated honestly:
//!  - A finished browser download has no recoverable source URL: that lives
//!    only in the browser's history database. The watcher therefore reports
//!    the local file (path, name, size) and the caller decides what it can do
//!    with it; it never pretends to have a URL.
//!  - This is opt-in and off by default (`enabled: false` / no folders).
//!
//! Implementation: a polling scan rather than OS notifications. It is
//! portable, needs no extra dependency, and naturally handles browser rename
//! dances (`x.crdownload` -> `x.exe`). A file is delivered exactly once,
//! after its size has been stable for [`FolderWatcherConfig::stable_for`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Temporary suffixes the major browsers use while a download is in flight.
pub const PARTIAL_SUFFIXES: [&str; 6] = [
    ".crdownload",
    ".part",
    ".partial",
    ".download",
    ".tmp",
    ".opdownload",
];

/// Bound on remembered deliveries so a long session cannot leak entries.
const MAX_DELIVERED: usize = 500;
/// Forget delivered entries after this long; the file itself is unchanged by
/// then, so a fresh copy with the same path is a genuinely new download.
const DELIVERED_TTL: Duration = Duration::from_secs(3600);

/// One finished browser download found in a watched folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedDownload {
    pub path: PathBuf,
    pub filename: String,
    /// Bytes written so far, when known.
    pub size: u64,
    /// Unix epoch milliseconds.
    pub detected_at: u64,
}

/// Callback invoked once per detected file. Runs on the watcher thread, so it
/// must not block for long.
pub type DetectCallback = Arc<dyn Fn(DetectedDownload) + Send + Sync + 'static>;

/// What to watch and how patient to be.
#[derive(Debug, Clone)]
pub struct FolderWatcherConfig {
    /// Off by default: watching is opt-in.
    pub enabled: bool,
    /// Folders to monitor.
    pub folders: Vec<PathBuf>,
    /// How long a file's size must stay unchanged before it is delivered.
    pub stable_for: Duration,
    /// How often the folders are scanned.
    pub poll_interval: Duration,
}

impl Default for FolderWatcherConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            folders: Vec::new(),
            stable_for: Duration::from_secs(2),
            poll_interval: Duration::from_millis(250),
        }
    }
}

impl FolderWatcherConfig {
    /// Watches `folders`, enabled, with the default timing.
    pub fn watching(folders: Vec<PathBuf>) -> Self {
        Self {
            enabled: true,
            folders,
            ..Self::default()
        }
    }
}

struct Pending {
    size: u64,
    last_change: Instant,
}

/// A running folder watcher. Dropping it stops the worker thread.
pub struct FolderWatcher {
    folders: Vec<PathBuf>,
    running: bool,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FolderWatcher {
    /// Starts watching. With `enabled: false` or no folders this is a cheap
    /// no-op: no thread, no timer, and the callback is never invoked.
    pub fn start(config: FolderWatcherConfig, on_detected: DetectCallback) -> Self {
        let folders: Vec<PathBuf> = if config.enabled {
            config
                .folders
                .iter()
                .filter(|folder| std::fs::create_dir_all(folder).is_ok())
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        if folders.is_empty() {
            return Self {
                folders,
                running: false,
                stop: Arc::new(AtomicBool::new(false)),
                thread: None,
            };
        }
        let config = FolderWatcherConfig {
            folders: folders.clone(),
            ..config
        };
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        // Seed before returning: a file created right after `start` is a new
        // download, while anything already in the folder is history.
        let seeded = seed_existing(&folders);
        let thread = std::thread::Builder::new()
            .name("moth-folder-watcher".to_string())
            .spawn(move || watch_loop(config, on_detected, thread_stop, seeded))
            .ok();
        let running = thread.is_some();
        Self {
            folders,
            running,
            stop,
            thread,
        }
    }

    /// Folders actually being scanned (a folder that could not be created is
    /// excluded rather than reported as watched).
    pub fn folders(&self) -> &[PathBuf] {
        &self.folders
    }

    pub fn is_running(&self) -> bool {
        self.running && self.thread.is_some()
    }

    /// Stops scanning and joins the worker.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.running = false;
    }
}

impl Drop for FolderWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn watch_loop(
    config: FolderWatcherConfig,
    on_detected: DetectCallback,
    stop: Arc<AtomicBool>,
    mut delivered: HashMap<PathBuf, Instant>,
) {
    let mut pending: HashMap<PathBuf, Pending> = HashMap::new();
    while !stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        for folder in &config.folders {
            let Ok(entries) = std::fs::read_dir(folder) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if !metadata.is_file() || is_partial(&path) {
                    // A partial file is still growing; forget its progress so
                    // the final name starts a clean stability window.
                    pending.remove(&path);
                    continue;
                }
                let size = metadata.len();
                if size == 0 {
                    // Browsers create the file before the first byte.
                    pending.remove(&path);
                    continue;
                }
                match pending.get_mut(&path) {
                    Some(entry) if entry.size == size => {
                        if now.duration_since(entry.last_change) >= config.stable_for
                            && !delivered.contains_key(&path)
                        {
                            delivered.insert(path.clone(), now);
                            let detected = DetectedDownload {
                                filename: file_name(&path),
                                path: path.clone(),
                                size,
                                detected_at: epoch_ms(),
                            };
                            // A panicking consumer must not kill the watcher.
                            let callback = on_detected.clone();
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                callback(detected)
                            }));
                        }
                    }
                    Some(entry) => {
                        entry.size = size;
                        entry.last_change = now;
                    }
                    None => {
                        pending.insert(
                            path.clone(),
                            Pending {
                                size,
                                last_change: now,
                            },
                        );
                    }
                }
            }
        }
        // Files that disappeared (moved, deleted, renamed away) are no longer
        // pending; a rename to a final name is picked up as a fresh entry.
        pending.retain(|path, _| path.is_file());
        if delivered.len() > MAX_DELIVERED {
            delivered.retain(|_, at| now.duration_since(*at) < DELIVERED_TTL);
        }
        std::thread::sleep(config.poll_interval);
    }
}

/// Files that predate the watcher are not "new browser downloads": mark them
/// delivered so enabling watching never re-adopts the folder's history. A
/// still-running download has a partial suffix and is not seeded, so it is
/// adopted when the browser renames it on completion.
fn seed_existing(folders: &[PathBuf]) -> HashMap<PathBuf, Instant> {
    let seeded_at = Instant::now();
    let mut delivered = HashMap::new();
    for folder in folders {
        let Ok(entries) = std::fs::read_dir(folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_file = entry
                .metadata()
                .map(|metadata| metadata.is_file())
                .unwrap_or(false);
            if is_file && !is_partial(&path) {
                delivered.insert(path, seeded_at);
            }
        }
    }
    delivered
}

/// True when `path` still carries a browser's in-progress suffix.
pub fn is_partial(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    PARTIAL_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_string()
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}
