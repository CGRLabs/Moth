//! Magnet parsing.
//!
//! Mirrors the TypeScript `parseMagnetUri` semantics: a bounded `magnet:` URL
//! with no credentials, a v1 (`btih`, hex or base32) and/or v2 (`btmh`)
//! info-hash topic, and the v1 hash preferred as the torrent identity.

use url::Url;

use crate::error::TorrentError;

/// Same bound as the TypeScript parser.
pub const MAX_MAGNET_LENGTH: usize = 4096;

/// Parsed magnet identity, shaped like the TypeScript `MagnetInfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MagnetInfo {
    /// Normalized magnet URI.
    pub uri: String,
    /// Preferred identity: v1 when present, otherwise v2.
    pub info_hash: String,
    pub v1_info_hash: Option<String>,
    pub v2_info_hash: Option<String>,
    pub display_name: Option<String>,
}

impl MagnetInfo {
    /// Whether the native engine can download this magnet.
    ///
    /// librqbit resolves magnets through their v1 (`btih`) info hash. Hybrid
    /// magnets carry one, so they work; pure v2 magnets do not.
    pub fn is_supported_by_engine(&self) -> bool {
        self.v1_info_hash.is_some()
    }
}

/// Parse a magnet URI. Does not require the engine to support it; see
/// [`MagnetInfo::is_supported_by_engine`].
pub fn parse_magnet(uri: &str) -> Result<MagnetInfo, TorrentError> {
    if uri.len() > MAX_MAGNET_LENGTH {
        return Err(TorrentError::InvalidSource(
            "magnet link is too long".into(),
        ));
    }
    let url = Url::parse(uri)
        .map_err(|error| TorrentError::InvalidSource(format!("invalid magnet URL: {error}")))?;
    if url.scheme() != "magnet" {
        return Err(TorrentError::InvalidSource("expected a magnet: URL".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(TorrentError::InvalidSource(
            "magnet links must not contain credentials".into(),
        ));
    }

    let mut v1_info_hash: Option<String> = None;
    let mut v2_info_hash: Option<String> = None;
    let mut display_name: Option<String> = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "xt" => {
                if v1_info_hash.is_none()
                    && let Some(hash) = decode_v1_topic(&value)
                {
                    v1_info_hash = Some(hash);
                } else if v2_info_hash.is_none() {
                    v2_info_hash = decode_v2_topic(&value);
                }
            }
            "dn" if !value.is_empty() && display_name.is_none() => {
                display_name = Some(value.into_owned());
            }
            _ => {}
        }
    }

    let info_hash = v1_info_hash
        .clone()
        .or_else(|| v2_info_hash.clone())
        .ok_or_else(|| TorrentError::InvalidSource("magnet link has no info hash".into()))?;

    Ok(MagnetInfo {
        uri: url.to_string(),
        info_hash,
        v1_info_hash,
        v2_info_hash,
        display_name,
    })
}

/// `urn:btih:<40 hex>` or `urn:btih:<32 base32>`, case-insensitive.
fn decode_v1_topic(topic: &str) -> Option<String> {
    let topic = topic.to_ascii_lowercase();
    let raw = topic.strip_prefix("urn:btih:")?;
    if raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(raw.to_string());
    }
    if raw.len() == 32 {
        let bytes = decode_base32(raw)?;
        if bytes.len() == 20 {
            return Some(bytes.iter().map(|b| format!("{b:02x}")).collect());
        }
    }
    None
}

/// `urn:btmh:1220<64 hex>` or the base32 multihash form, case-insensitive.
fn decode_v2_topic(topic: &str) -> Option<String> {
    let multihash = topic.to_ascii_lowercase();
    let multihash = multihash.strip_prefix("urn:btmh:")?;
    if let Some(hash) = multihash.strip_prefix("1220")
        && hash.len() == 64
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Some(hash.to_string());
    }
    let encoded = multihash.strip_prefix('b')?;
    let bytes = decode_base32(encoded)?;
    if bytes.len() != 34 || bytes[0] != 0x12 || bytes[1] != 0x20 {
        return None;
    }
    Some(bytes[2..].iter().map(|b| format!("{b:02x}")).collect())
}

/// RFC 4648 base32, lowercase, no padding - the alphabet used by magnet links.
fn decode_base32(value: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut bits = 0u32;
    let mut buffer = 0u32;
    let mut bytes = Vec::new();
    for character in value.bytes() {
        let digit = ALPHABET.iter().position(|&a| a == character)? as u32;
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

#[cfg(test)]
mod tests {
    use super::*;

    const V1_HEX: &str = "a621779b5e3d486e127c3efbca9b6f8d135f52e5";
    const V2_HEX: &str = "caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa9f6105232b28ad099f3a302e";

    #[test]
    fn parses_v1_hex() {
        let magnet = parse_magnet(&format!("magnet:?xt=urn:btih:{V1_HEX}&dn=ubuntu")).unwrap();
        assert_eq!(magnet.v1_info_hash.as_deref(), Some(V1_HEX));
        assert_eq!(magnet.v2_info_hash, None);
        assert_eq!(magnet.info_hash, V1_HEX);
        assert_eq!(magnet.display_name.as_deref(), Some("ubuntu"));
        assert!(magnet.is_supported_by_engine());
    }

    #[test]
    fn parses_v1_base32() {
        // 20 zero bytes encode to 32 'a' characters.
        let zeros = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let magnet = parse_magnet(&format!("magnet:?xt=urn:btih:{zeros}")).unwrap();
        assert_eq!(
            magnet.v1_info_hash.as_deref(),
            Some("0000000000000000000000000000000000000000")
        );
    }

    #[test]
    fn prefers_v1_for_hybrid_magnets() {
        let magnet = parse_magnet(&format!(
            "magnet:?xt=urn:btmh:1220{V2_HEX}&xt=urn:btih:{V1_HEX}"
        ))
        .unwrap();
        assert_eq!(magnet.info_hash, V1_HEX);
        assert_eq!(magnet.v1_info_hash.as_deref(), Some(V1_HEX));
        assert_eq!(magnet.v2_info_hash.as_deref(), Some(V2_HEX));
    }

    #[test]
    fn parses_v2_only_but_reports_engine_limitation() {
        let magnet = parse_magnet(&format!("magnet:?xt=urn:btmh:1220{V2_HEX}")).unwrap();
        assert_eq!(magnet.info_hash, V2_HEX);
        assert_eq!(magnet.v1_info_hash, None);
        assert!(!magnet.is_supported_by_engine());
    }

    #[test]
    fn rejects_invalid_magnets() {
        assert!(parse_magnet("").is_err());
        assert!(parse_magnet("https://example.com/file.torrent").is_err());
        assert!(parse_magnet("magnet:?dn=no-hash").is_err());
        assert!(parse_magnet("magnet:?xt=urn:btih:zzzz").is_err());
        assert!(
            parse_magnet(
                "magnet://user:pass@?xt=urn:btih:a621779b5e3d486e127c3efbca9b6f8d135f52e5"
            )
            .is_err()
        );
        let long = format!(
            "magnet:?xt=urn:btih:{V1_HEX}&dn={}",
            "x".repeat(MAX_MAGNET_LENGTH)
        );
        assert!(parse_magnet(&long).is_err());
    }
}
