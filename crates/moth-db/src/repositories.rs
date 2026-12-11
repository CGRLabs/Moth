//! Repositories: the only place that knows data-access SQL, and the only place
//! that maps between SQLite rows and domain objects.
//!
//! Mapping is defensive on purpose. A database file that was truncated, edited
//! by hand, or written by a future version must not be able to produce a
//! half-populated [`Download`] that crashes the engine: every column is coerced
//! to its declared type with an explicit fallback, and enum-like strings are
//! validated against the known set.
//!
//! Placeholder lists are always derived from a column array (or a slice
//! length), never hand-counted, so adding a column cannot silently desync the
//! `INSERT`.

use std::collections::{BTreeMap, HashSet};

use moth_core::{
    ChecksumAlgorithm, ChecksumSpec, Chunk, ChunkStatus, Download, DownloadCategory,
    DownloadStatus, ErrorCode,
};
use rusqlite::Row;
use rusqlite::types::{Value, ValueRef};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::driver::{Database, DbError, DbResult, unix_time_ms};

// --- schema-independent SQL helpers -----------------------------------------

/// `col_a, col_b, ...` for a column array.
pub(crate) fn column_list(columns: &[&str]) -> String {
    columns.join(", ")
}

/// `?, ?, ...`, one marker per column. Derived, never hand-counted.
pub(crate) fn placeholders(columns: &[&str]) -> String {
    placeholders_for(columns.len())
}

/// `?, ?, ...` for `count` parameters.
pub(crate) fn placeholders_for(count: usize) -> String {
    let mut out = String::with_capacity(count.saturating_mul(2));
    for index in 0..count {
        if index > 0 {
            out.push(',');
        }
        out.push('?');
    }
    out
}

/// `col=excluded.col, ...` for every column not in `skip`.
pub(crate) fn upsert_clause(columns: &[&str], skip: &[&str]) -> String {
    columns
        .iter()
        .filter(|column| !skip.contains(column))
        .map(|column| format!("{column}=excluded.{column}"))
        .collect::<Vec<_>>()
        .join(", ")
}

// --- parameter helpers ------------------------------------------------------

pub(crate) fn value_text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

pub(crate) fn value_opt_text(value: Option<&str>) -> Value {
    value.map_or(Value::Null, value_text)
}

pub(crate) fn value_owned_opt_text(value: &Option<String>) -> Value {
    value_opt_text(value.as_deref())
}

pub(crate) fn value_i64(value: i64) -> Value {
    Value::Integer(value)
}

/// SQLite INTEGER is signed; clamp huge sizes instead of wrapping negative.
pub(crate) fn value_u64(value: u64) -> Value {
    Value::Integer(i64::try_from(value).unwrap_or(i64::MAX))
}

pub(crate) fn value_opt_i64(value: Option<i64>) -> Value {
    value.map_or(Value::Null, Value::Integer)
}

pub(crate) fn value_opt_u64(value: Option<u64>) -> Value {
    value.map_or(Value::Null, value_u64)
}

pub(crate) fn value_bool(value: bool) -> Value {
    Value::Integer(if value { 1 } else { 0 })
}

// --- defensive coercion -----------------------------------------------------

/// Reads a column, turning a missing column into NULL rather than an error.
pub(crate) fn raw_value<'r>(row: &'r Row<'_>, column: &str) -> ValueRef<'r> {
    row.get_ref(column).unwrap_or(ValueRef::Null)
}

pub(crate) fn col_text(row: &Row<'_>, column: &str, fallback: &str) -> String {
    match raw_value(row, column) {
        ValueRef::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        _ => fallback.to_owned(),
    }
}

pub(crate) fn col_opt_text(row: &Row<'_>, column: &str) -> Option<String> {
    match raw_value(row, column) {
        ValueRef::Text(bytes) => {
            let text = String::from_utf8_lossy(bytes).into_owned();
            if text.is_empty() { None } else { Some(text) }
        }
        _ => None,
    }
}

pub(crate) fn col_i64(row: &Row<'_>, column: &str, fallback: i64) -> i64 {
    match raw_value(row, column) {
        ValueRef::Integer(value) => value,
        ValueRef::Real(value) if value.is_finite() => value as i64,
        ValueRef::Text(bytes) => {
            let text = String::from_utf8_lossy(bytes);
            parse_i64(&text).unwrap_or(fallback)
        }
        _ => fallback,
    }
}

pub(crate) fn col_opt_i64(row: &Row<'_>, column: &str) -> Option<i64> {
    match raw_value(row, column) {
        ValueRef::Null => None,
        ValueRef::Integer(value) => Some(value),
        ValueRef::Real(value) if value.is_finite() => Some(value as i64),
        ValueRef::Text(bytes) => parse_i64(&String::from_utf8_lossy(bytes)),
        _ => None,
    }
}

pub(crate) fn col_u64(row: &Row<'_>, column: &str, fallback: u64) -> u64 {
    let fallback = i64::try_from(fallback).unwrap_or(i64::MAX);
    u64::try_from(col_i64(row, column, fallback)).unwrap_or(0)
}

pub(crate) fn col_opt_u64(row: &Row<'_>, column: &str) -> Option<u64> {
    col_opt_i64(row, column).and_then(|value| u64::try_from(value).ok())
}

pub(crate) fn col_u32(row: &Row<'_>, column: &str, fallback: u32) -> u32 {
    u32::try_from(col_u64(row, column, u64::from(fallback))).unwrap_or(u32::MAX)
}

pub(crate) fn col_opt_u32(row: &Row<'_>, column: &str) -> Option<u32> {
    col_opt_i64(row, column).and_then(|value| u32::try_from(value).ok())
}

pub(crate) fn col_bool(row: &Row<'_>, column: &str) -> bool {
    col_i64(row, column, 0) != 0
}

fn parse_i64(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed.parse::<i64>().ok().or_else(|| {
        trimmed
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .map(|value| value as i64)
    })
}

// --- enum-like string validation -------------------------------------------

pub(crate) fn download_status_from(raw: &str) -> DownloadStatus {
    match raw {
        "connecting" => DownloadStatus::Connecting,
        "downloading" => DownloadStatus::Downloading,
        "paused" => DownloadStatus::Paused,
        "verifying" => DownloadStatus::Verifying,
        "completed" => DownloadStatus::Completed,
        "failed" => DownloadStatus::Failed,
        "canceled" => DownloadStatus::Canceled,
        "scheduled" => DownloadStatus::Scheduled,
        "review" => DownloadStatus::Review,
        _ => DownloadStatus::Queued,
    }
}

pub(crate) fn category_from(raw: &str) -> DownloadCategory {
    match raw {
        "video" => DownloadCategory::Video,
        "audio" => DownloadCategory::Audio,
        "document" => DownloadCategory::Document,
        "archive" => DownloadCategory::Archive,
        "executable" => DownloadCategory::Executable,
        "image" => DownloadCategory::Image,
        "installer" => DownloadCategory::Installer,
        _ => DownloadCategory::Other,
    }
}

pub(crate) fn category_as_str(category: DownloadCategory) -> &'static str {
    match category {
        DownloadCategory::Video => "video",
        DownloadCategory::Audio => "audio",
        DownloadCategory::Document => "document",
        DownloadCategory::Archive => "archive",
        DownloadCategory::Executable => "executable",
        DownloadCategory::Image => "image",
        DownloadCategory::Installer => "installer",
        DownloadCategory::Other => "other",
    }
}

pub(crate) fn chunk_status_from(raw: &str) -> ChunkStatus {
    match raw {
        "active" => ChunkStatus::Active,
        "complete" => ChunkStatus::Complete,
        _ => ChunkStatus::Pending,
    }
}

pub(crate) fn chunk_status_as_str(status: ChunkStatus) -> &'static str {
    match status {
        ChunkStatus::Pending => "pending",
        ChunkStatus::Active => "active",
        ChunkStatus::Complete => "complete",
    }
}

fn checksum_algorithm_from(raw: &str) -> Option<ChecksumAlgorithm> {
    match raw {
        "fast" => Some(ChecksumAlgorithm::Fast),
        "md5" => Some(ChecksumAlgorithm::Md5),
        "sha1" => Some(ChecksumAlgorithm::Sha1),
        "sha256" => Some(ChecksumAlgorithm::Sha256),
        "sha512" => Some(ChecksumAlgorithm::Sha512),
        _ => None,
    }
}

fn checksum_algorithm_as_str(algorithm: ChecksumAlgorithm) -> &'static str {
    match algorithm {
        ChecksumAlgorithm::Fast => "fast",
        ChecksumAlgorithm::Md5 => "md5",
        ChecksumAlgorithm::Sha1 => "sha1",
        ChecksumAlgorithm::Sha256 => "sha256",
        ChecksumAlgorithm::Sha512 => "sha512",
    }
}

fn error_code_from(raw: &str) -> Option<ErrorCode> {
    match raw {
        "NETWORK" => Some(ErrorCode::Network),
        "TIMEOUT" => Some(ErrorCode::Timeout),
        "HTTP_CLIENT_ERROR" => Some(ErrorCode::HttpClientError),
        "HTTP_SERVER_ERROR" => Some(ErrorCode::HttpServerError),
        "HTTP_TOO_MANY_REQUESTS" => Some(ErrorCode::HttpTooManyRequests),
        "RANGE_UNSUPPORTED" => Some(ErrorCode::RangeUnsupported),
        "FILE_IO" => Some(ErrorCode::FileIo),
        "DISK_FULL" => Some(ErrorCode::DiskFull),
        "CHECKSUM_MISMATCH" => Some(ErrorCode::ChecksumMismatch),
        "CANCELED" => Some(ErrorCode::Canceled),
        "PAUSED" => Some(ErrorCode::Paused),
        "PRECONDITION_FAILED" => Some(ErrorCode::PreconditionFailed),
        "INTERNAL" => Some(ErrorCode::Internal),
        _ => None,
    }
}

// --- JSON columns -----------------------------------------------------------

/// `headers` is a JSON object of string values. Anything else - wrong type,
/// invalid JSON, a BLOB - falls back to an empty map.
pub(crate) fn headers_from(value: ValueRef<'_>) -> BTreeMap<String, String> {
    let ValueRef::Text(bytes) = value else {
        return BTreeMap::new();
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        tracing::warn!("Corrupt headers JSON (invalid UTF-8); using empty map");
        return BTreeMap::new();
    };
    if text.is_empty() {
        return BTreeMap::new();
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Object(map)) => map
            .into_iter()
            .filter_map(|(key, value)| value.as_str().map(|value| (key, value.to_owned())))
            .collect(),
        _ => {
            tracing::warn!("Corrupt headers JSON; using empty map");
            BTreeMap::new()
        }
    }
}

/// `torrent_files` is a JSON array of unique non-negative file indexes.
/// `None` means "all files wanted".
pub(crate) fn torrent_files_from(value: ValueRef<'_>) -> Option<Vec<usize>> {
    let ValueRef::Text(bytes) = value else {
        return None;
    };
    let text = std::str::from_utf8(bytes).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(text).ok()?;
    let array = parsed.as_array()?;
    let mut seen = HashSet::with_capacity(array.len());
    let mut files = Vec::with_capacity(array.len());
    for item in array {
        let index = item.as_u64()?;
        if !seen.insert(index) {
            return None;
        }
        files.push(usize::try_from(index).ok()?);
    }
    Some(files)
}

/// `subtitle_languages` is a JSON array of language tags. Anything else -
/// wrong type, invalid JSON, a BLOB - falls back to an empty list.
pub(crate) fn subtitle_languages_from(value: ValueRef<'_>) -> Vec<String> {
    let ValueRef::Text(bytes) = value else {
        return Vec::new();
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        tracing::warn!("Corrupt subtitle_languages JSON (invalid UTF-8); using empty list");
        return Vec::new();
    };
    if text.is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Array(items)) => items
            .into_iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => {
            tracing::warn!("Corrupt subtitle_languages JSON; using empty list");
            Vec::new()
        }
    }
}

fn subtitle_languages_json(languages: &[String]) -> Value {
    Value::Text(serde_json::to_string(languages).unwrap_or_else(|_| "[]".to_owned()))
}

// --- downloads --------------------------------------------------------------

/// Column list as an array, so the placeholder string can be derived from it.
pub(crate) const DOWNLOAD_COLUMN_LIST: &[&str] = &[
    "id",
    "url",
    "final_url",
    "filename",
    "temp_path",
    "final_path",
    "file_size",
    "accept_ranges",
    "etag",
    "last_modified",
    "content_type",
    "category",
    "status",
    "downloaded_bytes",
    "expected_algorithm",
    "expected_checksum",
    "computed_checksum",
    "priority",
    "retry_count",
    "max_retries",
    "error_code",
    "error_message",
    "speed_limit",
    "upload_speed_limit",
    "torrent_files",
    "quota_bytes",
    "scheduled_start_at",
    "connections",
    "headers",
    "created_at",
    "updated_at",
    "started_at",
    "completed_at",
    "media_format",
    "video_quality",
    "audio_format",
    "subtitle_languages",
    "destination",
];

const DOWNLOAD_UPSERT_SKIP: &[&str] = &["id", "created_at"];

/// Maps one raw row to a [`Download`], coercing every column defensively.
pub fn row_to_download(row: &Row<'_>) -> Download {
    let expected_value = col_opt_text(row, "expected_checksum");
    let expected_algorithm = col_opt_text(row, "expected_algorithm")
        .and_then(|raw| checksum_algorithm_from(&raw));

    Download {
        id: col_text(row, "id", ""),
        url: col_text(row, "url", ""),
        final_url: col_opt_text(row, "final_url"),
        filename: col_text(row, "filename", "download"),
        temp_path: col_text(row, "temp_path", ""),
        final_path: col_opt_text(row, "final_path"),
        file_size: col_u64(row, "file_size", 0),
        accept_ranges: col_bool(row, "accept_ranges"),
        etag: col_opt_text(row, "etag"),
        last_modified: col_opt_text(row, "last_modified"),
        content_type: col_opt_text(row, "content_type"),
        category: category_from(&col_text(row, "category", "other")),
        status: download_status_from(&col_text(row, "status", "queued")),
        downloaded_bytes: col_u64(row, "downloaded_bytes", 0),
        expected_checksum: match (expected_algorithm, expected_value) {
            (Some(algorithm), Some(value)) => Some(ChecksumSpec { algorithm, value }),
            _ => None,
        },
        computed_checksum: col_opt_text(row, "computed_checksum"),
        priority: col_i64(row, "priority", 0),
        retry_count: col_u32(row, "retry_count", 0),
        max_retries: col_u32(row, "max_retries", 5),
        error_code: col_opt_text(row, "error_code").and_then(|raw| error_code_from(&raw)),
        error_message: col_opt_text(row, "error_message"),
        speed_limit: col_opt_u64(row, "speed_limit"),
        upload_speed_limit: col_opt_u64(row, "upload_speed_limit"),
        torrent_files: torrent_files_from(raw_value(row, "torrent_files")),
        quota_bytes: col_opt_u64(row, "quota_bytes"),
        scheduled_start_at: col_opt_i64(row, "scheduled_start_at"),
        connections: col_opt_u32(row, "connections"),
        headers: headers_from(raw_value(row, "headers")),
        media_format: col_opt_text(row, "media_format"),
        video_quality: col_opt_u32(row, "video_quality"),
        audio_format: col_opt_text(row, "audio_format"),
        subtitle_languages: subtitle_languages_from(raw_value(row, "subtitle_languages")),
        destination: col_opt_text(row, "destination"),
        created_at: col_i64(row, "created_at", 0),
        updated_at: col_i64(row, "updated_at", 0),
        started_at: col_opt_i64(row, "started_at"),
        completed_at: col_opt_i64(row, "completed_at"),
    }
}

fn download_params(download: &Download) -> Vec<Value> {
    // Order must match DOWNLOAD_COLUMN_LIST.
    vec![
        value_text(&download.id),
        value_text(&download.url),
        value_owned_opt_text(&download.final_url),
        value_text(&download.filename),
        value_text(&download.temp_path),
        value_owned_opt_text(&download.final_path),
        value_u64(download.file_size),
        value_bool(download.accept_ranges),
        value_owned_opt_text(&download.etag),
        value_owned_opt_text(&download.last_modified),
        value_owned_opt_text(&download.content_type),
        value_text(category_as_str(download.category)),
        value_text(download.status.as_str()),
        value_u64(download.downloaded_bytes),
        download
            .expected_checksum
            .as_ref()
            .map_or(Value::Null, |spec| value_text(checksum_algorithm_as_str(spec.algorithm))),
        download
            .expected_checksum
            .as_ref()
            .map_or(Value::Null, |spec| value_text(&spec.value)),
        value_owned_opt_text(&download.computed_checksum),
        value_i64(download.priority),
        value_i64(i64::from(download.retry_count)),
        value_i64(i64::from(download.max_retries)),
        download
            .error_code
            .map_or(Value::Null, |code| value_text(code.as_str())),
        value_owned_opt_text(&download.error_message),
        value_opt_u64(download.speed_limit),
        value_opt_u64(download.upload_speed_limit),
        download.torrent_files.as_ref().map_or(Value::Null, |files| {
            Value::Text(serde_json::to_string(files).unwrap_or_else(|_| "null".to_owned()))
        }),
        value_opt_u64(download.quota_bytes),
        value_opt_i64(download.scheduled_start_at),
        download.connections.map_or(Value::Null, |value| value_i64(i64::from(value))),
        Value::Text(serde_json::to_string(&download.headers).unwrap_or_else(|_| "{}".to_owned())),
        value_i64(download.created_at),
        value_i64(download.updated_at),
        value_opt_i64(download.started_at),
        value_opt_i64(download.completed_at),
        value_owned_opt_text(&download.media_format),
        download
            .video_quality
            .map_or(Value::Null, |value| value_i64(i64::from(value))),
        value_owned_opt_text(&download.audio_format),
        subtitle_languages_json(&download.subtitle_languages),
        value_owned_opt_text(&download.destination),
    ]
}

/// A partial update for one download row.
///
/// Built by chaining setters:
///
/// ```
/// use moth_db::repositories::DownloadPatch;
/// use moth_core::DownloadStatus;
///
/// let patch = DownloadPatch::new()
///     .status(DownloadStatus::Downloading)
///     .downloaded_bytes(1024);
/// assert!(!patch.is_empty());
/// ```
///
/// Nullable columns take `Option`: `Some(value)` sets, `None` clears to SQL
/// NULL. Columns that are not mentioned are left untouched.
#[derive(Debug, Clone, Default)]
pub struct DownloadPatch {
    changes: Vec<(&'static str, Value)>,
}

impl DownloadPatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    fn set(mut self, column: &'static str, value: Value) -> Self {
        // Last write wins, and SQL never sees the same column twice.
        self.changes.retain(|(existing, _)| *existing != column);
        self.changes.push((column, value));
        self
    }

    pub fn url(self, value: &str) -> Self {
        self.set("url", value_text(value))
    }

    pub fn final_url(self, value: Option<&str>) -> Self {
        self.set("final_url", value_opt_text(value))
    }

    pub fn filename(self, value: &str) -> Self {
        self.set("filename", value_text(value))
    }

    pub fn temp_path(self, value: &str) -> Self {
        self.set("temp_path", value_text(value))
    }

    pub fn final_path(self, value: Option<&str>) -> Self {
        self.set("final_path", value_opt_text(value))
    }

    pub fn file_size(self, value: u64) -> Self {
        self.set("file_size", value_u64(value))
    }

    pub fn accept_ranges(self, value: bool) -> Self {
        self.set("accept_ranges", value_bool(value))
    }

    pub fn etag(self, value: Option<&str>) -> Self {
        self.set("etag", value_opt_text(value))
    }

    pub fn last_modified(self, value: Option<&str>) -> Self {
        self.set("last_modified", value_opt_text(value))
    }

    pub fn content_type(self, value: Option<&str>) -> Self {
        self.set("content_type", value_opt_text(value))
    }

    pub fn category(self, value: DownloadCategory) -> Self {
        self.set("category", value_text(category_as_str(value)))
    }

    pub fn status(self, value: DownloadStatus) -> Self {
        self.set("status", value_text(value.as_str()))
    }

    pub fn downloaded_bytes(self, value: u64) -> Self {
        self.set("downloaded_bytes", value_u64(value))
    }

    pub fn expected_checksum(self, value: Option<&ChecksumSpec>) -> Self {
        self.set(
            "expected_algorithm",
            value.map_or(Value::Null, |spec| value_text(checksum_algorithm_as_str(spec.algorithm))),
        )
        .set("expected_checksum", value.map_or(Value::Null, |spec| value_text(&spec.value)))
    }

    pub fn computed_checksum(self, value: Option<&str>) -> Self {
        self.set("computed_checksum", value_opt_text(value))
    }

    pub fn priority(self, value: i64) -> Self {
        self.set("priority", value_i64(value))
    }

    pub fn retry_count(self, value: u32) -> Self {
        self.set("retry_count", value_i64(i64::from(value)))
    }

    pub fn max_retries(self, value: u32) -> Self {
        self.set("max_retries", value_i64(i64::from(value)))
    }

    pub fn error_code(self, value: Option<ErrorCode>) -> Self {
        self.set(
            "error_code",
            value.map_or(Value::Null, |code| value_text(code.as_str())),
        )
    }

    pub fn error_message(self, value: Option<&str>) -> Self {
        self.set("error_message", value_opt_text(value))
    }

    /// Sets both error columns at once.
    pub fn error(self, code: Option<ErrorCode>, message: Option<&str>) -> Self {
        self.error_code(code).error_message(message)
    }

    pub fn speed_limit(self, value: Option<u64>) -> Self {
        self.set("speed_limit", value_opt_u64(value))
    }

    pub fn upload_speed_limit(self, value: Option<u64>) -> Self {
        self.set("upload_speed_limit", value_opt_u64(value))
    }

    pub fn torrent_files(self, value: Option<&[usize]>) -> Self {
        self.set(
            "torrent_files",
            value.map_or(Value::Null, |files| {
                Value::Text(serde_json::to_string(files).unwrap_or_else(|_| "null".to_owned()))
            }),
        )
    }

    /// Writes NULL, which means "all files wanted". [`Self::torrent_files`]
    /// with `None` does the same, but the explicit name keeps call sites that
    /// mean to clear readable; `None` elsewhere keeps meaning "unspecified".
    pub fn clear_torrent_selection(self) -> Self {
        self.set("torrent_files", Value::Null)
    }

    pub fn quota_bytes(self, value: Option<u64>) -> Self {
        self.set("quota_bytes", value_opt_u64(value))
    }

    pub fn scheduled_start_at(self, value: Option<i64>) -> Self {
        self.set("scheduled_start_at", value_opt_i64(value))
    }

    pub fn connections(self, value: Option<u32>) -> Self {
        self.set(
            "connections",
            value.map_or(Value::Null, |value| value_i64(i64::from(value))),
        )
    }

    pub fn headers(self, value: &BTreeMap<String, String>) -> Self {
        self.set(
            "headers",
            Value::Text(serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned())),
        )
    }

    pub fn media_format(self, value: Option<&str>) -> Self {
        self.set("media_format", value_opt_text(value))
    }

    pub fn video_quality(self, value: Option<u32>) -> Self {
        self.set(
            "video_quality",
            value.map_or(Value::Null, |value| value_i64(i64::from(value))),
        )
    }

    pub fn audio_format(self, value: Option<&str>) -> Self {
        self.set("audio_format", value_opt_text(value))
    }

    pub fn subtitle_languages(self, value: Option<&[String]>) -> Self {
        self.set(
            "subtitle_languages",
            value.map_or(Value::Null, subtitle_languages_json),
        )
    }

    pub fn destination(self, value: Option<&str>) -> Self {
        self.set("destination", value_opt_text(value))
    }

    pub fn started_at(self, value: Option<i64>) -> Self {
        self.set("started_at", value_opt_i64(value))
    }

    pub fn completed_at(self, value: Option<i64>) -> Self {
        self.set("completed_at", value_opt_i64(value))
    }
}

pub struct DownloadRepository<'a> {
    db: &'a Database,
}

impl<'a> DownloadRepository<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    pub fn insert(&self, download: &Download) -> DbResult<()> {
        self.db.execute(
            &format!(
                "INSERT INTO downloads ({}) VALUES ({})",
                column_list(DOWNLOAD_COLUMN_LIST),
                placeholders(DOWNLOAD_COLUMN_LIST)
            ),
            rusqlite::params_from_iter(download_params(download)),
        )?;
        Ok(())
    }

    /// Full-row upsert. Used by recovery when it rebuilds state.
    /// `created_at` is preserved, matching the TypeScript repository.
    pub fn upsert(&self, download: &Download) -> DbResult<()> {
        self.db.execute(
            &format!(
                "INSERT INTO downloads ({columns}) VALUES ({placeholders})
                 ON CONFLICT(id) DO UPDATE SET {updates}",
                columns = column_list(DOWNLOAD_COLUMN_LIST),
                placeholders = placeholders(DOWNLOAD_COLUMN_LIST),
                updates = upsert_clause(DOWNLOAD_COLUMN_LIST, DOWNLOAD_UPSERT_SKIP),
            ),
            rusqlite::params_from_iter(download_params(download)),
        )?;
        Ok(())
    }

    pub fn get(&self, id: &str) -> DbResult<Option<Download>> {
        self.db.query_one(
            &format!(
                "SELECT {} FROM downloads WHERE id = ?",
                column_list(DOWNLOAD_COLUMN_LIST)
            ),
            [id],
            row_to_download,
        )
    }

    pub fn list(&self) -> DbResult<Vec<Download>> {
        self.db.query_all(
            &format!(
                "SELECT {} FROM downloads ORDER BY priority ASC, created_at ASC, id ASC",
                column_list(DOWNLOAD_COLUMN_LIST)
            ),
            [],
            row_to_download,
        )
    }

    pub fn list_by_status(&self, statuses: &[DownloadStatus]) -> DbResult<Vec<Download>> {
        if statuses.is_empty() {
            return Ok(Vec::new());
        }
        let params: Vec<Value> = statuses
            .iter()
            .map(|status| value_text(status.as_str()))
            .collect();
        self.db.query_all(
            &format!(
                "SELECT {} FROM downloads WHERE status IN ({}) ORDER BY priority ASC, created_at ASC, id ASC",
                column_list(DOWNLOAD_COLUMN_LIST),
                placeholders_for(statuses.len())
            ),
            rusqlite::params_from_iter(params),
            row_to_download,
        )
    }

    /// Applies a partial update and bumps `updated_at`.
    pub fn update(&self, id: &str, patch: &DownloadPatch) -> DbResult<()> {
        if patch.is_empty() {
            return Ok(());
        }
        let setters = patch
            .changes
            .iter()
            .map(|(column, _)| format!("{column} = ?"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut params: Vec<Value> = patch.changes.iter().map(|(_, value)| value.clone()).collect();
        params.push(value_i64(unix_time_ms()));
        params.push(value_text(id));

        self.db.execute(
            &format!("UPDATE downloads SET {setters}, updated_at = ? WHERE id = ?"),
            rusqlite::params_from_iter(params),
        )?;
        Ok(())
    }

    pub fn remove(&self, id: &str) -> DbResult<()> {
        // chunks and media_metadata cascade via the foreign key
        self.db.transaction(|tx| {
            tx.execute("DELETE FROM activity WHERE download_id = ?", [id])?;
            tx.execute("DELETE FROM downloads WHERE id = ?", [id])?;
            Ok(())
        })
    }

    pub fn remove_many(&self, ids: &[String]) -> DbResult<Vec<String>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let params: Vec<Value> = ids.iter().map(|id| value_text(id)).collect();
        let placeholders = placeholders_for(ids.len());
        self.db.transaction(|tx| {
            tx.execute(
                &format!("DELETE FROM activity WHERE download_id IN ({placeholders})"),
                rusqlite::params_from_iter(params.iter()),
            )?;
            tx.execute(
                &format!("DELETE FROM downloads WHERE id IN ({placeholders})"),
                rusqlite::params_from_iter(params.iter()),
            )?;
            Ok(())
        })?;
        Ok(ids.to_vec())
    }

    /// Applies the priority implied by a drag-and-drop reorder.
    pub fn apply_order(&self, ordered_ids: &[String]) -> DbResult<()> {
        self.db.transaction(|tx| {
            let now = unix_time_ms();
            for (index, id) in ordered_ids.iter().enumerate() {
                tx.execute(
                    "UPDATE downloads SET priority = ?, updated_at = ? WHERE id = ?",
                    rusqlite::params![index as i64, now, id],
                )?;
            }
            Ok(())
        })
    }

    pub fn count_by_status(&self, statuses: &[DownloadStatus]) -> DbResult<u64> {
        if statuses.is_empty() {
            return Ok(0);
        }
        let params: Vec<Value> = statuses
            .iter()
            .map(|status| value_text(status.as_str()))
            .collect();
        let count = self.db.query_i64(
            &format!(
                "SELECT COUNT(*) FROM downloads WHERE status IN ({})",
                placeholders_for(statuses.len())
            ),
            rusqlite::params_from_iter(params),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    pub fn total_downloaded_bytes(&self) -> DbResult<u64> {
        let total = self.db.query_i64(
            "SELECT COALESCE(SUM(downloaded_bytes), 0) FROM downloads WHERE status = 'completed'",
            [],
        )?;
        Ok(u64::try_from(total).unwrap_or(0))
    }
}

// --- chunks -----------------------------------------------------------------

const CHUNK_COLUMN_LIST: &[&str] = &[
    "id",
    "download_id",
    "idx",
    "start_byte",
    "end_byte",
    "size",
    "status",
    "bytes_written",
    "attempts",
    "last_error",
    "checksum",
    "updated_at",
];

/// The TypeScript repository deliberately preserves retry bookkeeping when a
/// chunk row is re-inserted; only geometry and progress are overwritten.
const CHUNK_UPSERT_SKIP: &[&str] = &["id", "download_id", "idx", "attempts", "last_error", "checksum"];

/// One entry of a bulk progress write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkProgressUpdate {
    pub chunk_id: String,
    pub bytes_written: u64,
}

impl ChunkProgressUpdate {
    pub fn new(chunk_id: impl Into<String>, bytes_written: u64) -> Self {
        Self {
            chunk_id: chunk_id.into(),
            bytes_written,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChunkStats {
    pub total: u64,
    pub complete: u64,
    pub bytes: u64,
}

pub fn row_to_chunk(row: &Row<'_>) -> Chunk {
    Chunk {
        id: col_text(row, "id", ""),
        download_id: col_text(row, "download_id", ""),
        index: col_u32(row, "idx", 0),
        start: col_u64(row, "start_byte", 0),
        end: col_u64(row, "end_byte", 0),
        size: col_u64(row, "size", 0),
        status: chunk_status_from(&col_text(row, "status", "pending")),
        bytes_written: col_u64(row, "bytes_written", 0),
        attempts: col_u32(row, "attempts", 0),
        last_error: col_opt_text(row, "last_error"),
        checksum: col_opt_text(row, "checksum"),
        updated_at: col_i64(row, "updated_at", 0),
    }
}

fn chunk_params(chunk: &Chunk) -> Vec<Value> {
    // Order must match CHUNK_COLUMN_LIST.
    vec![
        value_text(&chunk.id),
        value_text(&chunk.download_id),
        value_i64(i64::from(chunk.index)),
        value_u64(chunk.start),
        value_u64(chunk.end),
        value_u64(chunk.size),
        value_text(chunk_status_as_str(chunk.status)),
        value_u64(chunk.bytes_written),
        value_i64(i64::from(chunk.attempts)),
        value_owned_opt_text(&chunk.last_error),
        value_owned_opt_text(&chunk.checksum),
        value_i64(chunk.updated_at),
    ]
}

pub struct ChunkRepository<'a> {
    db: &'a Database,
}

impl<'a> ChunkRepository<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Wholesale replacement of one download's chunk map, atomically.
    pub fn replace_all(&self, download_id: &str, chunks: &[Chunk]) -> DbResult<()> {
        self.db.transaction(|tx| {
            tx.execute("DELETE FROM chunks WHERE download_id = ?", [download_id])?;
            for chunk in chunks {
                self.insert(chunk)?;
            }
            Ok(())
        })
    }

    pub fn insert(&self, chunk: &Chunk) -> DbResult<()> {
        self.db.execute(
            &format!(
                "INSERT INTO chunks ({columns}) VALUES ({placeholders})
                 ON CONFLICT(download_id, idx) DO UPDATE SET {updates}",
                columns = column_list(CHUNK_COLUMN_LIST),
                placeholders = placeholders(CHUNK_COLUMN_LIST),
                updates = upsert_clause(CHUNK_COLUMN_LIST, CHUNK_UPSERT_SKIP),
            ),
            rusqlite::params_from_iter(chunk_params(chunk)),
        )?;
        Ok(())
    }

    pub fn list_by_download(&self, download_id: &str) -> DbResult<Vec<Chunk>> {
        self.db.query_all(
            &format!(
                "SELECT {} FROM chunks WHERE download_id = ? ORDER BY idx ASC",
                column_list(CHUNK_COLUMN_LIST)
            ),
            [download_id],
            row_to_chunk,
        )
    }

    /// Only the chunks that still need work.
    pub fn list_pending(&self, download_id: &str) -> DbResult<Vec<Chunk>> {
        self.db.query_all(
            &format!(
                "SELECT {} FROM chunks WHERE download_id = ? AND status != 'complete' ORDER BY idx ASC",
                column_list(CHUNK_COLUMN_LIST)
            ),
            [download_id],
            row_to_chunk,
        )
    }

    pub fn list_complete(&self, download_id: &str) -> DbResult<Vec<Chunk>> {
        self.db.query_all(
            &format!(
                "SELECT {} FROM chunks WHERE download_id = ? AND status = 'complete' ORDER BY idx ASC",
                column_list(CHUNK_COLUMN_LIST)
            ),
            [download_id],
            row_to_chunk,
        )
    }

    pub fn mark_active(&self, chunk_id: &str, bytes_written: u64) -> DbResult<()> {
        self.db.execute(
            "UPDATE chunks SET status = 'active', bytes_written = ?, updated_at = ? WHERE id = ?",
            rusqlite::params![value_u64(bytes_written), unix_time_ms(), chunk_id],
        )?;
        Ok(())
    }

    /// A chunk is only marked complete after every byte is durably written,
    /// so `bytes_written` is set to the chunk's full size here.
    pub fn mark_complete(&self, chunk_id: &str, checksum: Option<&str>) -> DbResult<()> {
        self.db.execute(
            "UPDATE chunks SET status = 'complete', bytes_written = size, checksum = ?, last_error = NULL, updated_at = ? WHERE id = ?",
            rusqlite::params![value_opt_text(checksum), unix_time_ms(), chunk_id],
        )?;
        Ok(())
    }

    pub fn mark_failed(&self, chunk_id: &str, error: &str) -> DbResult<()> {
        // 2000 characters, not bytes, so the stored text stays valid UTF-8.
        let truncated: String = error.chars().take(2000).collect();
        self.db.execute(
            "UPDATE chunks SET status = 'pending', attempts = attempts + 1, last_error = ?, updated_at = ? WHERE id = ?",
            rusqlite::params![truncated, unix_time_ms(), chunk_id],
        )?;
        Ok(())
    }

    /// Resets in-flight chunks back to pending; used when a transfer aborts.
    pub fn reset_active(&self, download_id: &str) -> DbResult<()> {
        self.db.execute(
            "UPDATE chunks SET status = 'pending', updated_at = ? WHERE download_id = ? AND status = 'active'",
            rusqlite::params![unix_time_ms(), download_id],
        )?;
        Ok(())
    }

    pub fn update_progress(&self, chunk_id: &str, bytes_written: u64) -> DbResult<()> {
        self.db.execute(
            "UPDATE chunks SET bytes_written = ?, updated_at = ? WHERE id = ?",
            rusqlite::params![value_u64(bytes_written), unix_time_ms(), chunk_id],
        )?;
        Ok(())
    }

    /// Bulk progress write, called on the telemetry cadence.
    pub fn update_progress_batch(&self, entries: &[ChunkProgressUpdate]) -> DbResult<()> {
        if entries.is_empty() {
            return Ok(());
        }
        self.db.transaction(|tx| {
            let now = unix_time_ms();
            for entry in entries {
                tx.execute(
                    "UPDATE chunks SET bytes_written = ?, updated_at = ? WHERE id = ?",
                    rusqlite::params![value_u64(entry.bytes_written), now, entry.chunk_id],
                )?;
            }
            Ok(())
        })
    }

    /// Marks every chunk pending, discarding all progress.
    pub fn invalidate_all(&self, download_id: &str) -> DbResult<()> {
        self.db.execute(
            "UPDATE chunks SET status = 'pending', bytes_written = 0, checksum = NULL, last_error = NULL, updated_at = ? WHERE download_id = ?",
            rusqlite::params![unix_time_ms(), download_id],
        )?;
        Ok(())
    }

    /// Discards chunks outside `[0, file_size)` after the remote size changed.
    pub fn invalidate_out_of_range(&self, download_id: &str, file_size: u64) -> DbResult<usize> {
        Ok(self.db.execute(
            "UPDATE chunks SET status = 'pending', bytes_written = 0, checksum = NULL, updated_at = ?
             WHERE download_id = ? AND (end_byte >= ? OR start_byte < 0)",
            rusqlite::params![unix_time_ms(), download_id, value_u64(file_size)],
        )?)
    }

    pub fn remove_for_download(&self, download_id: &str) -> DbResult<()> {
        self.db
            .execute("DELETE FROM chunks WHERE download_id = ?", [download_id])?;
        Ok(())
    }

    pub fn stats(&self, download_id: &str) -> DbResult<ChunkStats> {
        Ok(self
            .db
            .query_one(
                "SELECT COUNT(*) AS total,
                        COALESCE(SUM(CASE WHEN status = 'complete' THEN 1 ELSE 0 END), 0) AS complete,
                        COALESCE(SUM(CASE WHEN status = 'complete' THEN size ELSE 0 END), 0) AS bytes
                 FROM chunks WHERE download_id = ?",
                [download_id],
                |row| ChunkStats {
                    total: col_u64(row, "total", 0),
                    complete: col_u64(row, "complete", 0),
                    bytes: col_u64(row, "bytes", 0),
                },
            )?
            .unwrap_or_default())
    }
}

// --- settings ---------------------------------------------------------------

const SETTINGS_COLUMN_LIST: &[&str] = &["key", "value", "updated_at"];

pub struct SettingsRepository<'a> {
    db: &'a Database,
}

impl<'a> SettingsRepository<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    pub fn get(&self, key: &str) -> DbResult<Option<String>> {
        self.db.query_one(
            "SELECT value FROM settings WHERE key = ?",
            [key],
            |row| col_text(row, "value", ""),
        )
    }

    /// Reads and parses a JSON-valued setting. Invalid JSON is treated as
    /// absent, so a corrupt settings blob falls back to the caller's default.
    pub fn get_json<T: DeserializeOwned>(&self, key: &str) -> DbResult<Option<T>> {
        let Some(raw) = self.get(key)? else {
            return Ok(None);
        };
        match serde_json::from_str(&raw) {
            Ok(value) => Ok(Some(value)),
            Err(err) => {
                tracing::warn!(key, error = %err, "Corrupt settings JSON; using default");
                Ok(None)
            }
        }
    }

    pub fn set(&self, key: &str, value: &str) -> DbResult<()> {
        self.db.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            rusqlite::params![key, value, unix_time_ms()],
        )?;
        Ok(())
    }

    pub fn set_json<T: Serialize>(&self, key: &str, value: &T) -> DbResult<()> {
        let raw = serde_json::to_string(value).map_err(|err| DbError::Json(err.to_string()))?;
        self.set(key, &raw)
    }

    pub fn set_many(&self, entries: &BTreeMap<String, String>) -> DbResult<()> {
        if entries.is_empty() {
            return Ok(());
        }
        self.db.transaction(|tx| {
            for (key, value) in entries {
                SettingsRepository { db: tx }.set(key, value)?;
            }
            Ok(())
        })
    }

    pub fn all(&self) -> DbResult<BTreeMap<String, String>> {
        let rows = self.db.query_all(
            &format!(
                "SELECT {} FROM settings",
                column_list(&SETTINGS_COLUMN_LIST[..2])
            ),
            [],
            |row| (col_text(row, "key", ""), col_text(row, "value", "")),
        )?;
        Ok(rows.into_iter().collect())
    }
}

// --- queue plans ------------------------------------------------------------

// The domain types live in `moth-core`; re-exported here so the repository API
// (and `moth_db::QueuePlan`) stays source-compatible.
pub use moth_core::{
    QueuePlan, QueuePlanEndAction, QueuePlanMode, QueuePlanStatus, QueuePlanStrategy,
};

const QUEUE_PLAN_COLUMN_LIST: &[&str] = &[
    "id",
    "name",
    "download_ids",
    "starts_at",
    "duration_minutes",
    "mode",
    "strategy",
    "end_action",
    "status",
    "created_at",
    "ended_at",
];

fn queue_plan_params(plan: &QueuePlan) -> Vec<Value> {
    // Order must match QUEUE_PLAN_COLUMN_LIST.
    vec![
        value_text(&plan.id),
        value_text(&plan.name),
        Value::Text(serde_json::to_string(&plan.download_ids).unwrap_or_else(|_| "[]".to_owned())),
        value_i64(plan.starts_at),
        value_i64(plan.duration_minutes),
        value_text(plan.mode.as_str()),
        value_text(plan.strategy.as_str()),
        value_text(plan.end_action.as_str()),
        value_text(plan.status.as_str()),
        value_i64(plan.created_at),
        value_opt_i64(plan.ended_at),
    ]
}

/// Mirrors the TypeScript mapper: a plan whose persisted fields are invalid is
/// skipped (returns `None`) rather than materialised half-populated.
fn row_to_queue_plan(row: &Row<'_>) -> Option<QueuePlan> {
    let id = col_text(row, "id", "");
    let name = col_text(row, "name", "");

    let download_ids = match raw_value(row, "download_ids") {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .and_then(|value| {
                let array = value.as_array()?;
                array
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            }),
        _ => None,
    };

    let mode = QueuePlanMode::parse(&col_text(row, "mode", "window"));
    let strategy = QueuePlanStrategy::parse(&col_text(row, "strategy", ""));
    let end_action = QueuePlanEndAction::parse(&col_text(row, "end_action", ""));
    let status = QueuePlanStatus::parse(&col_text(row, "status", ""));

    let (Some(download_ids), Some(mode), Some(strategy), Some(end_action), Some(status)) =
        (download_ids, mode, strategy, end_action, status)
    else {
        tracing::warn!(id, "Skipping queue plan with invalid persisted fields");
        return None;
    };
    if id.is_empty() || name.is_empty() {
        tracing::warn!("Skipping queue plan with empty identity");
        return None;
    }

    Some(QueuePlan {
        id,
        name,
        download_ids,
        starts_at: col_i64(row, "starts_at", 0),
        duration_minutes: col_i64(row, "duration_minutes", 0),
        mode,
        strategy,
        end_action,
        status,
        created_at: col_i64(row, "created_at", 0),
        ended_at: col_opt_i64(row, "ended_at"),
    })
}

pub struct QueuePlanRepository<'a> {
    db: &'a Database,
}

impl<'a> QueuePlanRepository<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    pub fn insert(&self, plan: &QueuePlan) -> DbResult<()> {
        self.db.execute(
            &format!(
                "INSERT INTO queue_plans ({}) VALUES ({})",
                column_list(QUEUE_PLAN_COLUMN_LIST),
                placeholders(QUEUE_PLAN_COLUMN_LIST)
            ),
            rusqlite::params_from_iter(queue_plan_params(plan)),
        )?;
        Ok(())
    }

    /// Invalid persisted plans are skipped, matching the TypeScript behaviour.
    pub fn get(&self, id: &str) -> DbResult<Option<QueuePlan>> {
        Ok(self
            .db
            .query_one("SELECT * FROM queue_plans WHERE id = ?", [id], row_to_queue_plan)?
            .flatten())
    }

    pub fn list(&self) -> DbResult<Vec<QueuePlan>> {
        Ok(self
            .db
            .query_all(
                "SELECT * FROM queue_plans ORDER BY starts_at DESC, created_at DESC, id DESC",
                [],
                row_to_queue_plan,
            )?
            .into_iter()
            .flatten()
            .collect())
    }

    pub fn update_status(
        &self,
        id: &str,
        status: QueuePlanStatus,
        ended_at: Option<i64>,
    ) -> DbResult<()> {
        self.db.execute(
            "UPDATE queue_plans SET status = ?, ended_at = ? WHERE id = ?",
            rusqlite::params![status.as_str(), ended_at, id],
        )?;
        Ok(())
    }

    pub fn remove(&self, id: &str) -> DbResult<()> {
        self.db.execute("DELETE FROM queue_plans WHERE id = ?", [id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::test_support::TempDir;
    use crate::schema::migrate;
    use serde::{Deserialize, Serialize};

    fn test_db(tag: &str) -> (TempDir, Database) {
        let dir = TempDir::new(tag);
        let db = Database::open(dir.db_path()).expect("open test database");
        migrate(&db).expect("migrate test database");
        (dir, db)
    }

    fn sample_download(id: &str) -> Download {
        Download {
            id: id.to_owned(),
            url: format!("https://example.test/{id}.bin"),
            final_url: Some(format!("https://cdn.example.test/{id}.bin")),
            filename: format!("{id}.bin"),
            temp_path: format!("C:/downloads/{id}.bin.mothpart"),
            final_path: None,
            file_size: 4096,
            accept_ranges: true,
            etag: Some("\"abc123\"".to_owned()),
            last_modified: Some("Wed, 21 Oct 2015 07:28:00 GMT".to_owned()),
            content_type: Some("application/octet-stream".to_owned()),
            category: DownloadCategory::Archive,
            status: DownloadStatus::Queued,
            downloaded_bytes: 0,
            expected_checksum: Some(ChecksumSpec {
                algorithm: ChecksumAlgorithm::Sha256,
                value: "deadbeef".to_owned(),
            }),
            computed_checksum: None,
            priority: 0,
            retry_count: 0,
            max_retries: 5,
            error_code: None,
            error_message: None,
            speed_limit: Some(1024),
            upload_speed_limit: None,
            torrent_files: Some(vec![0, 2]),
            quota_bytes: Some(1_000_000),
            scheduled_start_at: None,
            connections: Some(4),
            headers: BTreeMap::from([("User-Agent".to_owned(), "Moth".to_owned())]),
            media_format: Some("video".to_owned()),
            video_quality: Some(1080),
            audio_format: Some("mp3".to_owned()),
            subtitle_languages: vec!["en".to_owned(), "es".to_owned()],
            destination: Some("C:/downloads".to_owned()),
            created_at: 1_000,
            updated_at: 1_000,
            started_at: None,
            completed_at: None,
        }
    }

    fn sample_chunk(download_id: &str, index: u32) -> Chunk {
        Chunk {
            id: format!("{download_id}-{index}"),
            download_id: download_id.to_owned(),
            index,
            start: u64::from(index) * 100,
            end: u64::from(index) * 100 + 99,
            size: 100,
            status: ChunkStatus::Pending,
            bytes_written: 0,
            attempts: 0,
            last_error: None,
            checksum: None,
            updated_at: 500,
        }
    }

    #[test]
    fn download_crud_round_trip() {
        let (_dir, db) = test_db("repo-download-crud");
        let repo = DownloadRepository::new(&db);
        let original = sample_download("dl-1");

        repo.insert(&original).unwrap();
        let loaded = repo.get("dl-1").unwrap().expect("row present");
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&original).unwrap()
        );

        repo.update(
            "dl-1",
            &DownloadPatch::new()
                .status(DownloadStatus::Downloading)
                .downloaded_bytes(512)
                .error(Some(ErrorCode::Timeout), Some("slow server"))
                .final_path(Some("C:/downloads/dl-1.bin")),
        )
        .unwrap();

        let updated = repo.get("dl-1").unwrap().unwrap();
        assert_eq!(updated.status, DownloadStatus::Downloading);
        assert_eq!(updated.downloaded_bytes, 512);
        assert_eq!(updated.error_code, Some(ErrorCode::Timeout));
        assert_eq!(updated.error_message.as_deref(), Some("slow server"));
        assert_eq!(updated.final_path.as_deref(), Some("C:/downloads/dl-1.bin"));

        // Clearing a nullable column really writes NULL.
        repo.update("dl-1", &DownloadPatch::new().error(None, None))
            .unwrap();
        let cleared = repo.get("dl-1").unwrap().unwrap();
        assert_eq!(cleared.error_code, None);
        assert_eq!(cleared.error_message, None);

        repo.remove("dl-1").unwrap();
        assert!(repo.get("dl-1").unwrap().is_none());
    }

    #[test]
    fn download_patch_round_trips_media_shape_and_clears_torrent_selection() {
        let (_dir, db) = test_db("repo-download-media-shape");
        let repo = DownloadRepository::new(&db);
        repo.insert(&sample_download("dl-media")).unwrap();

        repo.update(
            "dl-media",
            &DownloadPatch::new()
                .media_format(Some("audio"))
                .video_quality(Some(480))
                .audio_format(Some("source"))
                .subtitle_languages(Some(&["de".to_owned(), "fr".to_owned()]))
                .destination(Some("D:/elsewhere")),
        )
        .unwrap();

        let loaded = repo.get("dl-media").unwrap().unwrap();
        assert_eq!(loaded.media_format.as_deref(), Some("audio"));
        assert_eq!(loaded.video_quality, Some(480));
        assert_eq!(loaded.audio_format.as_deref(), Some("source"));
        assert_eq!(loaded.subtitle_languages, vec!["de".to_owned(), "fr".to_owned()]);
        assert_eq!(loaded.destination.as_deref(), Some("D:/elsewhere"));

        // Clearing the torrent selection writes NULL, which means all files.
        assert_eq!(loaded.torrent_files, Some(vec![0, 2]));
        repo.update("dl-media", &DownloadPatch::new().clear_torrent_selection())
            .unwrap();
        assert_eq!(repo.get("dl-media").unwrap().unwrap().torrent_files, None);

        // Cleared media columns read back as their defensive defaults.
        repo.update(
            "dl-media",
            &DownloadPatch::new()
                .media_format(None)
                .video_quality(None)
                .audio_format(None)
                .subtitle_languages(None)
                .destination(None),
        )
        .unwrap();
        let cleared = repo.get("dl-media").unwrap().unwrap();
        assert_eq!(cleared.media_format, None);
        assert_eq!(cleared.video_quality, None);
        assert_eq!(cleared.audio_format, None);
        assert!(cleared.subtitle_languages.is_empty());
        assert_eq!(cleared.destination, None);
    }

    #[test]
    fn corrupt_subtitle_json_falls_back_to_an_empty_list() {
        let (_dir, db) = test_db("repo-download-subtitles-corrupt");
        let repo = DownloadRepository::new(&db);
        repo.insert(&sample_download("dl-bad-subtitles")).unwrap();
        db.execute(
            "UPDATE downloads SET subtitle_languages = ? WHERE id = ?",
            rusqlite::params!["{\"not\":\"an array\"}", "dl-bad-subtitles"],
        )
        .unwrap();

        let stored = repo.get("dl-bad-subtitles").unwrap().unwrap();
        assert!(stored.subtitle_languages.is_empty());
    }

    #[test]
    fn download_upsert_preserves_created_at() {
        let (_dir, db) = test_db("repo-download-upsert");
        let repo = DownloadRepository::new(&db);
        let mut download = sample_download("dl-upsert");
        repo.insert(&download).unwrap();

        download.status = DownloadStatus::Completed;
        download.created_at = 9_999; // must not overwrite the original
        download.updated_at = 2_000;
        repo.upsert(&download).unwrap();

        let loaded = repo.get("dl-upsert").unwrap().unwrap();
        assert_eq!(loaded.status, DownloadStatus::Completed);
        assert_eq!(loaded.created_at, 1_000);
        assert_eq!(loaded.updated_at, 2_000);
    }

    #[test]
    fn download_list_orders_by_priority_then_created_at() {
        let (_dir, db) = test_db("repo-download-list");
        let repo = DownloadRepository::new(&db);

        let mut second = sample_download("b");
        second.priority = 1;
        second.created_at = 10;
        let mut first = sample_download("a");
        first.priority = 0;
        first.created_at = 20;
        let mut third = sample_download("c");
        third.priority = 0;
        third.created_at = 5;

        repo.insert(&second).unwrap();
        repo.insert(&first).unwrap();
        repo.insert(&third).unwrap();

        let ids: Vec<String> = repo.list().unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(ids, vec!["c", "a", "b"]);
    }

    #[test]
    fn download_list_by_status_filters_and_handles_empty() {
        let (_dir, db) = test_db("repo-download-status");
        let repo = DownloadRepository::new(&db);

        let mut queued = sample_download("queued");
        queued.status = DownloadStatus::Queued;
        let mut failed = sample_download("failed");
        failed.status = DownloadStatus::Failed;
        repo.insert(&queued).unwrap();
        repo.insert(&failed).unwrap();

        assert!(repo.list_by_status(&[]).unwrap().is_empty());
        let failed_only = repo.list_by_status(&[DownloadStatus::Failed]).unwrap();
        assert_eq!(failed_only.len(), 1);
        assert_eq!(failed_only[0].id, "failed");
        assert_eq!(
            repo.list_by_status(&[DownloadStatus::Queued, DownloadStatus::Failed])
                .unwrap()
                .len(),
            2
        );
        assert_eq!(repo.count_by_status(&[DownloadStatus::Failed]).unwrap(), 1);
        assert_eq!(repo.count_by_status(&[]).unwrap(), 0);
    }

    #[test]
    fn download_apply_order_and_totals() {
        let (_dir, db) = test_db("repo-download-order");
        let repo = DownloadRepository::new(&db);
        for id in ["a", "b", "c"] {
            repo.insert(&sample_download(id)).unwrap();
        }
        repo.apply_order(&["c".to_owned(), "a".to_owned(), "b".to_owned()])
            .unwrap();
        let ids: Vec<String> = repo.list().unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(ids, vec!["c", "a", "b"]);

        let mut done = sample_download("done");
        done.status = DownloadStatus::Completed;
        done.downloaded_bytes = 1234;
        repo.insert(&done).unwrap();
        assert_eq!(repo.total_downloaded_bytes().unwrap(), 1234);
    }

    #[test]
    fn download_remove_many_deletes_all_rows() {
        let (_dir, db) = test_db("repo-download-remove-many");
        let repo = DownloadRepository::new(&db);
        for id in ["a", "b", "c"] {
            repo.insert(&sample_download(id)).unwrap();
        }
        let removed = repo
            .remove_many(&["a".to_owned(), "c".to_owned()])
            .unwrap();
        assert_eq!(removed.len(), 2);
        let ids: Vec<String> = repo.list().unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(ids, vec!["b"]);
        assert!(repo.remove_many(&[]).unwrap().is_empty());
    }

    #[test]
    fn download_transaction_rolls_back_a_failed_patch() {
        let (_dir, db) = test_db("repo-download-rollback");
        let repo = DownloadRepository::new(&db);
        repo.insert(&sample_download("tx")).unwrap();

        let result: DbResult<()> = db.transaction(|tx| {
            DownloadRepository { db: tx }
                .update("tx", &DownloadPatch::new().status(DownloadStatus::Failed))?;
            Err(DbError::Closed)
        });
        assert!(result.is_err());

        let loaded = repo.get("tx").unwrap().unwrap();
        assert_eq!(loaded.status, DownloadStatus::Queued);
    }

    #[test]
    fn chunks_replace_all_replaces_the_map() {
        let (_dir, db) = test_db("repo-chunks-replace");
        let downloads = DownloadRepository::new(&db);
        let chunks = ChunkRepository::new(&db);
        downloads.insert(&sample_download("dl")).unwrap();

        chunks
            .replace_all(
                "dl",
                &[
                    sample_chunk("dl", 0),
                    sample_chunk("dl", 1),
                    sample_chunk("dl", 2),
                ],
            )
            .unwrap();
        assert_eq!(chunks.list_by_download("dl").unwrap().len(), 3);

        let mut replacement = sample_chunk("dl", 0);
        replacement.size = 50;
        chunks
            .replace_all("dl", &[replacement, sample_chunk("dl", 1)])
            .unwrap();

        let listed = chunks.list_by_download("dl").unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].size, 50);
        assert_eq!(listed[1].index, 1);
    }

    #[test]
    fn chunk_insert_conflict_preserves_retry_bookkeeping() {
        let (_dir, db) = test_db("repo-chunks-conflict");
        DownloadRepository::new(&db)
            .insert(&sample_download("dl"))
            .unwrap();
        let chunks = ChunkRepository::new(&db);

        let mut chunk = sample_chunk("dl", 0);
        chunks.insert(&chunk).unwrap();
        chunks.mark_failed(&chunk.id, "boom").unwrap();

        chunk.status = ChunkStatus::Complete;
        chunks.insert(&chunk).unwrap();

        let stored = chunks.list_by_download("dl").unwrap().remove(0);
        assert_eq!(stored.attempts, 1, "attempts must survive re-insert");
        assert_eq!(stored.last_error.as_deref(), Some("boom"));
        assert_eq!(stored.status, ChunkStatus::Complete);
    }

    #[test]
    fn chunk_mark_complete_sets_full_size_and_checksum() {
        let (_dir, db) = test_db("repo-chunks-complete");
        DownloadRepository::new(&db)
            .insert(&sample_download("dl"))
            .unwrap();
        let chunks = ChunkRepository::new(&db);
        let chunk = sample_chunk("dl", 0);
        chunks.insert(&chunk).unwrap();

        chunks.mark_active(&chunk.id, 40).unwrap();
        chunks.mark_complete(&chunk.id, Some("digest")).unwrap();

        let stored = chunks.list_by_download("dl").unwrap().remove(0);
        assert_eq!(stored.status, ChunkStatus::Complete);
        assert_eq!(stored.bytes_written, stored.size);
        assert_eq!(stored.checksum.as_deref(), Some("digest"));
        assert_eq!(chunks.list_complete("dl").unwrap().len(), 1);
        assert!(chunks.list_pending("dl").unwrap().is_empty());
    }

    #[test]
    fn chunk_mark_failed_increments_attempts_and_truncates() {
        let (_dir, db) = test_db("repo-chunks-failed");
        DownloadRepository::new(&db)
            .insert(&sample_download("dl"))
            .unwrap();
        let chunks = ChunkRepository::new(&db);
        let chunk = sample_chunk("dl", 0);
        chunks.insert(&chunk).unwrap();

        let long_error = "é".repeat(3_000);
        chunks.mark_failed(&chunk.id, &long_error).unwrap();
        chunks.mark_failed(&chunk.id, "second").unwrap();

        let stored = chunks.list_by_download("dl").unwrap().remove(0);
        assert_eq!(stored.attempts, 2);
        assert_eq!(stored.status, ChunkStatus::Pending);
        assert_eq!(stored.last_error.as_deref(), Some("second"));
    }

    #[test]
    fn chunk_update_progress_and_batch() {
        let (_dir, db) = test_db("repo-chunks-progress");
        DownloadRepository::new(&db)
            .insert(&sample_download("dl"))
            .unwrap();
        let chunks = ChunkRepository::new(&db);
        for index in 0..3 {
            chunks.insert(&sample_chunk("dl", index)).unwrap();
        }

        chunks.update_progress("dl-0", 10).unwrap();
        chunks
            .update_progress_batch(&[
                ChunkProgressUpdate::new("dl-1", 20),
                ChunkProgressUpdate::new("dl-2", 30),
            ])
            .unwrap();
        chunks.update_progress_batch(&[]).unwrap();

        let written: Vec<u64> = chunks
            .list_by_download("dl")
            .unwrap()
            .into_iter()
            .map(|chunk| chunk.bytes_written)
            .collect();
        assert_eq!(written, vec![10, 20, 30]);
    }

    #[test]
    fn chunk_invalidate_all_resets_every_column() {
        let (_dir, db) = test_db("repo-chunks-invalidate");
        DownloadRepository::new(&db)
            .insert(&sample_download("dl"))
            .unwrap();
        let chunks = ChunkRepository::new(&db);
        let chunk = sample_chunk("dl", 0);
        chunks.insert(&chunk).unwrap();
        chunks.mark_complete(&chunk.id, Some("digest")).unwrap();

        chunks.invalidate_all("dl").unwrap();

        let stored = chunks.list_by_download("dl").unwrap().remove(0);
        assert_eq!(stored.status, ChunkStatus::Pending);
        assert_eq!(stored.bytes_written, 0);
        assert_eq!(stored.checksum, None);
        assert_eq!(stored.last_error, None);
    }

    #[test]
    fn chunk_invalidate_out_of_range_discards_the_tail() {
        let (_dir, db) = test_db("repo-chunks-range");
        DownloadRepository::new(&db)
            .insert(&sample_download("dl"))
            .unwrap();
        let chunks = ChunkRepository::new(&db);
        for index in 0..3 {
            chunks.insert(&sample_chunk("dl", index)).unwrap();
        }
        for index in 0..3 {
            chunks
                .mark_complete(&format!("dl-{index}"), None)
                .unwrap();
        }

        let changed = chunks.invalidate_out_of_range("dl", 200).unwrap();
        assert_eq!(changed, 1);

        let stored = chunks.list_by_download("dl").unwrap();
        assert_eq!(stored[0].status, ChunkStatus::Complete);
        assert_eq!(stored[1].status, ChunkStatus::Complete);
        assert_eq!(stored[2].status, ChunkStatus::Pending);
        assert_eq!(stored[2].bytes_written, 0);
    }

    #[test]
    fn chunk_stats_sums_completed_bytes() {
        let (_dir, db) = test_db("repo-chunks-stats");
        DownloadRepository::new(&db)
            .insert(&sample_download("dl"))
            .unwrap();
        let chunks = ChunkRepository::new(&db);
        for index in 0..3 {
            chunks.insert(&sample_chunk("dl", index)).unwrap();
        }
        chunks.mark_complete("dl-0", None).unwrap();
        chunks.mark_complete("dl-2", None).unwrap();

        let stats = chunks.stats("dl").unwrap();
        assert_eq!(stats.total, 3);
        assert_eq!(stats.complete, 2);
        assert_eq!(stats.bytes, 200);
        assert_eq!(chunks.stats("missing").unwrap(), ChunkStats::default());
    }

    #[test]
    fn foreign_key_cascades_chunks_and_media_from_download() {
        let (_dir, db) = test_db("repo-cascade");
        let downloads = DownloadRepository::new(&db);
        let chunks = ChunkRepository::new(&db);
        downloads.insert(&sample_download("dl")).unwrap();
        chunks.insert(&sample_chunk("dl", 0)).unwrap();
        chunks.insert(&sample_chunk("dl", 1)).unwrap();

        downloads.remove("dl").unwrap();

        assert!(chunks.list_by_download("dl").unwrap().is_empty());
    }

    #[test]
    fn foreign_key_rejects_orphan_chunk() {
        let (_dir, db) = test_db("repo-fk-orphan");
        let chunks = ChunkRepository::new(&db);
        assert!(chunks.insert(&sample_chunk("missing", 0)).is_err());
    }

    #[test]
    fn corrupt_download_row_falls_back_instead_of_panicking() {
        let (_dir, db) = test_db("repo-corrupt-download");
        let repo = DownloadRepository::new(&db);
        repo.insert(&sample_download("bad")).unwrap();

        db.execute_batch(
            "UPDATE downloads SET
               status = 'bogus-status',
               category = 'bogus-category',
               file_size = 'not-a-number',
               downloaded_bytes = x'00ff',
               accept_ranges = 'yes',
               expected_algorithm = 'rot13',
               expected_checksum = 'value',
               error_code = 'WAT',
               headers = '{not json',
               torrent_files = '[1, \"x\"]',
               max_retries = 'nope'
             WHERE id = 'bad'",
        )
        .unwrap();

        let loaded = repo.get("bad").unwrap().expect("row still maps");
        assert_eq!(loaded.status, DownloadStatus::Queued);
        assert_eq!(loaded.category, DownloadCategory::Other);
        assert_eq!(loaded.file_size, 0);
        assert_eq!(loaded.downloaded_bytes, 0);
        assert!(!loaded.accept_ranges);
        assert_eq!(loaded.expected_checksum, None);
        assert_eq!(loaded.error_code, None);
        assert!(loaded.headers.is_empty());
        assert_eq!(loaded.torrent_files, None);
        assert_eq!(loaded.max_retries, 5);
    }

    #[test]
    fn corrupt_chunk_row_falls_back_instead_of_panicking() {
        let (_dir, db) = test_db("repo-corrupt-chunk");
        DownloadRepository::new(&db)
            .insert(&sample_download("dl"))
            .unwrap();
        let chunks = ChunkRepository::new(&db);
        chunks.insert(&sample_chunk("dl", 0)).unwrap();

        db.execute_batch(
            "UPDATE chunks SET status = 'bogus', bytes_written = 'NaN', idx = 'nope',
                               attempts = x'00', checksum = x'00ff' WHERE id = 'dl-0'",
        )
        .unwrap();

        let stored = chunks.list_by_download("dl").unwrap().remove(0);
        assert_eq!(stored.status, ChunkStatus::Pending);
        assert_eq!(stored.bytes_written, 0);
        assert_eq!(stored.index, 0);
        assert_eq!(stored.attempts, 0);
        assert_eq!(stored.checksum, None);
    }

    #[test]
    fn settings_round_trip_raw_and_json() {
        let (_dir, db) = test_db("repo-settings");
        let settings = SettingsRepository::new(&db);
        assert_eq!(settings.get("missing").unwrap(), None);

        settings.set("theme", "midnight").unwrap();
        settings.set("theme", "dawn").unwrap();
        assert_eq!(settings.get("theme").unwrap().as_deref(), Some("dawn"));

        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Config {
            max_connections: u32,
            categories: BTreeMap<String, String>,
        }
        let config = Config {
            max_connections: 4,
            categories: BTreeMap::from([("video".to_owned(), "Videos".to_owned())]),
        };
        settings.set_json("config", &config).unwrap();
        assert_eq!(
            settings.get_json::<Config>("config").unwrap(),
            Some(config)
        );

        settings.set("broken", "{not json").unwrap();
        assert_eq!(settings.get_json::<Config>("broken").unwrap(), None);
        assert_eq!(settings.get_json::<Config>("missing").unwrap(), None);

        let mut many = BTreeMap::new();
        many.insert("a".to_owned(), "1".to_owned());
        many.insert("b".to_owned(), "2".to_owned());
        settings.set_many(&many).unwrap();
        settings.set_many(&BTreeMap::new()).unwrap();

        let all = settings.all().unwrap();
        assert_eq!(all.get("a").map(String::as_str), Some("1"));
        assert_eq!(all.get("b").map(String::as_str), Some("2"));
        assert_eq!(all.get("theme").map(String::as_str), Some("dawn"));
    }

    fn sample_plan(id: &str) -> QueuePlan {
        QueuePlan {
            id: id.to_owned(),
            name: format!("plan {id}"),
            download_ids: vec!["dl-1".to_owned(), "dl-2".to_owned()],
            starts_at: 10_000,
            duration_minutes: 30,
            mode: QueuePlanMode::Focus,
            strategy: QueuePlanStrategy::SmallestFirst,
            end_action: QueuePlanEndAction::Pause,
            status: QueuePlanStatus::Scheduled,
            created_at: 9_000,
            ended_at: None,
        }
    }

    #[test]
    fn queue_plan_round_trip() {
        let (_dir, db) = test_db("repo-plans");
        let repo = QueuePlanRepository::new(&db);
        let plan = sample_plan("p1");

        repo.insert(&plan).unwrap();
        assert_eq!(repo.get("p1").unwrap(), Some(plan.clone()));
        assert_eq!(repo.list().unwrap(), vec![plan.clone()]);

        repo.update_status("p1", QueuePlanStatus::Running, Some(11_000))
            .unwrap();
        let running = repo.get("p1").unwrap().unwrap();
        assert_eq!(running.status, QueuePlanStatus::Running);
        assert_eq!(running.ended_at, Some(11_000));

        repo.remove("p1").unwrap();
        assert_eq!(repo.get("p1").unwrap(), None);
    }

    #[test]
    fn queue_plan_list_orders_newest_start_first() {
        let (_dir, db) = test_db("repo-plans-order");
        let repo = QueuePlanRepository::new(&db);
        let mut older = sample_plan("older");
        older.starts_at = 100;
        let mut newer = sample_plan("newer");
        newer.starts_at = 200;
        repo.insert(&older).unwrap();
        repo.insert(&newer).unwrap();

        let ids: Vec<String> = repo.list().unwrap().into_iter().map(|p| p.id).collect();
        assert_eq!(ids, vec!["newer", "older"]);
    }

    #[test]
    fn queue_plan_with_invalid_json_is_skipped() {
        let (_dir, db) = test_db("repo-plans-invalid");
        let repo = QueuePlanRepository::new(&db);
        db.execute_batch(
            "INSERT INTO queue_plans
               (id, name, download_ids, starts_at, duration_minutes, mode, strategy, end_action, status, created_at)
             VALUES ('broken', 'broken', 'not-json', 0, 10, 'window', 'queue-order', 'pause', 'scheduled', 0)",
        )
        .unwrap();

        assert_eq!(repo.get("broken").unwrap(), None);
        assert!(repo.list().unwrap().is_empty());
    }

    #[test]
    fn queue_plan_enum_strings_round_trip() {
        for (value, raw) in [
            (QueuePlanStatus::Scheduled, "scheduled"),
            (QueuePlanStatus::Running, "running"),
            (QueuePlanStatus::Completed, "completed"),
            (QueuePlanStatus::Canceled, "canceled"),
        ] {
            assert_eq!(value.as_str(), raw);
            assert_eq!(QueuePlanStatus::parse(raw), Some(value));
        }
        assert_eq!(QueuePlanStatus::parse("bogus"), None);
        assert_eq!(QueuePlanMode::parse("focus"), Some(QueuePlanMode::Focus));
        assert_eq!(
            QueuePlanStrategy::parse("queue-order"),
            Some(QueuePlanStrategy::QueueOrder)
        );
        assert_eq!(
            QueuePlanEndAction::parse("continue"),
            Some(QueuePlanEndAction::Continue)
        );
    }
}
