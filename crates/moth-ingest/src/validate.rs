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
use serde_json::{Map, Value};
use url::Url;

pub(crate) const MAX_URL_LENGTH: usize = 4096;

/// A validated `/ingest` payload.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct IngestPayload {
    pub url: String,
    pub filename: Option<String>,
    pub referer: Option<String>,
    pub cookies: Option<String>,
    pub user_agent: Option<String>,
    pub auto_start: bool,
    // Media routing is not ported yet; these are validated for compatibility
    // with the extension and then intentionally ignored.
    pub format: Option<String>,
    pub video_quality: Option<u64>,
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
        // TODO(media): `format`, `videoQuality` and `audioFormat` are accepted
        // but media routing is not ported to the Rust engine yet.
        // TODO(scheduler): `autoStart == false` should set `scheduled_start_at`
        // once the engine has a scheduler; for now the download is queued.
        AddDownloadRequest {
            url: self.url,
            filename: self.filename,
            headers,
            ..AddDownloadRequest::default()
        }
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

fn optional_video_quality(record: &Map<String, Value>) -> Result<Option<u64>, String> {
    const QUALITIES: [u64; 6] = [360, 480, 720, 1080, 1440, 2160];
    match record.get("videoQuality") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) if QUALITIES.contains(&value) => Ok(Some(value)),
            _ => Err(
                "Invalid \"videoQuality\" - expected 360, 480, 720, 1080, 1440, or 2160"
                    .to_string(),
            ),
        },
        Some(_) => Err(
            "Invalid \"videoQuality\" - expected 360, 480, 720, 1080, 1440, or 2160".to_string(),
        ),
    }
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
        assert!(
            validate_ingest_request(json!({
                "url": "https://example.com/a.bin",
                "format": "audio",
                "videoQuality": 2160,
                "audioFormat": "mp3",
            }))
            .is_ok()
        );
        assert!(
            validate_ingest_request(json!({
                "url": "https://example.com/a.bin",
                "format": "gif",
            }))
            .is_err()
        );
        assert!(
            validate_ingest_request(json!({
                "url": "https://example.com/a.bin",
                "videoQuality": 999,
            }))
            .is_err()
        );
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
