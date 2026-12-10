//! YouTube URL recognition.
//!
//! Host matching is exact or dot-suffixed, so `youtube.com.attacker.example`
//! and `evilyoutube.com` are rejected. `youtube-nocookie.com` embeds count as
//! YouTube pages because yt-dlp handles them the same way.

use url::Url;

fn is_youtube_host(hostname: &str) -> bool {
    let host = hostname.trim_end_matches('.').to_ascii_lowercase();
    host == "youtu.be"
        || host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
}

/// `true` for an http(s) URL on a YouTube host (the shared `isYouTubeUrl`).
pub fn is_youtube_url(raw: &str) -> bool {
    match Url::parse(raw) {
        Ok(url) => {
            matches!(url.scheme(), "http" | "https")
                && is_youtube_host(url.host_str().unwrap_or_default())
        }
        Err(_) => false,
    }
}

/// `true` when the URL's host is YouTube, regardless of scheme.
///
/// This is the router's check: routing only cares which site a page belongs
/// to, while [`is_youtube_url`] also proves it is fetchable over HTTP.
pub fn is_youtube_page(raw: &str) -> bool {
    Url::parse(raw)
        .map(|url| is_youtube_host(url.host_str().unwrap_or_default()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_youtube_hosts_and_embeds() {
        for url in [
            "https://youtube.com/watch?v=abc",
            "https://www.youtube.com/watch?v=abc",
            "https://m.youtube.com/watch?v=abc",
            "https://music.youtube.com/watch?v=abc",
            "https://youtu.be/abc",
            "https://www.youtube-nocookie.com/embed/abc",
        ] {
            assert!(is_youtube_url(url), "{url}");
            assert!(is_youtube_page(url), "{url}");
        }
        assert!(is_youtube_url("https://www.youtube.com./watch?v=abc"));
    }

    #[test]
    fn rejects_lookalike_hosts() {
        for url in [
            "https://youtube.com.attacker.example/watch?v=abc",
            "https://evilyoutube.com/watch?v=abc",
            "https://youtube.com@attacker.example/watch?v=abc",
            "https://notyoutube.com/watch?v=abc",
            "https://example.com/watch?v=abc",
        ] {
            assert!(!is_youtube_url(url), "{url}");
            assert!(!is_youtube_page(url), "{url}");
        }
    }

    #[test]
    fn url_helper_requires_http_but_page_helper_does_not() {
        assert!(!is_youtube_url("ftp://youtube.com/watch"));
        assert!(is_youtube_page("ftp://youtube.com/watch"));
        assert!(!is_youtube_page("not a url"));
    }
}
