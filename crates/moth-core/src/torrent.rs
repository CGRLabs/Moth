//! BitTorrent source detection and magnet parsing.
//!
//! Pure string handling, ported from the TypeScript `src/shared/torrent.ts`.
//! The rules are deliberately identical: a bounded `magnet:` URI without
//! credentials, a v1 (`btih`, hex or base32) and/or v2 (`btmh`) info-hash
//! topic, and v1 preferred as the torrent identity. Trackers (`tr`) are
//! collected as well because the app stores them for diagnostics.
//!
//! Nothing here performs I/O or talks to a torrent engine; the engine lives in
//! `moth-torrent` and consumes these results.

/// Same bound as the TypeScript parser.
pub const MAX_MAGNET_LENGTH: usize = 4096;

const V1_PREFIX: &str = "urn:btih:";
const V2_PREFIX: &str = "urn:btmh:";
const IMPORTED_PREFIX: &str = "moth-torrent-file:";

/// Parsed magnet identity, shaped like the TypeScript `MagnetInfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MagnetInfo {
    /// The URI exactly as submitted.
    pub uri: String,
    /// Preferred identity: v1 when present, otherwise v2.
    pub info_hash: String,
    pub v1_info_hash: Option<String>,
    pub v2_info_hash: Option<String>,
    pub display_name: Option<String>,
    /// `tr` parameters, percent-decoded, in submission order.
    pub trackers: Vec<String>,
}

/// Parse a magnet URI, mirroring `parseMagnetUri`.
///
/// Returns `None` for anything the TypeScript parser rejects: URLs longer
/// than [`MAX_MAGNET_LENGTH`], non-`magnet:` schemes, credentials, malformed
/// info hashes and links without an info hash.
pub fn parse_magnet_uri(value: &str) -> Option<MagnetInfo> {
    if value.len() > MAX_MAGNET_LENGTH {
        return None;
    }
    let rest = strip_prefix_ignore_ascii_case(value, "magnet:")?;

    // The TypeScript parser builds a `URL` and rejects credentials. A magnet
    // URI has no meaningful authority, so anything before the query is only
    // inspected for a userinfo section.
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if rest[..authority_end].contains('@') {
        return None;
    }

    let query_start = rest.find('?')?;
    let query = &rest[query_start + 1..];
    let query = query.split('#').next().unwrap_or(query);

    let mut v1_info_hash: Option<String> = None;
    let mut v2_info_hash: Option<String> = None;
    let mut display_name: Option<String> = None;
    let mut trackers = Vec::new();

    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(key);
        let value = percent_decode(raw_value);
        match key.as_str() {
            "xt" => {
                if v1_info_hash.is_none()
                    && let Some(hash) = decode_v1_topic(&value)
                {
                    v1_info_hash = Some(hash);
                    continue;
                }
                if v2_info_hash.is_none() {
                    v2_info_hash = decode_v2_topic(&value);
                }
            }
            // `URLSearchParams.get` returns the first value; an empty name is
            // not a name.
            "dn" if !value.is_empty() && display_name.is_none() => display_name = Some(value),
            "tr" if !value.is_empty() => trackers.push(value),
            _ => {}
        }
    }

    let info_hash = v1_info_hash.clone().or_else(|| v2_info_hash.clone())?;
    Some(MagnetInfo {
        uri: value.to_string(),
        info_hash,
        v1_info_hash,
        v2_info_hash,
        display_name,
        trackers,
    })
}

/// Whether a value is an http(s) URL whose path ends in `.torrent`.
///
/// Mirrors `isTorrentFileUrl`: the query and fragment are not part of the
/// path, and the extension test is case-insensitive.
pub fn is_torrent_file_url(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let Some(rest) = rest.strip_prefix("//") else {
        return false;
    };
    // A URL needs a non-empty host.
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if authority_end == 0 {
        return false;
    }
    let after_authority = &rest[authority_end..];
    let path_end = after_authority
        .find(['?', '#'])
        .unwrap_or(after_authority.len());
    let path = &after_authority[..path_end];
    path.to_ascii_lowercase().ends_with(".torrent")
}

/// Whether a value is an imported `.torrent` file reference.
///
/// The URI is `moth-torrent-file:<sha256 hex>`; the digest identifies the
/// metainfo bytes kept in the managed sidecar.
pub fn is_imported_torrent_file_uri(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let Some(suffix) = lower.strip_prefix(IMPORTED_PREFIX) else {
        return false;
    };
    suffix.len() == 64 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether a URL belongs to the BitTorrent engine: a magnet, a remote
/// `.torrent` file or an imported `.torrent` file reference.
pub fn is_torrent_source(value: &str) -> bool {
    parse_magnet_uri(value).is_some()
        || is_torrent_file_url(value)
        || is_imported_torrent_file_uri(value)
}

fn strip_prefix_ignore_ascii_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

/// `urn:btih:<40 hex>` or `urn:btih:<32 base32>`, case-insensitive.
fn decode_v1_topic(topic: &str) -> Option<String> {
    let raw = strip_prefix_ignore_ascii_case(topic, V1_PREFIX)?.to_ascii_lowercase();
    if raw.len() == 40 && raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Some(raw);
    }
    if raw.len() == 32 {
        let bytes = decode_base32(&raw)?;
        if bytes.len() == 20 {
            return Some(to_hex(&bytes));
        }
    }
    None
}

/// `urn:btmh:1220<64 hex>` or the base32 multihash form, case-insensitive.
fn decode_v2_topic(topic: &str) -> Option<String> {
    let multihash = strip_prefix_ignore_ascii_case(topic, V2_PREFIX)?.to_ascii_lowercase();
    if let Some(hash) = multihash.strip_prefix("1220")
        && hash.len() == 64
        && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Some(hash.to_string());
    }
    let encoded = multihash.strip_prefix('b')?;
    let bytes = decode_base32(encoded)?;
    if bytes.len() != 34 || bytes[0] != 0x12 || bytes[1] != 0x20 {
        return None;
    }
    Some(to_hex(&bytes[2..]))
}

/// RFC 4648 base32, lowercase, no padding - the alphabet used by magnet links.
fn decode_base32(value: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut bits = 0u32;
    let mut buffer = 0u32;
    let mut bytes = Vec::new();
    for character in value.bytes() {
        let digit = ALPHABET.iter().position(|&entry| entry == character)? as u32;
        buffer = (buffer << 5) | digit;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push(((buffer >> bits) & 0xff) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    if buffer & ((1 << bits) - 1) != 0 {
        return None;
    }
    Some(bytes)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Minimal `application/x-www-form-urlencoded` decoding: `+` is a space and
/// `%XX` is a byte. Invalid escapes are kept verbatim, like the URL parser.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                match (
                    (bytes[index + 1] as char).to_digit(16),
                    (bytes[index + 2] as char).to_digit(16),
                ) {
                    (Some(high), Some(low)) => {
                        output.push((high * 16 + low) as u8);
                        index += 3;
                    }
                    _ => {
                        output.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const V1_HEX: &str = "0123456789abcdef0123456789abcdef01234567";
    const V2_HEX: &str = "abababababababababababababababababababababababababababababababab";

    #[test]
    fn normalizes_hex_v1_info_hashes_and_preserves_an_optional_name() {
        let uri = format!("magnet:?xt=urn:btih:{}&dn=Example", V1_HEX.to_uppercase());
        let magnet = parse_magnet_uri(&uri).expect("valid magnet");
        assert_eq!(magnet.uri, uri);
        assert_eq!(magnet.info_hash, V1_HEX);
        assert_eq!(magnet.v1_info_hash.as_deref(), Some(V1_HEX));
        assert_eq!(magnet.v2_info_hash, None);
        assert_eq!(magnet.display_name.as_deref(), Some("Example"));
    }

    #[test]
    fn decodes_base32_v1_info_hashes_to_canonical_hex() {
        // 20 zero bytes encode to 32 'a' characters.
        let magnet = parse_magnet_uri(&format!("magnet:?xt=urn:btih:{}", "a".repeat(32)))
            .expect("valid magnet");
        assert_eq!(magnet.info_hash, "0".repeat(40));
    }

    #[test]
    fn accepts_v2_multihashes_and_hybrid_magnets() {
        let v2 = parse_magnet_uri(&format!("magnet:?xt=urn:btmh:1220{V2_HEX}")).expect("v2 magnet");
        assert_eq!(v2.info_hash, V2_HEX);
        assert_eq!(v2.v1_info_hash, None);
        assert_eq!(v2.v2_info_hash.as_deref(), Some(V2_HEX));

        let base32 = parse_magnet_uri(
            "magnet:?xt=urn:btmh:bciqkxk5lvov2xk5lvov2xk5lvov2xk5lvov2xk5lvov2xk5lvov2xky",
        )
        .expect("base32 v2 magnet");
        assert_eq!(base32.v2_info_hash.as_deref(), Some(V2_HEX));

        let hybrid =
            parse_magnet_uri(&format!("magnet:?xt=urn:btmh:1220{V2_HEX}&xt=urn:btih:{V1_HEX}"))
                .expect("hybrid magnet");
        assert_eq!(hybrid.info_hash, V1_HEX, "v1 is the preferred identity");
        assert_eq!(hybrid.v1_info_hash.as_deref(), Some(V1_HEX));
        assert_eq!(hybrid.v2_info_hash.as_deref(), Some(V2_HEX));
    }

    #[test]
    fn collects_trackers() {
        let magnet = parse_magnet_uri(&format!(
            "magnet:?xt=urn:btih:{V1_HEX}&tr=https%3A%2F%2Ftracker.example%2Fannounce&tr=udp%3A%2F%2Ftracker.example%3A80"
        ))
        .expect("valid magnet");
        assert_eq!(
            magnet.trackers,
            vec![
                "https://tracker.example/announce".to_string(),
                "udp://tracker.example:80".to_string()
            ]
        );
    }

    #[test]
    fn rejects_malformed_and_unsupported_magnets() {
        let long = format!("magnet:?xt=urn:btih:{V1_HEX}&dn={}", "a".repeat(5000));
        for uri in [
            "",
            "https://example.com/file.torrent",
            "magnet:?dn=no-hash",
            "magnet:?xt=urn:btih:short",
            &format!("magnet:?xt=urn:btih:{}", "0".repeat(32)),
            "magnet:?xt=urn:btmh:1220abcdef",
            &format!("magnet://user:pass@?xt=urn:btih:{V1_HEX}"),
            &long,
        ] {
            assert!(parse_magnet_uri(uri).is_none(), "should reject {uri}");
        }
    }

    #[test]
    fn detects_torrent_file_urls_without_mistaking_other_http_files() {
        assert!(is_torrent_file_url(
            "https://tracker.example/releases/show.TORRENT?token=redacted"
        ));
        assert!(is_torrent_file_url("http://example.com/a/b.torrent"));
        assert!(!is_torrent_file_url("https://example.com/file.zip"));
        assert!(!is_torrent_file_url("https://example.com/dir.torrent/file.zip"));
        assert!(!is_torrent_file_url("ftp://example.com/file.torrent"));
        assert!(!is_torrent_file_url(&format!("magnet:?xt=urn:btih:{V1_HEX}")));
    }

    #[test]
    fn detects_imported_torrent_file_uris() {
        let digest = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        assert!(is_imported_torrent_file_uri(&format!(
            "moth-torrent-file:{digest}"
        )));
        assert!(is_imported_torrent_file_uri(&format!(
            "MOTH-TORRENT-FILE:{}",
            digest.to_uppercase()
        )));
        assert!(!is_imported_torrent_file_uri("moth-torrent-file:abc"));
        assert!(!is_imported_torrent_file_uri(&format!(
            "moth-torrent-file:{digest}0"
        )));
        assert!(!is_imported_torrent_file_uri(
            "moth-torrent-file:zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"
        ));
    }

    #[test]
    fn classifies_torrent_sources() {
        assert!(is_torrent_source(&format!("magnet:?xt=urn:btih:{V1_HEX}")));
        assert!(is_torrent_source("https://example.com/file.torrent"));
        assert!(is_torrent_source(&format!(
            "moth-torrent-file:{}",
            "0".repeat(64)
        )));
        assert!(!is_torrent_source("https://example.com/file.zip"));
        assert!(!is_torrent_source("magnet:?xt=urn:btih:short"));
    }
}
