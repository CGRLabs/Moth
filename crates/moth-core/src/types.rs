//! Core domain vocabulary, mirroring the TypeScript app's `src/shared/types.ts`.
//!
//! Serialized in camelCase because the renderer (and the persisted JSON in a
//! few columns) speaks the same shape as the original app.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub type DownloadId = String;
pub type ChunkId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    Queued,
    Connecting,
    Downloading,
    Paused,
    Verifying,
    Completed,
    Failed,
    Canceled,
    Scheduled,
    Review,
}

impl DownloadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Connecting => "connecting",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Verifying => "verifying",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
            Self::Scheduled => "scheduled",
            Self::Review => "review",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkStatus {
    Pending,
    Active,
    Complete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadCategory {
    Video,
    Audio,
    Document,
    Archive,
    Executable,
    Image,
    Installer,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    Network,
    Timeout,
    HttpClientError,
    HttpServerError,
    HttpTooManyRequests,
    RangeUnsupported,
    FileIo,
    DiskFull,
    ChecksumMismatch,
    Canceled,
    Paused,
    PreconditionFailed,
    Internal,
}

impl ErrorCode {
    /// The exact string stored in the `downloads.error_code` column.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Network => "NETWORK",
            Self::Timeout => "TIMEOUT",
            Self::HttpClientError => "HTTP_CLIENT_ERROR",
            Self::HttpServerError => "HTTP_SERVER_ERROR",
            Self::HttpTooManyRequests => "HTTP_TOO_MANY_REQUESTS",
            Self::RangeUnsupported => "RANGE_UNSUPPORTED",
            Self::FileIo => "FILE_IO",
            Self::DiskFull => "DISK_FULL",
            Self::ChecksumMismatch => "CHECKSUM_MISMATCH",
            Self::Canceled => "CANCELED",
            Self::Paused => "PAUSED",
            Self::PreconditionFailed => "PRECONDITION_FAILED",
            Self::Internal => "INTERNAL",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChecksumAlgorithm {
    Fast,
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChecksumSpec {
    pub algorithm: ChecksumAlgorithm,
    /// Lowercase hex digest.
    pub value: String,
}

/// What the HTTP layer learned while probing a URL.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteMetadata {
    pub final_url: String,
    pub size: Option<u64>,
    pub accept_ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub content_disposition: Option<String>,
    pub range_unsupported: bool,
}

/// Persisted per-download record. Mirrors the `downloads` table.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Download {
    pub id: DownloadId,
    pub url: String,
    pub final_url: Option<String>,
    pub filename: String,
    /// In-flight path; always suffixed `.mothpart`.
    pub temp_path: String,
    pub final_path: Option<String>,
    pub file_size: u64,
    pub accept_ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub category: DownloadCategory,
    pub status: DownloadStatus,
    pub downloaded_bytes: u64,
    pub expected_checksum: Option<ChecksumSpec>,
    pub computed_checksum: Option<String>,
    /// 0 = highest.
    pub priority: i64,
    pub retry_count: u32,
    pub max_retries: u32,
    pub error_code: Option<ErrorCode>,
    pub error_message: Option<String>,
    pub speed_limit: Option<u64>,
    pub upload_speed_limit: Option<u64>,
    pub torrent_files: Option<Vec<usize>>,
    pub quota_bytes: Option<u64>,
    pub scheduled_start_at: Option<i64>,
    pub connections: Option<u32>,
    pub headers: BTreeMap<String, String>,
    /// Requested media shape (`video` or `audio`) for a staged media row.
    pub media_format: Option<String>,
    /// Height cap requested for a media capture.
    pub video_quality: Option<u32>,
    /// Requested audio output (`source` or `mp3`).
    pub audio_format: Option<String>,
    /// Subtitle languages to save as sidecar files.
    pub subtitle_languages: Vec<String>,
    /// Destination the user asked for, kept so a review round-trip can
    /// return it even though the transfer path is resolved separately.
    pub destination: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
}

/// Persisted piece record. Mirrors the `chunks` table.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Chunk {
    pub id: ChunkId,
    pub download_id: DownloadId,
    pub index: u32,
    /// Inclusive start offset in the final file.
    pub start: u64,
    /// Inclusive end offset in the final file.
    pub end: u64,
    pub size: u64,
    pub status: ChunkStatus,
    /// Bytes durably written for this chunk; 0 when pending.
    pub bytes_written: u64,
    pub attempts: u32,
    pub last_error: Option<String>,
    pub checksum: Option<String>,
    pub updated_at: i64,
}

/// What the caller asks the engine to download.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AddDownloadRequest {
    pub url: String,
    pub filename: Option<String>,
    pub category: Option<DownloadCategory>,
    pub destination: Option<String>,
    pub expected_checksum: Option<String>,
    pub checksum_algorithm: Option<ChecksumAlgorithm>,
    pub speed_limit: Option<u64>,
    pub upload_speed_limit: Option<u64>,
    pub torrent_files: Option<Vec<usize>>,
    /// Clears the persisted torrent selection. `torrent_files: None` keeps
    /// its existing meaning ("all files" on add, "keep current" on
    /// configure), so going back to all files needs this explicit flag.
    pub clear_torrent_selection: bool,
    pub scheduled_start_at: Option<i64>,
    pub connections: Option<u32>,
    pub headers: BTreeMap<String, String>,
    /// Requested media shape for page-URL grabs: `video` or `audio`.
    pub format: Option<String>,
    /// Maximum video height requested for media-page captures.
    pub video_quality: Option<u32>,
    /// Audio output choice for audio-page grabs: `source` or `mp3`.
    pub audio_format: Option<String>,
    /// Optional subtitle languages to save as sidecar files.
    pub subtitle_languages: Vec<String>,
    /// Base64 `.torrent` bytes for an imported file. Only used with a
    /// BitTorrent source URL; the engine stages it in the managed sidecar.
    #[serde(default)]
    pub torrent_metainfo: Option<String>,
}

/// Everything the UI needs to draw a row.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadSnapshot {
    #[serde(flatten)]
    pub download: Download,
    pub speed: u64,
    pub eta: Option<u64>,
    pub chunks_complete: usize,
    pub chunks_total: usize,
    pub chunk_bitmap: Vec<u8>,
}

/// One file inside a BitTorrent download, for the file-selection UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TorrentFileView {
    /// Engine file index used by the selection.
    pub index: usize,
    /// Relative path inside the torrent, `/`-separated.
    pub name: String,
    pub size: u64,
    /// Verified bytes for this file, when the engine can report them.
    pub downloaded: u64,
    /// Whether the persisted selection includes this file.
    pub wanted: bool,
    /// 1 for a wanted file, 0 for a skipped one.
    pub priority: u8,
}

/// What the app thinks a pasted URL is, before any download starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewKind {
    Direct,
    Page,
    Torrent,
}

/// Whether a direct HTTP source can be resumed without mixing versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResumeSupport {
    Safe,
    Restart,
    Unknown,
}

/// The Add-dialog card for one URL. Mirrors the TypeScript
/// `PreviewDownloadResult`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    pub kind: PreviewKind,
    /// Final URL after redirects (the input when nothing redirected).
    pub final_url: String,
    pub host: String,
    /// Suggested filename; a page has no title yet, so it is URL-derived.
    pub filename: String,
    /// Total size in bytes, when the server discloses it.
    pub file_size: Option<u64>,
    pub content_type: Option<String>,
    pub accept_ranges: bool,
    pub resume_support: ResumeSupport,
    pub category: DownloadCategory,
    /// True when the probe failed or disclosed nothing; the dialog may still
    /// queue the URL, it just cannot describe it.
    pub undetermined: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineStats {
    pub active_downloads: usize,
    pub queued_downloads: usize,
    pub completed_downloads: usize,
    pub failed_downloads: usize,
    pub total_speed: u64,
    pub session_bytes: u64,
    pub global_speed_limit: Option<u64>,
    pub uptime_ms: u64,
}

/// Settings the transfer core needs. The full app settings grow later.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferSettings {
    pub download_directory: PathBuf,
    pub auto_categorize: bool,
    pub category_folders: BTreeMap<DownloadCategory, String>,
    pub global_speed_limit: Option<u64>,
    pub max_concurrent_downloads: usize,
    pub default_connections: u32,
    pub chunk_size: u64,
    pub max_retries: u32,
    pub verify_checksums: bool,
}

impl Default for TransferSettings {
    fn default() -> Self {
        Self {
            download_directory: PathBuf::new(),
            auto_categorize: true,
            category_folders: BTreeMap::new(),
            global_speed_limit: None,
            max_concurrent_downloads: 3,
            default_connections: 4,
            chunk_size: 2 * 1024 * 1024,
            max_retries: 5,
            verify_checksums: true,
        }
    }
}
