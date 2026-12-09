//! Container format detection from magic bytes, extension or content type.
//!
//! Sniffing is deliberately conservative: a false positive makes the parser
//! walk a file that is not what it claims, and a false negative only costs us
//! metadata we could have had. When in doubt, return [`MediaFormat::Unknown`].
//!
//! Every comparison is bounds-safe by construction: slices are checked before
//! indexing, so a two-byte buffer can never panic a four-byte signature check.

use std::path::Path;

use crate::types::MediaFormat;

/// True when `buf` starts with `bytes`.
fn starts_with(buf: &[u8], bytes: &[u8]) -> bool {
    buf.len() >= bytes.len() && &buf[..bytes.len()] == bytes
}

/// True when `bytes` occurs in `buf` at `offset`.
fn at(buf: &[u8], offset: usize, bytes: &[u8]) -> bool {
    offset
        .checked_add(bytes.len())
        .is_some_and(|end| end <= buf.len() && &buf[offset..end] == bytes)
}

/// MPEG audio frame sync: `111` in the top three bits of the second byte.
///
/// The version bits (`01`) and layer bits (`00`) are reserved, so exclude them
/// - otherwise random data gets misread as MP3 and the parser walks garbage.
fn looks_like_mpeg_frame(buf: &[u8]) -> bool {
    if buf.len() < 2 {
        return false;
    }
    let first = buf[0];
    let second = buf[1];
    if first != 0xff {
        return false;
    }
    if second & 0xe0 != 0xe0 {
        return false;
    }
    let version = (second >> 3) & 0x03;
    let layer = (second >> 1) & 0x03;
    version != 0x01 && layer != 0x00
}

/// Identifies a container from its leading bytes. Never fails.
pub fn detect_format(buf: &[u8]) -> MediaFormat {
    if buf.len() < 4 {
        return MediaFormat::Unknown;
    }

    // ID3v2 tags precede the audio frames, so check them first.
    if starts_with(buf, b"ID3") {
        return MediaFormat::Mp3;
    }
    if looks_like_mpeg_frame(buf) {
        return MediaFormat::Mp3;
    }

    // ISO-BMFF: a 4-byte size followed by 'ftyp' at offset 4.
    if at(buf, 4, b"ftyp") {
        return MediaFormat::Mp4;
    }

    // Matroska and WebM share the EBML magic.
    if starts_with(buf, &[0x1a, 0x45, 0xdf, 0xa3]) {
        return MediaFormat::Matroska;
    }

    if starts_with(buf, b"fLaC") {
        return MediaFormat::Flac;
    }
    if starts_with(buf, b"OggS") {
        return MediaFormat::Ogg;
    }

    // RIFF....WAVE
    if starts_with(buf, b"RIFF") && at(buf, 8, b"WAVE") {
        return MediaFormat::Wav;
    }

    MediaFormat::Unknown
}

/// Detects a format from a file extension (without needing the file).
pub fn detect_format_from_extension(path: &Path) -> MediaFormat {
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp3" | "mp2" | "mpga" => MediaFormat::Mp3,
        "mp4" | "m4a" | "m4b" | "m4v" | "mov" | "aac" => MediaFormat::Mp4,
        "mkv" | "mka" | "webm" => MediaFormat::Matroska,
        "flac" => MediaFormat::Flac,
        "ogg" | "oga" | "opus" | "spx" => MediaFormat::Ogg,
        "wav" | "wave" => MediaFormat::Wav,
        _ => MediaFormat::Unknown,
    }
}

/// Detects a format from an HTTP `Content-Type` header value.
pub fn detect_format_from_content_type(content_type: &str) -> MediaFormat {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "audio/mpeg" | "audio/mp3" | "audio/mpeg3" | "audio/x-mpeg" => MediaFormat::Mp3,
        "audio/mp4" | "video/mp4" | "audio/x-m4a" | "audio/m4a" | "video/quicktime" => MediaFormat::Mp4,
        "audio/flac" | "audio/x-flac" => MediaFormat::Flac,
        "audio/ogg" | "application/ogg" | "audio/opus" | "audio/vorbis" => MediaFormat::Ogg,
        "audio/wav" | "audio/wave" | "audio/x-wav" => MediaFormat::Wav,
        "video/x-matroska" | "audio/x-matroska" | "video/webm" | "audio/webm" => {
            MediaFormat::Matroska
        }
        _ => MediaFormat::Unknown,
    }
}

/// True when the format carries embedded metadata Moth can read.
pub fn format_is_supported(format: MediaFormat) -> bool {
    matches!(
        format,
        MediaFormat::Mp3 | MediaFormat::Mp4 | MediaFormat::Flac | MediaFormat::Ogg
    )
}

/// True when the format can carry an embedded cover image.
pub fn format_supports_artwork(format: MediaFormat) -> bool {
    format_is_supported(format)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_every_signature() {
        assert_eq!(detect_format(b"ID3\x03\x00"), MediaFormat::Mp3);
        assert_eq!(detect_format(&[0xff, 0xfb, 0x90, 0x00]), MediaFormat::Mp3);
        assert_eq!(detect_format(b"\x00\x00\x00\x20ftypisom"), MediaFormat::Mp4);
        assert_eq!(
            detect_format(&[0x1a, 0x45, 0xdf, 0xa3, 0x01]),
            MediaFormat::Matroska
        );
        assert_eq!(detect_format(b"fLaC\x00"), MediaFormat::Flac);
        assert_eq!(detect_format(b"OggS\x00"), MediaFormat::Ogg);
        assert_eq!(detect_format(b"RIFF\x00\x00\x00\x00WAVE"), MediaFormat::Wav);
    }

    #[test]
    fn rejects_reserved_mpeg_bits() {
        // version bits 01 are reserved, layer bits 00 are reserved.
        assert_eq!(detect_format(&[0xff, 0xeb, 0x90, 0x00]), MediaFormat::Unknown);
        assert_eq!(detect_format(&[0xff, 0xf9, 0x90, 0x00]), MediaFormat::Unknown);
    }

    #[test]
    fn short_and_random_input_is_unknown() {
        assert_eq!(detect_format(&[]), MediaFormat::Unknown);
        assert_eq!(detect_format(b"ID3"), MediaFormat::Unknown);
        assert_eq!(detect_format(b"\x00\x01\x02\x03"), MediaFormat::Unknown);
    }

    #[test]
    fn extension_and_content_type() {
        use std::path::PathBuf;
        assert_eq!(
            detect_format_from_extension(&PathBuf::from("a.MP3")),
            MediaFormat::Mp3
        );
        assert_eq!(
            detect_format_from_extension(&PathBuf::from("a.m4a")),
            MediaFormat::Mp4
        );
        assert_eq!(
            detect_format_from_extension(&PathBuf::from("a.bin")),
            MediaFormat::Unknown
        );
        assert_eq!(
            detect_format_from_content_type("audio/mpeg; charset=binary"),
            MediaFormat::Mp3
        );
        assert_eq!(
            detect_format_from_content_type("audio/ogg"),
            MediaFormat::Ogg
        );
        assert_eq!(
            detect_format_from_content_type("application/octet-stream"),
            MediaFormat::Unknown
        );
    }
}
