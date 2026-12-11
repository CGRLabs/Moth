//! Per-torrent handle: progress, file selection and lifecycle controls.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use librqbit::{ManagedTorrent, Session, TorrentStats, TorrentStatsState};
use serde::Serialize;
use tokio::time::sleep;

use crate::error::TorrentError;
use crate::metainfo::{TorrentFileEntry, validate_file_selection};

/// How often [`TorrentHandle::wait_for_completion`] samples torrent stats.
pub const PROGRESS_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Coarse torrent state for the app's status column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentStatus {
    /// Hashing existing files or waiting for magnet metadata.
    Checking,
    Downloading,
    Paused,
    Completed,
    Error,
}

/// Snapshot of one torrent, in the same spirit as Transmission's fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TorrentProgress {
    pub name: String,
    /// Size of every file in the torrent.
    pub total_size: u64,
    /// Size of the wanted (selected) files.
    pub wanted_size: u64,
    /// Verified bytes of wanted files.
    pub downloaded: u64,
    /// Verified bytes per file, in engine file-index order, from librqbit's
    /// `TorrentStats::file_progress` (`per_file_have_bytes`). Empty while the
    /// initial check has not produced a per-file snapshot yet.
    pub file_progress: Vec<u64>,
    /// `wanted_size - downloaded`, the field completion is judged on.
    pub left_until_done: u64,
    pub download_rate: u64,
    pub upload_rate: u64,
    pub peers: usize,
    pub status: TorrentStatus,
    /// Wanted size is positive and nothing is left.
    pub finished: bool,
    pub error: Option<String>,
}

impl TorrentProgress {
    /// Transmission's completion rule, preserved: a torrent with no wanted
    /// bytes is never complete, and a partially selected torrent completes
    /// when its wanted bytes are all present.
    pub fn is_complete(&self) -> bool {
        completion_reached(self.wanted_size, self.left_until_done)
    }
}

/// Transmission's completion rule: wanted size must be positive.
pub fn completion_reached(wanted_size: u64, left_until_done: u64) -> bool {
    wanted_size > 0 && left_until_done == 0
}

pub(crate) fn progress_from_stats(
    name: String,
    total_size: u64,
    stats: &TorrentStats,
) -> TorrentProgress {
    let wanted_size = stats.total_bytes;
    let downloaded = stats.progress_bytes.min(wanted_size);
    let left_until_done = wanted_size.saturating_sub(downloaded);
    // Only judge completion once the initial check is over: while
    // initializing, the engine reports the whole torrent's size rather than
    // the wanted size, and a still-checking torrent must never be "complete".
    let finished = matches!(
        stats.state,
        TorrentStatsState::Paused | TorrentStatsState::Live
    ) && completion_reached(wanted_size, left_until_done);
    let error = stats.error.clone();

    let (status, download_rate, upload_rate, peers) = match &stats.state {
        TorrentStatsState::Initializing { .. } => (TorrentStatus::Checking, 0, 0, 0),
        TorrentStatsState::Paused => (
            if finished {
                TorrentStatus::Completed
            } else {
                TorrentStatus::Paused
            },
            0,
            0,
            0,
        ),
        TorrentStatsState::Live => {
            let live = stats.live.as_ref();
            (
                if finished {
                    TorrentStatus::Completed
                } else {
                    TorrentStatus::Downloading
                },
                live.map(|live| live.download_speed.as_bytes()).unwrap_or(0),
                live.map(|live| live.upload_speed.as_bytes()).unwrap_or(0),
                live.map(|live| live.snapshot.peer_stats.live as usize)
                    .unwrap_or(0),
            )
        }
        TorrentStatsState::Error => (TorrentStatus::Error, 0, 0, 0),
    };

    TorrentProgress {
        name,
        total_size,
        wanted_size,
        downloaded,
        file_progress: stats.file_progress.clone(),
        left_until_done,
        download_rate,
        upload_rate,
        peers,
        status: if error.is_some() {
            TorrentStatus::Error
        } else {
            status
        },
        finished,
        error,
    }
}

/// A torrent managed by a [`crate::TorrentEngine`].
///
/// Cloning is cheap and shares the same torrent. The engine verifies pieces;
/// this handle only exposes state and controls.
#[derive(Clone)]
pub struct TorrentHandle {
    session: Arc<Session>,
    torrent: Arc<ManagedTorrent>,
}

impl std::fmt::Debug for TorrentHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TorrentHandle")
            .field("id", &self.id())
            .field("info_hash", &self.info_hash())
            .finish_non_exhaustive()
    }
}

impl TorrentHandle {
    pub(crate) fn new(session: Arc<Session>, torrent: Arc<ManagedTorrent>) -> Self {
        Self { session, torrent }
    }

    /// Session-local torrent id.
    pub fn id(&self) -> usize {
        self.torrent.id()
    }

    /// Hex v1 info hash.
    pub fn info_hash(&self) -> String {
        self.torrent.info_hash().as_string()
    }

    /// Torrent display name once metadata is known.
    pub fn name(&self) -> Option<String> {
        self.torrent.name()
    }

    /// The real file list, in engine index order.
    pub fn files(&self) -> Result<Vec<TorrentFileEntry>, TorrentError> {
        self.torrent
            .with_metadata(|metadata| crate::metainfo::file_entries(&metadata.info))
            .map_err(|error| TorrentError::Engine(error.to_string()))
    }

    /// Currently selected file indexes, if a selection was applied.
    pub fn selected_files(&self) -> Option<Vec<usize>> {
        self.torrent.only_files()
    }

    /// Replace the file selection. Validates against the real file list and
    /// returns the wanted size.
    pub async fn set_files(&self, files: &[usize]) -> Result<u64, TorrentError> {
        let entries = self.files()?;
        let wanted = validate_file_selection(&entries, files)?;
        let selected: HashSet<usize> = files.iter().copied().collect();
        self.session
            .update_only_files(&self.torrent, &selected)
            .await
            .map_err(|error| TorrentError::Engine(error.to_string()))?;
        Ok(wanted)
    }

    pub fn is_paused(&self) -> bool {
        self.torrent.is_paused()
    }

    /// Pause the torrent (Transmission's `torrent-stop`). Idempotent.
    pub async fn pause(&self) -> Result<(), TorrentError> {
        if self.torrent.is_paused() {
            return Ok(());
        }
        self.session
            .pause(&self.torrent)
            .await
            .map_err(|error| TorrentError::Engine(error.to_string()))
    }

    /// Stop the torrent. Same effect as [`Self::pause`]; there is no seeding
    /// state to leave behind because Moth stops torrents at completion.
    pub async fn stop(&self) -> Result<(), TorrentError> {
        self.pause().await
    }

    /// Resume a paused torrent. Idempotent.
    pub async fn resume(&self) -> Result<(), TorrentError> {
        if !self.torrent.is_paused() {
            return Ok(());
        }
        self.session
            .unpause(&self.torrent)
            .await
            .map_err(|error| TorrentError::Engine(error.to_string()))
    }

    /// Remove the torrent from the session, optionally deleting its data.
    pub async fn remove(&self, delete_data: bool) -> Result<(), TorrentError> {
        self.session
            .delete(
                librqbit::api::TorrentIdOrHash::Id(self.torrent.id()),
                delete_data,
            )
            .await
            .map_err(|error| TorrentError::Engine(error.to_string()))
    }

    /// Current progress snapshot.
    pub fn progress(&self) -> TorrentProgress {
        let total_size = self
            .torrent
            .with_metadata(|metadata| metadata.lengths().total_length())
            .unwrap_or(0);
        let name = self.torrent.name().unwrap_or_default();
        progress_from_stats(name, total_size, &self.torrent.stats())
    }

    /// Wait for every wanted byte, then stop the torrent so it does not seed.
    ///
    /// Returns an error when the torrent reaches an error state or is paused
    /// before completing.
    pub async fn wait_for_completion(&self) -> Result<TorrentProgress, TorrentError> {
        loop {
            let progress = self.progress();
            match progress.status {
                TorrentStatus::Completed => {
                    self.pause().await?;
                    return Ok(progress);
                }
                TorrentStatus::Error => {
                    return Err(TorrentError::Engine(
                        progress.error.unwrap_or_else(|| "torrent failed".into()),
                    ));
                }
                TorrentStatus::Paused => return Err(TorrentError::StoppedBeforeCompletion),
                TorrentStatus::Checking | TorrentStatus::Downloading => {}
            }
            sleep(PROGRESS_POLL_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(state: TorrentStatsState, total: u64, progress: u64) -> TorrentStats {
        TorrentStats {
            state,
            file_progress: vec![],
            error: None,
            progress_bytes: progress,
            uploaded_bytes: 0,
            total_bytes: total,
            finished: false,
            live: None,
        }
    }

    #[test]
    fn completion_requires_positive_wanted_size() {
        assert!(completion_reached(1, 0));
        assert!(!completion_reached(0, 0));
        assert!(!completion_reached(10, 1));
    }

    #[test]
    fn zero_wanted_torrent_is_never_completed() {
        let progress = progress_from_stats("x".into(), 10, &stats(TorrentStatsState::Paused, 0, 0));
        assert!(!progress.finished);
        assert!(!progress.is_complete());
        assert_eq!(progress.status, TorrentStatus::Paused);
    }

    #[test]
    fn partial_selection_completes_on_wanted_bytes() {
        let progress =
            progress_from_stats("x".into(), 100, &stats(TorrentStatsState::Paused, 50, 50));
        assert!(progress.finished);
        assert_eq!(progress.wanted_size, 50);
        assert_eq!(progress.total_size, 100);
        assert_eq!(progress.left_until_done, 0);
        assert_eq!(progress.status, TorrentStatus::Completed);
    }

    #[test]
    fn progress_is_clamped_to_wanted_size() {
        let progress =
            progress_from_stats("x".into(), 100, &stats(TorrentStatsState::Live, 50, 80));
        assert_eq!(progress.downloaded, 50);
        assert_eq!(progress.left_until_done, 0);
    }

    #[test]
    fn per_file_progress_is_exposed_in_file_index_order() {
        let mut snapshot = stats(TorrentStatsState::Live, 10, 7);
        snapshot.file_progress = vec![3, 4];
        let progress = progress_from_stats("x".into(), 10, &snapshot);
        assert_eq!(progress.file_progress, vec![3, 4]);
        assert_eq!(progress.downloaded, 7);
    }

    #[test]
    fn initializing_torrent_is_never_completed() {
        let progress = progress_from_stats(
            "x".into(),
            10,
            &stats(TorrentStatsState::Initializing { paused: false }, 10, 10),
        );
        assert!(!progress.finished);
        assert_eq!(progress.status, TorrentStatus::Checking);
    }

    #[test]
    fn error_state_is_surfaced() {
        let mut snapshot = stats(TorrentStatsState::Error, 10, 0);
        snapshot.error = Some("disk full".into());
        let progress = progress_from_stats("x".into(), 10, &snapshot);
        assert_eq!(progress.status, TorrentStatus::Error);
        assert_eq!(progress.error.as_deref(), Some("disk full"));
    }
}
