//! ID3v2 frame primitives.
//!
//! Two details in this format produce most real-world bugs, so they are
//! isolated here and tested on their own:
//!
//! - **Integer widths.** The tag header size is *always* a 28-bit syncsafe
//!   integer (7 bits per byte). Frame sizes are syncsafe only in v2.4: v2.3 and
//!   v2.2 use plain big-endian integers. Writing a plain integer where a
//!   syncsafe one is expected (or the reverse) produces a size other players
//!   read as enormous, which is the classic "plays for ten seconds then
//!   desyncs" corruption.
//! - **Text encodings.** v2.2 uses ISO-8859-1 only; v2.3 adds UTF-16 with a
//!   BOM; v2.4 adds UTF-16BE and UTF-8. The encoding byte is the first byte of
//!   the frame payload and the text is NUL-terminated.

use crate::error::{MediaError, MediaResult};
use crate::text::{
    decode_latin1, decode_utf16_be, decode_utf16_le, decode_utf8_lossy, encode_latin1,
    encode_utf16_le_with_bom, trim_null,
};

/// Text encodings defined by the ID3v2 spec.
pub const LATIN1: u8 = 0;
pub const UTF16_BOM: u8 = 1;
pub const UTF16_BE: u8 = 2;
pub const UTF8: u8 = 3;

/// Reads a 28-bit syncsafe integer. Out-of-range bytes read as zero.
pub fn read_syncsafe(buf: &[u8], offset: usize) -> u32 {
    let mut value = 0u32;
    for index in 0..4 {
        let byte = buf.get(offset + index).copied().unwrap_or(0);
        value = (value << 7) | u32::from(byte & 0x7f);
    }
    value
}

/// Writes a 28-bit syncsafe integer.
pub fn encode_syncsafe(value: u32) -> [u8; 4] {
    let mut out = [0u8; 4];
    let mut remaining = value;
    for index in (0..4).rev() {
        out[index] = (remaining & 0x7f) as u8;
        remaining >>= 7;
    }
    out
}

/// Reads a plain 24-bit big-endian integer (v2.2 frame sizes).
pub fn read_uint24(buf: &[u8], offset: usize) -> u32 {
    let a = u32::from(buf.get(offset).copied().unwrap_or(0));
    let b = u32::from(buf.get(offset + 1).copied().unwrap_or(0));
    let c = u32::from(buf.get(offset + 2).copied().unwrap_or(0));
    (a << 16) | (b << 8) | c
}

pub fn encode_uint24(value: u32) -> [u8; 3] {
    [
        ((value >> 16) & 0xff) as u8,
        ((value >> 8) & 0xff) as u8,
        (value & 0xff) as u8,
    ]
}

/// Reads a plain 32-bit big-endian integer.
pub fn read_uint32(buf: &[u8], offset: usize) -> u32 {
    let a = u32::from(buf.get(offset).copied().unwrap_or(0));
    let b = u32::from(buf.get(offset + 1).copied().unwrap_or(0));
    let c = u32::from(buf.get(offset + 2).copied().unwrap_or(0));
    let d = u32::from(buf.get(offset + 3).copied().unwrap_or(0));
    (a << 24) | (b << 16) | (c << 8) | d
}

/// One frame located inside a tag body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// 3 characters for v2.2, 4 otherwise.
    pub id: String,
    /// Payload length, excluding the frame header.
    pub size: usize,
    /// Offset of the payload within the tag buffer.
    pub offset: usize,
    /// Offset of the frame header within the tag buffer.
    pub header_offset: usize,
    /// 6 for v2.2, 10 otherwise.
    pub header_size: usize,
    /// v2.3/v2.4 frame flags (0 for v2.2).
    pub flags: u16,
}

impl Frame {
    /// Offset one past the frame payload.
    pub fn end(&self) -> usize {
        self.offset + self.size
    }

    /// Raw bytes of the frame, header included, for lossless preservation.
    pub fn raw<'a>(&self, buf: &'a [u8]) -> &'a [u8] {
        let end = self.end().min(buf.len());
        buf.get(self.header_offset..end).unwrap_or(&[])
    }

    /// False for frames whose payload is compressed, encrypted or
    /// unsynchronised and therefore not directly decodable.
    pub fn is_decodable(&self, version: u8) -> bool {
        match version {
            3 => self.flags & 0x00c0 == 0, // compression | encryption
            4 => self.flags & 0x000e == 0, // compression | encryption | unsync
            _ => true,
        }
    }
}

/// True when `byte` may appear in a frame id.
fn is_id_byte(byte: u8) -> bool {
    byte.is_ascii_uppercase() || byte.is_ascii_digit()
}

/// Decides a frame size, tolerating the two historical mistakes.
///
/// Standard v2.3 uses a plain 32-bit size and v2.4 a syncsafe one. But v2.3
/// writers (including the TypeScript app) have emitted syncsafe sizes, and some
/// v2.4 writers emit plain ones. When the standard reading would run past the
/// end of the tag but the alternative fits, the alternative is used - a
/// corrupt size is far more likely than a legitimately huge frame.
fn frame_size(raw: [u8; 4], version: u8, remaining: usize) -> u32 {
    let plain = u32::from_be_bytes(raw);
    let syncsafe = read_syncsafe(&raw, 0);
    if plain == syncsafe {
        return plain;
    }
    match version {
        4 => {
            if syncsafe as usize <= remaining {
                syncsafe
            } else {
                plain
            }
        }
        _ => {
            if plain as usize <= remaining {
                plain
            } else {
                syncsafe
            }
        }
    }
}

/// Walks the frames of an ID3v2 tag body.
///
/// `end` is the offset one past the tag body. Frames whose declared size would
/// run past it are a hard error: continuing would mean reading another frame
/// out of the middle of a payload. A zero byte where an id should be is the
/// padding that follows the last frame, so parsing stops there.
pub fn parse_frames(buf: &[u8], start: usize, end: usize, version: u8) -> MediaResult<Vec<Frame>> {
    let is_v2 = version == 2;
    let header_size = if is_v2 { 6 } else { 10 };
    let id_len = if is_v2 { 3 } else { 4 };
    let limit = end.min(buf.len());
    let mut frames = Vec::new();
    let mut offset = start;

    while offset + header_size <= limit {
        let id_bytes = &buf[offset..offset + id_len];
        if id_bytes[0] == 0 {
            break; // padding
        }
        if !id_bytes.iter().all(|&byte| is_id_byte(byte)) {
            break; // garbage after the last frame; stop rather than guess
        }
        let id = id_bytes.iter().map(|&byte| byte as char).collect::<String>();

        let size = if is_v2 {
            read_uint24(buf, offset + 3)
        } else {
            let raw = [
                buf[offset + 4],
                buf[offset + 5],
                buf[offset + 6],
                buf[offset + 7],
            ];
            let remaining = limit - (offset + header_size);
            frame_size(raw, version, remaining)
        } as usize;

        let flags = if is_v2 {
            0
        } else {
            u16::from_be_bytes([buf[offset + 8], buf[offset + 9]])
        };

        let payload = offset + header_size;
        let frame_end = payload.checked_add(size).ok_or_else(|| {
            MediaError::malformed("id3", format!("frame {id} size overflows"))
        })?;
        if frame_end > limit {
            return Err(MediaError::malformed(
                "id3",
                format!("frame {id} claims {size} bytes but only {} remain", limit - payload),
            ));
        }

        frames.push(Frame {
            id,
            size,
            offset: payload,
            header_offset: offset,
            header_size,
            flags,
        });
        offset = frame_end;
    }

    Ok(frames)
}

/// Decodes an ID3 text frame payload (encoding byte + text).
///
/// Unknown encodings fall back to Latin-1, which is what every v2.2 tag in
/// existence uses.
pub fn decode_text(buf: &[u8], offset: usize, length: usize) -> String {
    if length == 0 || offset >= buf.len() {
        return String::new();
    }
    let available = (buf.len() - offset - 1).min(length.saturating_sub(1));
    let encoding = buf[offset];
    let body = &buf[offset + 1..offset + 1 + available];

    let text = match encoding {
        UTF16_BOM => match crate::text::decode_utf16_with_bom(body) {
            Some(text) => text,
            None => decode_latin1(body),
        },
        UTF16_BE => decode_utf16_be(body),
        UTF8 => decode_utf8_lossy(body),
        _ => decode_latin1(body),
    };
    trim_null(&text).to_owned()
}

/// An encoded text payload plus the ID3 encoding byte that describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedText {
    pub encoding: u8,
    pub data: Vec<u8>,
}

/// Encodes text for an ID3v2.3 frame.
///
/// Latin-1 is preferred because every player understands it; anything outside
/// it becomes UTF-16LE with a BOM, which v2.3 also mandates supporting.
pub fn encode_text(value: &str) -> EncodedText {
    match encode_latin1(value) {
        Some(data) => EncodedText {
            encoding: LATIN1,
            data,
        },
        None => EncodedText {
            encoding: UTF16_BOM,
            data: encode_utf16_le_with_bom(value),
        },
    }
}

/// Decodes UTF-16LE, exposed for callers that know the byte order.
pub fn decode_utf16le(bytes: &[u8]) -> String {
    decode_utf16_le(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syncsafe_round_trips() {
        for value in [
            0u32, 1, 127, 128, 255, 256, 16_383, 16_384, 2_097_151, 0x0fff_ffff,
        ] {
            assert_eq!(read_syncsafe(&encode_syncsafe(value), 0), value);
        }
        for byte in encode_syncsafe(0x0fff_ffff) {
            assert_eq!(byte & 0x80, 0);
        }
    }

    #[test]
    fn text_encodings_round_trip() {
        for value in ["Night Drive", "Café del Mar", "真夜中のドア", "🎵 emoji"] {
            let encoded = encode_text(value);
            let mut payload = vec![encoded.encoding];
            payload.extend_from_slice(&encoded.data);
            assert_eq!(decode_text(&payload, 0, payload.len()), value);
        }
    }

    #[test]
    fn truncated_text_is_empty_not_panicking() {
        assert_eq!(decode_text(&[], 0, 10), "");
        assert_eq!(decode_text(&[UTF8], 0, 1), "");
        // A lone byte after the encoding marker is not a BOM; it decodes as
        // Latin-1 rather than panicking on an odd-length UTF-16 string.
        assert_eq!(decode_text(&[UTF16_BOM, 0xff], 0, 2), "\u{ff}");
    }
}
