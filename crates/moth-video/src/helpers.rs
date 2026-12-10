//! Download-on-demand helper binaries.
//!
//! yt-dlp (the page resolver/transferrer) and FFmpeg (transcoding, muxing,
//! validation) are fetched into `<userData>/bin` (or the configured helper
//! directory) on first use, pinned by version, verified against a digest
//! pinned in this source tree or the vendor's published checksum file, and
//! only then written and executed.
//!
//! Every failure names the manual fallback: the vendor page and the exact
//! destination path. A helper with no available checksum is refused, never
//! trusted.
//!
//! Network and process access are injected ([`HelperSource`],
//! [`ProcessRunner`]) so no test performs a live download or spawn.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use md5::Md5;
use moth_core::{EngineError, ErrorCode};
use moth_net::{FileRequest, HttpClient};
use sha2::{Digest, Sha256};

use crate::extract::{ExtractOptions, extract_ffmpeg_archive, verify_ffmpeg_binary};
use crate::paths::{ensure_dir, make_executable, path_exists, promote_staged, resolve_within};
use crate::process::{ProcessRunner, StdProcessRunner};

/// Directory under user-data that holds the helpers.
pub const HELPER_BIN_DIR_NAME: &str = "bin";
/// Cap on a single response body while fetching a helper (300 MiB).
pub const HELPER_DOWNLOAD_CAP_BYTES: usize = 300 * 1024 * 1024;
/// Cap on a vendor checksum file; real ones are a few hundred bytes.
pub const HELPER_CHECKSUM_CAP_BYTES: usize = 64 * 1024;
pub const HELPER_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const VERIFY_TIMEOUT: Duration = Duration::from_secs(15);

/// Official yt-dlp release page (also the manual fallback for every OS).
pub const YT_DLP_RELEASES_PAGE: &str = "https://github.com/yt-dlp/yt-dlp/releases";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperPlatform {
    Windows,
    MacOs,
    Linux,
}

impl HelperPlatform {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperKind {
    YtDlp,
    Ffmpeg,
}

impl HelperKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::YtDlp => "yt-dlp",
            Self::Ffmpeg => "ffmpeg",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperChecksumAlgorithm {
    Sha256,
    Md5,
}

/// Vendor-published checksum file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperChecksumSource {
    pub url: String,
    pub algorithm: HelperChecksumAlgorithm,
    /// Entry name to select when the checksum file lines carry file names.
    pub entry: Option<String>,
}

/// A pinned helper artefact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperAsset {
    /// File name of the binary (or archive) on disk.
    pub file_name: String,
    /// Where to fetch it for the pinned version.
    pub url: String,
    /// SHA-256 digest pinned in code, when the exact artefact is known.
    pub sha256: Option<String>,
    /// Fallback when the artefact is a rolling build.
    pub vendor_checksum: Option<HelperChecksumSource>,
    /// Vendor page where the user can fetch the binary by hand.
    pub manual_page: String,
}

/// An FFmpeg archive plus the binary name inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegAsset {
    pub helper: HelperAsset,
    pub binary_name: String,
}

/// SHA-256 digests copied from each yt-dlp release's `SHA2-256SUMS`.
const YT_DLP_PINNED_SHA256: &[(&str, &[(&str, &str)])] = &[(
    "2026.08.19",
    &[
        (
            "yt-dlp",
            "1fa6733c37ea6fb51c99ad8fe785e7b7e5f3246c9b980230329d4fb72ed8d4d6",
        ),
        (
            "yt-dlp.exe",
            "66674953fe251b89f4d08c5f0e35e0728679bd67ab3d7d05c0562af101dd3e7a",
        ),
        (
            "yt-dlp_macos",
            "0f192b7ec147ab6288885d6351d9ab67367640029b4377576ef46dd79cf7b202",
        ),
    ],
)];

/// evermeet.cx publishes GPG signatures but no checksum file, so the macOS
/// ZIP is pinned by hand per version label.
const FFMPEG_MACOS_PINNED_SHA256: &[(&str, &str)] = &[(
    "7.1",
    "5a1303c7babaffff3c32c141ff49c7f44bd3b3b3e7dcea992fd7d04b6558ef43",
)];

fn lookup<'a>(table: &'a [(&str, &'a str)], key: &str) -> Option<&'a str> {
    table
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, value)| *value)
}

fn pinned_yt_dlp(version: &str, file_name: &str) -> Option<String> {
    YT_DLP_PINNED_SHA256
        .iter()
        .find(|(candidate, _)| *candidate == version)
        .and_then(|(_, entries)| {
            entries
                .iter()
                .find(|(name, _)| *name == file_name)
                .map(|(_, digest)| (*digest).to_string())
        })
}

fn yt_dlp_url(version: &str, asset: &str) -> String {
    format!("https://github.com/yt-dlp/yt-dlp/releases/download/{version}/{asset}")
}

/// Standalone resolver binary per OS. Ships as a single file, no extraction.
pub fn yt_dlp_asset_for(platform: HelperPlatform, version: &str) -> HelperAsset {
    let file_name = match platform {
        HelperPlatform::Windows => "yt-dlp.exe",
        HelperPlatform::MacOs => "yt-dlp_macos",
        HelperPlatform::Linux => "yt-dlp",
    };
    HelperAsset {
        file_name: file_name.to_string(),
        url: yt_dlp_url(version, file_name),
        sha256: pinned_yt_dlp(version, file_name),
        vendor_checksum: Some(HelperChecksumSource {
            url: yt_dlp_url(version, "SHA2-256SUMS"),
            algorithm: HelperChecksumAlgorithm::Sha256,
            entry: Some(file_name.to_string()),
        }),
        manual_page: YT_DLP_RELEASES_PAGE.to_string(),
    }
}

/// Official FFmpeg builds per OS (never a fork, always the vendor build).
pub fn ffmpeg_asset_for(platform: HelperPlatform, version: &str) -> FfmpegAsset {
    match platform {
        HelperPlatform::Windows => FfmpegAsset {
            // Gyan's release-essentials ZIP is versioned by build date, not a
            // stable version string, so the digest comes from the file the
            // vendor republishes with every build.
            helper: HelperAsset {
                file_name: "ffmpeg-release-essentials.zip".to_string(),
                url: "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip"
                    .to_string(),
                sha256: None,
                vendor_checksum: Some(HelperChecksumSource {
                    url: "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip.sha256"
                        .to_string(),
                    algorithm: HelperChecksumAlgorithm::Sha256,
                    entry: None,
                }),
                manual_page: "https://www.gyan.dev/ffmpeg/builds/".to_string(),
            },
            binary_name: "ffmpeg.exe".to_string(),
        },
        HelperPlatform::MacOs => FfmpegAsset {
            helper: HelperAsset {
                file_name: format!("ffmpeg-{version}.zip"),
                url: format!("https://evermeet.cx/ffmpeg/ffmpeg-{version}.zip"),
                sha256: lookup(FFMPEG_MACOS_PINNED_SHA256, version).map(str::to_string),
                vendor_checksum: None,
                manual_page: "https://evermeet.cx/ffmpeg/".to_string(),
            },
            binary_name: "ffmpeg".to_string(),
        },
        HelperPlatform::Linux => FfmpegAsset {
            // johnvansickle's static build is one stable URL for latest
            // release, with an .md5 file republished alongside each build.
            helper: HelperAsset {
                file_name: "ffmpeg-release-amd64-static.tar.xz".to_string(),
                url: "https://johnvansickle.com/ffmpeg/releases/ffmpeg-release-amd64-static.tar.xz"
                    .to_string(),
                sha256: None,
                vendor_checksum: Some(HelperChecksumSource {
                    url: "https://johnvansickle.com/ffmpeg/releases/ffmpeg-release-amd64-static.tar.xz.md5"
                        .to_string(),
                    algorithm: HelperChecksumAlgorithm::Md5,
                    entry: Some("ffmpeg-release-amd64-static.tar.xz".to_string()),
                }),
                manual_page: "https://johnvansickle.com/ffmpeg/".to_string(),
            },
            binary_name: "ffmpeg".to_string(),
        },
    }
}

// ---------------------------------------------------------------------------
// Downloads
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperProgress {
    pub asset: HelperKind,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

pub type HelperProgressCallback = Arc<dyn Fn(HelperProgress) + Send + Sync>;

/// One helper fetch.
pub struct HelperFetch<'a> {
    pub url: &'a str,
    pub asset: HelperKind,
    pub max_bytes: usize,
    pub on_progress: Option<HelperProgressCallback>,
}

/// Injectable HTTP boundary for helper downloads.
pub trait HelperSource: Send + Sync {
    fn fetch(
        &self,
        request: HelperFetch<'_>,
    ) -> impl std::future::Future<Output = Result<Vec<u8>, EngineError>> + Send;
}

/// Real helper source backed by the project's HTTP transport.
pub struct HttpHelperSource {
    client: HttpClient,
}

impl HttpHelperSource {
    pub fn new() -> Result<Self, EngineError> {
        Ok(Self {
            client: HttpClient::new()?,
        })
    }
}

impl HelperSource for HttpHelperSource {
    async fn fetch(&self, request: HelperFetch<'_>) -> Result<Vec<u8>, EngineError> {
        let HelperFetch {
            url,
            asset,
            max_bytes,
            on_progress,
        } = request;
        let work = async {
            let response = self.client.open_file(FileRequest::new(url)).await?;
            let total = (response.content_length > 0).then_some(response.content_length);
            if let Some(total) = total {
                if total > max_bytes as u64 {
                    return Err(EngineError::new(
                        ErrorCode::Internal,
                        format!(
                            "The helper download for {} is implausibly large",
                            asset.as_str()
                        ),
                    ));
                }
            }
            let mut body = response.body;
            let mut bytes = Vec::new();
            while let Some(chunk) = body.next_chunk().await {
                let chunk = chunk?;
                if bytes.len() + chunk.len() > max_bytes {
                    return Err(EngineError::new(
                        ErrorCode::Internal,
                        format!(
                            "The helper download for {} exceeded its size cap",
                            asset.as_str()
                        ),
                    ));
                }
                bytes.extend_from_slice(&chunk);
                if let Some(callback) = &on_progress {
                    callback(HelperProgress {
                        asset,
                        downloaded_bytes: bytes.len() as u64,
                        total_bytes: total,
                    });
                }
            }
            Ok(bytes)
        };
        tokio::time::timeout(HELPER_DOWNLOAD_TIMEOUT, work)
            .await
            .map_err(|_| {
                EngineError::new(
                    ErrorCode::Timeout,
                    format!("Fetching the {} helper timed out", asset.as_str()),
                )
                .retryable(true)
            })?
    }
}

// ---------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
pub struct EnsureHelpersOptions {
    /// App user-data directory; `bin/` lives underneath it by default.
    pub user_data_dir: PathBuf,
    /// Absolute override (the `helperDir` setting); `None`/empty = default.
    pub helper_dir: Option<PathBuf>,
    pub yt_dlp_version: String,
    pub ffmpeg_version: String,
    pub on_progress: Option<HelperProgressCallback>,
    /// Defaults to the host platform.
    pub platform: Option<HelperPlatform>,
    /// PATH entries to search for a system FFmpeg. Defaults to the real PATH.
    pub path_dirs: Option<Vec<PathBuf>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperPaths {
    pub bin_dir: PathBuf,
    pub yt_dlp_path: PathBuf,
    pub ffmpeg_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtDlpHelperPath {
    pub bin_dir: PathBuf,
    pub yt_dlp_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegHelperPath {
    pub bin_dir: PathBuf,
    pub ffmpeg_path: PathBuf,
}

fn validate_version(label: &str, value: &str) -> Result<(), EngineError> {
    let valid = !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'));
    if valid {
        Ok(())
    } else {
        Err(EngineError::new(
            ErrorCode::Internal,
            format!("Invalid helper configuration - {label} must be a plain version label"),
        ))
    }
}

/// Resolves the helper directory: user-data `bin/` by default, or an
/// absolute override. Every path is contained with [`resolve_within`].
pub fn resolve_bin_dir(
    user_data_dir: &Path,
    helper_dir: Option<&Path>,
) -> Result<PathBuf, EngineError> {
    match helper_dir.filter(|dir| !dir.as_os_str().is_empty()) {
        Some(dir) => {
            if !dir.is_absolute() {
                return Err(EngineError::new(
                    ErrorCode::Internal,
                    "The helper directory override must be an absolute path",
                ));
            }
            resolve_within(dir, ".")
        }
        None => resolve_within(user_data_dir, HELPER_BIN_DIR_NAME),
    }
}

/// Extracts one digest from a vendor checksum file.
///
/// Line shapes vary: GNU sums (`<digest>  <name>`), a bare digest, and an
/// optional `*` binary marker. A named entry must match when requested; a bare
/// digest is accepted because there is nothing to disagree with.
pub fn parse_checksum_file(
    text: &str,
    algorithm: HelperChecksumAlgorithm,
    entry: Option<&str>,
) -> Option<String> {
    let length = match algorithm {
        HelperChecksumAlgorithm::Sha256 => 64,
        HelperChecksumAlgorithm::Md5 => 32,
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(digest) = parts.next() else {
            continue;
        };
        if digest.len() != length || !digest.chars().all(|ch| ch.is_ascii_hexdigit()) {
            continue;
        }
        let name = parts.next().map(|name| name.trim_start_matches('*'));
        if let (Some(entry), Some(name)) = (entry, name) {
            if name != entry {
                continue;
            }
        }
        return Some(digest.to_ascii_lowercase());
    }
    None
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex(&digest)
}

fn md5_hex(bytes: &[u8]) -> String {
    let digest = Md5::digest(bytes);
    hex(&digest)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn verify_digest(
    bytes: &[u8],
    algorithm: HelperChecksumAlgorithm,
    expected: &str,
    asset: &HelperAsset,
) -> Result<(), EngineError> {
    let actual = match algorithm {
        HelperChecksumAlgorithm::Sha256 => sha256_hex(bytes),
        HelperChecksumAlgorithm::Md5 => md5_hex(bytes),
    };
    if actual.eq_ignore_ascii_case(expected) {
        return Ok(());
    }
    Err(EngineError::new(
        ErrorCode::ChecksumMismatch,
        format!(
            "The downloaded helper failed checksum verification ({}); it was discarded. Fetch it by hand from {}.",
            asset.file_name, asset.manual_page
        ),
    ))
}

async fn verify_helper<S: HelperSource>(
    source: &S,
    bytes: &[u8],
    asset: &HelperAsset,
    kind: HelperKind,
) -> Result<(), EngineError> {
    if let Some(expected) = &asset.sha256 {
        return verify_digest(bytes, HelperChecksumAlgorithm::Sha256, expected, asset);
    }
    if let Some(vendor) = &asset.vendor_checksum {
        let text = source
            .fetch(HelperFetch {
                url: &vendor.url,
                asset: kind,
                max_bytes: HELPER_CHECKSUM_CAP_BYTES,
                on_progress: None,
            })
            .await?;
        let text = String::from_utf8_lossy(&text);
        let expected = parse_checksum_file(&text, vendor.algorithm, vendor.entry.as_deref())
            .ok_or_else(|| {
                EngineError::new(
                    ErrorCode::ChecksumMismatch,
                    format!(
                        "The vendor checksum file did not list {}; refusing to run an unverified helper. Fetch it by hand from {}.",
                        vendor.entry.as_deref().unwrap_or(&asset.file_name),
                        asset.manual_page
                    ),
                )
            })?;
        return verify_digest(bytes, vendor.algorithm, &expected, asset);
    }
    Err(EngineError::new(
        ErrorCode::PreconditionFailed,
        format!(
            "No checksum is available for {}; refusing to run it unverified. Fetch it by hand from {}.",
            asset.file_name, asset.manual_page
        ),
    ))
}

fn with_manual_fallback(
    error: EngineError,
    asset: &HelperAsset,
    destination: &Path,
) -> EngineError {
    if error.code == ErrorCode::ChecksumMismatch {
        return error;
    }
    let detail = error.message.clone();
    let retryable = error.retryable;
    let code = if retryable {
        error.code
    } else {
        ErrorCode::Internal
    };
    let manual = format!(
        "Fetch it by hand from {} and place it at {}, then retry.",
        asset.manual_page,
        destination.display()
    );
    EngineError::new(
        code,
        format!(
            "Could not fetch the media helper ({}): {detail}. {manual}",
            asset.file_name
        ),
    )
    .retryable(retryable)
    .with_source(error)
}

async fn ensure_single_file<S: HelperSource>(
    source: &S,
    asset: &HelperAsset,
    destination: &Path,
    bin_dir: &Path,
    kind: HelperKind,
    on_progress: Option<HelperProgressCallback>,
) -> Result<(), EngineError> {
    if path_exists(destination).await {
        make_executable(destination).await;
        return Ok(());
    }
    tracing::info!(asset = %asset.file_name, url = %asset.url, "Fetching helper on first use");
    let result = async {
        let bytes = source
            .fetch(HelperFetch {
                url: &asset.url,
                asset: kind,
                max_bytes: HELPER_DOWNLOAD_CAP_BYTES,
                on_progress,
            })
            .await?;
        verify_helper(source, &bytes, asset, kind).await?;
        let file_name = destination
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let staged = resolve_within(bin_dir, format!("{file_name}.download"))?;
        tokio::fs::write(&staged, &bytes)
            .await
            .map_err(EngineError::from)?;
        if let Err(error) = promote_staged(&staged, destination, true).await {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(error);
        }
        Ok::<(), EngineError>(())
    }
    .await;
    result.map_err(|error| with_manual_fallback(error, asset, destination))?;
    make_executable(destination).await;
    tracing::info!(path = %destination.display(), "Helper ready");
    Ok(())
}

/// Ensures only the page resolver exists; ordinary media resolution does not
/// need FFmpeg.
pub async fn ensure_yt_dlp_helper<S: HelperSource, R: ProcessRunner>(
    source: &S,
    _runner: &R,
    options: &EnsureHelpersOptions,
) -> Result<YtDlpHelperPath, EngineError> {
    validate_version("ytDlpVersion", &options.yt_dlp_version)?;
    let bin_dir = resolve_bin_dir(&options.user_data_dir, options.helper_dir.as_deref())?;
    ensure_dir(&bin_dir).await?;
    let platform = options.platform.unwrap_or_else(HelperPlatform::current);
    let asset = yt_dlp_asset_for(platform, &options.yt_dlp_version);
    let destination = resolve_within(&bin_dir, &asset.file_name)?;
    ensure_single_file(
        source,
        &asset,
        &destination,
        &bin_dir,
        HelperKind::YtDlp,
        options.on_progress.clone(),
    )
    .await?;
    Ok(YtDlpHelperPath {
        bin_dir,
        yt_dlp_path: destination,
    })
}

fn search_path_dirs(options: &EnsureHelpersOptions) -> Vec<PathBuf> {
    match &options.path_dirs {
        Some(dirs) => dirs.clone(),
        None => std::env::var_os("PATH")
            .map(|value| std::env::split_paths(&value).collect())
            .unwrap_or_default(),
    }
}

/// Ensures FFmpeg only when a conversion, mux or validation actually needs it.
pub async fn ensure_ffmpeg_helper<S: HelperSource, R: ProcessRunner>(
    source: &S,
    runner: &R,
    options: &EnsureHelpersOptions,
) -> Result<FfmpegHelperPath, EngineError> {
    validate_version("ffmpegVersion", &options.ffmpeg_version)?;
    let bin_dir = resolve_bin_dir(&options.user_data_dir, options.helper_dir.as_deref())?;
    ensure_dir(&bin_dir).await?;
    let platform = options.platform.unwrap_or_else(HelperPlatform::current);
    let asset = ffmpeg_asset_for(platform, &options.ffmpeg_version);
    let destination = resolve_within(&bin_dir, &asset.binary_name)?;

    if !path_exists(&destination).await {
        // A working system FFmpeg avoids a download entirely.
        if platform == HelperPlatform::current() {
            for directory in search_path_dirs(options) {
                let candidate = directory.join(&asset.binary_name);
                if !path_exists(&candidate).await {
                    continue;
                }
                match verify_ffmpeg_binary(runner, &candidate, VERIFY_TIMEOUT).await {
                    Ok(()) => {
                        tracing::info!(path = %candidate.display(), "Using FFmpeg found on PATH");
                        return Ok(FfmpegHelperPath {
                            bin_dir,
                            ffmpeg_path: candidate,
                        });
                    }
                    Err(error) => {
                        tracing::warn!(path = %candidate.display(), %error, "Ignoring an unusable FFmpeg found on PATH");
                    }
                }
            }
        }

        let archive_path = resolve_within(&bin_dir, &asset.helper.file_name)?;
        if !path_exists(&archive_path).await {
            tracing::info!(url = %asset.helper.url, "Fetching transcoder archive on first use");
            let bytes = source
                .fetch(HelperFetch {
                    url: &asset.helper.url,
                    asset: HelperKind::Ffmpeg,
                    max_bytes: HELPER_DOWNLOAD_CAP_BYTES,
                    on_progress: options.on_progress.clone(),
                })
                .await
                .map_err(|error| with_manual_fallback(error, &asset.helper, &destination))?;
            verify_helper(source, &bytes, &asset.helper, HelperKind::Ffmpeg)
                .await
                .map_err(|error| with_manual_fallback(error, &asset.helper, &destination))?;
            tokio::fs::write(&archive_path, &bytes)
                .await
                .map_err(|error| {
                    with_manual_fallback(EngineError::from(error), &asset.helper, &destination)
                })?;
        }

        if !path_exists(&destination).await {
            extract_ffmpeg_archive(
                runner,
                &archive_path,
                &bin_dir,
                &asset.binary_name,
                &ExtractOptions::default(),
            )
            .await
            .map_err(|error| with_manual_fallback(error, &asset.helper, &destination))?;
        }

        if !path_exists(&destination).await {
            return Err(with_manual_fallback(
                EngineError::new(
                    ErrorCode::Internal,
                    format!(
                        "Extraction finished but {} was not found in the archive",
                        asset.binary_name
                    ),
                ),
                &asset.helper,
                &destination,
            ));
        }
        verify_ffmpeg_binary(runner, &destination, VERIFY_TIMEOUT)
            .await
            .map_err(|error| with_manual_fallback(error, &asset.helper, &destination))?;
    }
    make_executable(&destination).await;
    Ok(FfmpegHelperPath {
        bin_dir,
        ffmpeg_path: destination,
    })
}

/// Ensures both helpers exist, downloading pinned builds on first use.
pub async fn ensure_helpers<S: HelperSource, R: ProcessRunner>(
    source: &S,
    runner: &R,
    options: &EnsureHelpersOptions,
) -> Result<HelperPaths, EngineError> {
    let (yt_dlp, ffmpeg) = tokio::try_join!(
        ensure_yt_dlp_helper(source, runner, options),
        ensure_ffmpeg_helper(source, runner, options)
    )?;
    Ok(HelperPaths {
        bin_dir: yt_dlp.bin_dir,
        yt_dlp_path: yt_dlp.yt_dlp_path,
        ffmpeg_path: ffmpeg.ffmpeg_path,
    })
}

/// Convenience for the engine: real HTTP source and the real process runner.
pub async fn ensure_helpers_online(
    options: &EnsureHelpersOptions,
) -> Result<HelperPaths, EngineError> {
    let source = HttpHelperSource::new()?;
    ensure_helpers(&source, &StdProcessRunner, options).await
}

/// Keeps helper state in a map-friendly shape for callers that cache paths.
pub type HelperPathMap = BTreeMap<HelperKind, PathBuf>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::process::{ProcessOutput, ProcessRequest};

    struct FakeSource {
        files: BTreeMap<String, Vec<u8>>,
        fetched: Mutex<Vec<String>>,
    }

    impl FakeSource {
        fn new(files: BTreeMap<String, Vec<u8>>) -> Self {
            Self {
                files,
                fetched: Mutex::new(Vec::new()),
            }
        }

        fn fetched(&self) -> Vec<String> {
            self.fetched.lock().unwrap().clone()
        }
    }

    impl HelperSource for FakeSource {
        async fn fetch(&self, request: HelperFetch<'_>) -> Result<Vec<u8>, EngineError> {
            self.fetched.lock().unwrap().push(request.url.to_string());
            self.files.get(request.url).cloned().ok_or_else(|| {
                EngineError::new(ErrorCode::Network, "No fixture for this helper URL")
            })
        }
    }

    struct ScriptedRunner {
        outputs: Mutex<Vec<ProcessOutput>>,
        requests: Mutex<Vec<ProcessRequest>>,
    }

    impl ScriptedRunner {
        fn new(outputs: Vec<ProcessOutput>) -> Self {
            Self {
                outputs: Mutex::new(outputs),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn ok() -> Self {
            Self::new(vec![ProcessOutput {
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            }])
        }
    }

    impl ProcessRunner for ScriptedRunner {
        async fn run(&self, request: ProcessRequest) -> Result<ProcessOutput, EngineError> {
            self.requests.lock().unwrap().push(request);
            let mut outputs = self.outputs.lock().unwrap();
            if outputs.is_empty() {
                return Ok(ProcessOutput {
                    code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            Ok(outputs.remove(0))
        }
    }

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn options(user_data: &Path) -> EnsureHelpersOptions {
        EnsureHelpersOptions {
            user_data_dir: user_data.to_path_buf(),
            helper_dir: None,
            yt_dlp_version: "test".to_string(),
            ffmpeg_version: "test".to_string(),
            on_progress: None,
            platform: Some(HelperPlatform::Windows),
            path_dirs: Some(Vec::new()),
        }
    }

    #[test]
    fn resolves_the_bin_directory_with_containment() {
        let dir = resolve_bin_dir(Path::new("/tmp/moth-userdata"), None).unwrap();
        assert!(dir.ends_with("bin"));
        assert!(resolve_bin_dir(Path::new("/tmp/u"), Some(Path::new("relative/bin"))).is_err());
        let absolute = if cfg!(windows) {
            Path::new(r"C:\ProgramData\Moth\bin")
        } else {
            Path::new("/opt/moth/bin")
        };
        assert_eq!(
            resolve_bin_dir(Path::new("/tmp/u"), Some(absolute)).unwrap(),
            absolute
        );
    }
    #[test]
    fn parses_vendor_checksum_files() {
        let sha = "a".repeat(64);
        let md5 = "b".repeat(32);
        assert_eq!(
            parse_checksum_file(&format!("{sha}\n"), HelperChecksumAlgorithm::Sha256, None),
            Some(sha.clone())
        );
        let text = format!("{}  other.exe\n{sha}  yt-dlp.exe\n", "c".repeat(64));
        assert_eq!(
            parse_checksum_file(&text, HelperChecksumAlgorithm::Sha256, Some("yt-dlp.exe")),
            Some(sha.clone())
        );
        assert_eq!(
            parse_checksum_file(&text, HelperChecksumAlgorithm::Sha256, Some("missing.exe")),
            None
        );
        assert_eq!(
            parse_checksum_file(
                &format!("{sha} *yt-dlp.exe"),
                HelperChecksumAlgorithm::Sha256,
                Some("yt-dlp.exe")
            ),
            Some(sha)
        );
        assert_eq!(
            parse_checksum_file(
                &format!("{md5}  ffmpeg-release-amd64-static.tar.xz"),
                HelperChecksumAlgorithm::Md5,
                Some("ffmpeg-release-amd64-static.tar.xz")
            ),
            Some(md5)
        );
        assert_eq!(
            parse_checksum_file(
                "not a checksum\nffff",
                HelperChecksumAlgorithm::Sha256,
                None
            ),
            None
        );
    }

    #[test]
    fn pins_resolver_assets_per_platform() {
        assert_eq!(
            yt_dlp_asset_for(HelperPlatform::Windows, "2026.08.01").file_name,
            "yt-dlp.exe"
        );
        assert_eq!(
            yt_dlp_asset_for(HelperPlatform::MacOs, "2026.08.01").file_name,
            "yt-dlp_macos"
        );
        assert_eq!(
            yt_dlp_asset_for(HelperPlatform::Linux, "2026.08.01").file_name,
            "yt-dlp"
        );
        for platform in [
            HelperPlatform::Windows,
            HelperPlatform::MacOs,
            HelperPlatform::Linux,
        ] {
            assert!(
                yt_dlp_asset_for(platform, "2026.08.01")
                    .url
                    .contains("2026.08.01")
            );
            let ffmpeg = ffmpeg_asset_for(platform, "7.1");
            assert!(ffmpeg.helper.sha256.is_some() || ffmpeg.helper.vendor_checksum.is_some());
        }
        assert_eq!(
            ffmpeg_asset_for(HelperPlatform::Windows, "7.1").binary_name,
            "ffmpeg.exe"
        );
    }

    #[tokio::test]
    async fn fetches_and_verifies_yt_dlp_against_the_vendor_checksum() {
        let dir = tempdir();
        let payload = vec![1u8, 2, 3];
        let digest = sha256_hex(&payload);
        let asset = yt_dlp_asset_for(HelperPlatform::Windows, "test");
        let source = FakeSource::new(BTreeMap::from([
            (asset.url.clone(), payload.clone()),
            (
                asset.vendor_checksum.as_ref().unwrap().url.clone(),
                format!("{digest}  yt-dlp.exe\n").into_bytes(),
            ),
        ]));
        let runner = ScriptedRunner::ok();
        let paths = ensure_yt_dlp_helper(&source, &runner, &options(dir.path()))
            .await
            .unwrap();
        assert_eq!(paths.yt_dlp_path, dir.path().join("bin").join("yt-dlp.exe"));
        assert_eq!(tokio::fs::read(&paths.yt_dlp_path).await.unwrap(), payload);
        assert_eq!(source.fetched().len(), 2);
        assert!(source.fetched()[0].ends_with("yt-dlp.exe"));
        assert!(source.fetched()[1].ends_with("SHA2-256SUMS"));
    }

    #[tokio::test]
    async fn rejects_a_helper_that_does_not_match_and_writes_nothing() {
        let dir = tempdir();
        let asset = yt_dlp_asset_for(HelperPlatform::Windows, "test");
        let source = FakeSource::new(BTreeMap::from([
            (asset.url.clone(), vec![1u8, 2, 3]),
            (
                asset.vendor_checksum.as_ref().unwrap().url.clone(),
                format!("{}  yt-dlp.exe\n", "0".repeat(64)).into_bytes(),
            ),
        ]));
        let error = ensure_yt_dlp_helper(&source, &ScriptedRunner::ok(), &options(dir.path()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("checksum") || error.to_string().contains("discarded"));
        assert!(!dir.path().join("bin").join("yt-dlp.exe").exists());
    }

    #[tokio::test]
    async fn rejects_when_the_checksum_file_does_not_list_the_asset() {
        let dir = tempdir();
        let payload = vec![1u8];
        let asset = yt_dlp_asset_for(HelperPlatform::Windows, "test");
        let source = FakeSource::new(BTreeMap::from([
            (asset.url.clone(), payload),
            (
                asset.vendor_checksum.as_ref().unwrap().url.clone(),
                format!("{}  some-other-asset\n", sha256_hex(&[1])).into_bytes(),
            ),
        ]));
        let error = ensure_yt_dlp_helper(&source, &ScriptedRunner::ok(), &options(dir.path()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("did not list"));
    }

    #[tokio::test]
    async fn a_pinned_digest_wins_over_the_vendor_file() {
        let dir = tempdir();
        let asset = yt_dlp_asset_for(HelperPlatform::Windows, "2026.08.19");
        assert!(asset.sha256.is_some());
        let mut opts = options(dir.path());
        opts.yt_dlp_version = "2026.08.19".to_string();
        let source = FakeSource::new(BTreeMap::from([(asset.url.clone(), vec![9u8; 8])]));
        let error = ensure_yt_dlp_helper(&source, &ScriptedRunner::ok(), &opts)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("checksum"), "{error}");
        // Only the binary was fetched: the pinned digest is authoritative.
        assert_eq!(source.fetched().len(), 1);
    }

    #[tokio::test]
    async fn uses_a_working_ffmpeg_from_path_without_fetching() {
        let dir = tempdir();
        let path_dir = dir.path().join("system");
        tokio::fs::create_dir_all(&path_dir).await.unwrap();
        let current = HelperPlatform::current();
        let mut opts = options(dir.path());
        opts.platform = Some(current);
        let binary = path_dir.join(ffmpeg_asset_for(current, "test").binary_name);
        tokio::fs::write(&binary, b"fake").await.unwrap();
        opts.path_dirs = Some(vec![path_dir]);
        let source = FakeSource::new(BTreeMap::new());
        let result = ensure_ffmpeg_helper(&source, &ScriptedRunner::ok(), &opts)
            .await
            .unwrap();
        assert_eq!(result.ffmpeg_path, binary);
        assert!(source.fetched().is_empty());
    }

    #[tokio::test]
    async fn downloads_and_extracts_a_ffmpeg_zip_archive() {
        let dir = tempdir();
        let mut opts = options(dir.path());
        opts.yt_dlp_version = "test".into();
        let asset = ffmpeg_asset_for(HelperPlatform::Windows, "test");
        let zip = stored_zip(
            &format!("{}/bin/{}", "ffmpeg-7.1", asset.binary_name),
            b"MZ-ffmpeg",
        );
        let archive_digest = sha256_hex(&zip);
        let source = FakeSource::new(BTreeMap::from([
            (asset.helper.url.clone(), zip),
            (
                asset.helper.vendor_checksum.as_ref().unwrap().url.clone(),
                archive_digest.into_bytes(),
            ),
        ]));
        let result = ensure_ffmpeg_helper(&source, &ScriptedRunner::ok(), &opts)
            .await
            .unwrap();
        assert_eq!(
            tokio::fs::read(&result.ffmpeg_path).await.unwrap(),
            b"MZ-ffmpeg"
        );
    }

    /// Minimal stored (uncompressed) ZIP for fixture tests.
    fn stored_zip(name: &str, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let name = name.as_bytes();
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&[0u8; 8]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(data);
        let central_start = out.len() as u32;
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&[0u8; 8]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0u8; 8]);
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name);
        let central_len = out.len() as u32 - central_start;
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&central_len.to_le_bytes());
        out.extend_from_slice(&central_start.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
}
