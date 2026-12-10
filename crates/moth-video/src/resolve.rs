//! Page-URL resolution.
//!
//! The resolver tier runs yt-dlp in JSON-dump mode (`-J`): it lists page
//! metadata and available streams without downloading media. YouTube
//! transfers are later delegated to yt-dlp; other supported pages select a
//! direct URL for Moth's chunk pipeline.
//!
//! Hard rules carried over from the TypeScript app:
//!  - the selected quality is a maximum; the best stream at or below it wins,
//!    and a separate audio track is muxed when that yields higher video
//!    quality than an available single-file stream;
//!  - audio direct-copy happens only when `acodec` is actually MP3 - an AAC
//!    or Opus track renamed `.mp3` breaks tags and players, so it transcodes;
//!  - cookies travel only as forwarded headers (`--add-header`).
//!    `--cookies-from-browser` is NEVER used: the app must not reach into the
//!    user's browser profile;
//!  - protected playback is not refused by format flag.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use moth_core::{EngineError, ErrorCode};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::paths::sanitize_filename;
use crate::process::{ProcessRequest, ProcessRunner};

/// Policy maximum when the caller does not select a quality.
pub const VIDEO_MAX_HEIGHT: u32 = 720;
/// The video quality caps the UI offers.
pub const VIDEO_QUALITIES: [u32; 6] = [360, 480, 720, 1080, 1440, 2160];
/// Resolver subprocess timeout: listing formats must not hang a grab.
pub const RESOLVER_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCaptureFormat {
    Video,
    Audio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AudioOutputFormat {
    #[default]
    Mp3,
    Source,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeContainer {
    Mp4,
    WebM,
    Mkv,
}

impl MergeContainer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::WebM => "webm",
            Self::Mkv => "mkv",
        }
    }
}

impl std::fmt::Display for MergeContainer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct YtDlpThumbnail {
    pub url: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct YtDlpFormat {
    pub url: Option<String>,
    pub protocol: Option<String>,
    pub ext: Option<String>,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub height: Option<u32>,
    pub abr: Option<f64>,
    pub vbr: Option<f64>,
    pub tbr: Option<f64>,
    pub format_id: Option<String>,
    pub has_drm: Option<bool>,
    pub thumbnail: Option<String>,
    pub http_headers: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct YtDlpSubtitle {
    pub url: Option<String>,
    pub ext: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct YtDlpDump {
    pub id: Option<String>,
    pub extractor_key: Option<String>,
    pub title: Option<String>,
    pub thumbnail: Option<String>,
    pub thumbnails: Option<Vec<YtDlpThumbnail>>,
    pub duration: Option<f64>,
    pub http_headers: Option<BTreeMap<String, String>>,
    pub formats: Option<Vec<YtDlpFormat>>,
    pub subtitles: Option<BTreeMap<String, Vec<YtDlpSubtitle>>>,
    pub automatic_captions: Option<BTreeMap<String, Vec<YtDlpSubtitle>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoHint {
    /// True when the grabbed file must still be transcoded to MP3.
    pub needs_transcode: bool,
    pub acodec: Option<String>,
    pub vcodec: Option<String>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MediaHint {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_image: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSubtitleTrack {
    pub language: String,
    pub url: String,
    pub extension: String,
    pub automatic: bool,
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct ResolvedVideo {
    /// Direct file URL for the chunk engine.
    pub url: String,
    pub filename: Option<String>,
    pub hint: Option<VideoHint>,
    /// Separate audio URL to mux after the video track completes.
    pub audio_url: Option<String>,
    /// Safe request headers supplied by yt-dlp for the selected stream.
    pub headers: BTreeMap<String, String>,
    /// Headers supplied for a separately resolved audio stream.
    pub audio_headers: BTreeMap<String, String>,
    pub merge_container: Option<MergeContainer>,
    pub media_hint: Option<MediaHint>,
    pub source_key: Option<String>,
    pub subtitle_tracks: Vec<MediaSubtitleTrack>,
}

#[derive(Debug, Clone, Default)]
pub struct ResolveVideoOptions {
    /// Extension-forwarded `Cookie` header value (never a browser profile).
    pub cookies: Option<String>,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    pub timeout: Option<Duration>,
    pub video_quality: Option<u32>,
    pub audio_format: Option<AudioOutputFormat>,
    pub subtitle_languages: Vec<String>,
    /// Return page metadata without selecting direct URLs when yt-dlp owns
    /// the transfer.
    pub transfer_with_yt_dlp: bool,
}

/// Builds the resolver argv. Pure, so the never-`--cookies-from-browser`
/// rule is pinned by a test rather than by review.
pub fn build_yt_dlp_args(page_url: &str, options: &ResolveVideoOptions) -> Vec<String> {
    let mut args = vec![
        "-J".to_string(),
        "--no-warnings".to_string(),
        "--no-playlist".to_string(),
    ];
    if let Some(user_agent) = &options.user_agent {
        args.push("--user-agent".to_string());
        args.push(user_agent.clone());
    }
    if let Some(referer) = &options.referer {
        args.push("--referer".to_string());
        args.push(referer.clone());
    }
    if let Some(cookies) = &options.cookies {
        args.push("--add-header".to_string());
        args.push(format!("Cookie: {cookies}"));
    }
    args.push(page_url.to_string());
    args
}

/// Keeps resolver diagnostics generic and free of URLs or credentials.
///
/// Vendor error lines name extractors, sites and signed media URLs. The site
/// name becomes "the media page", every http(s) URL becomes `[media URL]`,
/// and header-like secrets are redacted.
pub fn sanitize_resolver_message(raw: &str) -> String {
    let without_urls = redact_urls(raw);
    let without_site = replace_case_insensitive(&without_urls, "youtube", "the media page");
    let mut lines = Vec::new();
    for line in without_site.lines() {
        let lower = line.to_ascii_lowercase();
        let sensitive_at = [
            "cookie:",
            "set-cookie:",
            "authorization:",
            "proxy-authorization:",
            "x-api-key:",
        ]
        .iter()
        .filter_map(|name| lower.find(name))
        .min();
        match sensitive_at {
            Some(position) => {
                let colon = line[position..]
                    .find(':')
                    .map(|offset| position + offset)
                    .unwrap_or(position);
                lines.push(format!("{} [redacted]", &line[..=colon]));
            }
            None => lines.push(line.to_string()),
        }
    }
    lines.join("\n").trim().to_string()
}

fn redact_urls(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut rest = raw;
    loop {
        let lower = rest.to_ascii_lowercase();
        let next = [lower.find("http://"), lower.find("https://")]
            .into_iter()
            .flatten()
            .min();
        let Some(index) = next else {
            output.push_str(rest);
            break;
        };
        output.push_str(&rest[..index]);
        let tail = &rest[index..];
        let end = tail
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | ')' | ']'))
            .map(|(offset, _)| offset)
            .unwrap_or(tail.len());
        output.push_str("[media URL]");
        rest = &tail[end..];
    }
    output
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    let lower_haystack = haystack.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let mut output = String::with_capacity(haystack.len());
    let mut cursor = 0;
    while let Some(found) = lower_haystack[cursor..].find(&lower_needle) {
        let start = cursor + found;
        output.push_str(&haystack[cursor..start]);
        output.push_str(replacement);
        cursor = start + needle.len();
    }
    output.push_str(&haystack[cursor..]);
    output
}

/// Parses and validates a `yt-dlp -J` dump. Throws a clear error, never raw
/// JSON.
pub fn parse_yt_dlp_dump(input: &str) -> Result<YtDlpDump, EngineError> {
    let value: serde_json::Value = serde_json::from_str(input).map_err(|error| {
        EngineError::new(
            ErrorCode::Internal,
            "The resolver returned an unreadable response for this page",
        )
        .with_source(error)
    })?;
    parse_yt_dlp_value(value)
}

/// Validates an already-decoded JSON value.
pub fn parse_yt_dlp_value(value: serde_json::Value) -> Result<YtDlpDump, EngineError> {
    serde_json::from_value(value).map_err(|error| {
        EngineError::new(
            ErrorCode::Internal,
            "The resolver returned a response this version does not understand",
        )
        .with_source(error)
    })
}

fn is_http_url(value: &str) -> bool {
    Url::parse(value)
        .map(|url| matches!(url.scheme(), "http" | "https"))
        .unwrap_or(false)
}

fn starts_with_any(codec: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|prefix| codec.starts_with(prefix))
}

fn has_audio(codec: Option<&str>) -> bool {
    let Some(codec) = codec else {
        return false;
    };
    let codec = codec.to_ascii_lowercase();
    starts_with_any(
        &codec,
        &[
            "aac",
            "mp1",
            "mp2",
            "mp3",
            "mp4a",
            "opus",
            "vorbis",
            "flac",
            "alac",
            "ac3",
            "ac-3",
            "eac3",
            "e-ac3",
            "e-ac-3",
            "dts",
            "truehd",
            "pcm",
            "speex",
            "amr",
            "wma",
            "atrac",
            "cook",
            "gsm",
            "nellymoser",
            "ra",
            "wavpack",
        ],
    )
}

fn has_video(codec: Option<&str>) -> bool {
    let Some(codec) = codec else {
        return false;
    };
    let codec = codec.to_ascii_lowercase();
    starts_with_any(
        &codec,
        &[
            "avc",
            "h263",
            "h264",
            "h265",
            "h.263",
            "h.264",
            "h.265",
            "hevc",
            "hvc1",
            "hev1",
            "vp8",
            "vp9",
            "vp08",
            "vp09",
            "vp10",
            "av01",
            "av1",
            "theora",
            "mpeg1",
            "mpeg2",
            "mpeg4",
            "mpegvideo",
            "mpeg1video",
            "mpeg2video",
            "mpeg4video",
            "prores",
            "dvvideo",
            "wmv",
            "vc1",
            "vc-1",
            "realvideo",
            "ffv1",
            "mjpeg",
            "rawvideo",
            "cinepak",
            "indeo",
        ],
    )
}

/// The chunk engine can fetch only complete direct HTTP resources, not
/// manifests or fragments.
fn is_direct_media_format(format: &YtDlpFormat) -> bool {
    let Some(raw) = format.url.as_deref() else {
        return false;
    };
    if !is_http_url(raw) {
        return false;
    }
    if let Some(protocol) = &format.protocol {
        let protocol = protocol.to_ascii_lowercase();
        if !protocol.is_empty() && protocol != "http" && protocol != "https" {
            return false;
        }
    }
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if host == "manifest.googlevideo.com" || host.ends_with(".manifest.googlevideo.com") {
        return false;
    }
    let path = url.path().to_ascii_lowercase();
    let segmented =
        |extension: &str| path.ends_with(extension) || path.contains(&format!("{extension}/"));
    if segmented(".m3u8") || segmented(".mpd") || path.contains("/api/manifest/") {
        return false;
    }
    true
}

fn rate_of(format: &YtDlpFormat) -> f64 {
    format.abr.or(format.tbr).unwrap_or(0.0)
}

fn video_rate_of(format: &YtDlpFormat) -> f64 {
    format.vbr.or(format.tbr).unwrap_or(0.0)
}

fn find_header<'a>(
    headers: &'a BTreeMap<String, String>,
    name: &str,
) -> Option<(&'a String, &'a String)> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
}

/// Avoid forwarding page cookies to a different host's signed media URL.
pub fn headers_for_resolved_audio(
    headers: &BTreeMap<String, String>,
    page_url: &str,
    audio_url: &str,
    stream_headers: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut output = BTreeMap::new();
    for name in [
        "referer",
        "user-agent",
        "accept",
        "accept-language",
        "origin",
    ] {
        let entry = find_header(stream_headers, name).or_else(|| find_header(headers, name));
        if let Some((key, value)) = entry {
            output.insert(key.clone(), value.clone());
        }
    }
    let same_host = match (Url::parse(page_url), Url::parse(audio_url)) {
        (Ok(page), Ok(audio)) => page
            .host_str()
            .zip(audio.host_str())
            .map(|(a, b)| a.eq_ignore_ascii_case(b))
            .unwrap_or(false),
        _ => false,
    };
    if same_host {
        if let Some((key, value)) = find_header(headers, "cookie") {
            output.insert(key.clone(), value.clone());
        }
    }
    output
}

fn is_mp4_family(extension: Option<&str>) -> bool {
    matches!(extension, Some("mp4" | "m4v" | "m4a"))
}

fn mux_container(video_ext: Option<&str>, audio_ext: Option<&str>) -> MergeContainer {
    if is_mp4_family(video_ext) && is_mp4_family(audio_ext) {
        MergeContainer::Mp4
    } else if video_ext == Some("webm") && audio_ext == Some("webm") {
        MergeContainer::WebM
    } else {
        MergeContainer::Mkv
    }
}

fn get_media_hint(dump: &YtDlpDump) -> MediaHint {
    let thumbnail = dump.thumbnail.clone().or_else(|| {
        let mut thumbnails: Vec<&YtDlpThumbnail> = dump
            .thumbnails
            .as_ref()
            .map(|thumbnails| thumbnails.iter().collect())
            .unwrap_or_default();
        thumbnails.sort_by(|a, b| {
            let area = |thumb: &YtDlpThumbnail| {
                f64::from(thumb.width.unwrap_or(0)) * f64::from(thumb.height.unwrap_or(0))
            };
            area(b).total_cmp(&area(a))
        });
        thumbnails
            .into_iter()
            .find(|thumb| thumb.url.is_some())
            .and_then(|thumb| thumb.url.clone())
    });
    let page_image = thumbnail.filter(|url| is_http_url(url));
    MediaHint {
        title: dump.title.clone(),
        page_image,
    }
}

fn stream_headers(dump: &YtDlpDump, format: &YtDlpFormat) -> BTreeMap<String, String> {
    let supplied = format.http_headers.as_ref().or(dump.http_headers.as_ref());
    let mut headers = BTreeMap::new();
    if let Some(supplied) = supplied {
        for (name, value) in supplied {
            let lower = name.to_ascii_lowercase();
            if [
                "user-agent",
                "referer",
                "accept",
                "accept-language",
                "origin",
            ]
            .contains(&lower.as_str())
            {
                headers.insert(name.clone(), value.clone());
            }
        }
    }
    headers
}

fn canonical_source_key(extractor: Option<&str>, id: Option<&str>, url: &str) -> Option<String> {
    let id = id?;
    let host = Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
    let source: String = extractor
        .map(str::to_ascii_lowercase)
        .unwrap_or(host)
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        .collect();
    let item: String = id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        .collect();
    if source.is_empty() || item.is_empty() {
        return None;
    }
    Some(format!("{source}:{item}").chars().take(512).collect())
}

fn build_filename(title: Option<&str>, extension: &str) -> Option<String> {
    let title = title?;
    let clean_ext = if (1..=8).contains(&extension.len())
        && extension.chars().all(|ch| ch.is_ascii_alphanumeric())
    {
        extension
    } else {
        "bin"
    };
    Some(sanitize_filename(
        &format!("{title}.{clean_ext}"),
        "download",
    ))
}

/// Picks stream URL(s) from a validated dump.
pub fn pick_format(
    dump: &YtDlpDump,
    format: VideoCaptureFormat,
    quality: u32,
    audio_format: AudioOutputFormat,
) -> Result<ResolvedVideo, EngineError> {
    let http_formats: Vec<&YtDlpFormat> = dump
        .formats
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|candidate| candidate.url.as_deref().is_some_and(is_http_url))
        .collect();
    let artwork_hint = get_media_hint(dump);

    let playable: Vec<&YtDlpFormat> = http_formats
        .iter()
        .copied()
        .filter(|candidate| is_direct_media_format(candidate))
        .collect();
    if !http_formats.is_empty() && playable.is_empty() {
        return Err(EngineError::new(
            ErrorCode::HttpClientError,
            "The page only exposed segmented or manifest streams; no direct media file is available",
        ));
    }
    if playable.is_empty() {
        return Err(EngineError::new(
            ErrorCode::HttpClientError,
            "The resolver returned no downloadable streams for this page",
        ));
    }

    if format == VideoCaptureFormat::Audio {
        let mut audio_only: Vec<&YtDlpFormat> = playable
            .iter()
            .copied()
            .filter(|candidate| {
                !has_video(candidate.vcodec.as_deref()) && has_audio(candidate.acodec.as_deref())
            })
            .collect();
        audio_only.sort_by(|a, b| rate_of(b).total_cmp(&rate_of(a)));
        let best = audio_only.first().copied().ok_or_else(|| {
            EngineError::new(
                ErrorCode::HttpClientError,
                "No audio stream is available for this page yet",
            )
        })?;
        let url = best.url.clone().ok_or_else(|| {
            EngineError::new(
                ErrorCode::HttpClientError,
                "No audio stream is available for this page yet",
            )
        })?;
        let acodec = best.acodec.clone();
        let source_key =
            canonical_source_key(dump.extractor_key.as_deref(), dump.id.as_deref(), &url);
        return Ok(ResolvedVideo {
            url,
            filename: build_filename(dump.title.as_deref(), best.ext.as_deref().unwrap_or("m4a")),
            hint: Some(VideoHint {
                needs_transcode: audio_format == AudioOutputFormat::Mp3
                    && !is_direct_copy_audio(acodec.as_deref()),
                acodec,
                vcodec: best.vcodec.clone(),
                height: None,
            }),
            headers: stream_headers(dump, best),
            media_hint: Some(artwork_hint),
            source_key,
            ..Default::default()
        });
    }

    let muxed_filter = |candidate: &&YtDlpFormat| {
        has_video(candidate.vcodec.as_deref())
            && has_audio(candidate.acodec.as_deref())
            && candidate.height.is_some_and(|height| height <= quality)
    };
    let mut muxed: Vec<&YtDlpFormat> = playable.iter().copied().filter(muxed_filter).collect();
    muxed.sort_by(|a, b| {
        b.height
            .unwrap_or(0)
            .cmp(&a.height.unwrap_or(0))
            .then_with(|| video_rate_of(b).total_cmp(&video_rate_of(a)))
    });
    let best_muxed = muxed.first().copied();

    let video_only_filter = |candidate: &&YtDlpFormat| {
        has_video(candidate.vcodec.as_deref())
            && !has_audio(candidate.acodec.as_deref())
            && candidate.height.is_some_and(|height| height <= quality)
    };
    let mut video_only: Vec<&YtDlpFormat> =
        playable.iter().copied().filter(video_only_filter).collect();
    video_only.sort_by(|a, b| {
        b.height
            .unwrap_or(0)
            .cmp(&a.height.unwrap_or(0))
            .then_with(|| video_rate_of(b).total_cmp(&video_rate_of(a)))
    });
    let best_video = video_only.first().copied();

    let mut audio_only: Vec<&YtDlpFormat> = playable
        .iter()
        .copied()
        .filter(|candidate| {
            !has_video(candidate.vcodec.as_deref()) && has_audio(candidate.acodec.as_deref())
        })
        .collect();
    audio_only.sort_by(|a, b| rate_of(b).total_cmp(&rate_of(a)));

    let compatible_audio = best_video.and_then(|video| {
        let mut sorted = audio_only.clone();
        let compatible = |audio: &&YtDlpFormat| -> bool {
            match video.ext.as_deref() {
                extension if is_mp4_family(extension) => is_mp4_family(audio.ext.as_deref()),
                Some("webm") => audio.ext.as_deref() == Some("webm"),
                _ => false,
            }
        };
        sorted.sort_by(|a, b| {
            compatible(b)
                .cmp(&compatible(a))
                .then_with(|| rate_of(b).total_cmp(&rate_of(a)))
        });
        sorted.first().copied()
    });

    let separate_video_wins = best_video.is_some_and(|video| video.url.is_some())
        && compatible_audio.is_some_and(|audio| audio.url.is_some())
        && match best_muxed {
            None => true,
            Some(muxed) => {
                best_video
                    .map(|video| video.height.unwrap_or(0))
                    .unwrap_or(0)
                    > muxed.height.unwrap_or(0)
                    || (best_video
                        .map(|video| video.height.unwrap_or(0))
                        .unwrap_or(0)
                        == muxed.height.unwrap_or(0)
                        && best_video.map(video_rate_of).unwrap_or(0.0) > video_rate_of(muxed))
            }
        };

    if !separate_video_wins {
        if let Some(best_muxed) = best_muxed {
            if let Some(url) = best_muxed.url.clone() {
                let source_key =
                    canonical_source_key(dump.extractor_key.as_deref(), dump.id.as_deref(), &url);
                return Ok(ResolvedVideo {
                    url,
                    filename: build_filename(
                        dump.title.as_deref(),
                        best_muxed.ext.as_deref().unwrap_or("mp4"),
                    ),
                    hint: Some(VideoHint {
                        needs_transcode: false,
                        acodec: best_muxed.acodec.clone(),
                        vcodec: best_muxed.vcodec.clone(),
                        height: best_muxed.height,
                    }),
                    headers: stream_headers(dump, best_muxed),
                    media_hint: Some(artwork_hint),
                    source_key,
                    ..Default::default()
                });
            }
        }
    }

    let (Some(best_video), Some(compatible_audio)) = (best_video, compatible_audio) else {
        return Err(no_suitable_streams(quality));
    };
    let (Some(video_url), Some(audio_url)) = (best_video.url.clone(), compatible_audio.url.clone())
    else {
        return Err(no_suitable_streams(quality));
    };
    let container = mux_container(best_video.ext.as_deref(), compatible_audio.ext.as_deref());
    let source_key = canonical_source_key(
        dump.extractor_key.as_deref(),
        dump.id.as_deref(),
        &video_url,
    );
    Ok(ResolvedVideo {
        url: video_url,
        filename: build_filename(dump.title.as_deref(), container.as_str()),
        hint: Some(VideoHint {
            needs_transcode: false,
            acodec: compatible_audio.acodec.clone(),
            vcodec: best_video.vcodec.clone(),
            height: best_video.height,
        }),
        audio_url: Some(audio_url),
        headers: stream_headers(dump, best_video),
        audio_headers: stream_headers(dump, compatible_audio),
        merge_container: Some(container),
        media_hint: Some(artwork_hint),
        source_key,
        ..Default::default()
    })
}

fn no_suitable_streams(quality: u32) -> EngineError {
    EngineError::new(
        ErrorCode::HttpClientError,
        format!(
            "No video and audio streams suitable for muxing at or below {quality}p are available for this page yet"
        ),
    )
}

fn resolve_subtitle_tracks(
    dump: &YtDlpDump,
    languages: &[String],
    page_url: &str,
    options: &ResolveVideoOptions,
) -> Vec<MediaSubtitleTrack> {
    let supported = ["vtt", "srt", "ass", "ssa", "ttml"];
    let mut base_headers: BTreeMap<String, String> = dump.http_headers.clone().unwrap_or_default();
    if let Some(user_agent) = &options.user_agent {
        base_headers.insert("user-agent".to_string(), user_agent.clone());
    }
    if let Some(referer) = &options.referer {
        base_headers.insert("referer".to_string(), referer.clone());
    }
    if let Some(cookies) = &options.cookies {
        base_headers.insert("cookie".to_string(), cookies.clone());
    }

    let mut unique = Vec::new();
    for language in languages {
        if !unique.contains(language) {
            unique.push(language.clone());
        }
    }
    unique.truncate(8);

    let mut output = Vec::new();
    for language in unique {
        let requested = language.to_ascii_lowercase();
        let candidates = |source: &BTreeMap<String, Vec<YtDlpSubtitle>>, automatic: bool| {
            let base_headers = &base_headers;
            let mut tracks: Vec<MediaSubtitleTrack> = source
                .iter()
                .filter(|(code, _)| {
                    let code = code.to_ascii_lowercase();
                    code == requested || code.starts_with(&format!("{requested}-"))
                })
                .flat_map(|(code, entries)| {
                    entries.iter().filter_map(move |track| {
                        let url = track.url.clone()?;
                        let extension = track.ext.as_deref()?.to_ascii_lowercase();
                        if !is_http_url(&url) || !supported.contains(&extension.as_str()) {
                            return None;
                        }
                        Some(MediaSubtitleTrack {
                            language: code.clone(),
                            headers: headers_for_resolved_audio(
                                base_headers,
                                page_url,
                                &url,
                                &BTreeMap::new(),
                            ),
                            url,
                            extension,
                            automatic,
                        })
                    })
                })
                .collect();
            tracks.sort_by_key(|track| track.extension != "vtt");
            tracks
        };
        let mut track = candidates(dump.subtitles.as_ref().unwrap_or(&BTreeMap::new()), false)
            .into_iter()
            .next();
        if track.is_none() {
            track = candidates(
                dump.automatic_captions.as_ref().unwrap_or(&BTreeMap::new()),
                true,
            )
            .into_iter()
            .next();
        }
        if let Some(track) = track {
            output.push(track);
        }
    }
    output
}

/// True only when the source audio is already MP3 and can be kept as-is.
pub fn is_direct_copy_audio(acodec: Option<&str>) -> bool {
    match acodec {
        Some(codec) => {
            let codec = codec.to_ascii_lowercase();
            codec == "mp3" || codec.starts_with("mp3.")
        }
        None => false,
    }
}

fn parse_http_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| raw.to_string())
}

/// Resolves page metadata and, unless yt-dlp owns the transfer, selects
/// direct file URL(s) for the caller's transfer path.
pub async fn resolve_video<R: ProcessRunner>(
    runner: &R,
    yt_dlp_path: &Path,
    page_url: &str,
    format: VideoCaptureFormat,
    options: &ResolveVideoOptions,
) -> Result<ResolvedVideo, EngineError> {
    let page_url = parse_http_url(page_url).ok_or_else(|| {
        EngineError::new(
            ErrorCode::HttpClientError,
            "Not a supported page URL - only http and https pages can be grabbed",
        )
    })?;
    let args = build_yt_dlp_args(&page_url, options);
    let output = runner
        .run(
            ProcessRequest::new(yt_dlp_path)
                .args(args)
                .timeout(options.timeout.unwrap_or(RESOLVER_TIMEOUT)),
        )
        .await?;
    if !output.success() {
        let detail = output
            .stderr_tail()
            .map(sanitize_resolver_message)
            .filter(|detail| !detail.is_empty());
        return Err(EngineError::new(
            ErrorCode::HttpClientError,
            match detail {
                Some(detail) => {
                    format!("Could not resolve a downloadable file from this page: {detail}")
                }
                None => "Could not resolve a downloadable file from this page".to_string(),
            },
        ));
    }
    let dump = parse_yt_dlp_dump(&output.stdout)?;
    if options.transfer_with_yt_dlp {
        let audio_extension = if options.audio_format.unwrap_or_default() == AudioOutputFormat::Mp3
        {
            "mp3"
        } else {
            "m4a"
        };
        let extension = match format {
            VideoCaptureFormat::Audio => audio_extension,
            VideoCaptureFormat::Video => "mp4",
        };
        let subtitle_tracks = if options.subtitle_languages.is_empty() {
            Vec::new()
        } else {
            resolve_subtitle_tracks(&dump, &options.subtitle_languages, &page_url, options)
        };
        return Ok(ResolvedVideo {
            url: page_url.clone(),
            filename: build_filename(dump.title.as_deref(), extension),
            source_key: canonical_source_key(
                dump.extractor_key.as_deref(),
                dump.id.as_deref(),
                &page_url,
            ),
            media_hint: Some(get_media_hint(&dump)),
            subtitle_tracks,
            ..Default::default()
        });
    }
    let mut selected = pick_format(
        &dump,
        format,
        options.video_quality.unwrap_or(VIDEO_MAX_HEIGHT),
        options.audio_format.unwrap_or_default(),
    )?;
    if !options.subtitle_languages.is_empty() {
        selected.subtitle_tracks =
            resolve_subtitle_tracks(&dump, &options.subtitle_languages, &page_url, options);
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use serde_json::json;

    use crate::process::{ProcessOutput, ProcessRequest};

    struct ScriptedRunner {
        output: Mutex<Option<ProcessOutput>>,
        requests: Mutex<Vec<ProcessRequest>>,
    }

    impl ScriptedRunner {
        fn responding(stdout: impl Into<String>) -> Self {
            Self {
                output: Mutex::new(Some(ProcessOutput {
                    code: Some(0),
                    stdout: stdout.into(),
                    stderr: String::new(),
                })),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<ProcessRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl ProcessRunner for ScriptedRunner {
        async fn run(&self, request: ProcessRequest) -> Result<ProcessOutput, EngineError> {
            self.requests.lock().unwrap().push(request);
            Ok(self.output.lock().unwrap().take().unwrap_or_default())
        }
    }

    fn dump(value: serde_json::Value) -> YtDlpDump {
        parse_yt_dlp_value(value).unwrap()
    }

    fn canned_dump() -> YtDlpDump {
        dump(json!({
            "id": "abc123",
            "title": "Some Title",
            "formats": [
                { "url": "https://cdn.example/v1080.mp4", "ext": "mp4", "vcodec": "avc1.640028", "acodec": "none", "height": 1080, "tbr": 4000.0 },
                { "url": "https://cdn.example/v720.mp4", "ext": "mp4", "vcodec": "avc1.64001f", "acodec": "mp4a.40.2", "height": 720, "tbr": 2000.0 },
                { "url": "https://cdn.example/v480.mp4", "ext": "mp4", "vcodec": "avc1.64001e", "acodec": "mp4a.40.2", "height": 480, "tbr": 900.0 },
                { "url": "https://cdn.example/a-opus.webm", "ext": "webm", "vcodec": "none", "acodec": "opus", "abr": 160.0 },
                { "url": "https://cdn.example/a-m4a.m4a", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2", "abr": 128.0 },
                { "url": "https://cdn.example/a-mp3.mp3", "ext": "mp3", "vcodec": "none", "acodec": "mp3", "abr": 128.0 }
            ]
        }))
    }

    fn pick(
        dump: &YtDlpDump,
        format: VideoCaptureFormat,
        quality: u32,
    ) -> Result<ResolvedVideo, EngineError> {
        pick_format(dump, format, quality, AudioOutputFormat::Mp3)
    }

    #[test]
    fn unknown_video_codec_is_not_proof_of_video() {
        let dump = dump(json!({
            "title": "Unknown video codec",
            "formats": [{ "url": "https://cdn.example/audio.mp4", "ext": "mp4", "vcodec": "unknown", "acodec": "mp4a.40.2", "height": 1080 }]
        }));
        let error = pick(&dump, VideoCaptureFormat::Video, 1080).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("video and audio streams suitable for muxing")
        );
    }

    #[test]
    fn picks_the_tallest_muxed_stream_under_the_cap() {
        let picked = pick(&canned_dump(), VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT).unwrap();
        assert_eq!(picked.url, "https://cdn.example/v720.mp4");
        assert_eq!(picked.filename.as_deref(), Some("Some Title.mp4"));
        assert!(!picked.hint.as_ref().unwrap().needs_transcode);
        assert_eq!(picked.hint.as_ref().unwrap().height, Some(720));
    }

    #[test]
    fn a_higher_video_only_stream_wins_over_a_muxed_one() {
        let dump = dump(json!({
            "title": "Higher quality",
            "formats": [
                { "url": "https://cdn.example/video-480.mp4", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a.40.2", "height": 480, "vbr": 900.0 },
                { "url": "https://cdn.example/video-1080.mp4", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 1080, "vbr": 3000.0 },
                { "url": "https://cdn.example/audio.m4a", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2", "abr": 128.0 }
            ]
        }));
        let picked = pick(&dump, VideoCaptureFormat::Video, 1080).unwrap();
        assert_eq!(picked.url, "https://cdn.example/video-1080.mp4");
        assert_eq!(
            picked.audio_url.as_deref(),
            Some("https://cdn.example/audio.m4a")
        );
        assert_eq!(picked.merge_container, Some(MergeContainer::Mp4));
        assert_eq!(picked.hint.unwrap().height, Some(1080));
    }

    #[test]
    fn an_audio_codec_mislabeled_as_video_is_not_video() {
        let dump = dump(json!({
            "title": "Audio-only MP4",
            "formats": [{ "url": "https://cdn.example/audio-only.mp4", "ext": "mp4", "vcodec": "mp4a.40.2", "acodec": "mp4a.40.2", "height": 1080 }]
        }));
        let error = pick(&dump, VideoCaptureFormat::Video, 1080).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("video and audio streams suitable for muxing")
        );
    }

    #[test]
    fn honors_every_quality_cap() {
        for quality in VIDEO_QUALITIES {
            let formats: Vec<serde_json::Value> = VIDEO_QUALITIES
                .iter()
                .map(|height| {
                    json!({
                        "url": format!("https://cdn.example/v{height}.mp4"),
                        "ext": "mp4",
                        "vcodec": "avc1",
                        "acodec": "mp4a.40.2",
                        "height": height,
                        "tbr": f64::from(*height) * 2.0
                    })
                })
                .collect();
            let picked = pick(
                &dump(json!({ "title": "Quality sample", "formats": formats })),
                VideoCaptureFormat::Video,
                quality,
            )
            .unwrap();
            assert_eq!(picked.hint.unwrap().height, Some(quality));
        }
    }

    #[test]
    fn skips_google_manifest_endpoints_for_a_direct_fallback() {
        let dump = dump(json!({
            "title": "Manifest fallback",
            "formats": [
                { "url": "https://manifest.googlevideo.com/api/manifest/dash/id/example", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 720 },
                { "url": "https://cdn.example/direct.mp4", "protocol": "https", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a.40.2", "height": 480 }
            ]
        }));
        assert_eq!(
            pick(&dump, VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT)
                .unwrap()
                .url,
            "https://cdn.example/direct.mp4"
        );
    }

    #[test]
    fn rejects_a_page_with_only_manifests_or_segmented_protocols() {
        let dump = dump(json!({
            "formats": [
                { "url": "https://manifest.googlevideo.com/api/manifest/dash/id/example", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 720 },
                { "url": "https://cdn.example/segments.mp4", "protocol": "http_dash_segments", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 720 }
            ]
        }));
        let error = pick(&dump, VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("only exposed segmented or manifest streams")
        );
    }

    #[test]
    fn returns_a_validated_thumbnail_hint() {
        let mut value = serde_json::to_value(canned_dump()).unwrap();
        value["thumbnail"] = json!("https://cdn.example/poster.jpg");
        let hint = pick(&dump(value), VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT)
            .unwrap()
            .media_hint
            .unwrap();
        assert_eq!(hint.title.as_deref(), Some("Some Title"));
        assert_eq!(
            hint.page_image.as_deref(),
            Some("https://cdn.example/poster.jpg")
        );
    }

    #[test]
    fn prefers_the_selected_thumbnail_over_a_larger_variant() {
        let mut value = serde_json::to_value(canned_dump()).unwrap();
        value["thumbnail"] = json!("https://cdn.example/selected.jpg");
        value["thumbnails"] =
            json!([{ "url": "https://cdn.example/largest.jpg", "width": 3840, "height": 2160 }]);
        let picked = pick(&dump(value), VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT).unwrap();
        assert_eq!(
            picked.media_hint.unwrap().page_image.as_deref(),
            Some("https://cdn.example/selected.jpg")
        );
    }

    #[test]
    fn falls_back_to_the_largest_thumbnail() {
        let mut value = serde_json::to_value(canned_dump()).unwrap();
        value.as_object_mut().unwrap().remove("thumbnail");
        value["thumbnails"] = json!([
            { "url": "https://cdn.example/small.jpg", "width": 120, "height": 90 },
            { "url": "https://cdn.example/large.jpg", "width": 1280, "height": 720 }
        ]);
        let picked = pick(&dump(value), VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT).unwrap();
        assert_eq!(
            picked.media_hint.unwrap().page_image.as_deref(),
            Some("https://cdn.example/large.jpg")
        );
    }

    #[test]
    fn ignores_an_invalid_thumbnail_url() {
        let mut value = serde_json::to_value(canned_dump()).unwrap();
        value["thumbnail"] = json!("javascript:alert(1)");
        let picked = pick(&dump(value), VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT).unwrap();
        assert_eq!(
            picked.media_hint.unwrap(),
            MediaHint {
                title: Some("Some Title".into()),
                page_image: None
            }
        );
    }

    #[test]
    fn pairs_separate_video_and_audio_when_no_muxed_stream_exists() {
        let dump = dump(json!({
            "title": "Separate tracks",
            "formats": [
                { "url": "https://cdn.example/v1080.mp4", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 1080, "tbr": 5000.0 },
                { "url": "https://cdn.example/v720.mp4", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 720, "tbr": 2500.0 },
                { "url": "https://cdn.example/a.m4a", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2", "abr": 160.0 },
                { "url": "https://cdn.example/a.webm", "ext": "webm", "vcodec": "none", "acodec": "opus", "abr": 256.0 }
            ]
        }));
        let picked = pick(&dump, VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT).unwrap();
        assert_eq!(picked.url, "https://cdn.example/v720.mp4");
        assert_eq!(
            picked.audio_url.as_deref(),
            Some("https://cdn.example/a.m4a")
        );
        assert_eq!(picked.merge_container, Some(MergeContainer::Mp4));
        assert_eq!(picked.filename.as_deref(), Some("Separate tracks.mp4"));
        assert_eq!(picked.hint.unwrap().height, Some(720));
    }

    #[test]
    fn uses_matroska_when_the_codecs_share_no_container() {
        let dump = dump(json!({
            "title": "Mixed tracks",
            "formats": [
                { "url": "https://cdn.example/v.mp4", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 720 },
                { "url": "https://cdn.example/a.opus", "ext": "opus", "vcodec": "none", "acodec": "opus", "abr": 160.0 }
            ]
        }));
        let picked = pick(&dump, VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT).unwrap();
        assert_eq!(
            picked.audio_url.as_deref(),
            Some("https://cdn.example/a.opus")
        );
        assert_eq!(picked.merge_container, Some(MergeContainer::Mkv));
        assert_eq!(picked.filename.as_deref(), Some("Mixed tracks.mkv"));
    }

    #[test]
    fn picks_the_highest_bitrate_audio_and_marks_non_mp3_for_transcode() {
        let picked = pick(&canned_dump(), VideoCaptureFormat::Audio, VIDEO_MAX_HEIGHT).unwrap();
        assert_eq!(picked.url, "https://cdn.example/a-opus.webm");
        assert!(picked.hint.unwrap().needs_transcode);
    }

    #[test]
    fn keeps_the_source_container_when_source_output_is_requested() {
        let picked = pick_format(
            &canned_dump(),
            VideoCaptureFormat::Audio,
            VIDEO_MAX_HEIGHT,
            AudioOutputFormat::Source,
        )
        .unwrap();
        assert_eq!(picked.url, "https://cdn.example/a-opus.webm");
        assert_eq!(picked.filename.as_deref(), Some("Some Title.webm"));
        assert!(!picked.hint.unwrap().needs_transcode);
    }

    #[test]
    fn an_mp3_track_is_direct_copy() {
        let dump = dump(json!({
            "title": "Song",
            "formats": [{ "url": "https://cdn.example/song.mp3", "ext": "mp3", "vcodec": "none", "acodec": "mp3", "abr": 192.0 }]
        }));
        let picked = pick(&dump, VideoCaptureFormat::Audio, VIDEO_MAX_HEIGHT).unwrap();
        assert_eq!(picked.url, "https://cdn.example/song.mp3");
        assert!(!picked.hint.unwrap().needs_transcode);
    }

    #[test]
    fn forwards_cookies_only_to_the_page_host() {
        let headers = BTreeMap::from([
            ("Cookie".to_string(), "session=secret".to_string()),
            (
                "Referer".to_string(),
                "https://video.example/watch".to_string(),
            ),
            ("User-Agent".to_string(), "Moth/1".to_string()),
        ]);
        let cross = headers_for_resolved_audio(
            &headers,
            "https://video.example/watch",
            "https://cdn.example/audio.m4a",
            &BTreeMap::new(),
        );
        assert_eq!(
            cross,
            BTreeMap::from([
                (
                    "Referer".to_string(),
                    "https://video.example/watch".to_string()
                ),
                ("User-Agent".to_string(), "Moth/1".to_string()),
            ])
        );
        let same_host = BTreeMap::from([("cookie".to_string(), "session=value".to_string())]);
        assert_eq!(
            headers_for_resolved_audio(
                &same_host,
                "https://media.example/watch",
                "https://media.example/audio.m4a",
                &BTreeMap::new()
            ),
            same_host
        );
    }

    #[test]
    fn preserves_safe_stream_headers() {
        let dump = dump(json!({
            "title": "Header sample",
            "formats": [
                {
                    "url": "https://cdn.example/video.mp4", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 720,
                    "http_headers": { "User-Agent": "yt-dlp test agent", "Referer": "https://www.youtube.com/", "Cookie": "must-not-forward=1", "Host": "attacker.example" }
                },
                {
                    "url": "https://cdn.example/audio.m4a", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2", "abr": 128.0,
                    "http_headers": { "User-Agent": "audio agent", "Referer": "https://www.youtube.com/" }
                }
            ]
        }));
        let picked = pick(&dump, VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT).unwrap();
        assert_eq!(
            picked.headers,
            BTreeMap::from([
                ("User-Agent".to_string(), "yt-dlp test agent".to_string()),
                (
                    "Referer".to_string(),
                    "https://www.youtube.com/".to_string()
                ),
            ])
        );
        assert_eq!(
            picked.audio_headers,
            BTreeMap::from([
                ("User-Agent".to_string(), "audio agent".to_string()),
                (
                    "Referer".to_string(),
                    "https://www.youtube.com/".to_string()
                ),
            ])
        );
        let page = BTreeMap::from([
            ("Cookie".to_string(), "page=session".to_string()),
            ("User-Agent".to_string(), "browser agent".to_string()),
        ]);
        assert_eq!(
            headers_for_resolved_audio(
                &page,
                "https://www.youtube.com/watch?v=1",
                "https://cdn.example/audio.m4a",
                &picked.audio_headers
            ),
            BTreeMap::from([
                ("User-Agent".to_string(), "audio agent".to_string()),
                (
                    "Referer".to_string(),
                    "https://www.youtube.com/".to_string()
                ),
            ])
        );
    }

    #[test]
    fn fails_honestly_when_only_video_only_tracks_exist_above_the_cap() {
        let dump = dump(json!({
            "title": "Tall",
            "formats": [
                { "url": "https://cdn.example/v1080.mp4", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 1080 },
                { "url": "https://cdn.example/a.m4a", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2", "abr": 128.0 }
            ]
        }));
        let error = pick(&dump, VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT).unwrap_err();
        assert!(error.to_string().contains("720p"));
    }

    #[test]
    fn passes_protected_streams_through() {
        let dump = dump(json!({
            "title": "Locked",
            "formats": [{ "url": "https://cdn.example/v.mp4", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a.40.2", "height": 720, "has_drm": true }]
        }));
        assert_eq!(
            pick(&dump, VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT)
                .unwrap()
                .url,
            "https://cdn.example/v.mp4"
        );
    }

    #[test]
    fn fails_when_no_stream_has_a_fetchable_url() {
        let dump = dump(json!({ "title": "Empty", "formats": [] }));
        let error = pick(&dump, VideoCaptureFormat::Video, VIDEO_MAX_HEIGHT).unwrap_err();
        assert!(error.to_string().contains("no downloadable streams"));
    }

    #[test]
    fn parses_a_json_string_dump() {
        let parsed = parse_yt_dlp_dump(
            &serde_json::to_string(&json!({
                "title": "Some Title",
                "formats": [
                    { "url": "https://cdn.example/a.mp4" },
                    { "url": "https://cdn.example/b.mp4" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(parsed.title.as_deref(), Some("Some Title"));
        assert_eq!(parsed.formats.unwrap().len(), 2);
    }

    #[test]
    fn rejects_unreadable_and_unsupported_dumps() {
        assert!(
            parse_yt_dlp_dump("not json{{{")
                .unwrap_err()
                .to_string()
                .contains("unreadable")
        );
        assert!(
            parse_yt_dlp_value(json!({ "formats": "nope" }))
                .unwrap_err()
                .to_string()
                .contains("does not understand")
        );
    }

    #[test]
    fn builds_resolver_args_without_touching_a_browser_profile() {
        let args = build_yt_dlp_args(
            "https://example.com/watch?v=1",
            &ResolveVideoOptions {
                cookies: Some("session=abc".into()),
                user_agent: Some("agent/1".into()),
                referer: Some("https://example.com/".into()),
                ..Default::default()
            },
        );
        assert!(args.contains(&"-J".to_string()));
        assert!(args.contains(&"--no-playlist".to_string()));
        assert!(args.contains(&"https://example.com/watch?v=1".to_string()));
        assert!(!args.join(" ").contains("cookies-from-browser"));
        assert!(args.contains(&"Cookie: session=abc".to_string()));
    }

    #[test]
    fn direct_copy_audio_requires_real_mp3() {
        for (codec, expected) in [
            (Some("mp3"), true),
            (Some("MP3"), true),
            (Some("aac"), false),
            (Some("mp4a.40.2"), false),
            (Some("opus"), false),
            (None, false),
        ] {
            assert_eq!(is_direct_copy_audio(codec), expected, "{codec:?}");
        }
    }

    #[tokio::test]
    async fn resolves_a_page_through_an_injected_runner() {
        let runner = ScriptedRunner::responding(serde_json::to_string(&json!({
            "title": "Some Title",
            "formats": [{ "url": "https://cdn.example/v720.mp4", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a.40.2", "height": 720 }]
        })).unwrap());
        let resolved = resolve_video(
            &runner,
            Path::new("yt-dlp"),
            "https://example.com/watch?v=abc12345",
            VideoCaptureFormat::Video,
            &ResolveVideoOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(resolved.url, "https://cdn.example/v720.mp4");
        assert_eq!(resolved.filename.as_deref(), Some("Some Title.mp4"));
    }

    #[tokio::test]
    async fn resolves_subtitles_without_forwarding_cross_host_cookies() {
        let runner = ScriptedRunner::responding(serde_json::to_string(&json!({
            "id": "subtitle123",
            "extractor_key": "Example",
            "title": "Captioned",
            "formats": [{ "url": "https://cdn.example/video.mp4", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a.40.2", "height": 360 }],
            "subtitles": {
                "en": [
                    { "url": "https://captions.example/en.vtt", "ext": "vtt" },
                    { "url": "javascript:alert(1)", "ext": "vtt" }
                ]
            },
            "automatic_captions": { "es": [{ "url": "https://captions.example/es.vtt", "ext": "vtt" }] }
        })).unwrap());
        let picked = resolve_video(
            &runner,
            Path::new("yt-dlp"),
            "https://page.example/watch/123",
            VideoCaptureFormat::Video,
            &ResolveVideoOptions {
                cookies: Some("session=secret".into()),
                subtitle_languages: vec!["en".into(), "es".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(picked.subtitle_tracks.len(), 2);
        assert_eq!(picked.subtitle_tracks[0].language, "en");
        assert_eq!(
            picked.subtitle_tracks[0].url,
            "https://captions.example/en.vtt"
        );
        assert!(!picked.subtitle_tracks[0].automatic);
        assert!(picked.subtitle_tracks[0].headers.is_empty());
        assert_eq!(picked.subtitle_tracks[1].language, "es");
        assert!(picked.subtitle_tracks[1].automatic);
    }

    #[tokio::test]
    async fn rejects_a_non_http_page_without_calling_the_runner() {
        let runner = ScriptedRunner::responding("{}");
        let error = resolve_video(
            &runner,
            Path::new("yt-dlp"),
            "ftp://example.com/file",
            VideoCaptureFormat::Video,
            &ResolveVideoOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("page URL"));
        assert!(runner.requests().is_empty());
    }

    #[test]
    fn sanitizes_urls_credentials_and_site_names() {
        let message = sanitize_resolver_message(
            "ERROR: youtube https://cdn.example/video.mp4?sig=secret Cookie: SID=secret Authorization: Bearer token",
        );
        assert!(!message.contains("youtube"));
        assert!(!message.contains("cdn.example"));
        assert!(!message.contains("SID=secret"));
        assert!(!message.contains("Bearer token"));
        assert!(message.contains("the media page"));
        assert!(message.contains("[media URL]"));
        assert!(message.contains("[redacted]"));
    }
}
