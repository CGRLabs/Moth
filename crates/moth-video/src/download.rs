//! yt-dlp transfer orchestration.
//!
//! Builds the exact argv the TypeScript app used, parses its
//! `MOTH_PROGRESS` template lines, and pins resume identity with a SHA-256
//! fingerprint so `--continue` never stitches fragments from a different
//! stream onto fresh bytes.
//!
//! The fingerprint file stores only the digest - never the page URL, cookie or
//! any other forwarded header value. A stale or mismatched identity clears the
//! work directory; an unreadable identity is never trusted as a resume.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use moth_core::{EngineError, ErrorCode};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::paths::{ensure_dir, is_within, normalize_path, resolve_within};
use crate::process::{LineSink, ProcessRequest, ProcessRunner};
use crate::resolve::{AudioOutputFormat, VideoCaptureFormat, sanitize_resolver_message};

pub const PROGRESS_PREFIX: &str = "MOTH_PROGRESS\t";
const FRAGMENT_KEY_FILENAME: &str = ".moth-fragments.json";
const MEDIA_EXTENSIONS: &[&str] = &["mp4", "mkv", "webm", "m4a", "mp3", "mov", "m4v"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtDlpDownloadOptions {
    pub binary_path: PathBuf,
    pub ffmpeg_path: PathBuf,
    pub page_url: String,
    pub format: VideoCaptureFormat,
    pub video_quality: u32,
    pub audio_format: AudioOutputFormat,
    pub headers: BTreeMap<String, String>,
    pub work_dir: PathBuf,
    pub speed_limit: Option<u64>,
    pub yt_dlp_version: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct YtDlpProgress {
    /// Per-file destination yt-dlp reports (e.g. `media.f308.mp4`); `None`
    /// for legacy 5-field lines.
    pub filename: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed: f64,
    pub eta: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtDlpFormatSelection {
    pub selector: String,
    pub format_sort: Option<String>,
    pub remux_video: Option<String>,
    pub merge_output_format: Option<String>,
    pub audio_extraction: Option<(String, String)>,
}

fn format_selection(options: &YtDlpDownloadOptions) -> YtDlpFormatSelection {
    // Prefer native H.264/AAC in MP4 so yt-dlp can remux (stream copy)
    // instead of re-encoding. Fallbacks preserve old behavior for
    // VP9/AV1/Opus sources.
    let selector = match options.format {
        VideoCaptureFormat::Video => format!(
            "bestvideo[height<={quality}][vcodec^=avc][ext=mp4]+bestaudio[acodec^=mp4a][ext=m4a]/bestvideo[height<={quality}][ext=mp4]+bestaudio[ext=m4a]/bestvideo[height<={quality}]+bestaudio/best[height<={quality}]/best",
            quality = options.video_quality
        ),
        VideoCaptureFormat::Audio => "bestaudio".to_string(),
    };
    let video = options.format == VideoCaptureFormat::Video;
    YtDlpFormatSelection {
        selector,
        format_sort: video.then(|| "res,fps,vcodec:avc,acodec:mp4a,ext".to_string()),
        remux_video: video.then(|| "mp4".to_string()),
        merge_output_format: video.then(|| "mp4".to_string()),
        audio_extraction: (options.format == VideoCaptureFormat::Audio
            && options.audio_format == AudioOutputFormat::Mp3)
            .then(|| ("mp3".to_string(), "0".to_string())),
    }
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+.^_`|~-".contains(&byte))
}

fn is_safe_header_value(value: &str) -> bool {
    !value.contains('\r') && !value.contains('\n')
}

/// Builds the yt-dlp transfer argv. Pure and unit-tested.
pub fn build_yt_dlp_download_args(options: &YtDlpDownloadOptions) -> Vec<String> {
    let selection = format_selection(options);
    let output_template = options.work_dir.join("media.%(ext)s");
    let mut args = vec![
        "--ignore-config".to_string(),
        "--no-playlist".to_string(),
        "--no-warnings".to_string(),
        "--newline".to_string(),
        "--progress".to_string(),
        "--progress-template".to_string(),
        format!(
            "download:{PROGRESS_PREFIX}%(progress.filename)s\t%(progress.downloaded_bytes)s\t%(progress.total_bytes)s\t%(progress.total_bytes_estimate)s\t%(progress.speed)s\t%(progress.eta)s"
        ),
        "--continue".to_string(),
        "--format".to_string(),
        selection.selector.clone(),
        "--output".to_string(),
        output_template.to_string_lossy().into_owned(),
        "--print".to_string(),
        "after_move:filepath".to_string(),
        "--ffmpeg-location".to_string(),
        options.ffmpeg_path.to_string_lossy().into_owned(),
    ];
    if let (Some(format_sort), Some(remux), Some(merge)) = (
        &selection.format_sort,
        &selection.remux_video,
        &selection.merge_output_format,
    ) {
        args.push("--format-sort".to_string());
        args.push(format_sort.clone());
        args.push("--remux-video".to_string());
        args.push(remux.clone());
        args.push("--merge-output-format".to_string());
        args.push(merge.clone());
    }
    if let Some((format, quality)) = &selection.audio_extraction {
        args.push("--extract-audio".to_string());
        args.push("--audio-format".to_string());
        args.push(format.clone());
        args.push("--audio-quality".to_string());
        args.push(quality.clone());
    }
    if let Some(limit) = options.speed_limit.filter(|limit| *limit > 0) {
        args.push("--limit-rate".to_string());
        args.push(limit.to_string());
    }
    for (name, value) in &options.headers {
        if !is_valid_header_name(name) || !is_safe_header_value(value) {
            continue;
        }
        args.push("--add-header".to_string());
        args.push(format!("{name}:{value}"));
    }
    args.push(options.page_url.clone());
    args
}

/// Strips ANSI CSI escape sequences (yt-dlp colours its console output).
fn strip_ansi(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        output.push(ch);
    }
    output
}

fn parse_number(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("NA") {
        return None;
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

/// Parses one `MOTH_PROGRESS` template line. `None` for any other line.
pub fn parse_yt_dlp_progress_line(line: &str) -> Option<YtDlpProgress> {
    let stripped = strip_ansi(line);
    let trimmed = stripped.trim_start();
    let trimmed = trimmed.strip_prefix("[download]").unwrap_or(trimmed).trim();
    let payload = trimmed.strip_prefix(PROGRESS_PREFIX)?;
    let fields: Vec<&str> = payload.split('\t').collect();
    // The 6-field template includes the filename first; accept legacy
    // 5-field lines too.
    let (filename, rest) = match fields.len() {
        6 => {
            let raw_name = fields[0].trim();
            (
                (!raw_name.is_empty() && raw_name != "NA").then(|| raw_name.to_string()),
                &fields[1..],
            )
        }
        5 => (None, &fields[..]),
        _ => return None,
    };
    let downloaded = parse_number(rest[0])?;
    if downloaded < 0.0 {
        return None;
    }
    let total = parse_number(rest[1]);
    let estimate = parse_number(rest[2]);
    let speed = parse_number(rest[3]);
    let eta = parse_number(rest[4]);
    Some(YtDlpProgress {
        filename,
        downloaded_bytes: downloaded as u64,
        total_bytes: total
            .filter(|value| *value > 0.0)
            .or(estimate.filter(|value| *value > 0.0))
            .map(|value| value as u64),
        speed: speed.filter(|value| *value > 0.0).unwrap_or(0.0),
        eta: eta.filter(|value| *value >= 0.0).map(|value| value as u64),
    })
}

/// Last non-empty line of yt-dlp's stdout, with its console decorations
/// stripped. This is the `after_move:filepath` output.
pub fn parse_yt_dlp_output_path(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .map(|line| {
            let line = strip_ansi(line);
            let line = line.trim();
            let line = line.strip_prefix("[download]").unwrap_or(line).trim();
            let line = line
                .strip_prefix('"')
                .and_then(|inner| inner.strip_suffix('"'))
                .or_else(|| {
                    line.strip_prefix('\'')
                        .and_then(|inner| inner.strip_suffix('\''))
                })
                .unwrap_or(line);
            line.to_string()
        })
        .rfind(|line| !line.is_empty())
}

/// Normalises the path yt-dlp reports.
///
/// yt-dlp sometimes emits an extended-length prefix (`\\?\C:\...`), forward
/// slashes or different drive-letter case. Strip those before comparing, so
/// the same directory never reads as "outside".
pub fn normalize_reported_path(raw: &str) -> String {
    let mut out = raw.trim();
    if out.len() >= 2
        && ((out.starts_with('"') && out.ends_with('"'))
            || (out.starts_with('\'') && out.ends_with('\'')))
    {
        out = &out[1..out.len() - 1];
    }
    let out = out.trim();
    let out = out
        .strip_prefix("\\\\?\\UNC\\")
        .map(|rest| format!("\\\\{rest}"))
        .unwrap_or_else(|| out.to_string());
    let out = out.strip_prefix("\\\\?\\").unwrap_or(&out).to_string();
    out.strip_prefix("\\\\.\\").unwrap_or(&out).to_string()
}

/// Work directory holding yt-dlp's fragments next to a temp file.
pub fn yt_dlp_work_directory(temp_path: &Path) -> Result<PathBuf, EngineError> {
    let parent = temp_path.parent().ok_or_else(|| {
        EngineError::new(ErrorCode::FileIo, "The download path has no parent folder")
    })?;
    let name = temp_path
        .file_name()
        .ok_or_else(|| EngineError::new(ErrorCode::FileIo, "The download path has no file name"))?;
    resolve_within(parent, format!("{}.yt-dlp", name.to_string_lossy()))
}

/// Removes the work directory after completion or cancellation.
pub async fn clear_yt_dlp_work_directory(temp_path: &Path) -> Result<(), EngineError> {
    let work_dir = yt_dlp_work_directory(temp_path)?;
    match tokio::fs::remove_dir_all(&work_dir).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(EngineError::from(error)),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FragmentSelection {
    selector: String,
    format_sort: Option<String>,
    remux_video: Option<String>,
    merge_output_format: Option<String>,
    audio_extraction: Option<(String, String)>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FragmentIdentity<'a> {
    page_url: &'a str,
    format: VideoCaptureFormat,
    video_quality: u32,
    audio_format: AudioOutputFormat,
    format_selection: FragmentSelection,
    headers: Vec<(String, String)>,
    yt_dlp_version: &'a str,
}

/// Key identifying which fragments a run will produce. Any change means old
/// partials are for different streams and `--continue` must not touch them.
pub fn yt_dlp_fragment_key(options: &YtDlpDownloadOptions) -> String {
    let selection = format_selection(options);
    let mut headers: Vec<(String, String)> = options
        .headers
        .iter()
        .filter(|(name, value)| is_valid_header_name(name) && is_safe_header_value(value))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect();
    headers.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let identity = FragmentIdentity {
        page_url: &options.page_url,
        format: options.format,
        video_quality: options.video_quality,
        audio_format: options.audio_format,
        format_selection: FragmentSelection {
            selector: selection.selector,
            format_sort: selection.format_sort,
            remux_video: selection.remux_video,
            merge_output_format: selection.merge_output_format,
            audio_extraction: selection.audio_extraction,
        },
        headers,
        yt_dlp_version: &options.yt_dlp_version,
    };
    let json = serde_json::to_vec(&identity).unwrap_or_default();
    sha256_hex(&json)
}

/// Reads the pinned fragment key, or `None` when the work dir is fresh or
/// legacy. A malformed file reads as `None`, which makes the caller clear the
/// directory rather than trust unknown fragments.
pub async fn read_fragment_key(work_dir: &Path) -> Result<Option<String>, EngineError> {
    let raw = match tokio::fs::read_to_string(work_dir.join(FRAGMENT_KEY_FILENAME)).await {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(EngineError::from(error)),
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(_) => return Ok(None),
    };
    Ok(parsed
        .get("key")
        .and_then(|key| key.as_str())
        .map(str::to_string))
}

pub async fn write_fragment_key(work_dir: &Path, key: &str) -> Result<(), EngineError> {
    let destination = work_dir.join(FRAGMENT_KEY_FILENAME);
    let staged = work_dir.join(format!("{FRAGMENT_KEY_FILENAME}.tmp"));
    let payload = serde_json::json!({ "key": key }).to_string();
    tokio::fs::write(&staged, payload)
        .await
        .map_err(EngineError::from)?;
    match tokio::fs::rename(&staged, &destination).await {
        Ok(()) => Ok(()),
        Err(_) => {
            let _ = tokio::fs::remove_file(&destination).await;
            tokio::fs::rename(&staged, &destination)
                .await
                .map_err(EngineError::from)
        }
    }
}

/// True when the work dir holds any yt-dlp fragment/output from a prior run.
pub async fn work_dir_has_fragments(work_dir: &Path) -> Result<bool, EngineError> {
    let mut entries = match tokio::fs::read_dir(work_dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(EngineError::from(error)),
    };
    while let Some(entry) = entries.next_entry().await.map_err(EngineError::from)? {
        if entry.file_name() != FRAGMENT_KEY_FILENAME {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Prepares the work dir for `--continue`.
///
/// Fragments from an older run (a previous app version's format selector, a
/// different quality, a crashed merge) must never be stitched onto fresh
/// bytes: mixed-format fragments merge into a valid container with garbage
/// NAL units that plays blank. The selector is pinned in the work dir; any
/// change wipes it and starts clean. Same-selector resumes keep partials.
pub async fn ensure_yt_dlp_work_directory(
    work_dir: &Path,
    options: &YtDlpDownloadOptions,
) -> Result<(), EngineError> {
    ensure_dir(work_dir).await?;
    let key = yt_dlp_fragment_key(options);
    let pinned = read_fragment_key(work_dir).await?;
    if pinned.as_deref() == Some(key.as_str()) {
        return Ok(());
    }
    if pinned.is_some() || work_dir_has_fragments(work_dir).await? {
        tracing::info!("Clearing stale yt-dlp fragments from a previous run");
        match tokio::fs::remove_dir_all(work_dir).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(EngineError::from(error)),
        }
        ensure_dir(work_dir).await?;
    }
    write_fragment_key(work_dir, &key).await
}

/// Progress callback handed to the runner.
pub type ProgressCallback = Arc<dyn Fn(YtDlpProgress) + Send + Sync>;

/// One transfer invocation.
#[derive(Clone)]
pub struct YtDlpRunRequest {
    pub binary_path: PathBuf,
    pub args: Vec<String>,
    pub work_dir: PathBuf,
    pub on_progress: Option<ProgressCallback>,
}

/// Injectable transfer boundary.
pub trait YtDlpDownloadRunner: Send + Sync {
    fn run(
        &self,
        request: YtDlpRunRequest,
    ) -> impl std::future::Future<Output = Result<String, EngineError>> + Send;
}

/// Adapts the generic process runner to yt-dlp transfers: streams lines into
/// progress parsing and returns yt-dlp's reported output path.
pub struct ProcessDownloadRunner<R: ProcessRunner> {
    pub process: R,
}

impl<R: ProcessRunner> ProcessDownloadRunner<R> {
    pub fn new(process: R) -> Self {
        Self { process }
    }
}

impl<R: ProcessRunner> YtDlpDownloadRunner for ProcessDownloadRunner<R> {
    async fn run(&self, request: YtDlpRunRequest) -> Result<String, EngineError> {
        let on_progress = request.on_progress.clone();
        let on_line: LineSink = Arc::new(move |line: &str| {
            if let Some(callback) = &on_progress {
                if let Some(progress) = parse_yt_dlp_progress_line(line) {
                    callback(progress);
                }
            }
        });
        let output = self
            .process
            .run(
                ProcessRequest::new(&request.binary_path)
                    .args(request.args)
                    .cwd(request.work_dir)
                    .on_line(on_line),
            )
            .await?;
        if output.success() {
            if let Some(path) = parse_yt_dlp_output_path(&output.stdout) {
                return Ok(path);
            }
        }
        let detail = output
            .stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty() && parse_yt_dlp_progress_line(line).is_none())
            .map(sanitize_resolver_message);
        Err(EngineError::new(
            ErrorCode::Network,
            match detail {
                Some(detail) => format!("yt-dlp failed: {detail}"),
                None => format!(
                    "yt-dlp exited with code {}",
                    output
                        .code
                        .map(|code| code.to_string())
                        .unwrap_or_else(|| "unknown".to_string())
                ),
            },
        )
        .retryable(true))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedYtDlpOutput {
    pub path: PathBuf,
    pub fell_back: bool,
}

/// Resolves yt-dlp's reported output to a file inside `work_dir`.
///
/// 1. The reported path itself, when it is contained and exists.
/// 2. Otherwise the freshest playable file written into `work_dir` since the
///    transfer started (guards against stale files via `mtime >= since`).
pub async fn resolve_yt_dlp_output(
    work_dir: &Path,
    reported_path: &str,
    since: SystemTime,
) -> Result<ResolvedYtDlpOutput, EngineError> {
    let normalized = normalize_reported_path(reported_path);
    let direct = normalize_path(&work_dir.join(&normalized));
    if is_within(work_dir, &direct) {
        if let Ok(metadata) = tokio::fs::metadata(&direct).await {
            if metadata.is_file() {
                return Ok(ResolvedYtDlpOutput {
                    path: direct,
                    fell_back: false,
                });
            }
        }
    }

    let mut entries = tokio::fs::read_dir(work_dir)
        .await
        .map_err(EngineError::from)?;
    let cutoff = since
        .checked_sub(Duration::from_secs(5))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut best: Option<(PathBuf, SystemTime)> = None;
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(EngineError::from)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        names.push(name.clone());
        let extension = Path::new(&name)
            .extension()
            .map(|extension| extension.to_string_lossy().to_ascii_lowercase());
        if !extension
            .as_deref()
            .is_some_and(|extension| MEDIA_EXTENSIONS.contains(&extension))
        {
            continue;
        }
        let candidate = normalize_path(&work_dir.join(&name));
        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if !metadata.is_file() || metadata.len() == 0 || modified < cutoff {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(_, best_time)| modified > *best_time)
        {
            best = Some((candidate, modified));
        }
    }
    if let Some((path, _)) = best {
        tracing::warn!(
            reported = %normalized.chars().take(300).collect::<String>(),
            picked = %path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
            "yt-dlp reported an unusable output path; using the freshest file in its work directory"
        );
        return Ok(ResolvedYtDlpOutput {
            path,
            fell_back: true,
        });
    }
    Err(EngineError::new(
        ErrorCode::FileIo,
        format!(
            "yt-dlp reported an output path outside its work directory ({}). Its folder contained: {}",
            normalized.chars().take(200).collect::<String>(),
            if names.is_empty() {
                "(empty)".to_string()
            } else {
                names
                    .iter()
                    .take(10)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtDlpDownloadResult {
    pub output_path: PathBuf,
    pub reported_path: String,
    pub fell_back: bool,
}

/// Ensures the resume identity, runs yt-dlp and returns a contained,
/// non-empty output file. Does not finalise it into the destination - the
/// engine owns promotion, hashing and the database.
pub async fn download_with_yt_dlp<R: YtDlpDownloadRunner>(
    runner: &R,
    options: &YtDlpDownloadOptions,
    on_progress: Option<ProgressCallback>,
) -> Result<YtDlpDownloadResult, EngineError> {
    ensure_yt_dlp_work_directory(&options.work_dir, options).await?;
    let args = build_yt_dlp_download_args(options);
    let started = SystemTime::now();
    tracing::info!(
        format = ?options.format,
        quality = options.video_quality,
        "Starting yt-dlp media transfer"
    );
    let reported = runner
        .run(YtDlpRunRequest {
            binary_path: options.binary_path.clone(),
            args,
            work_dir: options.work_dir.clone(),
            on_progress,
        })
        .await?;
    let resolved = resolve_yt_dlp_output(&options.work_dir, &reported, started).await?;
    let metadata = tokio::fs::metadata(&resolved.path)
        .await
        .map_err(EngineError::from)?;
    if metadata.len() == 0 {
        return Err(EngineError::new(
            ErrorCode::FileIo,
            "yt-dlp finished without creating a media file",
        )
        .retryable(true));
    }
    Ok(YtDlpDownloadResult {
        output_path: resolved.path,
        reported_path: reported,
        fell_back: resolved.fell_back,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::process::{ProcessOutput, ProcessRequest};

    fn options(work_dir: &Path) -> YtDlpDownloadOptions {
        YtDlpDownloadOptions {
            binary_path: PathBuf::from("yt-dlp.exe"),
            ffmpeg_path: PathBuf::from("ffmpeg.exe"),
            page_url: "https://www.youtube.com/watch?v=abc123".to_string(),
            format: VideoCaptureFormat::Video,
            video_quality: 720,
            audio_format: AudioOutputFormat::Mp3,
            headers: BTreeMap::new(),
            work_dir: work_dir.to_path_buf(),
            speed_limit: None,
            yt_dlp_version: "2026.09.26".to_string(),
        }
    }

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn parses_progress_templates_with_the_console_prefix() {
        assert_eq!(
            parse_yt_dlp_progress_line("[download] MOTH_PROGRESS\t1024\t8192\tNA\t512\t14"),
            Some(YtDlpProgress {
                filename: None,
                downloaded_bytes: 1024,
                total_bytes: Some(8192),
                speed: 512.0,
                eta: Some(14)
            })
        );
    }

    #[test]
    fn parses_progress_without_a_known_total() {
        assert_eq!(
            parse_yt_dlp_progress_line("MOTH_PROGRESS\t1024\tNA\tNA\tNA\tNA"),
            Some(YtDlpProgress {
                filename: None,
                downloaded_bytes: 1024,
                total_bytes: None,
                speed: 0.0,
                eta: None
            })
        );
    }

    #[test]
    fn parses_the_filename_prefixed_template() {
        assert_eq!(
            parse_yt_dlp_progress_line("MOTH_PROGRESS\tmedia.f308.mp4\t1024\t8192\tNA\t512\t14"),
            Some(YtDlpProgress {
                filename: Some("media.f308.mp4".into()),
                downloaded_bytes: 1024,
                total_bytes: Some(8192),
                speed: 512.0,
                eta: Some(14)
            })
        );
    }

    #[test]
    fn parses_ansi_decorated_progress_and_ignores_other_lines() {
        assert!(
            parse_yt_dlp_progress_line(
                "\u{1b}[0;94m[download] \u{1b}[0mMOTH_PROGRESS\t1\t2\tNA\t3\t4"
            )
            .is_some()
        );
        assert_eq!(
            parse_yt_dlp_progress_line("[download] Destination: media.mp4"),
            None
        );
        assert_eq!(
            parse_yt_dlp_progress_line("MOTH_PROGRESS\tNA\t2\tNA\t3\t4"),
            None
        );
    }

    #[test]
    fn normalizes_extended_length_and_quoted_paths() {
        assert_eq!(
            normalize_reported_path(r"\\?\C:\work\media.mp4"),
            r"C:\work\media.mp4"
        );
        assert_eq!(
            normalize_reported_path("\"C:\\work\\media.mp4\""),
            r"C:\work\media.mp4"
        );
        assert_eq!(
            normalize_reported_path(r"\\?\UNC\server\share\media.mp4"),
            r"\\server\share\media.mp4"
        );
    }

    #[test]
    fn extracts_the_last_output_line() {
        assert_eq!(
            parse_yt_dlp_output_path(
                "[download] Destination: media.webm\n[download] C:\\temp\\media\\clip.mp4\n"
            ),
            Some(r"C:\temp\media\clip.mp4".to_string())
        );
    }

    #[test]
    fn work_directory_is_contained_next_to_the_temp_file() {
        let dir = tempdir();
        let temp = dir.path().join("clip.mp4.mothpart");
        let work = yt_dlp_work_directory(&temp).unwrap();
        assert_eq!(work, dir.path().join("clip.mp4.mothpart.yt-dlp"));
        assert!(is_within(dir.path(), &work));
    }

    #[tokio::test]
    async fn pins_fragment_identity_so_stale_partials_are_detectable() {
        let dir = tempdir();
        assert_eq!(read_fragment_key(dir.path()).await.unwrap(), None);
        assert!(!work_dir_has_fragments(dir.path()).await.unwrap());
        let mut opts = options(dir.path());
        opts.headers
            .insert("Cookie".to_string(), "SID=secret".to_string());
        let key = yt_dlp_fragment_key(&opts);
        write_fragment_key(dir.path(), &key).await.unwrap();
        assert_eq!(
            read_fragment_key(dir.path()).await.unwrap(),
            Some(key.clone())
        );
        let raw = tokio::fs::read_to_string(dir.path().join(FRAGMENT_KEY_FILENAME))
            .await
            .unwrap();
        assert!(!raw.contains(&opts.page_url));
        assert!(!raw.contains("SID=secret"));
        assert_ne!(
            yt_dlp_fragment_key(&YtDlpDownloadOptions {
                video_quality: 1080,
                ..opts.clone()
            }),
            key
        );
        tokio::fs::write(dir.path().join("media.f308.mp4.part"), b"stale")
            .await
            .unwrap();
        assert!(work_dir_has_fragments(dir.path()).await.unwrap());
    }

    #[test]
    fn fragment_key_redacts_values_and_normalizes_header_names() {
        let dir = Path::new("C:\\temp");
        let mut opts = options(dir);
        opts.headers.insert("Cookie".into(), "SID=secret".into());
        let key = yt_dlp_fragment_key(&opts);
        assert!(!key.contains(&opts.page_url));
        assert!(!key.contains("SID=secret"));
        assert_ne!(
            yt_dlp_fragment_key(&YtDlpDownloadOptions {
                page_url: "https://www.youtube.com/watch?v=other".into(),
                ..opts.clone()
            }),
            key
        );
        assert_ne!(
            yt_dlp_fragment_key(&YtDlpDownloadOptions {
                headers: BTreeMap::from([("Cookie".into(), "SID=rotated".into())]),
                ..opts.clone()
            }),
            key
        );
        assert_ne!(
            yt_dlp_fragment_key(&YtDlpDownloadOptions {
                yt_dlp_version: "2026.09.27".into(),
                ..opts.clone()
            }),
            key
        );
        assert_eq!(
            yt_dlp_fragment_key(&YtDlpDownloadOptions {
                headers: BTreeMap::from([("cookie".into(), "SID=secret".into())]),
                ..opts.clone()
            }),
            key
        );
    }

    #[tokio::test]
    async fn clears_stale_fragments_and_preserves_matching_resumes() {
        let dir = tempdir();
        let opts = options(dir.path());
        ensure_yt_dlp_work_directory(dir.path(), &opts)
            .await
            .unwrap();
        let fragment = dir.path().join("media.f308.mp4.part");
        tokio::fs::write(&fragment, b"partial").await.unwrap();

        ensure_yt_dlp_work_directory(dir.path(), &opts)
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&fragment).await.unwrap(), b"partial");

        let rotated = YtDlpDownloadOptions {
            headers: BTreeMap::from([("Cookie".into(), "SID=rotated".into())]),
            ..opts
        };
        ensure_yt_dlp_work_directory(dir.path(), &rotated)
            .await
            .unwrap();
        assert!(tokio::fs::metadata(&fragment).await.is_err());
        assert_eq!(
            read_fragment_key(dir.path()).await.unwrap(),
            Some(yt_dlp_fragment_key(&rotated))
        );
    }

    #[tokio::test]
    async fn an_unreadable_identity_clears_fragments_instead_of_trusting_them() {
        let dir = tempdir();
        let opts = options(dir.path());
        ensure_yt_dlp_work_directory(dir.path(), &opts)
            .await
            .unwrap();
        tokio::fs::write(
            dir.path().join("media.f308.mp4.part"),
            b"unknown provenance",
        )
        .await
        .unwrap();
        tokio::fs::write(dir.path().join(FRAGMENT_KEY_FILENAME), b"not json")
            .await
            .unwrap();

        ensure_yt_dlp_work_directory(dir.path(), &opts)
            .await
            .unwrap();
        assert!(
            tokio::fs::metadata(dir.path().join("media.f308.mp4.part"))
                .await
                .is_err()
        );
        assert_eq!(
            read_fragment_key(dir.path()).await.unwrap(),
            Some(yt_dlp_fragment_key(&opts))
        );
    }

    #[test]
    fn sets_the_height_cap_prefers_h264_aac_and_remuxes_to_mp4() {
        let opts = YtDlpDownloadOptions {
            video_quality: 2160,
            ..options(Path::new("C:\\temp\\media"))
        };
        let args = build_yt_dlp_download_args(&opts);
        let selector = &args[args.iter().position(|arg| arg == "--format").unwrap() + 1];
        assert!(selector.contains("[height<=2160]"));
        assert!(selector.contains("vcodec^=avc"));
        assert!(selector.contains("acodec^=mp4a"));
        assert!(args.contains(&"--continue".to_string()));
        assert!(args.contains(&"--no-playlist".to_string()));
        assert!(args.contains(&"--ffmpeg-location".to_string()));
        assert!(args.contains(&"--format-sort".to_string()));
        assert!(args.contains(&"res,fps,vcodec:avc,acodec:mp4a,ext".to_string()));
        assert!(args.contains(&"--remux-video".to_string()));
        assert!(args.contains(&"--merge-output-format".to_string()));
        assert!(args.contains(&"mp4".to_string()));
        assert!(!args.contains(&"--recode-video".to_string()));
        assert!(args.iter().any(|arg| arg.ends_with("media.%(ext)s")));
    }

    #[test]
    fn selects_best_audio_and_extracts_mp3_when_requested() {
        let opts = YtDlpDownloadOptions {
            format: VideoCaptureFormat::Audio,
            audio_format: AudioOutputFormat::Mp3,
            ..options(Path::new("C:\\temp"))
        };
        let args = build_yt_dlp_download_args(&opts);
        assert!(args.contains(&"bestaudio".to_string()));
        assert!(args.contains(&"--extract-audio".to_string()));
        assert!(args.contains(&"--audio-format".to_string()));
        assert!(args.contains(&"--audio-quality".to_string()));
        assert!(args.contains(&"0".to_string()));
        assert!(!args.contains(&"--recode-video".to_string()));
    }

    #[test]
    fn keeps_source_audio_without_an_mp3_conversion() {
        let opts = YtDlpDownloadOptions {
            format: VideoCaptureFormat::Audio,
            audio_format: AudioOutputFormat::Source,
            ..options(Path::new("C:\\temp"))
        };
        let args = build_yt_dlp_download_args(&opts);
        assert!(args.contains(&"bestaudio".to_string()));
        assert!(!args.contains(&"--extract-audio".to_string()));
    }

    #[test]
    fn passes_rate_limits_and_only_valid_forwarded_headers() {
        let mut opts = options(Path::new("C:\\temp"));
        opts.speed_limit = Some(1_000_000);
        opts.headers.insert("Cookie".into(), "SID=secret".into());
        opts.headers
            .insert("Bad\r\nHeader".into(), "ignored".into());
        opts.headers
            .insert("Referer".into(), "https://www.youtube.com/".into());
        let args = build_yt_dlp_download_args(&opts);
        assert!(args.contains(&"--limit-rate".to_string()));
        assert!(args.contains(&"1000000".to_string()));
        assert!(args.contains(&"--add-header".to_string()));
        assert!(args.contains(&"Cookie:SID=secret".to_string()));
        assert!(!args.iter().any(|arg| arg.contains("Bad\r\nHeader")));
    }

    struct WritingRunner {
        output: String,
        write_media: bool,
        requests: Mutex<Vec<YtDlpRunRequest>>,
    }

    impl WritingRunner {
        fn new(output: impl Into<String>, write_media: bool) -> Self {
            Self {
                output: output.into(),
                write_media,
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl YtDlpDownloadRunner for WritingRunner {
        async fn run(&self, request: YtDlpRunRequest) -> Result<String, EngineError> {
            if self.write_media {
                tokio::fs::write(request.work_dir.join("media.mp4"), b"media-bytes")
                    .await
                    .unwrap();
            }
            self.requests.lock().unwrap().push(request);
            Ok(self.output.clone())
        }
    }

    #[tokio::test]
    async fn downloads_and_resolves_the_reported_output() {
        let dir = tempdir();
        let opts = options(dir.path());
        let runner = WritingRunner::new("media.mp4", true);
        let result = download_with_yt_dlp(&runner, &opts, None).await.unwrap();
        assert_eq!(result.output_path, dir.path().join("media.mp4"));
        assert_eq!(result.reported_path, "media.mp4");
        assert!(!result.fell_back);
        assert!(dir.path().join(FRAGMENT_KEY_FILENAME).exists());
    }

    #[tokio::test]
    async fn falls_back_to_the_freshest_media_file_when_the_report_escapes() {
        let dir = tempdir();
        let opts = options(dir.path());
        let runner = WritingRunner::new(r"\\?\D:\elsewhere\media.mp4", true);
        let result = download_with_yt_dlp(&runner, &opts, None).await.unwrap();
        assert_eq!(result.output_path, dir.path().join("media.mp4"));
        assert!(result.fell_back);
    }

    struct EchoingRunner {
        output: ProcessOutput,
    }

    impl ProcessRunner for EchoingRunner {
        async fn run(&self, request: ProcessRequest) -> Result<ProcessOutput, EngineError> {
            if let Some(sink) = &request.on_line {
                for line in self.output.stdout.lines().chain(self.output.stderr.lines()) {
                    sink(line);
                }
            }
            Ok(self.output.clone())
        }
    }

    #[tokio::test]
    async fn the_process_runner_feeds_moth_progress_lines_to_the_callback() {
        let runner = ProcessDownloadRunner::new(EchoingRunner {
            output: ProcessOutput {
                code: Some(0),
                stdout: "[download] MOTH_PROGRESS\tmedia.f308.mp4\t100\t200\tNA\t10\t5\nC:\\temp\\media.mp4\n".into(),
                stderr: String::new(),
            },
        });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let callback_seen = seen.clone();
        let on_progress: ProgressCallback =
            Arc::new(move |progress| callback_seen.lock().unwrap().push(progress));
        let output = runner
            .run(YtDlpRunRequest {
                binary_path: PathBuf::from("yt-dlp"),
                args: vec![],
                work_dir: PathBuf::from("C:\\temp"),
                on_progress: Some(on_progress),
            })
            .await
            .unwrap();
        assert_eq!(output, r"C:\temp\media.mp4");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].downloaded_bytes, 100);
        assert_eq!(seen[0].total_bytes, Some(200));
    }

    #[tokio::test]
    async fn a_failed_transfer_reports_a_sanitized_detail() {
        let runner = ProcessDownloadRunner::new(EchoingRunner {
            output: ProcessOutput {
                code: Some(1),
                stdout: String::new(),
                stderr: "ERROR: unable to fetch https://cdn.example/media.mp4?sig=secret Cookie: SID=secret\n".into(),
            },
        });
        let error = runner
            .run(YtDlpRunRequest {
                binary_path: PathBuf::from("yt-dlp"),
                args: vec![],
                work_dir: PathBuf::from("C:\\temp"),
                on_progress: None,
            })
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("yt-dlp failed"));
        assert!(!message.contains("cdn.example"));
        assert!(!message.contains("SID=secret"));
        assert!(error.retryable);
    }
}
