//! URL classification for the Add dialog.
//!
//! Ported from the TypeScript `src/main/core/preview.ts` (URL-shape rules) and
//! the pure probe rules of `src/main/core/router.ts`
//! (`classifyProbedResponse`, `routeTransfer`). Nothing here performs I/O:
//! `DownloadEngine::preview` does the probe and feeds the result back in.
//!
//! The classifier is deliberately never wrong-fatally: `Page` only means
//! "offer the media choice", and the dialog always keeps a "not what you
//! expected" escape.

use moth_core::if_range::select_if_range_validator;
use moth_core::{DownloadCategory, Preview, PreviewKind, RemoteMetadata, ResumeSupport};

use crate::task::{category_for, filename_from_url, sanitize_filename};

/// Hosts that never serve the file itself - the page must be resolved first.
const PAGE_HOSTS: &[&str] = &[
    "youtube.com",
    "www.youtube.com",
    "m.youtube.com",
    "youtu.be",
    "vimeo.com",
    "www.vimeo.com",
    "tiktok.com",
    "www.tiktok.com",
    "vm.tiktok.com",
    "instagram.com",
    "www.instagram.com",
    "facebook.com",
    "www.facebook.com",
    "fb.watch",
    "x.com",
    "twitter.com",
    "www.x.com",
    "twitch.tv",
    "www.twitch.tv",
    "dailymotion.com",
    "www.dailymotion.com",
    "soundcloud.com",
    "www.soundcloud.com",
    "rumble.com",
    "www.rumble.com",
    "odysee.com",
    "bilibili.com",
    "www.bilibili.com",
];

const PAGE_PATH_HINTS: &[&str] = &[
    "/watch",
    "/video/",
    "/videos/",
    "/reel",
    "/shorts",
    "/live",
    "/embed/",
];

/// The file extensions the TypeScript categoriser knows, flattened from
/// `CATEGORY_EXTENSIONS`. A known extension is strong evidence of a file.
const KNOWN_FILE_EXTENSIONS: &[&str] = &[
    // video
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg", "ts", "m2ts", "vob",
    "ogv", "3gp", "rmvb", // audio
    "mp3", "flac", "wav", "aac", "ogg", "m4a", "wma", "opus", "aiff", "alac", "dsf", "ape",
    // document
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "txt", "rtf", "md",
    "epub", "mobi", "csv", "djvu", "tex", // archive
    "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst", "iso", "cab", "lz", "lzma", "tgz", "dmg",
    // executable
    "exe", "msi", "bat", "cmd", "com", "scr", "appimage", "deb", "rpm", "apk", // image
    "jpg", "jpeg", "png", "gif", "bmp", "webp", "svg", "tiff", "tif", "ico", "avif", "heic",
    // installer
    "msix", "msixbundle", "appx", "appxbundle", "pkg", "msu", "run", "img",
];

/// What a probed HTTP response says its source is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbedSourceKind {
    DirectFile,
    MediaPage,
    /// No usable signal at all (no content type and no size).
    Undetermined,
}

/// Instant local classification. Pure - safe to call on every keystroke.
///
/// BitTorrent sources are recognised first. Unknown hosts with a known file
/// extension are `Direct`; known page hosts, extension-less URLs and page-ish
/// paths are `Page`.
pub fn classify_url(raw: &str) -> PreviewKind {
    let trimmed = raw.trim();
    if moth_core::torrent::is_torrent_source(trimmed) {
        return PreviewKind::Torrent;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return PreviewKind::Direct;
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return PreviewKind::Direct;
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if is_known_page_host(&host) {
        return PreviewKind::Page;
    }
    let path = parsed.path();
    let extension = extension_of(path);
    if let Some(extension) = &extension
        && KNOWN_FILE_EXTENSIONS.contains(&extension.as_str())
    {
        return PreviewKind::Direct;
    }
    let lower = path.to_ascii_lowercase();
    if lower.is_empty() || lower == "/" || PAGE_PATH_HINTS.iter().any(|hint| lower.contains(hint))
    {
        return PreviewKind::Page;
    }
    if extension.is_none() {
        return PreviewKind::Page;
    }
    PreviewKind::Direct
}

/// Whether `host` is a known media-page host or a subdomain of one.
pub fn is_known_page_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    PAGE_HOSTS.contains(&host.as_str())
        || PAGE_HOSTS
            .iter()
            .any(|page_host| host.ends_with(&format!(".{page_host}")))
}

/// Classifies a source from the response the server actually sent.
///
/// Priority order, matching the TypeScript router:
/// 1. `Content-Disposition: attachment` - the server says "save this file".
/// 2. `text/html` / XHTML - the server says "this is a document".
/// 3. Any other declared content type is a file.
/// 4. No content type: a disclosed size is still a file, otherwise undetermined.
pub fn classify_probed_response(metadata: &RemoteMetadata) -> ProbedSourceKind {
    if is_attachment(metadata.content_disposition.as_deref()) {
        return ProbedSourceKind::DirectFile;
    }
    let content_type = metadata
        .content_type
        .as_deref()
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if matches!(
        content_type.as_str(),
        "text/html" | "application/xhtml+xml" | "application/xhtml"
    ) {
        return ProbedSourceKind::MediaPage;
    }
    if !content_type.is_empty() {
        return ProbedSourceKind::DirectFile;
    }
    if metadata.size.unwrap_or(0) > 0 {
        ProbedSourceKind::DirectFile
    } else {
        ProbedSourceKind::Undetermined
    }
}

fn is_attachment(disposition: Option<&str>) -> bool {
    let value = disposition.unwrap_or("").trim_start();
    let Some(rest) = value.get(..10) else {
        return false;
    };
    if !rest.eq_ignore_ascii_case("attachment") {
        return false;
    }
    // Word boundary: "attachment; filename=…" yes, "attachmentfoo" no.
    value[10..]
        .chars()
        .next()
        .is_none_or(|next| !next.is_ascii_alphanumeric() && next != '_')
}

/// Whether a direct HTTP source can resume without mixing versions: ranges,
/// a known size and a strong validator.
pub fn transfer_resumable(metadata: &RemoteMetadata) -> bool {
    metadata.accept_ranges
        && metadata.size.unwrap_or(0) > 0
        && select_if_range_validator(
            metadata.etag.as_deref(),
            metadata.last_modified.as_deref(),
        )
        .value
        .is_some()
}

/// The card shown for a media page: no resolution, the engine does that after
/// Add.
pub fn page_preview(url: &str, host: &str) -> Preview {
    Preview {
        kind: PreviewKind::Page,
        final_url: url.to_string(),
        host: host.to_string(),
        filename: sanitize_filename(&filename_from_url(url)),
        file_size: None,
        content_type: None,
        accept_ranges: false,
        resume_support: ResumeSupport::Unknown,
        category: DownloadCategory::Video,
        undetermined: true,
    }
}

/// The card shown for a BitTorrent source: nothing to probe here.
pub fn torrent_preview(url: &str, host: &str) -> Preview {
    let filename = sanitize_filename(&super::torrent_filename(url));
    Preview {
        kind: PreviewKind::Torrent,
        final_url: url.to_string(),
        host: host.to_string(),
        category: category_for(&filename, None),
        filename,
        file_size: None,
        content_type: None,
        accept_ranges: false,
        resume_support: ResumeSupport::Unknown,
        undetermined: false,
    }
}

/// The card shown for a file the server confirmed, whether or not the URL
/// said so.
pub fn direct_preview(metadata: &RemoteMetadata, fallback_host: &str) -> Preview {
    let final_host = host_of(&metadata.final_url);
    let filename = sanitize_filename(&filename_from_url(&metadata.final_url));
    let resume_support = if metadata.size.is_none() {
        ResumeSupport::Unknown
    } else if transfer_resumable(metadata) {
        ResumeSupport::Safe
    } else {
        ResumeSupport::Restart
    };
    Preview {
        kind: PreviewKind::Direct,
        final_url: metadata.final_url.clone(),
        host: if final_host.is_empty() {
            fallback_host.to_string()
        } else {
            final_host
        },
        category: category_for(&filename, metadata.content_type.as_deref()),
        filename,
        file_size: metadata.size,
        content_type: metadata.content_type.clone(),
        accept_ranges: metadata.accept_ranges && !metadata.range_unsupported,
        resume_support,
        undetermined: metadata.size.is_none() && metadata.content_type.is_none(),
    }
}

/// The card shown when the probe failed: the URL can still be queued.
pub fn undetermined_preview(url: &str, host: &str, kind: PreviewKind) -> Preview {
    let filename = sanitize_filename(&filename_from_url(url));
    Preview {
        kind,
        final_url: url.to_string(),
        host: host.to_string(),
        category: category_for(&filename, None),
        filename,
        file_size: None,
        content_type: None,
        accept_ranges: false,
        resume_support: ResumeSupport::Unknown,
        undetermined: true,
    }
}

/// Lowercased host of a URL, or an empty string when it cannot be parsed.
pub fn host_of(raw: &str) -> String {
    url::Url::parse(raw.trim())
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default()
}

/// Lowercase extension without the leading dot, for the last path segment.
fn extension_of(path: &str) -> Option<String> {
    let segment = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let index = segment.rfind('.')?;
    // A leading dot alone is a dotfile, not an extension.
    if index == 0 {
        return None;
    }
    let extension = &segment[index + 1..];
    if extension.is_empty() {
        return None;
    }
    Some(extension.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(content_type: Option<&str>, size: Option<u64>) -> RemoteMetadata {
        RemoteMetadata {
            final_url: "https://example.com/file".into(),
            size,
            content_type: content_type.map(str::to_string),
            ..RemoteMetadata::default()
        }
    }

    #[test]
    fn classifies_known_page_hosts_and_their_subdomains() {
        for url in [
            "https://www.youtube.com/watch?v=abc",
            "https://youtu.be/abc",
            "https://music.youtube.com/watch?v=abc",
            "https://vimeo.com/123",
        ] {
            assert_eq!(classify_url(url), PreviewKind::Page, "{url}");
        }
    }

    #[test]
    fn classifies_known_file_extensions_as_direct() {
        for url in [
            "https://example.com/file.zip",
            "https://example.com/dir/archive.tar.gz",
            "https://example.com/video.MP4",
            "https://example.com/readme.pdf?token=redacted",
        ] {
            assert_eq!(classify_url(url), PreviewKind::Direct, "{url}");
        }
    }

    #[test]
    fn classifies_extensionless_and_page_shaped_urls_as_pages() {
        for url in [
            "https://example.com",
            "https://example.com/",
            "https://example.com/download/pc/",
            "https://example.com/watch/123",
            "https://example.com/shorts/abc",
        ] {
            assert_eq!(classify_url(url), PreviewKind::Page, "{url}");
        }
    }

    #[test]
    fn unknown_extensions_are_direct_and_non_http_is_direct() {
        assert_eq!(
            classify_url("https://example.com/file.unknown"),
            PreviewKind::Direct
        );
        assert_eq!(classify_url("ftp://example.com/file.zip"), PreviewKind::Direct);
        assert_eq!(classify_url("not a url"), PreviewKind::Direct);
    }

    #[test]
    fn torrent_sources_win_over_the_extension_heuristic() {
        assert_eq!(
            classify_url("https://example.com/releases/file.torrent"),
            PreviewKind::Torrent
        );
        assert_eq!(
            classify_url("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"),
            PreviewKind::Torrent
        );
        assert_eq!(
            classify_url(&format!("moth-torrent-file:{}", "0".repeat(64))),
            PreviewKind::Torrent
        );
    }

    #[test]
    fn probed_response_rules_follow_their_priority_order() {
        let mut attachment = metadata(Some("text/html"), None);
        attachment.content_disposition = Some("attachment; filename=x.html".into());
        assert_eq!(
            classify_probed_response(&attachment),
            ProbedSourceKind::DirectFile
        );

        assert_eq!(
            classify_probed_response(&metadata(Some("text/html; charset=utf-8"), Some(10))),
            ProbedSourceKind::MediaPage
        );
        assert_eq!(
            classify_probed_response(&metadata(Some("application/xhtml+xml"), None)),
            ProbedSourceKind::MediaPage
        );
        assert_eq!(
            classify_probed_response(&metadata(Some("application/octet-stream"), Some(10))),
            ProbedSourceKind::DirectFile
        );
        assert_eq!(
            classify_probed_response(&metadata(None, Some(10))),
            ProbedSourceKind::DirectFile
        );
        assert_eq!(
            classify_probed_response(&metadata(None, None)),
            ProbedSourceKind::Undetermined
        );
    }

    #[test]
    fn attachment_needs_a_word_boundary() {
        let mut metadata = metadata(None, None);
        metadata.content_disposition = Some("attachmentfoo".into());
        assert_eq!(
            classify_probed_response(&metadata),
            ProbedSourceKind::Undetermined
        );
    }

    #[test]
    fn resumability_requires_ranges_size_and_a_strong_validator() {
        let resumable = RemoteMetadata {
            accept_ranges: true,
            size: Some(10),
            etag: Some("\"abc\"".into()),
            ..RemoteMetadata::default()
        };
        assert!(transfer_resumable(&resumable));

        let last_modified = RemoteMetadata {
            last_modified: Some("Wed, 01 Nov 2023 00:00:00 GMT".into()),
            ..resumable.clone()
        };
        assert!(transfer_resumable(&last_modified));

        let weak = RemoteMetadata {
            etag: Some("W/\"abc\"".into()),
            last_modified: None,
            ..resumable.clone()
        };
        assert!(!transfer_resumable(&weak));

        let no_ranges = RemoteMetadata {
            accept_ranges: false,
            ..resumable.clone()
        };
        assert!(!transfer_resumable(&no_ranges));

        let no_size = RemoteMetadata {
            size: None,
            ..resumable
        };
        assert!(!transfer_resumable(&no_size));
    }

    #[test]
    fn direct_preview_reports_resume_support_from_the_probe() {
        let probe = RemoteMetadata {
            final_url: "https://cdn.example.com/files/report.pdf".into(),
            size: Some(2048),
            accept_ranges: true,
            etag: Some("\"v1\"".into()),
            content_type: Some("application/pdf".into()),
            ..RemoteMetadata::default()
        };
        let preview = direct_preview(&probe, "example.com");
        assert_eq!(preview.kind, PreviewKind::Direct);
        assert_eq!(preview.host, "cdn.example.com");
        assert_eq!(preview.filename, "report.pdf");
        assert_eq!(preview.file_size, Some(2048));
        assert_eq!(preview.resume_support, ResumeSupport::Safe);
        assert!(preview.accept_ranges);
        assert!(!preview.undetermined);
    }

    #[test]
    fn direct_preview_without_a_size_is_unknown() {
        let probe = metadata(Some("video/mp4"), None);
        let preview = direct_preview(&probe, "example.com");
        assert_eq!(preview.resume_support, ResumeSupport::Unknown);
        assert!(!preview.undetermined, "a content type is a signal");
    }

    #[test]
    fn page_preview_is_always_the_media_choice() {
        let preview = page_preview("https://example.com/download/pc/", "example.com");
        assert_eq!(preview.kind, PreviewKind::Page);
        assert_eq!(preview.category, DownloadCategory::Video);
        assert_eq!(preview.resume_support, ResumeSupport::Unknown);
        assert!(preview.undetermined);
    }

    #[test]
    fn torrent_preview_uses_the_magnet_display_name() {
        let preview = torrent_preview(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Example",
            "",
        );
        assert_eq!(preview.kind, PreviewKind::Torrent);
        assert_eq!(preview.filename, "Example");
        assert!(!preview.undetermined);
    }

    #[test]
    fn extension_of_matches_node_semantics_for_the_cases_that_matter() {
        assert_eq!(extension_of("/a/b/file.TXT"), Some("txt".into()));
        assert_eq!(extension_of("/a/b/archive.tar.gz"), Some("gz".into()));
        assert_eq!(extension_of("/a/b/.bashrc"), None);
        assert_eq!(extension_of("/a/b/.config.json"), Some("json".into()));
        assert_eq!(extension_of("/a/b/file."), None);
        assert_eq!(extension_of("/a/b/file"), None);
    }
}
