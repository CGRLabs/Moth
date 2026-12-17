//! Playlist preview.
//!
//! Lists a playlist's entries without resolving each item's streams: yt-dlp
//! runs in flat-playlist JSON mode (`-J --flat-playlist`) and only the first
//! `cap + 1` entries are requested, so a truncated list is detectable from
//! the dump alone.
//!
//! The same hard rules as [`crate::resolve`] apply: cookies travel only as
//! forwarded headers (`--add-header`), never through `--cookies-from-browser`,
//! and resolver diagnostics are sanitized before they reach an error message.

use std::path::Path;
use std::time::Duration;

use moth_core::{EngineError, ErrorCode};
use serde_json::Value;
use url::Url;

use crate::process::{ProcessRequest, ProcessRunner};
use crate::resolve::{RESOLVER_TIMEOUT, sanitize_resolver_message};

/// Entries kept when the caller does not set a cap.
pub const MAX_PLAYLIST_ENTRIES: usize = 500;

/// How a playlist preview is fetched.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaylistPreviewOptions {
    /// Maximum entries to keep; 0 means [`MAX_PLAYLIST_ENTRIES`].
    pub max_entries: usize,
    /// Extension-forwarded `Cookie` header value (never a browser profile).
    pub cookies: Option<String>,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    /// Overrides [`RESOLVER_TIMEOUT`] for the yt-dlp run.
    pub timeout: Option<Duration>,
}

/// One playlist row, shaped for the renderer's `MediaPlaylistEntry`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistEntry {
    pub id: String,
    /// Extractor id when it is a string; used to match downloaded media.
    pub source_key: Option<String>,
    pub title: String,
    pub url: String,
    pub thumbnail_url: Option<String>,
    pub duration_seconds: Option<u64>,
}

/// A playlist listing, capped and flagged when the source had more entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistPreview {
    pub title: String,
    pub entries: Vec<PlaylistEntry>,
    pub truncated: bool,
}

fn playlist_cap(max_entries: usize) -> usize {
    if max_entries == 0 {
        MAX_PLAYLIST_ENTRIES
    } else {
        max_entries
    }
}

/// Builds the playlist resolver argv. Pure, so the never-
/// `--cookies-from-browser` rule is pinned by a test rather than by review.
pub fn build_yt_dlp_playlist_args(url: &str, options: &PlaylistPreviewOptions) -> Vec<String> {
    let cap = playlist_cap(options.max_entries);
    let mut args = vec![
        "-J".to_string(),
        "--flat-playlist".to_string(),
        "--playlist-end".to_string(),
        cap.saturating_add(1).to_string(),
        "--no-warnings".to_string(),
    ];
    if let Some(user_agent) = &options.user_agent {
        args.push("--user-agent".to_string());
        args.push(user_agent.clone());
    }
    if let Some(referer) = &options.referer {
        args.push("--add-header".to_string());
        args.push(format!("Referer: {referer}"));
    }
    if let Some(cookies) = &options.cookies {
        args.push("--add-header".to_string());
        args.push(format!("Cookie: {cookies}"));
    }
    args.push(url.to_string());
    args
}

fn parse_http_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| raw.to_string())
}

fn http_url(value: Option<String>) -> Option<String> {
    value.and_then(|raw| parse_http_url(&raw))
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// URL priority: `url`, then `webpage_url`, then a YouTube watch URL for a
/// string id - flat YouTube entries carry an id but no URL of their own.
fn entry_url(entry: &Value, id: Option<&str>) -> Option<String> {
    http_url(string_field(entry, "url"))
        .or_else(|| http_url(string_field(entry, "webpage_url")))
        .or_else(|| id.map(|id| format!("https://www.youtube.com/watch?v={id}")))
}

fn entry_thumbnail(entry: &Value) -> Option<String> {
    string_field(entry, "thumbnail").or_else(|| {
        entry
            .get("thumbnails")
            .and_then(Value::as_array)
            .and_then(|thumbnails| {
                thumbnails.iter().rev().find_map(|thumbnail| {
                    let url = match thumbnail {
                        Value::String(url) => Some(url.as_str()),
                        _ => thumbnail.get("url").and_then(Value::as_str),
                    }?;
                    let url = url.trim();
                    (!url.is_empty()).then(|| url.to_string())
                })
            })
    })
}

fn entry_duration(entry: &Value) -> Option<u64> {
    let seconds = entry.get("duration")?.as_f64()?;
    (seconds.is_finite() && seconds >= 0.0).then(|| seconds.round() as u64)
}

fn entry_from_value(entry: &Value, index: usize) -> Option<PlaylistEntry> {
    let raw_id = entry.get("id");
    let id_string = string_field(entry, "id");
    let url = entry_url(entry, id_string.as_deref());
    // A null row, or one with neither a URL nor any id, cannot be previewed.
    if url.is_none() && raw_id.is_none_or(Value::is_null) {
        return None;
    }
    Some(PlaylistEntry {
        id: id_string
            .clone()
            .unwrap_or_else(|| format!("entry-{index}")),
        source_key: id_string,
        title: string_field(entry, "title").unwrap_or_else(|| "Untitled".to_string()),
        url: url.unwrap_or_default(),
        thumbnail_url: entry_thumbnail(entry),
        duration_seconds: entry_duration(entry),
    })
}

fn playlist_title(dump: &Value) -> String {
    string_field(dump, "title")
        .or_else(|| string_field(dump, "webpage_title"))
        .unwrap_or_else(|| "Playlist".to_string())
}

/// Extracts a capped preview from a `yt-dlp -J --flat-playlist` dump.
///
/// A playlist dump carries an `entries` array; a single video has none and
/// is returned as one entry built from the dump itself. Null rows and rows
/// with neither a URL nor an id are skipped. A `max_entries` of 0 means
/// [`MAX_PLAYLIST_ENTRIES`].
pub fn parse_yt_dlp_playlist_dump(dump: &Value, max_entries: usize) -> PlaylistPreview {
    let cap = playlist_cap(max_entries);
    let title = playlist_title(dump);
    let Some(raw_entries) = dump.get("entries").and_then(Value::as_array) else {
        return PlaylistPreview {
            title,
            entries: entry_from_value(dump, 0).into_iter().collect(),
            truncated: false,
        };
    };
    let truncated = raw_entries.len() > cap;
    let mut entries: Vec<PlaylistEntry> = raw_entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry_from_value(entry, index))
        .collect();
    entries.truncate(cap);
    PlaylistPreview {
        title,
        entries,
        truncated,
    }
}

/// Lists a playlist through yt-dlp without resolving each item's streams.
///
/// The generic runner mirrors [`crate::resolve::resolve_video`]:
/// [`ProcessRunner`] is not dyn-compatible because its method returns an
/// opaque future, so callers pass a concrete runner such as
/// [`crate::process::StdProcessRunner`].
pub async fn resolve_playlist<R: ProcessRunner>(
    runner: &R,
    yt_dlp: &Path,
    url: &str,
    options: &PlaylistPreviewOptions,
) -> Result<PlaylistPreview, EngineError> {
    let url = parse_http_url(url).ok_or_else(|| {
        EngineError::new(
            ErrorCode::HttpClientError,
            "Not a supported page URL - only http and https pages can be previewed",
        )
    })?;
    let args = build_yt_dlp_playlist_args(&url, options);
    let output = runner
        .run(
            ProcessRequest::new(yt_dlp)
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
                Some(detail) => format!("Could not load the playlist from this page: {detail}"),
                None => "Could not load the playlist from this page".to_string(),
            },
        ));
    }
    let dump: Value = serde_json::from_str(&output.stdout).map_err(|error| {
        EngineError::new(
            ErrorCode::Internal,
            "The resolver returned an unreadable response for this page",
        )
        .with_source(error)
    })?;
    Ok(parse_yt_dlp_playlist_dump(&dump, options.max_entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use serde_json::json;

    use crate::process::{ProcessOutput, ProcessRequest};

    struct ScriptedRunner {
        output: Mutex<Option<ProcessOutput>>,
        requests: Mutex<Vec<ProcessRequest>>,
    }

    impl ScriptedRunner {
        fn responding(stdout: impl Into<String>) -> Self {
            Self::with(ProcessOutput {
                code: Some(0),
                stdout: stdout.into(),
                stderr: String::new(),
            })
        }

        fn failing(stderr: impl Into<String>) -> Self {
            Self::with(ProcessOutput {
                code: Some(1),
                stdout: String::new(),
                stderr: stderr.into(),
            })
        }

        fn with(output: ProcessOutput) -> Self {
            Self {
                output: Mutex::new(Some(output)),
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

    fn args_pair(args: &[String], name: &str, value: &str) -> bool {
        args.windows(2)
            .any(|pair| pair[0] == name && pair[1] == value)
    }

    #[test]
    fn parses_a_multi_entry_playlist() {
        let preview = parse_yt_dlp_playlist_dump(
            &json!({
                "title": "My List",
                "entries": [
                    {
                        "id": "aaa",
                        "title": "First",
                        "url": "https://example.com/1",
                        "thumbnail": "https://img.example/1.jpg",
                        "duration": 61.7
                    },
                    {
                        "id": "bbb",
                        "title": "Second",
                        "webpage_url": "https://example.com/2",
                        "thumbnails": [
                            { "url": "https://img.example/small.jpg" },
                            { "url": "https://img.example/large.jpg" }
                        ],
                        "duration": 30
                    }
                ]
            }),
            100,
        );
        assert_eq!(preview.title, "My List");
        assert!(!preview.truncated);
        assert_eq!(
            preview.entries,
            vec![
                PlaylistEntry {
                    id: "aaa".into(),
                    source_key: Some("aaa".into()),
                    title: "First".into(),
                    url: "https://example.com/1".into(),
                    thumbnail_url: Some("https://img.example/1.jpg".into()),
                    duration_seconds: Some(62),
                },
                PlaylistEntry {
                    id: "bbb".into(),
                    source_key: Some("bbb".into()),
                    title: "Second".into(),
                    url: "https://example.com/2".into(),
                    thumbnail_url: Some("https://img.example/large.jpg".into()),
                    duration_seconds: Some(30),
                },
            ]
        );
    }

    #[test]
    fn parses_a_single_video_dump_as_one_entry() {
        let preview = parse_yt_dlp_playlist_dump(
            &json!({
                "id": "vid123",
                "title": "A Video",
                "webpage_url": "https://example.com/watch?v=vid123",
                "thumbnail": "https://img.example/v.jpg",
                "duration": 90.0
            }),
            100,
        );
        assert_eq!(preview.title, "A Video");
        assert!(!preview.truncated);
        assert_eq!(
            preview.entries,
            vec![PlaylistEntry {
                id: "vid123".into(),
                source_key: Some("vid123".into()),
                title: "A Video".into(),
                url: "https://example.com/watch?v=vid123".into(),
                thumbnail_url: Some("https://img.example/v.jpg".into()),
                duration_seconds: Some(90),
            }]
        );
    }

    #[test]
    fn truncates_at_the_cap_and_flags_it() {
        let entries: Vec<Value> = (0..6)
            .map(|index| {
                json!({
                    "id": format!("id{index}"),
                    "title": format!("T{index}"),
                    "url": format!("https://example.com/{index}")
                })
            })
            .collect();
        let preview =
            parse_yt_dlp_playlist_dump(&json!({ "title": "Long", "entries": entries }), 5);
        assert!(preview.truncated);
        assert_eq!(preview.entries.len(), 5);
        assert_eq!(preview.entries[4].id, "id4");

        let exact: Vec<Value> = (0..5)
            .map(|index| json!({ "id": format!("id{index}") }))
            .collect();
        let preview = parse_yt_dlp_playlist_dump(&json!({ "entries": exact }), 5);
        assert!(!preview.truncated);
        assert_eq!(preview.entries.len(), 5);

        // A zero cap means the default cap, not "keep nothing".
        let preview =
            parse_yt_dlp_playlist_dump(&json!({ "entries": [{ "id": "a" }, { "id": "b" }] }), 0);
        assert!(!preview.truncated);
        assert_eq!(preview.entries.len(), 2);
    }

    #[test]
    fn skips_null_and_unusable_entries() {
        let preview = parse_yt_dlp_playlist_dump(
            &json!({
                "entries": [
                    null,
                    { "title": "No id or url" },
                    { "id": "kept", "url": "https://example.com/kept" }
                ]
            }),
            100,
        );
        assert_eq!(preview.title, "Playlist");
        assert_eq!(preview.entries.len(), 1);
        assert_eq!(preview.entries[0].id, "kept");
    }

    #[test]
    fn fills_defaults_for_missing_fields() {
        let preview = parse_yt_dlp_playlist_dump(&json!({ "entries": [{ "id": "bare" }] }), 100);
        let entry = &preview.entries[0];
        assert_eq!(entry.title, "Untitled");
        assert_eq!(entry.thumbnail_url, None);
        assert_eq!(entry.duration_seconds, None);
        // An id without a URL is a flat YouTube row; its watch URL is rebuilt.
        assert_eq!(entry.url, "https://www.youtube.com/watch?v=bare");
    }

    #[test]
    fn numeric_ids_get_a_stable_fallback() {
        let preview = parse_yt_dlp_playlist_dump(
            &json!({
                "entries": [
                    { "id": 12345, "title": "Numeric", "url": "https://example.com/n" },
                    { "title": "No id", "url": "https://example.com/x" }
                ]
            }),
            100,
        );
        assert_eq!(preview.entries[0].id, "entry-0");
        assert_eq!(preview.entries[0].source_key, None);
        assert_eq!(preview.entries[1].id, "entry-1");
    }

    #[test]
    fn falls_back_to_the_webpage_title() {
        let preview = parse_yt_dlp_playlist_dump(
            &json!({ "webpage_title": "Page Title", "entries": [] }),
            100,
        );
        assert_eq!(preview.title, "Page Title");
    }

    #[test]
    fn builds_playlist_args_with_credentials_as_headers_only() {
        let args = build_yt_dlp_playlist_args(
            "https://example.com/list",
            &PlaylistPreviewOptions {
                cookies: Some("session=abc".into()),
                user_agent: Some("agent/1".into()),
                referer: Some("https://example.com/".into()),
                ..Default::default()
            },
        );
        assert!(args.contains(&"-J".to_string()));
        assert!(args.contains(&"--flat-playlist".to_string()));
        assert!(!args.join(" ").contains("cookies-from-browser"));
        assert!(args_pair(&args, "--add-header", "Cookie: session=abc"));
        assert!(args_pair(
            &args,
            "--add-header",
            "Referer: https://example.com/"
        ));
        assert!(args_pair(&args, "--user-agent", "agent/1"));
    }

    #[test]
    fn playlist_end_is_the_cap_plus_one() {
        let args = build_yt_dlp_playlist_args(
            "https://example.com/list",
            &PlaylistPreviewOptions {
                max_entries: 25,
                ..Default::default()
            },
        );
        assert!(args_pair(&args, "--playlist-end", "26"));

        let default_args = build_yt_dlp_playlist_args(
            "https://example.com/list",
            &PlaylistPreviewOptions::default(),
        );
        assert!(args_pair(
            &default_args,
            "--playlist-end",
            &(MAX_PLAYLIST_ENTRIES + 1).to_string()
        ));
    }

    #[test]
    fn the_page_url_is_the_last_argument() {
        let args = build_yt_dlp_playlist_args(
            "https://example.com/watch?v=1",
            &PlaylistPreviewOptions::default(),
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some("https://example.com/watch?v=1")
        );
    }

    #[tokio::test]
    async fn resolves_a_playlist_through_an_injected_runner() {
        let runner = ScriptedRunner::responding(
            json!({
                "title": "Mix",
                "entries": [
                    { "id": "one", "title": "One", "url": "https://example.com/one", "duration": 30.0 },
                    null,
                    { "id": "two", "title": "Two", "url": "https://example.com/two" }
                ]
            })
            .to_string(),
        );
        let preview = resolve_playlist(
            &runner,
            Path::new("yt-dlp"),
            "https://example.com/playlist",
            &PlaylistPreviewOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(preview.title, "Mix");
        assert_eq!(preview.entries.len(), 2);
        let requests = runner.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].program, PathBuf::from("yt-dlp"));
        assert_eq!(
            requests[0].args.last().map(String::as_str),
            Some("https://example.com/playlist")
        );
        assert!(requests[0].timeout.is_some());
    }

    #[tokio::test]
    async fn reports_resolver_failure_with_a_sanitized_tail() {
        let runner = ScriptedRunner::failing(
            "WARNING: something\nERROR: [youtube] https://cdn.example/watch Cookie: SID=secret",
        );
        let error = resolve_playlist(
            &runner,
            Path::new("yt-dlp"),
            "https://example.com/list",
            &PlaylistPreviewOptions {
                timeout: Some(Duration::from_secs(5)),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("playlist"));
        assert!(!message.contains("youtube"));
        assert!(!message.contains("cdn.example"));
        assert!(!message.contains("SID=secret"));
        assert_eq!(runner.requests()[0].timeout, Some(Duration::from_secs(5)));
    }

    #[tokio::test]
    async fn rejects_a_non_http_page_without_calling_the_runner() {
        let runner = ScriptedRunner::responding("{}");
        let error = resolve_playlist(
            &runner,
            Path::new("yt-dlp"),
            "ftp://example.com/list",
            &PlaylistPreviewOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("page URL"));
        assert!(runner.requests().is_empty());
    }
}
