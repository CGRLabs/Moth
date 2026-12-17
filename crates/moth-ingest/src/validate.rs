//! Validation of the browser-extension `/ingest` payload.
//!
//! Mirrors `validateIngestRequest` in the TypeScript server: a required
//! source URL, bounded optional strings, and the media-shape fields the
//! extension can send. Over-long optional strings are rejected instead of
//! silently truncated.
//!
//! The accepted sources are http(s), BitTorrent magnets and imported
//! `.torrent` references (`moth-torrent-file:<sha256>`). Everything else -
//! `file:`, `javascript:`, `data:`, UNC paths - is refused before it reaches
//! the engine.

use std::collections::BTreeMap;

use moth_core::AddDownloadRequest;
use moth_engine::{AudioOutputFormat, MediaRequestOptions, VideoCaptureFormat};
use serde_json::{Map, Value};
use url::Url;

pub(crate) const MAX_URL_LENGTH: usize = 4096;

/// Height cap used when the extension asks for a video without a quality.
const DEFAULT_VIDEO_QUALITY: u32 = 720;
/// Largest height cap the media pipeline accepts.
const MAX_VIDEO_QUALITY: u32 = 4320;

/// A validated `/ingest` payload.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct IngestPayload {
    pub url: String,
    pub filename: Option<String>,
    pub referer: Option<String>,
    pub cookies: Option<String>,
    pub user_agent: Option<String>,
    pub auto_start: bool,
    /// Requested media shape (`video` or `audio`), when the extension sent one.
    pub format: Option<String>,
    /// Height cap for a video capture; validated to 1..=4320.
    pub video_quality: Option<u32>,
    /// Requested audio output (`source` or `mp3`).
    pub audio_format: Option<String>,
}

impl IngestPayload {
    pub fn into_add_request(self) -> AddDownloadRequest {
        let mut headers = BTreeMap::new();
        if let Some(referer) = self.referer {
            headers.insert("referer".to_string(), referer);
        }
        if let Some(cookies) = self.cookies {
            headers.insert("cookie".to_string(), cookies);
        }
        if let Some(user_agent) = self.user_agent {
            headers.insert("user-agent".to_string(), user_agent);
        }
        // TODO(scheduler): `autoStart == false` should set `scheduled_start_at`
        // once the engine has a scheduler; for now the download is queued.
        AddDownloadRequest {
            url: self.url,
            filename: self.filename,
            format: self.format,
            video_quality: self.video_quality,
            audio_format: self.audio_format,
            headers,
            ..AddDownloadRequest::default()
        }
    }

    /// Whether the extension asked for a media capture.
    ///
    /// Any of the media fields is enough: the extension normally sends
    /// `format`, but a quality or audio output alone still selects media.
    pub fn has_media_shape(&self) -> bool {
        self.format.is_some() || self.video_quality.is_some() || self.audio_format.is_some()
    }

    /// The engine options for a media-shaped payload, or `None` for a plain
    /// file request.
    pub fn media_options(&self) -> Option<MediaRequestOptions> {
        if !self.has_media_shape() {
            return None;
        }
        let mut options = MediaRequestOptions::default();
        if let Some(format) = self.format.as_deref() {
            options.format = match format {
                "audio" => VideoCaptureFormat::Audio,
                _ => VideoCaptureFormat::Video,
            };
        }
        options.video_quality = self.video_quality.unwrap_or(DEFAULT_VIDEO_QUALITY);
        if let Some(audio_format) = self.audio_format.as_deref() {
            options.audio_format = match audio_format {
                "source" => AudioOutputFormat::Source,
                _ => AudioOutputFormat::Mp3,
            };
        }
        options.cookies = self.cookies.clone();
        options.user_agent = self.user_agent.clone();
        options.referer = self.referer.clone();
        options.requested_filename = self.filename.clone();
        Some(options)
    }
}

pub(crate) fn validate_ingest_request(input: Value) -> Result<IngestPayload, String> {
    let Value::Object(record) = input else {
        return Err("Body must be a JSON object".to_string());
    };

    let url = match record.get("url") {
        Some(Value::String(url)) if !url.is_empty() && url.chars().count() <= MAX_URL_LENGTH => {
            url.clone()
        }
        Some(Value::String(url)) if url.chars().count() > MAX_URL_LENGTH => {
            return Err(format!(
                "\"url\" must be at most {MAX_URL_LENGTH} characters"
            ));
        }
        _ => return Err("A \"url\" string is required".to_string()),
    };
    validate_source_url(&url)?;

    Ok(IngestPayload {
        url,
        filename: optional_string(&record, "filename", 255)?,
        referer: optional_string(&record, "referer", 2048)?,
        cookies: optional_string(&record, "cookies", 8192)?,
        user_agent: optional_string(&record, "userAgent", 512)?,
        auto_start: record.get("autoStart") != Some(&Value::Bool(false)),
        format: optional_choice(&record, "format", &["video", "audio"])?,
        video_quality: optional_video_quality(&record)?,
        audio_format: optional_choice(&record, "audioFormat", &["source", "mp3"])?,
    })
}

/// Accepts http(s), a well-formed magnet and an imported `.torrent` reference.
///
/// Magnets go through the same bounded, credential-rejecting parser the
/// torrent engine uses, so an over-long or malformed link is a 400 here rather
/// than a failed download later. `moth-torrent-file:` must carry a SHA-256 hex
/// digest. Every other scheme is refused with the scheme named.
fn validate_source_url(url: &str) -> Result<(), String> {
    if moth_core::torrent::parse_magnet_uri(url).is_some() {
        return Ok(());
    }
    if moth_core::torrent::is_imported_torrent_file_uri(url) {
        return Ok(());
    }
    let parsed = Url::parse(url).map_err(|_| format!("Not a valid URL: {url}"))?;
    match parsed.scheme() {
        "http" | "https" => Ok(()),
        "magnet" => Err(
            "Invalid magnet link - it needs a valid info hash and must not contain credentials"
                .to_string(),
        ),
        "moth-torrent-file" => Err(
            "Invalid imported torrent file reference - expected moth-torrent-file:<sha256 hex>"
                .to_string(),
        ),
        scheme => Err(format!(
            "Refusing {scheme} - only http, https, magnet and imported torrent files are supported"
        )),
    }
}

fn optional_string(
    record: &Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<String>, String> {
    match record.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            if value.chars().count() > max {
                Err(format!("\"{key}\" must be at most {max} characters"))
            } else {
                Ok(Some(value.clone()))
            }
        }
        Some(_) => Err(format!("\"{key}\" must be a string")),
    }
}

fn optional_choice(
    record: &Map<String, Value>,
    key: &str,
    choices: &[&str],
) -> Result<Option<String>, String> {
    match record.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if choices.contains(&value.as_str()) => Ok(Some(value.clone())),
        Some(_) => Err(format!(
            "Invalid \"{key}\" - expected one of {}",
            choices
                .iter()
                .map(|choice| format!("\"{choice}\""))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn optional_video_quality(record: &Map<String, Value>) -> Result<Option<u32>, String> {
    match record.get("videoQuality") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            match number.as_u64().and_then(|value| u32::try_from(value).ok()) {
                Some(value) if (1..=MAX_VIDEO_QUALITY).contains(&value) => Ok(Some(value)),
                _ => Err(invalid_video_quality()),
            }
        }
        Some(_) => Err(invalid_video_quality()),
    }
}

fn invalid_video_quality() -> String {
    format!("Invalid \"videoQuality\" - expected an integer from 1 to {MAX_VIDEO_QUALITY}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_a_minimal_request() {
        let payload = validate_ingest_request(json!({"url": "https://example.com/a.bin"})).unwrap();
        assert_eq!(payload.url, "https://example.com/a.bin");
        assert!(payload.auto_start);
        assert!(payload.filename.is_none());
    }

    #[test]
    fn rejects_non_http_schemes_and_unc_paths() {
        for url in [
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
            "data:text/plain,hi",
            r"\\server\share\file",
        ] {
            assert!(
                validate_ingest_request(json!({ "url": url })).is_err(),
                "{url} should be rejected"
            );
        }
    }

    #[test]
    fn accepts_magnets_and_imported_torrent_references() {
        const V1: &str = "0123456789abcdef0123456789abcdef01234567";
        const V2: &str = "abababababababababababababababababababababababababababababababab";
        for url in [
            format!("magnet:?xt=urn:btih:{V1}&dn=Example"),
            format!("magnet:?xt=urn:btmh:1220{V2}"),
            format!("moth-torrent-file:{}", "0".repeat(64)),
        ] {
            assert!(
                validate_ingest_request(json!({ "url": url })).is_ok(),
                "{url} should be accepted"
            );
        }
    }

    #[test]
    fn rejects_malformed_magnets_and_torrent_references() {
        const V1: &str = "0123456789abcdef0123456789abcdef01234567";
        for url in [
            "magnet:?dn=no-hash".to_string(),
            "magnet:?xt=urn:btih:short".to_string(),
            format!("magnet://user:pass@?xt=urn:btih:{V1}"),
            "moth-torrent-file:abc".to_string(),
            format!("moth-torrent-file:{}z", "0".repeat(64)),
            format!("magnet:?xt=urn:btih:{V1}&dn={}", "a".repeat(5000)),
        ] {
            assert!(
                validate_ingest_request(json!({ "url": url })).is_err(),
                "{url} should be rejected"
            );
        }
    }

    #[test]
    fn rejects_over_long_optional_strings() {
        let error = validate_ingest_request(json!({
            "url": "https://example.com/a.bin",
            "filename": "a".repeat(256),
        }))
        .unwrap_err();
        assert!(error.contains("filename"));
    }

    #[test]
    fn validates_media_shape_fields() {
        for quality in [1, 360, 2160, 4320] {
            assert!(
                validate_ingest_request(json!({
                    "url": "https://example.com/a.bin",
                    "format": "audio",
                    "videoQuality": quality,
                    "audioFormat": "mp3",
                }))
                .is_ok(),
                "videoQuality {quality} should be accepted"
            );
        }
        for body in [
            json!({ "url": "https://example.com/a.bin", "format": "gif" }),
            json!({ "url": "https://example.com/a.bin", "videoQuality": 0 }),
            json!({ "url": "https://example.com/a.bin", "videoQuality": 4321 }),
            json!({ "url": "https://example.com/a.bin", "videoQuality": "720" }),
            json!({ "url": "https://example.com/a.bin", "videoQuality": 720.5 }),
            json!({ "url": "https://example.com/a.bin", "audioFormat": "wav" }),
        ] {
            assert!(
                validate_ingest_request(body.clone()).is_err(),
                "{body} should be rejected"
            );
        }
    }

    #[test]
    fn media_fields_survive_into_the_engine_request() {
        let payload = validate_ingest_request(json!({
            "url": "https://example.com/watch",
            "format": "video",
            "videoQuality": 1080,
            "audioFormat": "mp3",
        }))
        .unwrap();
        assert!(payload.has_media_shape());
        let request = payload.into_add_request();
        assert_eq!(request.format.as_deref(), Some("video"));
        assert_eq!(request.video_quality, Some(1080));
        assert_eq!(request.audio_format.as_deref(), Some("mp3"));
    }

    #[test]
    fn media_options_reflect_the_payload() {
        let payload = validate_ingest_request(json!({
            "url": "https://example.com/watch",
            "format": "audio",
            "audioFormat": "source",
            "filename": "song.mp3",
            "referer": "https://example.com/page",
            "cookies": "a=b",
            "userAgent": "moth-test",
        }))
        .unwrap();
        let options = payload.media_options().expect("media options");
        assert_eq!(options.format, VideoCaptureFormat::Audio);
        assert_eq!(options.audio_format, AudioOutputFormat::Source);
        assert_eq!(
            options.video_quality, DEFAULT_VIDEO_QUALITY,
            "quality defaults when the extension sends none"
        );
        assert_eq!(options.requested_filename.as_deref(), Some("song.mp3"));
        assert_eq!(options.referer.as_deref(), Some("https://example.com/page"));
        assert_eq!(options.cookies.as_deref(), Some("a=b"));
        assert_eq!(options.user_agent.as_deref(), Some("moth-test"));

        let payload = validate_ingest_request(json!({
            "url": "https://example.com/watch",
            "format": "video",
            "videoQuality": 2160,
        }))
        .unwrap();
        let options = payload.media_options().expect("media options");
        assert_eq!(options.format, VideoCaptureFormat::Video);
        assert_eq!(options.video_quality, 2160);
        assert_eq!(options.audio_format, AudioOutputFormat::Mp3);
    }

    #[test]
    fn absent_media_fields_are_none_and_not_a_media_shape() {
        let payload =
            validate_ingest_request(json!({ "url": "https://example.com/a.bin" })).unwrap();
        assert!(!payload.has_media_shape());
        assert!(payload.media_options().is_none());
        assert!(payload.format.is_none());
        assert!(payload.video_quality.is_none());
        assert!(payload.audio_format.is_none());
        let request = payload.into_add_request();
        assert!(request.format.is_none());
        assert!(request.video_quality.is_none());
        assert!(request.audio_format.is_none());
    }

    #[test]
    fn maps_headers_into_the_engine_request() {
        let payload = validate_ingest_request(json!({
            "url": "https://example.com/a.bin",
            "filename": "custom.bin",
            "referer": "https://example.com/",
            "cookies": "a=b",
            "userAgent": "moth-test",
        }))
        .unwrap();
        let request = payload.into_add_request();
        assert_eq!(request.filename.as_deref(), Some("custom.bin"));
        assert_eq!(
            request.headers.get("referer").map(String::as_str),
            Some("https://example.com/")
        );
        assert_eq!(
            request.headers.get("cookie").map(String::as_str),
            Some("a=b")
        );
        assert_eq!(
            request.headers.get("user-agent").map(String::as_str),
            Some("moth-test")
        );
    }
}
