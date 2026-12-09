//! Chunk (piece) planning.
//!
//! Splitting a file into fixed-size logical ranges is what makes Moth
//! resumable: progress is a bitmap of completed ranges, not a byte counter, so
//! a resume after a crash re-requests exactly the missing ranges regardless of
//! how out-of-order they were written.
//!
//! Everything here is pure and deterministic apart from the clock and the
//! chunk-id generator, which keeps the on-disk map stable across restarts.

use crate::error::EngineError;
use crate::types::{Chunk, ChunkStatus, DownloadId, ErrorCode};
use std::time::{SystemTime, UNIX_EPOCH};

/// Below this a file is treated as "tiny" and fetched with a single connection.
pub const MIN_CHUNK_SIZE: u64 = 64 * 1024;
/// Default size of one chunk (piece).
pub const DEFAULT_CHUNK_SIZE: u64 = 2 * 1024 * 1024;
/// Hard cap on a single chunk.
pub const MAX_CHUNK_SIZE: u64 = 64 * 1024 * 1024;
/// Hard cap on parallel connections.
pub const MAX_CONNECTIONS: u32 = 32;

/// Inputs to [`plan_chunks`].
#[derive(Debug, Clone)]
pub struct PlanOptions {
    pub download_id: DownloadId,
    /// Total file size in bytes. Must be greater than zero.
    pub file_size: u64,
    /// Requested chunk size; clamped to `[1, MAX_CHUNK_SIZE]`.
    pub desired_chunk_size: Option<u64>,
    /// Upper bound on the number of chunks; the chunk size is grown to fit.
    pub max_chunks: Option<u64>,
    /// Timestamp stored on each chunk. Defaults to the current clock.
    pub now: Option<i64>,
}

impl PlanOptions {
    /// Minimal options for `file_size` bytes of `download_id`.
    pub fn new(download_id: impl Into<DownloadId>, file_size: u64) -> Self {
        Self {
            download_id: download_id.into(),
            file_size,
            desired_chunk_size: None,
            max_chunks: None,
            now: None,
        }
    }
}

/// Chooses a chunk size.
///
/// A file smaller than one chunk is not worth splitting, so it collapses to a
/// single chunk. The requested size is otherwise honoured verbatim (bounded by
/// [`MAX_CHUNK_SIZE`]): the [`MIN_CHUNK_SIZE`] floor belongs at the settings
/// boundary, and re-applying it here would silently discard a deliberately
/// small request and collapse mid-size files to one chunk.
pub fn choose_chunk_size(file_size: u64, desired: Option<u64>) -> u64 {
    let requested = desired.unwrap_or(DEFAULT_CHUNK_SIZE);
    let size = requested.clamp(1, MAX_CHUNK_SIZE);
    if file_size <= size {
        file_size.max(1)
    } else {
        size
    }
}

/// Builds the full chunk map for a file of `file_size` bytes.
///
/// Offsets are inclusive on both ends, matching HTTP `Range: bytes=a-b`.
pub fn plan_chunks(options: &PlanOptions) -> Result<Vec<Chunk>, EngineError> {
    let file_size = options.file_size;
    if file_size == 0 {
        return Err(EngineError::new(
            ErrorCode::Internal,
            format!("Cannot plan chunks for file size {file_size}"),
        ));
    }
    let now = options.now.unwrap_or_else(now_millis);

    let mut chunk_size = choose_chunk_size(file_size, options.desired_chunk_size);

    // Never create more chunks than the ceiling allows; grow the piece instead.
    if let Some(max_chunks) = options.max_chunks.filter(|max| *max > 0) {
        let required = file_size.div_ceil(chunk_size);
        if required > max_chunks {
            chunk_size = file_size.div_ceil(max_chunks);
        }
    }

    let total = file_size.div_ceil(chunk_size);
    // `Chunk::index` is a u32, so the map may not have more entries than the
    // index type can address.
    if total > u64::from(u32::MAX) + 1 {
        return Err(EngineError::new(
            ErrorCode::Internal,
            format!("chunk count {total} exceeds the chunk index capacity"),
        ));
    }
    let capacity = usize::try_from(total).map_err(|_| {
        EngineError::new(
            ErrorCode::Internal,
            format!("chunk count {total} does not fit in memory on this platform"),
        )
    })?;

    let mut chunks = Vec::with_capacity(capacity);
    for index in 0..total {
        let start = index * chunk_size;
        // The final chunk absorbs the remainder so the ranges are contiguous
        // and the last byte of the file is always covered.
        let end = (file_size - 1).min(start.saturating_add(chunk_size - 1));
        chunks.push(Chunk {
            id: new_chunk_id(),
            download_id: options.download_id.clone(),
            index: index as u32,
            start,
            end,
            size: end - start + 1,
            status: ChunkStatus::Pending,
            bytes_written: 0,
            attempts: 0,
            last_error: None,
            checksum: None,
            updated_at: now,
        });
    }
    Ok(chunks)
}

/// Total bytes covered by a chunk map. Used to validate a recovered map.
pub fn total_size(chunks: &[Chunk]) -> u64 {
    chunks
        .iter()
        .fold(0u64, |total, chunk| total.saturating_add(chunk.size))
}

/// Number of chunks marked complete.
pub fn count_complete(chunks: &[Chunk]) -> usize {
    chunks
        .iter()
        .filter(|chunk| chunk.status == ChunkStatus::Complete)
        .count()
}

/// Sum of the sizes of complete chunks.
pub fn completed_bytes(chunks: &[Chunk]) -> u64 {
    chunks
        .iter()
        .filter(|chunk| chunk.status == ChunkStatus::Complete)
        .fold(0u64, |total, chunk| total.saturating_add(chunk.size))
}

/// Outcome of [`validate_chunk_map`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkMapValidation {
    pub valid: bool,
    /// Why the map is unusable.
    pub reason: Option<String>,
    /// Index of the offending chunk.
    pub index: Option<u32>,
}

impl ChunkMapValidation {
    fn valid() -> Self {
        Self {
            valid: true,
            reason: None,
            index: None,
        }
    }

    fn invalid(reason: impl Into<String>, index: Option<u32>) -> Self {
        Self {
            valid: false,
            reason: Some(reason.into()),
            index,
        }
    }
}

/// Verifies a chunk map recovered from the database describes exactly
/// `[0, file_size)` with no gaps, no overlaps and consistent sizes.
///
/// This is the gate that stops a corrupted database from producing a file with
/// a hole in the middle: an invalid map is discarded and rebuilt from scratch.
pub fn validate_chunk_map(chunks: &[Chunk], file_size: u64) -> ChunkMapValidation {
    if chunks.is_empty() {
        return ChunkMapValidation::invalid("chunk map is empty", None);
    }
    if file_size == 0 {
        return ChunkMapValidation::invalid("file size is unknown", None);
    }

    let mut sorted: Vec<&Chunk> = chunks.iter().collect();
    sorted.sort_by_key(|chunk| chunk.index);

    for (position, chunk) in sorted.iter().enumerate() {
        let position_index = u32::try_from(position).ok();
        if position_index != Some(chunk.index) {
            return ChunkMapValidation::invalid(
                format!(
                    "chunk index {} out of sequence at position {}",
                    chunk.index, position
                ),
                position_index,
            );
        }
        if chunk.end < chunk.start {
            return ChunkMapValidation::invalid(
                format!("chunk {position} has an invalid range"),
                position_index,
            );
        }
        let span = chunk
            .end
            .checked_sub(chunk.start)
            .and_then(|span| span.checked_add(1));
        if span != Some(chunk.size) {
            return ChunkMapValidation::invalid(
                format!("chunk {position} size does not match its range"),
                position_index,
            );
        }
        if chunk.end >= file_size {
            return ChunkMapValidation::invalid(
                format!("chunk {position} extends past the end of the file"),
                position_index,
            );
        }
    }

    let (Some(first), Some(last)) = (sorted.first(), sorted.last()) else {
        return ChunkMapValidation::invalid("chunk map is empty", None);
    };
    if first.start != 0 {
        return ChunkMapValidation::invalid("chunk map does not start at byte 0", Some(0));
    }
    if last.end != file_size - 1 {
        return ChunkMapValidation::invalid(
            "chunk map does not reach the end of the file",
            u32::try_from(sorted.len() - 1).ok(),
        );
    }

    // Contiguity: every chunk must begin exactly where the previous one ended.
    for position in 1..sorted.len() {
        let previous = sorted[position - 1];
        let current = sorted[position];
        if current.start != previous.end.saturating_add(1) {
            return ChunkMapValidation::invalid(
                format!("gap or overlap between chunk {} and {}", position - 1, position),
                u32::try_from(position).ok(),
            );
        }
    }

    ChunkMapValidation::valid()
}

/// Rebuilds a chunk map that fits the current `file_size` while preserving
/// progress.
///
/// Used when the remote file grew or shrank between sessions: any chunk whose
/// bytes are still valid in the new layout keeps its completion.
pub fn revalidate_chunks(
    existing: &[Chunk],
    download_id: impl Into<DownloadId>,
    file_size: u64,
    desired_chunk_size: Option<u64>,
    now: Option<i64>,
) -> Result<Vec<Chunk>, EngineError> {
    if validate_chunk_map(existing, file_size).valid {
        return Ok(existing.to_vec());
    }

    // The old layout is unusable. Build a fresh one, then salvage progress by
    // byte range: a new chunk is complete if the old map had every byte it needs.
    let mut fresh = plan_chunks(&PlanOptions {
        download_id: download_id.into(),
        file_size,
        desired_chunk_size,
        max_chunks: None,
        now,
    })?;
    if existing.is_empty() {
        return Ok(fresh);
    }

    let mut completed_ranges: Vec<(u64, u64)> = existing
        .iter()
        .filter(|chunk| chunk.status == ChunkStatus::Complete)
        .map(|chunk| (chunk.start, chunk.end))
        .collect();
    completed_ranges.sort_unstable();

    for chunk in &mut fresh {
        let mut covered = false;
        for &(range_start, range_end) in &completed_ranges {
            if range_start <= chunk.start && range_end >= chunk.end {
                covered = true;
                break;
            }
            if range_start > chunk.end {
                break;
            }
        }
        if covered {
            chunk.status = ChunkStatus::Complete;
            chunk.bytes_written = chunk.size;
        } else {
            chunk.status = ChunkStatus::Pending;
            chunk.bytes_written = 0;
        }
    }
    Ok(fresh)
}

/// Packs the chunk statuses into a compact bitmap for the UI heat map.
pub fn to_bitmap(chunks: &[Chunk]) -> Vec<u8> {
    chunks
        .iter()
        .map(|chunk| u8::from(chunk.status == ChunkStatus::Complete))
        .collect()
}

/// Builds the `Range` header value for an inclusive byte range.
pub fn range_header_for(start: u64, end: u64) -> String {
    format!("bytes={start}-{end}")
}

/// A parsed `Content-Range` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    pub start: u64,
    pub end: u64,
    /// `None` when the server sent `*` instead of a total.
    pub total: Option<u64>,
}

/// Parses a `Content-Range: bytes 0-1023/2048` response header.
pub fn parse_content_range(header: Option<&str>) -> Option<ContentRange> {
    let trimmed = header?.trim();
    let unit_end = trimmed.find(char::is_whitespace)?;
    if !trimmed[..unit_end].eq_ignore_ascii_case("bytes") {
        return None;
    }
    let rest = trimmed[unit_end..].trim_start();
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let total = if total == "*" {
        None
    } else {
        Some(parse_digits(total)?)
    };
    Some(ContentRange {
        start: parse_digits(start)?,
        end: parse_digits(end)?,
        total,
    })
}

fn parse_digits(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Inputs to [`choose_connections`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionOptions {
    pub file_size: u64,
    pub desired: u32,
    pub chunk_size: u64,
    /// Hard ceiling; defaults to [`MAX_CONNECTIONS`].
    pub max: Option<u32>,
}

/// Chooses how many connections to use for a given file.
///
/// Small files use fewer connections: 16 ranges on a 40 KB file is pure
/// overhead, and most servers cap or penalise excessive parallelism. The
/// heuristic only restricts genuinely small files; for anything substantial
/// the user's configured value is honoured, bounded by the number of available
/// chunks and the hard maximum.
pub fn choose_connections(options: ConnectionOptions) -> u32 {
    let ConnectionOptions {
        file_size,
        desired,
        chunk_size,
        max,
    } = options;
    let max = max.unwrap_or(MAX_CONNECTIONS);
    if file_size == 0 {
        return 1;
    }

    let available = file_size.div_ceil(chunk_size.max(1)).max(1);

    let mut allowed = desired;
    if file_size < 4 * MIN_CHUNK_SIZE {
        // A sub-256 KiB file is not worth splitting.
        allowed = 1;
    } else if file_size < 32 * MIN_CHUNK_SIZE {
        // Under ~2 MiB, extra connections cost more than they save.
        allowed = allowed.min(2);
    }

    let available = u32::try_from(available.min(u64::from(u32::MAX))).unwrap_or(u32::MAX);
    allowed.min(available).min(max).max(1)
}

/// Current wall-clock time in milliseconds since the Unix epoch.
fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// Generates a compact, URL-safe, roughly sortable identifier.
///
/// The TypeScript original uses `crypto.randomUUID()`; `moth-core` has no UUID
/// dependency, so this combines the wall clock, the process id and a
/// process-local counter instead. Collisions across processes are practically
/// impossible and ids sort by creation time.
fn new_chunk_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("{:x}{nanos:016x}{count:08x}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(download_id: &str, file_size: u64, desired: Option<u64>) -> Vec<Chunk> {
        plan_chunks(&PlanOptions {
            desired_chunk_size: desired,
            now: Some(0),
            ..PlanOptions::new(download_id, file_size)
        })
        .expect("planning a positive file size succeeds")
    }

    #[test]
    fn choose_chunk_size_never_exceeds_the_request_for_large_files() {
        assert_eq!(
            choose_chunk_size(100 * 1024 * 1024, Some(2 * 1024 * 1024)),
            2 * 1024 * 1024
        );
    }

    #[test]
    fn choose_chunk_size_collapses_a_small_file_to_one_chunk() {
        let size = 1000;
        assert_eq!(choose_chunk_size(size, Some(2 * 1024 * 1024)), size);
    }

    #[test]
    fn choose_chunk_size_honours_a_deliberately_small_request() {
        // The planner does not impose a floor; the settings schema is what
        // rejects a sub-64 KiB user setting, so clamping here would only hide
        // the request.
        assert_eq!(choose_chunk_size(10 * 1024 * 1024, Some(1)), 1);
    }

    #[test]
    fn choose_chunk_size_clamps_a_request_above_the_maximum() {
        let huge = 1024 * 1024 * 1024; // 1 GiB request
        assert_eq!(
            choose_chunk_size(200 * 1024 * 1024, Some(huge)),
            MAX_CHUNK_SIZE
        );
    }

    #[test]
    fn choose_chunk_size_never_returns_non_positive_for_a_positive_file() {
        for size in [1, 999, MIN_CHUNK_SIZE, 5 * 1024 * 1024] {
            let chosen = choose_chunk_size(size, None);
            assert!(chosen > 0);
            assert!(chosen <= size);
        }
    }

    #[test]
    fn choose_chunk_size_of_an_empty_file_is_one() {
        // Mirrors the TypeScript `Math.max(1, fileSize)` guard.
        assert_eq!(choose_chunk_size(0, None), 1);
    }

    #[test]
    fn plan_chunks_produces_a_contiguous_complete_non_overlapping_map() {
        let size = 10 * 1024 + 500;
        let chunk_size = 2 * 1024;
        let chunks = plan("d1", size, Some(chunk_size));

        assert_eq!(chunks.len() as u64, size.div_ceil(chunk_size));
        assert_eq!(total_size(&chunks), size);
        assert_eq!(chunks[0].start, 0);
        assert_eq!(chunks[chunks.len() - 1].end, size - 1);

        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.index, i as u32);
            assert_eq!(chunk.size, chunk.end - chunk.start + 1);
            assert_eq!(chunk.status, ChunkStatus::Pending);
            assert_eq!(chunk.bytes_written, 0);
            assert_eq!(chunk.updated_at, 0);
            if i > 0 {
                assert_eq!(chunk.start, chunks[i - 1].end + 1);
            }
        }
        assert!(validate_chunk_map(&chunks, size).valid);
    }

    #[test]
    fn plan_chunks_assigns_unique_ids() {
        let chunks = plan("d", 8 * 1024, Some(1024));
        let mut ids: Vec<&str> = chunks.iter().map(|chunk| chunk.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), chunks.len());
    }

    #[test]
    fn plan_chunks_makes_the_last_chunk_absorb_the_remainder() {
        // 2 full 4 KiB chunks plus a 96-byte tail.
        let size = 2 * 4 * 1024 + 96;
        let chunks = plan("d", size, Some(4 * 1024));
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[2].size, 96);
        assert_eq!(chunks[2].end, size - 1);
    }

    #[test]
    fn plan_chunks_creates_exactly_one_chunk_for_a_single_chunk_file() {
        let chunks = plan("d", 500, Some(64 * 1024));
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].start, 0);
        assert_eq!(chunks[0].end, 499);
        assert_eq!(chunks[0].size, 500);
    }

    #[test]
    fn plan_chunks_collapses_a_file_below_the_minimum_chunk_size() {
        // Deliberate: sub-chunk files are not worth splitting.
        let chunks = plan("d", 4 * 1024, Some(64 * 1024));
        assert_eq!(chunks.len(), 1);
        assert_eq!(total_size(&chunks), 4 * 1024);
    }

    #[test]
    fn plan_chunks_handles_a_one_byte_file() {
        let chunks = plan("d", 1, None);
        assert_eq!(chunks.len(), 1);
        assert_eq!((chunks[0].start, chunks[0].end, chunks[0].size), (0, 0, 1));
    }

    #[test]
    fn plan_chunks_grows_the_chunk_size_to_respect_max_chunks() {
        let size = 10 * 1024 * 1024;
        let chunks = plan_chunks(&PlanOptions {
            desired_chunk_size: Some(64 * 1024),
            max_chunks: Some(10),
            now: Some(0),
            ..PlanOptions::new("d", size)
        })
        .expect("planning succeeds");
        assert!(chunks.len() <= 10);
        assert_eq!(total_size(&chunks), size);
        assert!(validate_chunk_map(&chunks, size).valid);
    }

    #[test]
    fn plan_chunks_ignores_a_zero_max_chunks() {
        let size = 4 * 1024;
        let chunks = plan_chunks(&PlanOptions {
            desired_chunk_size: Some(1024),
            max_chunks: Some(0),
            now: Some(0),
            ..PlanOptions::new("d", size)
        })
        .expect("planning succeeds");
        assert_eq!(chunks.len(), 4);
    }

    #[test]
    fn plan_chunks_rejects_a_zero_file_size() {
        // Negative and NaN sizes are not representable in `u64`; the TypeScript
        // guard rejects them together with zero.
        let error = plan_chunks(&PlanOptions::new("d", 0)).expect_err("zero is rejected");
        assert_eq!(error.code, ErrorCode::Internal);
        assert!(error.message.contains("Cannot plan chunks"));
    }

    fn good_map() -> Vec<Chunk> {
        plan("d", 10 * 1024, Some(2 * 1024))
    }

    #[test]
    fn validate_chunk_map_accepts_a_well_formed_map() {
        let validation = validate_chunk_map(&good_map(), 10 * 1024);
        assert_eq!(
            validation,
            ChunkMapValidation {
                valid: true,
                reason: None,
                index: None
            }
        );
    }

    #[test]
    fn validate_chunk_map_rejects_an_empty_map() {
        let validation = validate_chunk_map(&[], 10 * 1024);
        assert!(!validation.valid);
        assert_eq!(validation.reason.as_deref(), Some("chunk map is empty"));
    }

    #[test]
    fn validate_chunk_map_rejects_a_map_that_does_not_start_at_zero() {
        let mut broken = good_map();
        // Shift the first chunk's whole range so its internal size stays
        // consistent and the start check is what trips.
        broken[0].start += 2;
        broken[0].end += 2;
        let validation = validate_chunk_map(&broken, 10 * 1024);
        assert!(!validation.valid);
        assert!(validation
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("does not start at byte 0")));
    }

    #[test]
    fn validate_chunk_map_rejects_a_map_that_does_not_reach_the_end() {
        let good = good_map();
        let broken = &good[..good.len() - 1];
        let validation = validate_chunk_map(broken, 10 * 1024);
        assert!(!validation.valid);
        assert!(validation
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("does not reach the end")));
    }

    #[test]
    fn validate_chunk_map_rejects_a_gap_between_chunks() {
        let mut broken = good_map();
        broken[2].start += 10;
        broken[2].end += 10;
        let validation = validate_chunk_map(&broken, 10 * 1024);
        assert!(!validation.valid);
        assert!(validation
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("gap or overlap")));
        assert_eq!(validation.index, Some(2));
    }

    #[test]
    fn validate_chunk_map_rejects_a_chunk_extending_past_the_end() {
        let size = 10 * 1024;
        let mut broken = good_map();
        let last = broken.len() - 1;
        broken[last].end = size;
        broken[last].size = broken[last].end - broken[last].start + 1;
        let validation = validate_chunk_map(&broken, size);
        assert!(!validation.valid);
        assert!(validation
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("extends past the end")));
    }

    #[test]
    fn validate_chunk_map_rejects_a_size_that_disagrees_with_the_range() {
        let mut broken = good_map();
        for chunk in &mut broken {
            chunk.size += 1;
        }
        let validation = validate_chunk_map(&broken, 10 * 1024);
        assert!(!validation.valid);
        assert!(validation
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("size does not match")));
    }

    #[test]
    fn validate_chunk_map_rejects_an_inverted_range() {
        let mut broken = good_map();
        broken[0].start = 500;
        broken[0].end = 100;
        let validation = validate_chunk_map(&broken, 10 * 1024);
        assert!(!validation.valid);
        assert!(validation
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("invalid range")));
    }

    #[test]
    fn validate_chunk_map_rejects_a_range_whose_size_overflows() {
        let mut broken = good_map();
        broken[0].start = 0;
        broken[0].end = u64::MAX;
        broken[0].size = 0;
        let validation = validate_chunk_map(&broken, 10 * 1024);
        assert!(!validation.valid);
        assert!(validation
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("size does not match")));
    }

    #[test]
    fn validate_chunk_map_rejects_out_of_sequence_indices() {
        let mut broken = good_map();
        broken[1].index = 5;
        let validation = validate_chunk_map(&broken, 10 * 1024);
        assert!(!validation.valid);
        assert_eq!(validation.index, Some(1));
    }

    #[test]
    fn validate_chunk_map_rejects_an_unknown_file_size() {
        assert!(!validate_chunk_map(&good_map(), 0).valid);
    }

    #[test]
    fn revalidate_chunks_returns_the_same_map_when_it_is_already_valid() {
        let size = 10 * 1024;
        let chunks = plan("d", size, Some(2 * 1024));
        let result = revalidate_chunks(&chunks, "d", size, Some(2 * 1024), Some(0))
            .expect("revalidation succeeds");
        assert_eq!(result.len(), chunks.len());
        assert_eq!(result[0].id, chunks[0].id);
    }

    #[test]
    fn revalidate_chunks_salvages_completed_ranges_when_the_remote_file_grew() {
        // The map was built for an 8 KiB file and is now invalid for 12 KiB,
        // so it must be rebuilt. Progress that is still fully covered is kept.
        let old_size = 8 * 1024;
        let mut old = plan("d", old_size, Some(2 * 1024));
        for chunk in old.iter_mut().take(2) {
            chunk.status = ChunkStatus::Complete;
            chunk.bytes_written = chunk.size;
        }
        let new_size = 12 * 1024;

        let result = revalidate_chunks(&old, "d", new_size, Some(2 * 1024), Some(0))
            .expect("revalidation succeeds");
        assert!(validate_chunk_map(&result, new_size).valid);
        assert_eq!(result[result.len() - 1].end, new_size - 1);

        // Bytes 0-4095 were downloaded and are still present, so the new
        // chunks covering that range stay complete.
        assert_eq!(result[0].status, ChunkStatus::Complete);
        assert_eq!(result[1].status, ChunkStatus::Complete);
        assert_eq!(result[0].bytes_written, result[0].size);
        // Everything past the old file must be pending.
        assert_eq!(result[2].status, ChunkStatus::Pending);
        assert!(result
            .iter()
            .all(|chunk| chunk.index <= 1 || chunk.status == ChunkStatus::Pending));
    }

    #[test]
    fn revalidate_chunks_does_not_salvage_a_chunk_that_is_only_partially_covered() {
        // A single completed range must cover a whole new chunk, otherwise the
        // new chunk would be marked complete with a hole inside it.
        let old_size = 6 * 1024;
        let mut old = plan("d", old_size, Some(2 * 1024));
        old[0].status = ChunkStatus::Complete;
        old[0].bytes_written = old[0].size;
        // Rebuild against a larger file with 4 KiB chunks: new chunk 0
        // (0-4095) is only half covered by the old chunk 0 (0-2047).
        let result = revalidate_chunks(&old, "d", 8 * 1024, Some(4 * 1024), Some(0))
            .expect("revalidation succeeds");
        assert!(validate_chunk_map(&result, 8 * 1024).valid);
        assert!(result
            .iter()
            .all(|chunk| chunk.status == ChunkStatus::Pending && chunk.bytes_written == 0));
    }

    #[test]
    fn revalidate_chunks_rebuilds_from_scratch_when_the_old_map_is_empty() {
        let size = 10 * 1024;
        let result =
            revalidate_chunks(&[], "d", size, Some(2 * 1024), Some(0)).expect("rebuild succeeds");
        assert!(validate_chunk_map(&result, size).valid);
        assert!(result
            .iter()
            .all(|chunk| chunk.status == ChunkStatus::Pending));
    }

    #[test]
    fn revalidate_chunks_rejects_an_unplannable_file_size() {
        assert!(revalidate_chunks(&[], "d", 0, None, Some(0)).is_err());
    }

    fn alternating_map() -> Vec<Chunk> {
        let mut chunks = plan("d", 8 * 1024, Some(2 * 1024));
        for (i, chunk) in chunks.iter_mut().enumerate() {
            if i % 2 == 0 {
                chunk.status = ChunkStatus::Complete;
                chunk.bytes_written = chunk.size;
            } else {
                chunk.status = ChunkStatus::Pending;
                chunk.bytes_written = 0;
            }
        }
        chunks
    }

    #[test]
    fn progress_helpers_count_completed_chunks() {
        assert_eq!(count_complete(&alternating_map()), 2);
        assert_eq!(count_complete(&[]), 0);
    }

    #[test]
    fn progress_helpers_sum_only_completed_bytes() {
        let chunks = alternating_map();
        assert_eq!(completed_bytes(&chunks), 4 * 1024);
        assert_eq!(total_size(&chunks), 8 * 1024);
        assert_eq!(completed_bytes(&[]), 0);
        assert_eq!(total_size(&[]), 0);
    }

    #[test]
    fn progress_helpers_produce_a_bitmap_matching_chunk_order() {
        assert_eq!(to_bitmap(&alternating_map()), vec![1, 0, 1, 0]);
        assert_eq!(to_bitmap(&[]), Vec::<u8>::new());
    }

    #[test]
    fn range_header_for_builds_an_inclusive_range() {
        assert_eq!(range_header_for(0, 1023), "bytes=0-1023");
        assert_eq!(range_header_for(1024, 2047), "bytes=1024-2047");
    }

    #[test]
    fn parse_content_range_reads_a_known_total() {
        assert_eq!(
            parse_content_range(Some("bytes 0-1023/4096")),
            Some(ContentRange {
                start: 0,
                end: 1023,
                total: Some(4096)
            })
        );
    }

    #[test]
    fn parse_content_range_reads_an_unknown_total() {
        assert_eq!(
            parse_content_range(Some("bytes 0-1023/*")),
            Some(ContentRange {
                start: 0,
                end: 1023,
                total: None
            })
        );
    }

    #[test]
    fn parse_content_range_is_case_insensitive_and_tolerates_whitespace() {
        assert_eq!(
            parse_content_range(Some("  BYTES   5-10/20  ")),
            Some(ContentRange {
                start: 5,
                end: 10,
                total: Some(20)
            })
        );
    }

    #[test]
    fn parse_content_range_does_not_validate_start_and_end_order() {
        // The TypeScript regex accepts it; consistency is checked later.
        assert_eq!(
            parse_content_range(Some("bytes 10-5/20")),
            Some(ContentRange {
                start: 10,
                end: 5,
                total: Some(20)
            })
        );
    }

    #[test]
    fn parse_content_range_returns_none_for_malformed_or_missing_headers() {
        assert_eq!(parse_content_range(None), None);
        assert_eq!(parse_content_range(Some("")), None);
        assert_eq!(parse_content_range(Some("items 0-10/20")), None);
        assert_eq!(parse_content_range(Some("bytes abc-def/20")), None);
        assert_eq!(parse_content_range(Some("bytes 0-10")), None);
        assert_eq!(parse_content_range(Some("bytes 0-10/")), None);
        assert_eq!(parse_content_range(Some("bytes 0-10/20extra")), None);
    }

    #[test]
    fn parse_content_range_rejects_numbers_that_do_not_fit() {
        assert_eq!(
            parse_content_range(Some("bytes 0-10/99999999999999999999999999")),
            None
        );
    }

    #[test]
    fn choose_connections_uses_a_single_connection_for_tiny_files() {
        assert_eq!(
            choose_connections(ConnectionOptions {
                file_size: 1000,
                desired: 8,
                chunk_size: 64 * 1024,
                max: None
            }),
            1
        );
    }

    #[test]
    fn choose_connections_never_exceeds_the_number_of_available_chunks() {
        // 640 KiB file, 128 KiB chunks -> 5 chunks available, but a file this
        // small is additionally capped at 2 connections.
        assert_eq!(
            choose_connections(ConnectionOptions {
                file_size: 10 * MIN_CHUNK_SIZE,
                desired: 16,
                chunk_size: 2 * MIN_CHUNK_SIZE,
                max: None
            }),
            2
        );
        // Only one chunk exists, so one connection regardless of the request.
        assert_eq!(
            choose_connections(ConnectionOptions {
                file_size: MIN_CHUNK_SIZE,
                desired: 16,
                chunk_size: 4 * MIN_CHUNK_SIZE,
                max: None
            }),
            1
        );
    }

    #[test]
    fn choose_connections_honours_the_configured_value_for_a_large_file() {
        // A 500 MB file: the user's setting must be respected, not clamped to 4.
        assert_eq!(
            choose_connections(ConnectionOptions {
                file_size: 500 * 1024 * 1024,
                desired: 8,
                chunk_size: 1024 * 1024,
                max: None
            }),
            8
        );
    }

    #[test]
    fn choose_connections_honours_the_configured_maximum() {
        let options = |max| ConnectionOptions {
            file_size: 500 * 1024 * 1024,
            desired: 64,
            chunk_size: 1024 * 1024,
            max: Some(max),
        };
        assert_eq!(choose_connections(options(8)), 8);
        assert_eq!(choose_connections(options(3)), 3);
        assert_eq!(choose_connections(options(0)), 1);
    }

    #[test]
    fn choose_connections_is_always_at_least_one() {
        assert_eq!(
            choose_connections(ConnectionOptions {
                file_size: 0,
                desired: 4,
                chunk_size: 1024,
                max: None
            }),
            1
        );
        assert_eq!(
            choose_connections(ConnectionOptions {
                file_size: 10,
                desired: 0,
                chunk_size: 1024,
                max: None
            }),
            1
        );
        // A zero chunk size must not divide by zero.
        assert_eq!(
            choose_connections(ConnectionOptions {
                file_size: 10,
                desired: 4,
                chunk_size: 0,
                max: None
            }),
            1
        );
    }
}
