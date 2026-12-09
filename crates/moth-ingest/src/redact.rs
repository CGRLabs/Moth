//! URL credential redaction applied to every download-bearing response.
//!
//! A download URL can carry a signed query string or HTTP userinfo; neither may
//! leave the process through the loopback API. This is the Rust counterpart of
//! the TypeScript `publicDownload`/`redactUrl` pair.

use moth_core::DownloadSnapshot;
use serde_json::Value;
use url::Url;

/// Serializes a snapshot for an API response: private request headers are
/// removed and credentials embedded in the URL are redacted.
pub fn public_download(snapshot: &DownloadSnapshot) -> Value {
    let mut value = serde_json::to_value(snapshot).unwrap_or(Value::Null);
    let Some(object) = value.as_object_mut() else {
        return Value::Null;
    };
    object.remove("headers");
    if let Some(url) = object.get("url").and_then(Value::as_str).map(str::to_owned) {
        object.insert("url".to_string(), Value::String(redact_url(&url)));
    }
    let final_url = object
        .get("finalUrl")
        .and_then(Value::as_str)
        .map(redact_url);
    object.insert(
        "finalUrl".to_string(),
        final_url.map(Value::String).unwrap_or(Value::Null),
    );
    value
}

/// Redacts HTTP userinfo and credential-looking query parameters.
///
/// The parameter heuristic mirrors the TypeScript regex
/// `token|secret|auth|api.?key|signature|(^|[_-])sig([_-]|$)|credential|password|session`.
pub fn redact_url(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw) else {
        return "[invalid-url]".to_string();
    };
    if !url.username().is_empty() {
        let _ = url.set_username("REDACTED");
    }
    if url.password().is_some() {
        let _ = url.set_password(Some("REDACTED"));
    }
    if url.query().is_some() {
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        let mut query = url.query_pairs_mut();
        query.clear();
        for (key, value) in &pairs {
            if is_sensitive_key(key) {
                query.append_pair(key, "REDACTED");
            } else {
                query.append_pair(key, value);
            }
        }
    }
    url.to_string()
}

fn is_sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    if [
        "token",
        "secret",
        "auth",
        "signature",
        "credential",
        "password",
        "session",
    ]
    .iter()
    .any(|needle| key.contains(needle))
    {
        return true;
    }
    // `(^|[_-])sig([_-]|$)`: "sig" as a whole `_`/`-` delimited segment.
    if key.split(['_', '-']).any(|segment| segment == "sig") {
        return true;
    }
    // `api.?key`: "api", at most one separator character, then "key".
    for (index, _) in key.match_indices("api") {
        let rest = &key[index + 3..];
        if rest.starts_with("key") {
            return true;
        }
        let mut chars = rest.chars();
        if chars.next().is_some() && chars.as_str().starts_with("key") {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_userinfo_and_credential_parameters() {
        let redacted = redact_url(
            "https://alice:s3cret@example.com/file.bin?token=abc&keep=1&api_key=k&x-sig=s&sig=z&signature=q",
        );
        assert_eq!(
            redacted,
            "https://REDACTED:REDACTED@example.com/file.bin?token=REDACTED&keep=1&api_key=REDACTED&x-sig=REDACTED&sig=REDACTED&signature=REDACTED"
        );
    }

    #[test]
    fn leaves_ordinary_urls_alone() {
        let url = "http://127.0.0.1:8080/file.bin?size=10&name=a";
        assert_eq!(redact_url(url), url);
    }

    #[test]
    fn invalid_urls_become_a_placeholder() {
        assert_eq!(redact_url("not a url"), "[invalid-url]");
    }

    #[test]
    fn sensitive_key_heuristic_matches_the_typescript_spirit() {
        for key in [
            "token",
            "access_token",
            "secret",
            "authorization",
            "apikey",
            "api_key",
            "api-key",
            "signature",
            "sig",
            "x-sig",
            "sig_x",
            "credential",
            "password",
            "session_id",
        ] {
            assert!(is_sensitive_key(key), "{key} should be redacted");
        }
        for key in ["keep", "size", "signal", "design", "path"] {
            assert!(!is_sensitive_key(key), "{key} should be kept");
        }
    }
}
