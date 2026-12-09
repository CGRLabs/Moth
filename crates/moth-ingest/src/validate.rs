//! Validation of the browser-extension `/ingest` payload.
//!
//! Mirrors `validateIngestRequest` in the TypeScript server: a required
//! http(s) URL, bounded optional strings, and the media-shape fields the
//! extension can send. Over-long optional strings are rejected instead of
//! silently truncated.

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
    let parsed = Url::parse(&url).map_err(|_| format!("Not a valid URL: {url}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(format!(
            "Refusing {} - only http and https are supported",
            parsed.scheme()
        ));
    }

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
