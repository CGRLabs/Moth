//! FFmpeg work: MP3 transcode, mux, normalise, probe and full-decode
//! validation.
//!
//! A video is never reported complete on process success alone: it must first
//! pass [`validate_video_file`], which probes its streams and then decodes the
//! whole file (`ffmpeg -v error -f null -`).
//!
//! Every write follows the staged-then-promote discipline: encode to
//! `<output>.<suffix>`, verify it is non-empty, then atomically replace the
//! original. A failure deletes the stage and leaves the source byte-identical.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use moth_core::{EngineError, ErrorCode};
use url::Url;

use crate::paths::{promote_staged, resolve_within};
use crate::process::{ProcessOutput, ProcessRequest, ProcessRunner};
use crate::resolve::{MergeContainer, sanitize_resolver_message};

/// yt-dlp's VBR MP3 quality for local transcodes (0 = best).
pub const MP3_VBR_QUALITY: &str = "2";
/// Transcoder subprocess timeout: a long source file encodes for a while.
pub const TRANSCODE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Probing/validating timeout.
pub const VALIDATE_TIMEOUT: Duration = Duration::from_secs(30);

fn sanitize_ffmpeg_message(raw: &str) -> String {
    sanitize_resolver_message(raw)
}

#[derive(Debug, Clone)]
pub struct TranscodeOptions {
    pub ffmpeg_path: PathBuf,
    /// VBR quality level, default [`MP3_VBR_QUALITY`] (~190 kbps).
    pub quality: Option<String>,
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone)]
pub struct MuxOptions {
    pub ffmpeg_path: PathBuf,
    pub audio_url: String,
    pub container: MergeContainer,
    pub headers: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, Default)]
pub struct VideoValidationOptions {
    pub timeout: Option<Duration>,
    /// Defaults to true.
    pub require_audio: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoStreamInfo {
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub has_audio: bool,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

fn staged_path(output: &Path, suffix: &str) -> Result<PathBuf, EngineError> {
    let parent = output.parent().ok_or_else(|| {
        EngineError::new(ErrorCode::FileIo, "The output path has no parent folder")
    })?;
    let name = output
        .file_name()
        .ok_or_else(|| EngineError::new(ErrorCode::FileIo, "The output path has no file name"))?;
    resolve_within(parent, format!("{}.{suffix}", name.to_string_lossy()))
}

/// Builds the single-pass MP3 argv. Pure and unit-tested: one process,
/// audio-only, libmp3lame VBR - never a remux-then-encode chain.
pub fn build_ffmpeg_args(input_path: &Path, staged_path: &Path, quality: &str) -> Vec<String> {
    vec![
        "-y".to_string(),
        "-i".to_string(),
        input_path.to_string_lossy().into_owned(),
        "-vn".to_string(),
        "-map".to_string(),
        "0:a:0".to_string(),
        "-c:a".to_string(),
        "libmp3lame".to_string(),
        "-q:a".to_string(),
        quality.to_string(),
        "-f".to_string(),
        "mp3".to_string(),
        staged_path.to_string_lossy().into_owned(),
    ]
}

/// Forces an `.mp3` file name while keeping the stem intact.
pub fn with_mp3_extension(name: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{}.mp3", &name[..dot]),
        _ => format!("{name}.mp3"),
    }
}

pub fn with_video_extension(name: &str, extension: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{}.{extension}", &name[..dot]),
        _ => format!("{name}.{extension}"),
    }
}

fn forwarded_headers(headers: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut forwarded = Vec::new();
    for name in ["cookie", "referer", "user-agent"] {
        let Some((_, value)) = headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
        else {
            continue;
        };
        if value.contains('\r') || value.contains('\n') {
            continue;
        }
        let canonical = match name {
            "user-agent" => "User-Agent",
            "referer" => "Referer",
            _ => "Cookie",
        };
        forwarded.push((canonical.to_string(), value.clone()));
    }
    forwarded
}

/// Builds a safe stream-copy mux command for a local video and remote audio.
pub fn build_ffmpeg_mux_args(
    video_path: &Path,
    audio_url: &str,
    staged_path: &Path,
    container: MergeContainer,
    headers: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut args = vec![
        "-y".to_string(),
        "-protocol_whitelist".to_string(),
        "file,http,https,tcp,tls,crypto,data".to_string(),
        "-i".to_string(),
        video_path.to_string_lossy().into_owned(),
    ];
    let forwarded = forwarded_headers(headers);
    if !forwarded.is_empty() {
        let joined: String = forwarded
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect();
        args.push("-headers".to_string());
        args.push(joined);
    }
    args.extend([
        "-protocol_whitelist".to_string(),
        "http,https,tcp,tls,crypto".to_string(),
        "-rw_timeout".to_string(),
        "30000000".to_string(),
        "-i".to_string(),
        audio_url.to_string(),
        "-map".to_string(),
        "0:v:0".to_string(),
        "-map".to_string(),
        "1:a:0".to_string(),
        "-c".to_string(),
        "copy".to_string(),
    ]);
    if container == MergeContainer::Mp4 {
        args.push("-movflags".to_string());
        args.push("+faststart".to_string());
    }
    args.push("-f".to_string());
    args.push(container.as_str().to_string());
    args.push(staged_path.to_string_lossy().into_owned());
    args
}

fn ffmpeg_failure(prefix: &str, output: &ProcessOutput) -> EngineError {
    let detail = output
        .stderr_tail()
        .map(sanitize_ffmpeg_message)
        .filter(|detail| !detail.is_empty());
    EngineError::new(
        ErrorCode::Internal,
        match detail {
            Some(detail) => format!("{prefix}: {detail}"),
            None => prefix.to_string(),
        },
    )
}

async fn run_ffmpeg<R: ProcessRunner>(
    runner: &R,
    request: ProcessRequest,
) -> Result<ProcessOutput, EngineError> {
    runner.run(request).await
}

/// Single-pass transcode of a grabbed file to MP3, staged then atomically
/// promoted over `output_path`.
pub async fn transcode_to_mp3<R: ProcessRunner>(
    runner: &R,
    input_path: &Path,
    output_path: &Path,
    options: &TranscodeOptions,
) -> Result<PathBuf, EngineError> {
    let quality = options.quality.as_deref().unwrap_or(MP3_VBR_QUALITY);
    if quality.len() != 1 || !quality.as_bytes()[0].is_ascii_digit() {
        return Err(EngineError::new(
            ErrorCode::Internal,
            "Invalid MP3 quality - expected a single VBR level 0-9",
        ));
    }
    let metadata = tokio::fs::metadata(input_path).await.map_err(|_| {
        EngineError::new(
            ErrorCode::FileIo,
            "The grabbed file is missing, so it cannot be converted to MP3",
        )
    })?;
    if metadata.len() == 0 {
        return Err(EngineError::new(
            ErrorCode::FileIo,
            "The grabbed file is empty, so it cannot be converted to MP3",
        ));
    }

    let staged = staged_path(output_path, "mothconvert")?;
    tracing::info!(input = %input_path.display(), quality, "Converting grab to MP3");
    let args = build_ffmpeg_args(input_path, &staged, quality);
    let result = run_ffmpeg(
        runner,
        ProcessRequest::new(&options.ffmpeg_path)
            .args(args)
            .timeout(options.timeout.unwrap_or(TRANSCODE_TIMEOUT)),
    )
    .await;
    match result {
        Ok(output) if output.success() => {}
        Ok(output) => {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(ffmpeg_failure("Could not convert the grab to MP3", &output));
        }
        Err(error) => {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(error);
        }
    }

    let staged_size = tokio::fs::metadata(&staged)
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if staged_size == 0 {
        let _ = tokio::fs::remove_file(&staged).await;
        return Err(EngineError::new(
            ErrorCode::Internal,
            "The MP3 conversion produced an empty file; the grab was left unchanged",
        ));
    }
    if let Err(error) = promote_staged(&staged, output_path, true).await {
        let _ = tokio::fs::remove_file(&staged).await;
        return Err(EngineError::new(
            ErrorCode::FileIo,
            format!(
                "Could not replace the grab with its MP3 version: {}",
                error.message
            ),
        ));
    }
    tracing::info!(output = %output_path.display(), "Grab converted to MP3");
    Ok(output_path.to_path_buf())
}

/// Muxes a separate remote audio track into a completed local video track.
pub async fn mux_audio_into_video<R: ProcessRunner>(
    runner: &R,
    video_path: &Path,
    output_path: &Path,
    options: &MuxOptions,
) -> Result<PathBuf, EngineError> {
    let audio = Url::parse(&options.audio_url)
        .map_err(|_| EngineError::new(ErrorCode::Internal, "Invalid media mux inputs"))?;
    if !matches!(audio.scheme(), "http" | "https") {
        return Err(EngineError::new(
            ErrorCode::Internal,
            "Invalid media mux inputs",
        ));
    }
    let metadata = tokio::fs::metadata(video_path).await.map_err(|_| {
        EngineError::new(
            ErrorCode::FileIo,
            "The grabbed video is missing, so its audio cannot be merged",
        )
    })?;
    if metadata.len() == 0 {
        return Err(EngineError::new(
            ErrorCode::FileIo,
            "The grabbed video is empty, so its audio cannot be merged",
        ));
    }

    let staged = staged_path(output_path, "mothmerge")?;
    tracing::info!(input = %video_path.display(), container = %options.container, "Merging a separate audio track into the video");
    let args = build_ffmpeg_mux_args(
        video_path,
        &options.audio_url,
        &staged,
        options.container,
        &options.headers,
    );
    let result = run_ffmpeg(
        runner,
        ProcessRequest::new(&options.ffmpeg_path)
            .args(args)
            .timeout(options.timeout.unwrap_or(TRANSCODE_TIMEOUT)),
    )
    .await;
    match result {
        Ok(output) if output.success() => {}
        Ok(output) => {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(ffmpeg_failure("Could not merge the audio track", &output));
        }
        Err(error) => {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(error);
        }
    }

    let staged_size = tokio::fs::metadata(&staged)
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if staged_size == 0 {
        let _ = tokio::fs::remove_file(&staged).await;
        return Err(EngineError::new(
            ErrorCode::Internal,
            "The audio merge produced an empty file; the grabbed video was left unchanged",
        ));
    }
    if let Err(error) = promote_staged(&staged, output_path, true).await {
        let _ = tokio::fs::remove_file(&staged).await;
        return Err(EngineError::new(
            ErrorCode::FileIo,
            format!(
                "Could not replace the grab with its merged version: {}",
                error.message
            ),
        ));
    }
    tracing::info!(output = %output_path.display(), "Separate audio track merged");
    Ok(output_path.to_path_buf())
}

fn parse_codec_token(line: &str, kind: &str) -> Option<String> {
    // e.g. "Stream #0:0: Video: h264 (High) ..." -> "h264"
    let marker = format!(": {kind}:");
    let index = line.find(&marker)?;
    let rest = line[index + marker.len()..].trim_start();
    let token: String = rest
        .chars()
        .take_while(|ch| !ch.is_whitespace() && *ch != ',' && *ch != '(')
        .collect();
    (!token.is_empty()).then(|| token.to_ascii_lowercase())
}

fn parse_dimensions(line: &str) -> Option<(u32, u32)> {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let width_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        let width_end = index;
        if bytes.get(index) != Some(&b'x') {
            continue;
        }
        let height_start = index + 1;
        let mut height_end = height_start;
        while height_end < bytes.len() && bytes[height_end].is_ascii_digit() {
            height_end += 1;
        }
        let width_len = width_end - width_start;
        let height_len = height_end - height_start;
        let before_ok =
            width_start == 0 || matches!(bytes[width_start - 1], b',' | b' ' | b'[' | b'(');
        let after_ok = height_end == bytes.len()
            || matches!(bytes[height_end], b',' | b' ' | b'[' | b']' | b'(' | b')');
        if (2..=5).contains(&width_len) && (2..=5).contains(&height_len) && before_ok && after_ok {
            let width = line[width_start..width_end].parse().ok()?;
            let height = line[height_start..height_end].parse().ok()?;
            return Some((width, height));
        }
    }
    None
}

/// Probes codecs via `ffmpeg -i` stderr (no ffprobe binary needed).
pub async fn probe_video_codecs<R: ProcessRunner>(
    runner: &R,
    ffmpeg_path: &Path,
    file_path: &Path,
    timeout: Duration,
) -> Result<VideoStreamInfo, EngineError> {
    let output = runner
        .run(
            ProcessRequest::new(ffmpeg_path)
                .args([
                    "-hide_banner".to_string(),
                    "-i".to_string(),
                    file_path.to_string_lossy().into_owned(),
                ])
                .timeout(timeout),
        )
        .await?;
    // ffmpeg exits non-zero for `-i` with no output; streams are in stderr.
    let mut info = VideoStreamInfo::default();
    for line in output.stderr.lines() {
        if info.video_codec.is_none() && line.contains(": Video:") {
            info.video_codec = parse_codec_token(line, "Video");
            if let Some((width, height)) = parse_dimensions(line) {
                info.width = Some(width);
                info.height = Some(height);
            }
        } else if info.audio_codec.is_none() && line.contains(": Audio:") {
            info.audio_codec = parse_codec_token(line, "Audio");
        }
    }
    info.has_audio = info.audio_codec.is_some();
    Ok(info)
}

/// Rejects missing streams and files that cannot be fully decoded.
///
/// This is the completion gate: process success or a non-zero file size is
/// not evidence that a video plays.
pub async fn validate_video_file<R: ProcessRunner>(
    runner: &R,
    ffmpeg_path: &Path,
    file_path: &Path,
    options: &VideoValidationOptions,
) -> Result<VideoStreamInfo, EngineError> {
    let timeout = options.timeout.unwrap_or(VALIDATE_TIMEOUT);
    let info = probe_video_codecs(runner, ffmpeg_path, file_path, timeout)
        .await
        .map_err(|error| {
            EngineError::new(
                ErrorCode::FileIo,
                format!("Could not inspect the downloaded video: {}", error.message),
            )
            .with_source(error)
        })?;
    if info.video_codec.is_none() {
        return Err(EngineError::new(
            ErrorCode::FileIo,
            "The downloaded file does not contain a readable video stream",
        ));
    }
    if options.require_audio.unwrap_or(true) && !info.has_audio {
        return Err(EngineError::new(
            ErrorCode::FileIo,
            "The downloaded video is missing its expected audio stream",
        ));
    }

    let output = runner
        .run(
            ProcessRequest::new(ffmpeg_path)
                .args([
                    "-hide_banner".to_string(),
                    "-v".to_string(),
                    "error".to_string(),
                    "-xerror".to_string(),
                    "-i".to_string(),
                    file_path.to_string_lossy().into_owned(),
                    "-map".to_string(),
                    "0:v:0".to_string(),
                    "-map".to_string(),
                    "0:a:0?".to_string(),
                    "-f".to_string(),
                    "null".to_string(),
                    "-".to_string(),
                ])
                .timeout(timeout),
        )
        .await?;
    if !output.success() {
        let detail = output
            .stderr_tail()
            .map(sanitize_ffmpeg_message)
            .filter(|detail| !detail.is_empty());
        return Err(EngineError::new(
            ErrorCode::FileIo,
            match detail {
                Some(detail) => {
                    format!("The downloaded video failed its full decode check: {detail}")
                }
                None => "The downloaded video failed its full decode check".to_string(),
            },
        ));
    }
    Ok(info)
}

fn is_h264(codec: Option<&str>) -> bool {
    matches!(codec, Some("h264" | "avc" | "avc1" | "avc3"))
}

fn is_aac(codec: Option<&str>) -> bool {
    matches!(codec, Some("aac" | "mp4a"))
}

/// True when the file is already broadly playable (H.264 video + AAC/no
/// audio).
pub fn is_playable_mp4(info: &VideoStreamInfo) -> bool {
    if !is_h264(info.video_codec.as_deref()) {
        return false;
    }
    if info.has_audio && !is_aac(info.audio_codec.as_deref()) {
        return false;
    }
    true
}

/// Builds an H.264/AAC normalise command; pure for tests.
pub fn build_video_normalize_args(
    input_path: &Path,
    staged_path: &Path,
    info: &VideoStreamInfo,
) -> Vec<String> {
    let mut args = vec![
        "-y".to_string(),
        "-i".to_string(),
        input_path.to_string_lossy().into_owned(),
        "-map".to_string(),
        "0:v:0".to_string(),
    ];
    if info.has_audio {
        args.push("-map".to_string());
        args.push("0:a:0".to_string());
    }
    if is_h264(info.video_codec.as_deref()) {
        args.extend(["-c:v".to_string(), "copy".to_string()]);
    } else {
        args.extend([
            "-c:v".to_string(),
            "libx264".to_string(),
            "-preset".to_string(),
            "veryfast".to_string(),
            "-crf".to_string(),
            "23".to_string(),
            "-pix_fmt".to_string(),
            "yuv420p".to_string(),
        ]);
    }
    if !info.has_audio {
        args.push("-an".to_string());
    } else if is_aac(info.audio_codec.as_deref()) {
        args.extend(["-c:a".to_string(), "copy".to_string()]);
    } else {
        args.extend([
            "-c:a".to_string(),
            "aac".to_string(),
            "-b:a".to_string(),
            "192k".to_string(),
        ]);
    }
    args.extend([
        "-movflags".to_string(),
        "+faststart".to_string(),
        "-f".to_string(),
        "mp4".to_string(),
        staged_path.to_string_lossy().into_owned(),
    ]);
    args
}

/// Re-encodes only when needed so the final MP4 plays everywhere
/// (H.264 + AAC). Returns true when a transcode ran, false when the file was
/// already playable.
pub async fn normalize_video_to_mp4<R: ProcessRunner>(
    runner: &R,
    file_path: &Path,
    ffmpeg_path: &Path,
    timeout: Option<Duration>,
) -> Result<bool, EngineError> {
    let info = probe_video_codecs(
        runner,
        ffmpeg_path,
        file_path,
        timeout.unwrap_or(VALIDATE_TIMEOUT),
    )
    .await?;
    if info.video_codec.is_none() {
        return Err(EngineError::new(
            ErrorCode::FileIo,
            "The downloaded file does not contain a readable video stream",
        ));
    }
    if is_playable_mp4(&info) {
        return Ok(false);
    }

    let staged = staged_path(file_path, "mothnormalize")?;
    tracing::info!(
        input = %file_path.display(),
        video_codec = ?info.video_codec,
        audio_codec = ?info.audio_codec,
        "Normalizing video to H.264/AAC"
    );
    let args = build_video_normalize_args(file_path, &staged, &info);
    let result = run_ffmpeg(
        runner,
        ProcessRequest::new(ffmpeg_path)
            .args(args)
            .timeout(timeout.unwrap_or(TRANSCODE_TIMEOUT)),
    )
    .await;
    match result {
        Ok(output) if output.success() => {}
        Ok(output) => {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(ffmpeg_failure(
                "Could not normalize the video to H.264/AAC",
                &output,
            ));
        }
        Err(error) => {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(error);
        }
    }

    let staged_size = tokio::fs::metadata(&staged)
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if staged_size == 0 {
        let _ = tokio::fs::remove_file(&staged).await;
        return Err(EngineError::new(
            ErrorCode::Internal,
            "Video normalization produced an empty file; the download was left unchanged",
        ));
    }
    validate_video_file(
        runner,
        ffmpeg_path,
        &staged,
        &VideoValidationOptions {
            timeout,
            require_audio: Some(info.has_audio),
        },
    )
    .await
    .inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })?;
    if let Err(error) = promote_staged(&staged, file_path, true).await {
        let _ = tokio::fs::remove_file(&staged).await;
        return Err(EngineError::new(
            ErrorCode::FileIo,
            format!(
                "Could not replace the video with its normalized version: {}",
                error.message
            ),
        ));
    }
    tracing::info!(output = %file_path.display(), "Video normalized to H.264/AAC");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn args_strings(args: &[String]) -> Vec<&str> {
        args.iter().map(String::as_str).collect()
    }

    #[test]
    fn builds_a_single_pass_libmp3lame_vbr_command() {
        let args = build_ffmpeg_args(
            Path::new("/tmp/in.m4a"),
            Path::new("/tmp/out.mp3.mothconvert"),
            "2",
        );
        assert_eq!(
            args_strings(&args),
            vec![
                "-y",
                "-i",
                "/tmp/in.m4a",
                "-vn",
                "-map",
                "0:a:0",
                "-c:a",
                "libmp3lame",
                "-q:a",
                "2",
                "-f",
                "mp3",
                "/tmp/out.mp3.mothconvert"
            ]
        );
        assert_eq!(args.iter().filter(|arg| *arg == "-i").count(), 1);
    }

    #[test]
    fn forces_the_requested_extensions() {
        assert_eq!(with_mp3_extension("song.m4a"), "song.mp3");
        assert_eq!(with_mp3_extension("song.mp3"), "song.mp3");
        assert_eq!(with_mp3_extension("noext"), "noext.mp3");
        assert_eq!(with_video_extension("clip.mp4", "mkv"), "clip.mkv");
    }

    #[test]
    fn builds_a_stream_copy_mux_with_a_protocol_whitelist() {
        let headers = BTreeMap::from([
            ("Cookie".to_string(), "session=value".to_string()),
            (
                "Referer".to_string(),
                "https://example.com/watch".to_string(),
            ),
            ("User-Agent".to_string(), "Moth/1".to_string()),
        ]);
        let args = build_ffmpeg_mux_args(
            Path::new("/tmp/video.mp4"),
            "https://cdn.example/audio.m4a?sig=secret",
            Path::new("/tmp/output.mp4.mothmerge"),
            MergeContainer::Mp4,
            &headers,
        );
        let joined = args.join(" ");
        assert!(args.contains(&"/tmp/video.mp4".to_string()));
        assert!(args.contains(&"https://cdn.example/audio.m4a?sig=secret".to_string()));
        assert!(args.contains(&"0:v:0".to_string()));
        assert!(args.contains(&"1:a:0".to_string()));
        assert!(args.contains(&"copy".to_string()));
        assert!(args.contains(&"+faststart".to_string()));
        assert!(args.contains(&"-f".to_string()));
        assert!(args.contains(&"mp4".to_string()));
        assert!(args.contains(&"Cookie: session=value\r\nReferer: https://example.com/watch\r\nUser-Agent: Moth/1\r\n".to_string()));
        assert!(joined.contains("file,http,https,tcp,tls,crypto,data"));
        assert!(!joined.contains("cookies-from-browser"));
    }

    #[test]
    fn drops_injected_newlines_from_forwarded_mux_headers() {
        let headers =
            BTreeMap::from([("cookie".to_string(), "a=b\r\nOther: injected".to_string())]);
        let args = build_ffmpeg_mux_args(
            Path::new("/tmp/video.webm"),
            "https://cdn.example/audio.webm",
            Path::new("/tmp/output.webm.mothmerge"),
            MergeContainer::WebM,
            &headers,
        );
        assert!(!args.contains(&"-headers".to_string()));
        assert!(!args.join(" ").contains("Other: injected"));
    }

    #[test]
    fn playability_requires_h264_and_aac_or_no_audio() {
        assert!(is_playable_mp4(&VideoStreamInfo {
            video_codec: Some("h264".into()),
            audio_codec: Some("aac".into()),
            has_audio: true,
            ..Default::default()
        }));
        assert!(is_playable_mp4(&VideoStreamInfo {
            video_codec: Some("avc1".into()),
            audio_codec: None,
            has_audio: false,
            ..Default::default()
        }));
        assert!(!is_playable_mp4(&VideoStreamInfo {
            video_codec: Some("vp9".into()),
            audio_codec: Some("opus".into()),
            has_audio: true,
            ..Default::default()
        }));
        assert!(!is_playable_mp4(&VideoStreamInfo {
            video_codec: Some("h264".into()),
            audio_codec: Some("opus".into()),
            has_audio: true,
            ..Default::default()
        }));
        assert!(!is_playable_mp4(&VideoStreamInfo {
            video_codec: None,
            ..Default::default()
        }));
    }

    #[test]
    fn normalize_re_encodes_only_what_is_not_playable() {
        let vp9 = build_video_normalize_args(
            Path::new("/tmp/in.webm"),
            Path::new("/tmp/in.webm.mothnormalize"),
            &VideoStreamInfo {
                video_codec: Some("vp9".into()),
                audio_codec: Some("opus".into()),
                has_audio: true,
                width: Some(1920),
                height: Some(1080),
            },
        );
        let joined = vp9.join(" ");
        assert!(joined.contains("-c:v libx264"));
        assert!(joined.contains("-pix_fmt yuv420p"));
        assert!(joined.contains("-c:a aac"));
        assert!(joined.contains("-movflags +faststart"));

        let already = build_video_normalize_args(
            Path::new("/tmp/in.mp4"),
            Path::new("/tmp/in.mp4.mothnormalize"),
            &VideoStreamInfo {
                video_codec: Some("h264".into()),
                audio_codec: Some("aac".into()),
                has_audio: true,
                ..Default::default()
            },
        );
        let joined = already.join(" ");
        assert!(joined.contains("-c:v copy"));
        assert!(joined.contains("-c:a copy"));
    }

    struct ScriptedRunner {
        outputs: Mutex<Vec<ProcessOutput>>,
        requests: Mutex<Vec<ProcessRequest>>,
        on_run: Option<Arc<dyn Fn(&ProcessRequest) + Send + Sync>>,
    }

    impl ScriptedRunner {
        fn new(outputs: Vec<ProcessOutput>) -> Self {
            Self {
                outputs: Mutex::new(outputs),
                requests: Mutex::new(Vec::new()),
                on_run: None,
            }
        }

        fn with_side_effect(mut self, effect: Arc<dyn Fn(&ProcessRequest) + Send + Sync>) -> Self {
            self.on_run = Some(effect);
            self
        }
    }

    impl ProcessRunner for ScriptedRunner {
        async fn run(&self, request: ProcessRequest) -> Result<ProcessOutput, EngineError> {
            if let Some(effect) = &self.on_run {
                effect(&request);
            }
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

    fn ok() -> ProcessOutput {
        ProcessOutput {
            code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn probe_stderr(video: &str, audio: Option<&str>, dimensions: Option<&str>) -> ProcessOutput {
        let mut stderr = format!(
            "Stream #0:0: Video: {video}, yuv420p, {} , 30 fps\n",
            dimensions.unwrap_or("")
        );
        if let Some(audio) = audio {
            stderr.push_str(&format!("Stream #0:1: Audio: {audio}, 48000 Hz, stereo\n"));
        }
        ProcessOutput {
            code: Some(1),
            stdout: String::new(),
            stderr,
        }
    }

    #[tokio::test]
    async fn probes_codecs_and_dimensions_from_stderr() {
        let runner = ScriptedRunner::new(vec![probe_stderr(
            "h264 (High)",
            Some("aac (LC)"),
            Some("1920x1080"),
        )]);
        let info = probe_video_codecs(
            &runner,
            Path::new("ffmpeg"),
            Path::new("in.mp4"),
            VALIDATE_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(info.video_codec.as_deref(), Some("h264"));
        assert_eq!(info.audio_codec.as_deref(), Some("aac"));
        assert!(info.has_audio);
        assert_eq!(info.width, Some(1920));
        assert_eq!(info.height, Some(1080));
    }

    #[tokio::test]
    async fn validation_requires_a_video_stream_and_a_full_decode() {
        let runner = ScriptedRunner::new(vec![
            probe_stderr("h264", Some("aac"), Some("640x360")),
            ok(),
        ]);
        let info = validate_video_file(
            &runner,
            Path::new("ffmpeg"),
            Path::new("in.mp4"),
            &VideoValidationOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(info.video_codec.as_deref(), Some("h264"));

        let missing_video = ScriptedRunner::new(vec![probe_stderr("", Some("aac"), None)]);
        assert!(
            validate_video_file(
                &missing_video,
                Path::new("ffmpeg"),
                Path::new("in.mp4"),
                &VideoValidationOptions::default()
            )
            .await
            .is_err()
        );

        let missing_audio = ScriptedRunner::new(vec![probe_stderr("h264", None, None)]);
        let error = validate_video_file(
            &missing_audio,
            Path::new("ffmpeg"),
            Path::new("in.mp4"),
            &VideoValidationOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("audio"));
    }

    #[tokio::test]
    async fn a_failed_decode_check_rejects_the_video() {
        let runner = ScriptedRunner::new(vec![
            probe_stderr("h264", Some("aac"), None),
            ProcessOutput {
                code: Some(1),
                stdout: String::new(),
                stderr: "Invalid NAL unit size\n".into(),
            },
        ]);
        let error = validate_video_file(
            &runner,
            Path::new("ffmpeg"),
            Path::new("in.mp4"),
            &VideoValidationOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("full decode check"));
        assert!(error.to_string().contains("Invalid NAL"));
    }

    #[tokio::test]
    async fn transcodes_to_a_staged_file_then_promotes_it() {
        let dir = tempdir();
        let input = dir.path().join("in.m4a");
        tokio::fs::write(&input, b"source").await.unwrap();
        let output = dir.path().join("out.mp3");
        tokio::fs::write(&output, b"old").await.unwrap();
        let runner = ScriptedRunner::new(vec![ok()]).with_side_effect(Arc::new(
            |request: &ProcessRequest| {
                let staged = request.args.last().unwrap();
                std::fs::write(staged, b"encoded-mp3").unwrap();
            },
        ));
        let result = transcode_to_mp3(
            &runner,
            &input,
            &output,
            &TranscodeOptions {
                ffmpeg_path: PathBuf::from("ffmpeg"),
                quality: None,
                timeout: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(result, output);
        assert_eq!(tokio::fs::read(&output).await.unwrap(), b"encoded-mp3");
        assert!(!dir.path().join("out.mp3.mothconvert").exists());
    }

    #[tokio::test]
    async fn a_failed_transcode_leaves_the_source_untouched() {
        let dir = tempdir();
        let input = dir.path().join("in.m4a");
        tokio::fs::write(&input, b"source").await.unwrap();
        let output = dir.path().join("out.mp3");
        tokio::fs::write(&output, b"old").await.unwrap();
        let runner = ScriptedRunner::new(vec![ProcessOutput {
            code: Some(1),
            stdout: String::new(),
            stderr: "encoder exploded\n".into(),
        }]);
        let error = transcode_to_mp3(
            &runner,
            &input,
            &output,
            &TranscodeOptions {
                ffmpeg_path: PathBuf::from("ffmpeg"),
                quality: None,
                timeout: None,
            },
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("encoder exploded"));
        assert_eq!(tokio::fs::read(&output).await.unwrap(), b"old");
        assert_eq!(tokio::fs::read(&input).await.unwrap(), b"source");
        assert!(!dir.path().join("out.mp3.mothconvert").exists());
    }

    #[tokio::test]
    async fn muxes_audio_into_a_staged_file_then_promotes_it() {
        let dir = tempdir();
        let video = dir.path().join("video.mp4");
        tokio::fs::write(&video, b"video").await.unwrap();
        let output = dir.path().join("merged.mp4");
        let runner = ScriptedRunner::new(vec![ok()]).with_side_effect(Arc::new(
            |request: &ProcessRequest| {
                let staged = request.args.last().unwrap();
                std::fs::write(staged, b"muxed").unwrap();
            },
        ));
        let result = mux_audio_into_video(
            &runner,
            &video,
            &output,
            &MuxOptions {
                ffmpeg_path: PathBuf::from("ffmpeg"),
                audio_url: "https://cdn.example/audio.m4a".into(),
                container: MergeContainer::Mp4,
                headers: BTreeMap::new(),
                timeout: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(result, output);
        assert_eq!(tokio::fs::read(&output).await.unwrap(), b"muxed");
    }

    #[tokio::test]
    async fn normalize_validates_the_staged_output_before_promoting() {
        let dir = tempdir();
        let input = dir.path().join("in.mp4");
        tokio::fs::write(&input, b"original").await.unwrap();
        let runner = ScriptedRunner::new(vec![
            probe_stderr("vp9", Some("opus"), Some("1280x720")),
            ok(),
            probe_stderr("h264", Some("aac"), Some("1280x720")),
            ok(),
        ])
        .with_side_effect(Arc::new(|request: &ProcessRequest| {
            if request.args.iter().any(|arg| arg == "libx264") {
                let staged = request.args.last().unwrap();
                std::fs::write(staged, b"normalized").unwrap();
            }
        }));
        let changed = normalize_video_to_mp4(&runner, &input, Path::new("ffmpeg"), None)
            .await
            .unwrap();
        assert!(changed);
        assert_eq!(tokio::fs::read(&input).await.unwrap(), b"normalized");
        assert!(!dir.path().join("in.mp4.mothnormalize").exists());
    }

    #[tokio::test]
    async fn normalize_leaves_a_playable_file_alone() {
        let dir = tempdir();
        let input = dir.path().join("in.mp4");
        tokio::fs::write(&input, b"playable").await.unwrap();
        let runner = ScriptedRunner::new(vec![probe_stderr("h264", Some("aac"), Some("640x360"))]);
        assert!(
            !normalize_video_to_mp4(&runner, &input, Path::new("ffmpeg"), None)
                .await
                .unwrap()
        );
        assert_eq!(tokio::fs::read(&input).await.unwrap(), b"playable");
    }
}
