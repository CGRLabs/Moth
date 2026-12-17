//! Crash recovery: reconcile what the database claims against what the disk
//! actually holds, before any transfer is allowed to resume.
//!
//! Ported from the TypeScript `src/main/core/recovery.ts`. On startup Moth does
//! not trust the database: a power cut can leave the SQLite chunk map and the
//! bytes on disk in disagreement, and only the *intersection* of the two is
//! provably good:
//!
//! ```text
//! DB says complete   + disk has the bytes   -> keep (verified by digest)
//! DB says complete   + disk is short/zero   -> re-download
//! DB says partial    + disk has more bytes  -> keep the checkpoint, rewind
//! DB says partial    + disk has fewer bytes -> re-download from the rewind point
//! ```
//!
//! Recovery is deliberately conservative: it would be far cheaper to trust the
//! database, but the whole promise of the product is that resuming never
//! silently produces a corrupt file, so a chunk is only trusted after its
//! digest is confirmed against the disk (subject to the caller's verify budget).
//!
//! The pass is also what makes "killed at 70% -> resumes from 70%" true: the
//! chunk map is a range bitmap, so the surviving 70% is kept and only the
//! missing 30% is re-requested.

use std::path::Path;
use std::time::Instant;

use moth_core::planner::{
    DEFAULT_CHUNK_SIZE, PlanOptions, completed_bytes, plan_chunks, validate_chunk_map,
};
use moth_core::{
    ChecksumAlgorithm, Chunk, ChunkStatus, Download, DownloadId, DownloadStatus, EngineError,
    ErrorCode,
};
use moth_db::{ChunkRepository, Database, DbError, DownloadPatch, DownloadRepository};

use crate::checksum::{digest_matches, hash_range, verify_file};
use crate::writer::inspect_partial_file;

/// How aggressively completed chunks are re-verified against the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerifyMode {
    /// Trust the recorded digests; only structural checks run.
    None,
    /// Re-digest a sample of chunks (always including the last one).
    Sample,
    /// Re-digest every completed chunk, bounded by `max_verify_bytes`.
    #[default]
    All,
}

/// Inputs to a recovery pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryOptions {
    /// How aggressively completed chunks are re-verified against the disk.
    pub verify: VerifyMode,
    /// Upper bound on bytes re-hashed per download, so a very large download
    /// cannot stall startup for minutes.
    pub max_verify_bytes: u64,
    /// Chunks sampled when `verify` is [`VerifyMode::Sample`].
    pub sample_size: usize,
    /// Chunk size to use if the map must be rebuilt. Must match the task's, or
    /// every salvaged chunk is invalidated by the layout change and the user
    /// silently loses their progress.
    pub desired_chunk_size: Option<u64>,
}

impl Default for RecoveryOptions {
    fn default() -> Self {
        // Matches the TypeScript DEFAULTS: all, 512 MiB, 8 samples.
        Self {
            verify: VerifyMode::All,
            max_verify_bytes: 512 * 1024 * 1024,
            sample_size: 8,
            desired_chunk_size: Some(DEFAULT_CHUNK_SIZE),
        }
    }
}

/// What recovery decided for one download, for the UI report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryActionKind {
    Resumable,
    Repaired,
    Replanned,
    Reset,
    Orphaned,
    Skipped,
}

/// One row of the recovery report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryAction {
    pub id: DownloadId,
    pub action: RecoveryActionKind,
    pub bytes_kept: u64,
    pub chunks_kept: usize,
    pub chunks_reset: usize,
    pub note: String,
}

/// Summary of a recovery pass, suitable for the UI and the log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub scanned: usize,
    pub repaired: usize,
    pub bytes_recovered: u64,
    pub duration_ms: u64,
    pub details: Vec<RecoveryAction>,
}

/// Scans every unfinished download and reconciles the database against the
/// disk. Mutates both; returns a report describing what was kept.
pub async fn run_recovery(
    db: &Database,
    options: RecoveryOptions,
) -> Result<RecoveryReport, EngineError> {
    let started = Instant::now();
    let downloads = DownloadRepository::new(db);

    let candidates: Vec<Download> = downloads
        .list()
        .map_err(|error| db_error("list downloads", error))?
        .into_iter()
        .filter(is_candidate)
        .collect();

    let mut details: Vec<RecoveryAction> = Vec::with_capacity(candidates.len());
    let mut bytes_recovered = 0_u64;
    let mut repaired = 0_usize;

    for download in &candidates {
        match recover_one(db, download, &options).await {
            Ok(action) => {
                if action.action != RecoveryActionKind::Skipped {
                    repaired += 1;
                }
                bytes_recovered = bytes_recovered.saturating_add(action.bytes_kept);
                details.push(action);
            }
            Err(error) => {
                tracing::error!(
                    id = %download.id,
                    error = %error,
                    "Recovery failed for download; marking as paused"
                );
                // Never let one bad row block startup. If the database itself is
                // broken the caller surfaces it on the next operation.
                let _ = downloads.update(
                    &download.id,
                    &DownloadPatch::new().status(DownloadStatus::Paused),
                );
                details.push(RecoveryAction {
                    id: download.id.clone(),
                    action: RecoveryActionKind::Skipped,
                    bytes_kept: 0,
                    chunks_kept: 0,
                    chunks_reset: 0,
                    note: format!("Recovery error: {error}"),
                });
            }
        }
    }

    let report = RecoveryReport {
        scanned: candidates.len(),
        repaired,
        bytes_recovered,
        duration_ms: elapsed_ms(started),
        details,
    };
    tracing::info!(
        scanned = report.scanned,
        repaired = report.repaired,
        bytes_recovered = report.bytes_recovered,
        duration_ms = report.duration_ms,
        "Recovery pass complete"
    );
    Ok(report)
}

/// Re-checks a single download on demand (the "Rescan disk" button).
pub async fn verify_against_disk(
    db: &Database,
    download_id: &str,
    options: RecoveryOptions,
) -> Result<RecoveryReport, EngineError> {
    let Some(download) = DownloadRepository::new(db)
        .get(download_id)
        .map_err(|error| db_error("load download", error))?
    else {
        return Ok(RecoveryReport::default());
    };
    let action = recover_one(db, &download, &options).await?;
    Ok(RecoveryReport {
        scanned: 1,
        repaired: usize::from(action.action != RecoveryActionKind::Skipped),
        bytes_recovered: action.bytes_kept,
        duration_ms: 0,
        details: vec![action],
    })
}

/// Unfinished downloads are candidates. Completed, canceled, review and
/// scheduled rows are left alone: the last has never transferred anything.
fn is_candidate(download: &Download) -> bool {
    // BitTorrent rows have their own piece state and a per-download directory
    // instead of a partial file; the torrent engine resumes them itself.
    !moth_core::torrent::is_torrent_source(&download.url)
        && !matches!(
            download.status,
            DownloadStatus::Completed
                | DownloadStatus::Canceled
                | DownloadStatus::Review
                | DownloadStatus::Scheduled
        )
}

/// Reconciles one download. Errors here are caught per row by
/// [`run_recovery`], which pauses the row and continues.
async fn recover_one(
    db: &Database,
    download: &Download,
    config: &RecoveryOptions,
) -> Result<RecoveryAction, EngineError> {
    let downloads = DownloadRepository::new(db);
    let chunks_repo = ChunkRepository::new(db);
    let temp_path = Path::new(&download.temp_path);

    // 1. The partial file is the ground truth for "how much do we actually
    //    have". An empty path means "no file", matching the TypeScript open()
    //    failure rather than an OS-specific error.
    let disk = if download.temp_path.is_empty() {
        crate::writer::PartialFileInspection {
            size: 0,
            complete: false,
        }
    } else {
        inspect_partial_file(temp_path, download.file_size).await?
    };

    if disk.size == 0 {
        // Promote-before-record crash window: finalise moves .mothpart -> final
        // and only then commits status:'completed'. A crash in between leaves
        // the temp gone, the DB still downloading, and a complete final file
        // that the naive path would wipe to 0% (and the next resume delete).
        if let Some(action) = recover_promoted_file(db, download).await? {
            return Ok(action);
        }
        // Nothing on disk. Any "complete" chunks in the DB are a lie: wipe them.
        let existing = chunks_repo
            .list_by_download(&download.id)
            .map_err(|error| db_error("list chunks", error))?;
        if download.downloaded_bytes > 0 || !existing.is_empty() {
            chunks_repo
                .invalidate_all(&download.id)
                .map_err(|error| db_error("invalidate chunks", error))?;
            // TODO(activity): emit "Partial file was missing; progress reset"
            // once moth-db has an ActivityRepository (the TypeScript app writes
            // to the `activity` table).
        }
        downloads
            .update(
                &download.id,
                &DownloadPatch::new()
                    .status(DownloadStatus::Paused)
                    .downloaded_bytes(0),
            )
            .map_err(|error| db_error("pause download", error))?;
        return Ok(RecoveryAction {
            id: download.id.clone(),
            action: RecoveryActionKind::Reset,
            bytes_kept: 0,
            chunks_kept: 0,
            chunks_reset: 0,
            note: "Partial file missing; progress reset to zero".to_owned(),
        });
    }

    // 2. A never-probed download has no size, so no map can be validated yet.
    if download.file_size == 0 {
        downloads
            .update(
                &download.id,
                &DownloadPatch::new().status(DownloadStatus::Paused),
            )
            .map_err(|error| db_error("pause download", error))?;
        return Ok(RecoveryAction {
            id: download.id.clone(),
            action: RecoveryActionKind::Resumable,
            bytes_kept: 0,
            chunks_kept: 0,
            chunks_reset: 0,
            note: "Awaiting first probe; will plan chunks on resume".to_owned(),
        });
    }

    // 3. The file on disk is shorter than the database believes. The tail
    //    chunks cannot be trusted; the trust boundary is trimmed below.
    let size_mismatch = disk.size < download.file_size;
    if size_mismatch {
        tracing::warn!(
            id = %download.id,
            disk_size = disk.size,
            expected = download.file_size,
            "Partial file is shorter than expected; trimming trust boundary"
        );
    }

    // 4. Load and validate the chunk map.
    let mut chunks = chunks_repo
        .list_by_download(&download.id)
        .map_err(|error| db_error("list chunks", error))?;
    let mut replanned = false;

    if chunks.is_empty() {
        // The map never made it to disk (crash between insert and plan).
        chunks = plan_for(download, config)?;
        chunks_repo
            .replace_all(&download.id, &chunks)
            .map_err(|error| db_error("replace chunks", error))?;
        replanned = true;
    } else {
        let validation = validate_chunk_map(&chunks, download.file_size);
        if !validation.valid {
            tracing::warn!(
                id = %download.id,
                reason = validation.reason.as_deref().unwrap_or("unknown"),
                "Chunk map invalid; replanning while salvaging progress"
            );
            let salvaged = salvage_progress(&chunks);
            chunks = plan_for(download, config)?;
            for chunk in &mut chunks {
                // Only a range FULLY covered by completed chunks may keep its
                // completion; a new chunk is never marked complete with a hole.
                if salvaged
                    .iter()
                    .any(|(start, end)| *start <= chunk.start && *end >= chunk.end)
                {
                    chunk.status = ChunkStatus::Complete;
                    chunk.bytes_written = chunk.size;
                }
            }
            chunks_repo
                .replace_all(&download.id, &chunks)
                .map_err(|error| db_error("replace chunks", error))?;
            replanned = true;
        }
    }

    // 5. Drop completed chunks that extend past the real end of the file.
    //    `disk.size > 0` and `file_size > 0` here, so the subtraction is safe.
    let last_usable_byte = disk.size.min(download.file_size) - 1;
    let mut chunks_reset = 0_usize;
    let mut dirty = false;
    for chunk in &mut chunks {
        if chunk.end > last_usable_byte && chunk.status == ChunkStatus::Complete {
            chunk.status = ChunkStatus::Pending;
            chunk.bytes_written = 0;
            chunk.checksum = None;
            chunks_reset += 1;
            dirty = true;
        }
    }

    // 6. Re-digest completed chunks against the bytes actually on disk.
    let mut verified_bytes = 0_u64;
    for index in select_chunks_to_verify(&chunks, config) {
        let (size, start, end, expected) = {
            let chunk = &chunks[index];
            (chunk.size, chunk.start, chunk.end, chunk.checksum.clone())
        };
        if verified_bytes.saturating_add(size) > config.max_verify_bytes {
            break;
        }
        verified_bytes = verified_bytes.saturating_add(size);

        match expected {
            None => {
                // No digest recorded (crash between fsync and digest): accept
                // the chunk but record one so the next recovery can check it.
                match hash_range(temp_path, start, end, ChecksumAlgorithm::Sha256).await {
                    Ok(digest) => {
                        chunks[index].checksum = Some(digest);
                        dirty = true;
                    }
                    Err(error) => {
                        tracing::warn!(
                            id = %download.id,
                            chunk = chunks[index].index,
                            error = %error,
                            "Could not digest chunk during recovery"
                        );
                    }
                }
            }
            Some(expected) => {
                let outcome = hash_range(temp_path, start, end, ChecksumAlgorithm::Sha256).await;
                let corrupt = match &outcome {
                    Ok(actual) => !digest_matches(actual, &expected),
                    Err(_) => true,
                };
                if corrupt {
                    match &outcome {
                        Ok(_) => tracing::warn!(
                            id = %download.id,
                            chunk = chunks[index].index,
                            "Corrupted chunk detected; scheduling re-download"
                        ),
                        Err(error) => tracing::warn!(
                            id = %download.id,
                            chunk = chunks[index].index,
                            error = %error,
                            "Chunk verification failed; resetting chunk"
                        ),
                    }
                    let chunk = &mut chunks[index];
                    chunk.status = ChunkStatus::Pending;
                    chunk.bytes_written = 0;
                    chunk.checksum = None;
                    chunks_reset += 1;
                    dirty = true;
                    // TODO(activity): emit "Chunk N was corrupted on disk and
                    // will be downloaded again".
                }
            }
        }
    }

    // Persist in one shot. `ChunkRepository::insert` deliberately preserves
    // `checksum` (and retry bookkeeping) on conflict, so a reset or a freshly
    // recorded digest could not be written through it; `replace_all` is the
    // existing atomic primitive that can.
    if dirty {
        chunks_repo
            .replace_all(&download.id, &chunks)
            .map_err(|error| db_error("persist chunks", error))?;
    }

    // 7. Partially written chunks keep their checkpoint; the task rewinds a
    //    safety margin before resuming, so a torn tail can never leave a hole.
    let pending_with_progress = chunks
        .iter()
        .filter(|chunk| chunk.status != ChunkStatus::Complete && chunk.bytes_written > 0)
        .count();
    if pending_with_progress > 0 {
        tracing::debug!(
            id = %download.id,
            count = pending_with_progress,
            "Partially written chunks will resume with a rewind"
        );
    }

    // 8. Commit the reconciled state.
    let kept = completed_bytes(&chunks);
    let all_complete = !chunks.is_empty()
        && chunks
            .iter()
            .all(|chunk| chunk.status == ChunkStatus::Complete);
    downloads
        .update(
            &download.id,
            &DownloadPatch::new()
                .downloaded_bytes(kept)
                .status(if all_complete {
                    DownloadStatus::Completed
                } else {
                    DownloadStatus::Paused
                })
                .error(None, None),
        )
        .map_err(|error| db_error("commit recovery", error))?;

    let action = RecoveryAction {
        id: download.id.clone(),
        action: if all_complete {
            RecoveryActionKind::Resumable
        } else if replanned {
            RecoveryActionKind::Replanned
        } else if chunks_reset > 0 || size_mismatch {
            RecoveryActionKind::Repaired
        } else {
            RecoveryActionKind::Resumable
        },
        bytes_kept: kept,
        chunks_kept: chunks
            .iter()
            .filter(|chunk| chunk.status == ChunkStatus::Complete)
            .count(),
        chunks_reset,
        note: if all_complete {
            "All chunks present; ready to finalise".to_owned()
        } else if size_mismatch {
            format!(
                "Kept {kept} of {} bytes; {chunks_reset} chunk(s) reset",
                download.file_size
            )
        } else {
            format!("Kept {kept} of {} bytes", download.file_size)
        },
    };

    if chunks_reset > 0 {
        // TODO(activity): emit "Recovery: {action.chunks_kept} chunks verified,
        // {chunks_reset} reset for re-download".
    }
    Ok(action)
}

/// Promote-before-record crash window: the final file is already in place at
/// full size (the move succeeded) but the DB never recorded `completed` (the
/// crash landed before the commit). Claim the file instead of wiping progress
/// to zero and re-downloading - or letting the next resume delete it.
///
/// Trust order: user-supplied expected digest first, then the baseline digest
/// recorded before the move, then size alone as a documented best effort (no
/// digest was ever recorded, and only our own move writes to `finalPath`).
///
/// A file that cannot be read pauses without wiping, so a transient IO error
/// can never destroy evidence of a good download.
async fn recover_promoted_file(
    db: &Database,
    download: &Download,
) -> Result<Option<RecoveryAction>, EngineError> {
    let Some(final_path) = download.final_path.as_deref() else {
        return Ok(None);
    };
    if final_path.is_empty() || final_path == download.temp_path || download.file_size == 0 {
        return Ok(None);
    }
    let final_path = Path::new(final_path);

    // TypeScript `inspectPath` swallows every stat error as "does not exist".
    let metadata = match tokio::fs::metadata(final_path).await {
        Ok(metadata) => metadata,
        Err(_) => return Ok(None),
    };
    if metadata.is_dir() || metadata.len() != download.file_size {
        return Ok(None);
    }

    if let Some(spec) = &download.expected_checksum {
        match verify_file(final_path, spec).await {
            Ok(result) if result.ok => {}
            Ok(_) => return Ok(None),
            Err(_) => return pause_unreadable_final(db, download).await,
        }
    } else if let Some(expected) = &download.computed_checksum {
        match hash_range(
            final_path,
            0,
            download.file_size - 1,
            ChecksumAlgorithm::Sha256,
        )
        .await
        {
            Ok(actual) if digest_matches(&actual, expected) => {}
            Ok(_) => return Ok(None),
            Err(_) => return pause_unreadable_final(db, download).await,
        }
    }
    // Else: no digest of any kind - size is the only signal. Best effort, and
    // said so: only our own move writes to finalPath.

    let chunks_repo = ChunkRepository::new(db);
    let mut chunks = chunks_repo
        .list_by_download(&download.id)
        .map_err(|error| db_error("list chunks", error))?;
    if !chunks.is_empty() {
        for chunk in &mut chunks {
            chunk.status = ChunkStatus::Complete;
            chunk.bytes_written = chunk.size;
        }
        chunks_repo
            .replace_all(&download.id, &chunks)
            .map_err(|error| db_error("replace chunks", error))?;
    }

    DownloadRepository::new(db)
        .update(
            &download.id,
            &DownloadPatch::new()
                .status(DownloadStatus::Completed)
                .downloaded_bytes(download.file_size)
                .completed_at(Some(now_millis()))
                .error(None, None),
        )
        .map_err(|error| db_error("record promoted completion", error))?;

    // TODO(activity): emit "Crash interrupted recording completion, but the
    // finished file verified OK; marked completed without re-downloading".
    tracing::info!(id = %download.id, "Recovered promoted file without re-download");

    Ok(Some(RecoveryAction {
        id: download.id.clone(),
        action: RecoveryActionKind::Resumable,
        bytes_kept: download.file_size,
        chunks_kept: chunks.len(),
        chunks_reset: 0,
        note: "Final file verified after an interrupted completion; marked completed".to_owned(),
    }))
}

/// Pauses a download whose promoted final file exists but could not be read,
/// leaving both files untouched.
async fn pause_unreadable_final(
    db: &Database,
    download: &Download,
) -> Result<Option<RecoveryAction>, EngineError> {
    DownloadRepository::new(db)
        .update(
            &download.id,
            &DownloadPatch::new().status(DownloadStatus::Paused),
        )
        .map_err(|error| db_error("pause download", error))?;
    // TODO(activity): emit "Finished file found but could not be verified (read
    // error); kept as-is instead of resetting".
    Ok(Some(RecoveryAction {
        id: download.id.clone(),
        action: RecoveryActionKind::Resumable,
        bytes_kept: 0,
        chunks_kept: 0,
        chunks_reset: 0,
        note: "Final file present but unreadable; paused without resetting".to_owned(),
    }))
}

/// Builds the chunk map the task itself would use for this download.
fn plan_for(download: &Download, config: &RecoveryOptions) -> Result<Vec<Chunk>, EngineError> {
    plan_chunks(&PlanOptions {
        download_id: download.id.clone(),
        file_size: download.file_size,
        desired_chunk_size: config.desired_chunk_size,
        max_chunks: None,
        now: None,
    })
}

/// Byte ranges of every completed chunk in a (possibly corrupt) map.
fn salvage_progress(chunks: &[Chunk]) -> Vec<(u64, u64)> {
    let mut ranges: Vec<(u64, u64)> = chunks
        .iter()
        .filter(|chunk| chunk.status == ChunkStatus::Complete)
        .map(|chunk| (chunk.start, chunk.end))
        .collect();
    ranges.sort_unstable();
    ranges
}

/// Chooses which completed chunks to re-verify, as indexes into `chunks`.
///
/// Sampling always includes the highest-index chunk, the one most likely to be
/// a torn write from the crash.
fn select_chunks_to_verify(chunks: &[Chunk], config: &RecoveryOptions) -> Vec<usize> {
    if config.verify == VerifyMode::None {
        return Vec::new();
    }
    let complete: Vec<usize> = chunks
        .iter()
        .enumerate()
        .filter(|(_, chunk)| chunk.status == ChunkStatus::Complete)
        .map(|(index, _)| index)
        .collect();
    if complete.is_empty() {
        return Vec::new();
    }
    if config.verify == VerifyMode::All {
        return complete;
    }

    // A zero sample size in TypeScript divides to Infinity, which selects only
    // the first chunk before the last is appended; usize::MAX mirrors that.
    let step = if config.sample_size == 0 {
        usize::MAX
    } else {
        (complete.len() / config.sample_size).max(1)
    };
    let mut sampled: Vec<usize> = complete
        .iter()
        .copied()
        .enumerate()
        .filter(|(position, _)| position % step == 0)
        .map(|(_, index)| index)
        .collect();
    if let Some(last) = complete.last().copied() {
        if !sampled.contains(&last) {
            sampled.push(last);
        }
    }
    sampled
}

fn db_error(context: &str, error: DbError) -> EngineError {
    EngineError::new(ErrorCode::Internal, format!("{context}: {error}"))
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checksum::hash_bytes;
    use moth_core::{ChecksumSpec, DownloadCategory};
    use moth_db::schema::migrate;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    /// A unique temporary directory, removed on drop.
    ///
    /// Bound before the [`Database`] in a test (`let (_dir, db) = ...`) so the
    /// connection drops first: Windows refuses to delete an open database.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("moth-recovery-{tag}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.join(name)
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

    fn test_db(tag: &str) -> (TempDir, Database) {
        let dir = TempDir::new(tag);
        let db = Database::open(dir.db_path()).expect("open test database");
        migrate(&db).expect("migrate test database");
        (dir, db)
    }

    fn sample_download(id: &str, temp_path: &Path, file_size: u64) -> Download {
        Download {
            id: id.to_owned(),
            url: format!("https://example.test/{id}.bin"),
            final_url: None,
            filename: format!("{id}.bin"),
            temp_path: temp_path.to_string_lossy().into_owned(),
            final_path: None,
            file_size,
            accept_ranges: true,
            etag: None,
            last_modified: None,
            content_type: None,
            category: DownloadCategory::Other,
            status: DownloadStatus::Downloading,
            downloaded_bytes: 0,
            expected_checksum: None,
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
            connections: None,
            headers: BTreeMap::new(),
            media_format: None,
            video_quality: None,
            audio_format: None,
            subtitle_languages: Vec::new(),
            destination: None,
            created_at: 1,
            updated_at: 1,
            started_at: None,
            completed_at: None,
        }
    }

    fn chunk_for(download: &Download, index: u32, start: u64, end: u64) -> Chunk {
        Chunk {
            id: format!("{}-{index}", download.id),
            download_id: download.id.clone(),
            index,
            start,
            end,
            size: end - start + 1,
            status: ChunkStatus::Pending,
            bytes_written: 0,
            attempts: 0,
            last_error: None,
            checksum: None,
            updated_at: 0,
        }
    }

    fn complete(chunk: &mut Chunk, checksum: Option<String>) {
        chunk.status = ChunkStatus::Complete;
        chunk.bytes_written = chunk.size;
        chunk.checksum = checksum;
    }

    fn sha(data: &[u8]) -> String {
        hash_bytes(data, ChecksumAlgorithm::Sha256)
    }

    fn seed_download(db: &Database, download: &Download) {
        DownloadRepository::new(db)
            .insert(download)
            .expect("insert download");
    }

    fn seed_chunks(db: &Database, chunks: &[Chunk]) {
        let repo = ChunkRepository::new(db);
        for chunk in chunks {
            repo.insert(chunk).expect("insert chunk");
        }
    }

    fn load_download(db: &Database, id: &str) -> Download {
        DownloadRepository::new(db)
            .get(id)
            .expect("query download")
            .expect("download exists")
    }

    fn load_chunks(db: &Database, id: &str) -> Vec<Chunk> {
        ChunkRepository::new(db)
            .list_by_download(id)
            .expect("query chunks")
    }

    async fn run(db: &Database, options: RecoveryOptions) -> RecoveryReport {
        run_recovery(db, options).await.expect("recovery succeeds")
    }

    fn only_detail(report: &RecoveryReport) -> &RecoveryAction {
        assert_eq!(report.details.len(), 1, "expected exactly one detail");
        &report.details[0]
    }

    #[tokio::test]
    async fn missing_partial_file_resets_progress() {
        let (dir, db) = test_db("missing");
        let temp = dir.file("missing.bin.mothpart");
        let mut download = sample_download("dl-missing", &temp, 200);
        download.downloaded_bytes = 100;
        seed_download(&db, &download);

        let mut first = chunk_for(&download, 0, 0, 99);
        complete(&mut first, Some("aa".to_owned()));
        let second = chunk_for(&download, 1, 100, 199);
        seed_chunks(&db, &[first, second]);

        let report = run(
            &db,
            RecoveryOptions {
                verify: VerifyMode::None,
                ..RecoveryOptions::default()
            },
        )
        .await;

        assert_eq!(report.scanned, 1);
        assert_eq!(report.repaired, 1);
        assert_eq!(report.bytes_recovered, 0);
        assert_eq!(only_detail(&report).action, RecoveryActionKind::Reset);

        let loaded = load_download(&db, "dl-missing");
        assert_eq!(loaded.status, DownloadStatus::Paused);
        assert_eq!(loaded.downloaded_bytes, 0);
        for chunk in load_chunks(&db, "dl-missing") {
            assert_eq!(chunk.status, ChunkStatus::Pending);
            assert_eq!(chunk.bytes_written, 0);
            assert_eq!(chunk.checksum, None);
        }
    }

    #[tokio::test]
    async fn short_partial_file_trims_chunks_past_eof() {
        let (dir, db) = test_db("short");
        let temp = dir.file("short.bin.mothpart");
        let data: Vec<u8> = (0..150_u32).map(|value| value as u8).collect();
        std::fs::write(&temp, &data).expect("seed partial file");
        let download = sample_download("dl-short", &temp, 300);
        seed_download(&db, &download);

        let mut first = chunk_for(&download, 0, 0, 99);
        complete(&mut first, Some(sha(&data[0..100])));
        let mut second = chunk_for(&download, 1, 100, 199);
        complete(&mut second, Some("bb".to_owned()));
        let mut third = chunk_for(&download, 2, 200, 299);
        complete(&mut third, Some("cc".to_owned()));
        seed_chunks(&db, &[first, second, third]);

        let report = run(&db, RecoveryOptions::default()).await;

        assert_eq!(only_detail(&report).action, RecoveryActionKind::Repaired);
        assert_eq!(only_detail(&report).chunks_reset, 2);

        let chunks = load_chunks(&db, "dl-short");
        assert_eq!(chunks[0].status, ChunkStatus::Complete);
        assert_eq!(
            chunks[0].checksum.as_deref(),
            Some(sha(&data[0..100]).as_str())
        );
        assert_eq!(chunks[1].status, ChunkStatus::Pending);
        assert_eq!(chunks[1].bytes_written, 0);
        assert_eq!(chunks[2].status, ChunkStatus::Pending);
        assert_eq!(chunks[2].bytes_written, 0);

        let loaded = load_download(&db, "dl-short");
        assert_eq!(loaded.status, DownloadStatus::Paused);
        assert_eq!(loaded.downloaded_bytes, 100);
    }

    #[tokio::test]
    async fn corrupted_completed_chunk_is_reset_and_good_one_kept() {
        let (dir, db) = test_db("corrupt");
        let temp = dir.file("corrupt.bin.mothpart");
        let data: Vec<u8> = (0..200_u32).map(|value| (value % 251) as u8).collect();
        std::fs::write(&temp, &data).expect("seed partial file");
        let download = sample_download("dl-corrupt", &temp, 200);
        seed_download(&db, &download);

        let mut good = chunk_for(&download, 0, 0, 99);
        complete(&mut good, Some(sha(&data[0..100])));
        let mut bad = chunk_for(&download, 1, 100, 199);
        complete(&mut bad, Some(sha(b"not the bytes on disk")));
        seed_chunks(&db, &[good, bad]);

        let report = run(&db, RecoveryOptions::default()).await;

        assert_eq!(only_detail(&report).action, RecoveryActionKind::Repaired);
        assert_eq!(only_detail(&report).chunks_reset, 1);

        let chunks = load_chunks(&db, "dl-corrupt");
        assert_eq!(chunks[0].status, ChunkStatus::Complete);
        assert_eq!(chunks[1].status, ChunkStatus::Pending);
        assert_eq!(chunks[1].bytes_written, 0);
        assert_eq!(
            chunks[1].checksum, None,
            "a reset chunk must not keep a stale digest"
        );

        let loaded = load_download(&db, "dl-corrupt");
        assert_eq!(loaded.status, DownloadStatus::Paused);
        assert_eq!(loaded.downloaded_bytes, 100);
    }

    #[tokio::test]
    async fn promoted_final_file_with_expected_checksum_is_marked_completed() {
        let (dir, db) = test_db("promoted-expected");
        let temp = dir.file("promoted.bin.mothpart");
        let final_path = dir.file("promoted.bin");
        let data: Vec<u8> = (0..120_u32).map(|value| value as u8).collect();
        std::fs::write(&final_path, &data).expect("seed final file");

        let mut download = sample_download("dl-promoted", &temp, 120);
        download.final_path = Some(final_path.to_string_lossy().into_owned());
        download.expected_checksum = Some(ChecksumSpec {
            algorithm: ChecksumAlgorithm::Sha256,
            value: sha(&data),
        });
        seed_download(&db, &download);

        let mut first = chunk_for(&download, 0, 0, 59);
        complete(&mut first, None);
        let second = chunk_for(&download, 1, 60, 119);
        seed_chunks(&db, &[first, second]);

        let report = run(
            &db,
            RecoveryOptions {
                verify: VerifyMode::None,
                ..RecoveryOptions::default()
            },
        )
        .await;

        let detail = only_detail(&report);
        assert_eq!(detail.action, RecoveryActionKind::Resumable);
        assert_eq!(detail.bytes_kept, 120);

        let loaded = load_download(&db, "dl-promoted");
        assert_eq!(loaded.status, DownloadStatus::Completed);
        assert_eq!(loaded.downloaded_bytes, 120);
        assert!(loaded.completed_at.is_some());
        for chunk in load_chunks(&db, "dl-promoted") {
            assert_eq!(chunk.status, ChunkStatus::Complete);
            assert_eq!(chunk.bytes_written, chunk.size);
        }
    }

    #[tokio::test]
    async fn promoted_final_file_with_only_a_baseline_digest_is_marked_completed() {
        let (dir, db) = test_db("promoted-baseline");
        let temp = dir.file("baseline.bin.mothpart");
        let final_path = dir.file("baseline.bin");
        let data: Vec<u8> = (0..80_u32).map(|value| (value * 3) as u8).collect();
        std::fs::write(&final_path, &data).expect("seed final file");

        let mut download = sample_download("dl-baseline", &temp, 80);
        download.final_path = Some(final_path.to_string_lossy().into_owned());
        download.computed_checksum = Some(sha(&data));
        seed_download(&db, &download);

        let report = run(
            &db,
            RecoveryOptions {
                verify: VerifyMode::None,
                ..RecoveryOptions::default()
            },
        )
        .await;

        assert_eq!(only_detail(&report).action, RecoveryActionKind::Resumable);
        let loaded = load_download(&db, "dl-baseline");
        assert_eq!(loaded.status, DownloadStatus::Completed);
        assert_eq!(loaded.downloaded_bytes, 80);
    }

    #[tokio::test]
    async fn verify_budget_cap_stops_rehashing() {
        let (dir, db) = test_db("budget");
        let temp = dir.file("budget.bin.mothpart");
        std::fs::write(&temp, vec![7_u8; 200]).expect("seed partial file");
        let download = sample_download("dl-budget", &temp, 200);
        seed_download(&db, &download);

        let mut first = chunk_for(&download, 0, 0, 99);
        complete(&mut first, Some("wrong-0".to_owned()));
        let mut second = chunk_for(&download, 1, 100, 199);
        complete(&mut second, Some("wrong-1".to_owned()));
        seed_chunks(&db, &[first, second]);

        let report = run(
            &db,
            RecoveryOptions {
                max_verify_bytes: 100,
                ..RecoveryOptions::default()
            },
        )
        .await;

        assert_eq!(only_detail(&report).chunks_reset, 1);
        let chunks = load_chunks(&db, "dl-budget");
        assert_eq!(chunks[0].status, ChunkStatus::Pending);
        // The second chunk exceeded the budget, so it was never hashed.
        assert_eq!(chunks[1].status, ChunkStatus::Complete);
        assert_eq!(chunks[1].checksum.as_deref(), Some("wrong-1"));
        assert_eq!(load_download(&db, "dl-budget").downloaded_bytes, 100);
    }

    #[tokio::test]
    async fn invalid_chunk_map_is_replanned_while_salvaging_fully_covered_progress() {
        let (dir, db) = test_db("replan");
        let temp = dir.file("replan.bin.mothpart");
        std::fs::write(&temp, vec![3_u8; 400]).expect("seed partial file");
        let download = sample_download("dl-replan", &temp, 400);
        seed_download(&db, &download);

        // A gap between 149 and 160 makes the map invalid.
        let mut first = chunk_for(&download, 0, 0, 149);
        complete(&mut first, None);
        let second = chunk_for(&download, 1, 160, 399);
        seed_chunks(&db, &[first, second]);

        let report = run(
            &db,
            RecoveryOptions {
                verify: VerifyMode::None,
                desired_chunk_size: Some(100),
                ..RecoveryOptions::default()
            },
        )
        .await;

        assert_eq!(only_detail(&report).action, RecoveryActionKind::Replanned);
        let chunks = load_chunks(&db, "dl-replan");
        assert!(validate_chunk_map(&chunks, 400).valid);
        assert_eq!(chunks.len(), 4);
        // 0-99 is fully inside the salvaged 0-149 range.
        assert_eq!(chunks[0].status, ChunkStatus::Complete);
        assert_eq!(chunks[0].bytes_written, 100);
        // 100-199 is only partly covered: it must not be marked complete.
        assert_eq!(chunks[1].status, ChunkStatus::Pending);
        assert_eq!(chunks[1].bytes_written, 0);
        assert_eq!(load_download(&db, "dl-replan").downloaded_bytes, 100);
    }

    #[tokio::test]
    async fn second_run_is_idempotent_and_records_missing_digests() {
        let (dir, db) = test_db("idempotent");
        let temp = dir.file("idem.bin.mothpart");
        let data: Vec<u8> = (0..300_u32).map(|value| (value % 253) as u8).collect();
        std::fs::write(&temp, &data).expect("seed partial file");
        let download = sample_download("dl-idem", &temp, 300);
        seed_download(&db, &download);

        let mut first = chunk_for(&download, 0, 0, 99);
        complete(&mut first, Some(sha(&data[0..100])));
        let mut second = chunk_for(&download, 1, 100, 199);
        complete(&mut second, None); // digest was never recorded
        let mut third = chunk_for(&download, 2, 200, 299);
        third.status = ChunkStatus::Active;
        third.bytes_written = 40; // checkpoint that must survive
        seed_chunks(&db, &[first, second, third]);

        let first_report = run(&db, RecoveryOptions::default()).await;
        assert_eq!(
            only_detail(&first_report).action,
            RecoveryActionKind::Resumable
        );

        let after_first = load_chunks(&db, "dl-idem");
        assert_eq!(
            after_first[1].checksum.as_deref(),
            Some(sha(&data[100..200]).as_str()),
            "a missing digest is recorded so the next pass can check it"
        );
        assert_eq!(after_first[2].status, ChunkStatus::Active);
        assert_eq!(after_first[2].bytes_written, 40);

        let download_after_first = load_download(&db, "dl-idem");
        assert_eq!(download_after_first.status, DownloadStatus::Paused);
        assert_eq!(download_after_first.downloaded_bytes, 200);

        let second_report = run(&db, RecoveryOptions::default()).await;
        assert_eq!(
            only_detail(&second_report).action,
            RecoveryActionKind::Resumable
        );
        let after_second = load_chunks(&db, "dl-idem");
        for (before, after) in after_first.iter().zip(&after_second) {
            assert_eq!(
                (before.status, before.bytes_written, before.checksum.clone()),
                (after.status, after.bytes_written, after.checksum.clone())
            );
        }
        let download_after_second = load_download(&db, "dl-idem");
        assert_eq!(
            download_after_second.downloaded_bytes,
            download_after_first.downloaded_bytes
        );
        assert_eq!(download_after_second.status, DownloadStatus::Paused);
    }

    #[tokio::test]
    async fn verify_against_disk_checks_only_the_requested_download() {
        let (dir, db) = test_db("verify-one");
        let temp = dir.file("one.bin.mothpart");
        std::fs::write(&temp, vec![1_u8; 100]).expect("seed partial file");
        let download = sample_download("dl-one", &temp, 100);
        seed_download(&db, &download);
        let mut first = chunk_for(&download, 0, 0, 99);
        complete(&mut first, Some(sha(&[1_u8; 100])));
        seed_chunks(&db, &[first]);

        let empty = verify_against_disk(&db, "does-not-exist", RecoveryOptions::default())
            .await
            .expect("missing id is not an error");
        assert_eq!(empty.scanned, 0);
        assert!(empty.details.is_empty());

        let report = verify_against_disk(&db, "dl-one", RecoveryOptions::default())
            .await
            .expect("verify succeeds");
        assert_eq!(report.scanned, 1);
        assert_eq!(report.repaired, 1);
        assert_eq!(report.bytes_recovered, 100);
        assert_eq!(report.details[0].action, RecoveryActionKind::Resumable);
    }
}
