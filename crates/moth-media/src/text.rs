//! Byte-to-text decoding shared by the tag parsers.
//!
//! ID3, MP4 and Vorbis each use a different mix of Latin-1, UTF-8 and UTF-16.
//! All decoding here is lossy and bounds-safe: tag text is untrusted and a
//! parser must never panic because a string was cut in half.

/// Decodes ISO-8859-1: every byte maps to the code point of the same value.
///
/// This matches Node's `'latin1'` buffer encoding, which the TypeScript app
/// used for these fields.
pub fn decode_latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&byte| byte as char).collect()
}

/// Encodes as ISO-8859-1, or returns `None` when a character does not fit.
pub fn encode_latin1(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    for ch in text.chars() {
        let code = ch as u32;
        if code > 0xff {
            return None;
        }
        out.push(code as u8);
    }
    Some(out)
}

/// Decodes big-endian UTF-16, ignoring a trailing odd byte.
pub fn decode_utf16_be(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// Decodes little-endian UTF-16, ignoring a trailing odd byte.
pub fn decode_utf16_le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// Decodes UTF-16 when the slice starts with a BOM.
///
/// `None` means there was no BOM; callers then fall back to Latin-1, which is
/// what the TypeScript implementation did for BOM-less ID3 text.
pub fn decode_utf16_with_bom(bytes: &[u8]) -> Option<String> {
    match bytes {
        [0xff, 0xfe, rest @ ..] => Some(decode_utf16_le(rest)),
        [0xfe, 0xff, rest @ ..] => Some(decode_utf16_be(rest)),
        _ => None,
    }
}

/// Decodes UTF-8, replacing invalid sequences instead of failing.
pub fn decode_utf8_lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Encodes as UTF-16 little-endian with a BOM (the ID3v2.3 convention).
pub fn encode_utf16_le_with_bom(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + text.len() * 2);
    out.extend_from_slice(&[0xff, 0xfe]);
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// Truncates at the first NUL, as tag text is NUL-terminated.
pub fn trim_null(text: &str) -> &str {
    match text.find('\0') {
        Some(index) => &text[..index],
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latin1_round_trips() {
        let encoded = encode_latin1("Café").unwrap();
        assert_eq!(encoded, vec![b'C', b'a', b'f', 0xe9]);
        assert_eq!(decode_latin1(&encoded), "Café");
        assert_eq!(encode_latin1("真"), None);
    }

    #[test]
    fn utf16_round_trips() {
        for text in ["hello", "真夜中のドア", "emoji 🎵"] {
            let bytes = encode_utf16_le_with_bom(text);
            assert_eq!(decode_utf16_with_bom(&bytes).as_deref(), Some(text));
        }
        assert_eq!(decode_utf16_be(&[0x00, 0x41, 0x00]), "A");
    }

    #[test]
    fn lossy_decoding_never_panics() {
        assert_eq!(decode_utf8_lossy(&[0xff, 0xfe, b'a']), "\u{fffd}\u{fffd}a");
        assert_eq!(decode_utf16_be(&[0xd8]), "");
        assert_eq!(trim_null("abc\0def"), "abc");
    }
}
