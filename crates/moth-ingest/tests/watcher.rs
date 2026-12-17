//! Folder-watcher behaviour with a real temporary directory: stable files are
//! delivered once, growing files wait, browser partial suffixes are ignored,
//! and a disabled watcher never calls back.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use moth_ingest::watcher::{DetectedDownload, FolderWatcher, FolderWatcherConfig, is_partial};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "moth-watcher-{tag}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn collector() -> (
    Arc<Mutex<Vec<DetectedDownload>>>,
    moth_ingest::watcher::DetectCallback,
) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let callback: moth_ingest::watcher::DetectCallback =
        Arc::new(move |download| sink.lock().expect("seen lock").push(download));
    (seen, callback)
}

fn fast_config(folder: &Path) -> FolderWatcherConfig {
    FolderWatcherConfig {
        enabled: true,
        folders: vec![folder.to_path_buf()],
        stable_for: Duration::from_millis(150),
        poll_interval: Duration::from_millis(20),
    }
}

fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    predicate()
}

fn count(seen: &Arc<Mutex<Vec<DetectedDownload>>>) -> usize {
    seen.lock().expect("seen lock").len()
}

#[test]
fn stable_file_is_delivered_exactly_once() {
    let dir = TempDir::new("stable");
    let (seen, callback) = collector();
    let watcher = FolderWatcher::start(fast_config(dir.path()), callback);
    assert!(watcher.is_running());

    std::fs::write(dir.path().join("setup.exe"), vec![0u8; 2048]).expect("write file");
    assert!(wait_until(Duration::from_secs(5), || count(&seen) == 1));
    {
        let seen = seen.lock().expect("seen lock");
        assert_eq!(seen[0].filename, "setup.exe");
        assert_eq!(seen[0].size, 2048);
        assert_eq!(seen[0].path, dir.path().join("setup.exe"));
    }

    // A later append to an already delivered path is not a second handoff.
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("setup.exe"))
        .expect("open file");
    file.write_all(&[1u8; 16]).expect("append");
    file.flush().expect("flush");
    std::thread::sleep(Duration::from_millis(450));
    assert_eq!(count(&seen), 1);
    drop(watcher);
}

#[test]
fn growing_file_is_not_delivered_until_its_size_is_stable() {
    let dir = TempDir::new("growing");
    let (seen, callback) = collector();
    let mut config = fast_config(dir.path());
    config.stable_for = Duration::from_millis(250);
    let watcher = FolderWatcher::start(config, callback);

    let mut file = std::fs::File::create(dir.path().join("clip.mp4")).expect("create file");
    for _ in 0..8 {
        file.write_all(&[7u8; 1024]).expect("write");
        file.flush().expect("flush");
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(count(&seen), 0, "a growing file must not be delivered");
    }
    drop(file);

    assert!(wait_until(Duration::from_secs(5), || count(&seen) == 1));
    assert_eq!(seen.lock().expect("seen lock")[0].size, 8 * 1024);
    drop(watcher);
}

#[test]
fn browser_partial_suffixes_are_ignored_until_renamed() {
    let dir = TempDir::new("partial");
    let (seen, callback) = collector();
    let watcher = FolderWatcher::start(fast_config(dir.path()), callback);

    for name in ["a.crdownload", "b.part", "c.tmp", "d.opdownload"] {
        assert!(is_partial(Path::new(name)), "{name} is a partial suffix");
        std::fs::write(dir.path().join(name), vec![1u8; 512]).expect("write partial");
    }
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(count(&seen), 0, "partial files are still growing");

    std::fs::rename(
        dir.path().join("a.crdownload"),
        dir.path().join("archive.zip"),
    )
    .expect("rename finished download");
    assert!(wait_until(Duration::from_secs(5), || count(&seen) == 1));
    assert_eq!(seen.lock().expect("seen lock")[0].filename, "archive.zip");
    drop(watcher);
}

#[test]
fn files_that_predate_the_watcher_are_not_adopted() {
    let dir = TempDir::new("preexisting");
    std::fs::write(dir.path().join("old-download.zip"), vec![0u8; 256]).expect("write old file");
    let (seen, callback) = collector();
    let watcher = FolderWatcher::start(fast_config(dir.path()), callback);

    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(count(&seen), 0, "history is not a new download");

    // A partial download that predates the watcher is still adopted when the
    // browser finishes it under its final name.
    std::fs::write(dir.path().join("in-flight.crdownload"), vec![1u8; 128]).expect("write partial");
    std::thread::sleep(Duration::from_millis(150));
    std::fs::rename(
        dir.path().join("in-flight.crdownload"),
        dir.path().join("in-flight.iso"),
    )
    .expect("rename");
    assert!(wait_until(Duration::from_secs(5), || count(&seen) == 1));
    assert_eq!(seen.lock().expect("seen lock")[0].filename, "in-flight.iso");
    drop(watcher);
}

#[test]
fn disabled_watcher_never_calls_back() {
    let dir = TempDir::new("disabled");
    let (seen, callback) = collector();
    let config = FolderWatcherConfig {
        enabled: false,
        folders: vec![dir.path().to_path_buf()],
        stable_for: Duration::from_millis(50),
        poll_interval: Duration::from_millis(10),
    };
    let watcher = FolderWatcher::start(config, callback);
    assert!(!watcher.is_running());
    assert!(watcher.folders().is_empty());

    std::fs::write(dir.path().join("finished.bin"), vec![0u8; 128]).expect("write file");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(count(&seen), 0);
    drop(watcher);
}
