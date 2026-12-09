//! Vorbis comments, shared by FLAC and Ogg.
//!
//! Both containers store metadata as a vendor string followed by `KEY=value`
//! pairs, which makes the parsing shared. The container framing differs:
//!
//! - **FLAC** wraps the comment in a `METADATA_BLOCK_VORBIS_COMMENT` (type 4)
//!   and the picture in a `METADATA_BLOCK_PICTURE` (type 6) block.
//! - **Ogg** stores it in a packet, length-prefixed, with a codec-specific
//!   prefix (`\x03vorbis` for Vorbis, `OpusTags` for Opus).
//!
//! A `METADATA_BLOCK_PICTURE` comment (base64 of the FLAC picture structure)
//! is accepted in either container and is the artwork representation used for
//! Ogg. FLAC writing prefers its native type-6 block, which every FLAC reader
//! understands; the comment form is still read for interoperability.
//!
//! All lengths are little-endian - the opposite of ID3 and MP4, and a common
//! source of bugs.

use base64::Engine;

pub mod flac;
pub mod ogg;

pub use flac::{parse_flac, rewrite_flac};
pub use ogg::{parse_ogg, rewrite_ogg};

use crate::error::{MediaError, MediaResult};
use crate::text::decode_utf8_lossy;
use crate::types::{Artwork, ArtworkMime, MediaFormat, MediaTags, empty_tags};

/// The comment key carrying an embedded picture.
pub const METADATA_BLOCK_PICTURE: &str = "METADATA_BLOCK_PICTURE";

/// Default vendor string used when none can be recovered.
pub const DEFAULT_VENDOR: &str = "Moth";

/// Reads a little-endian `u32`, with an explicit truncation error.
fn read_u32_le(buf: &[u8], offset: usize) -> MediaResult<u32> {
    let bytes = buf
        .get(offset..offset + 4)
        .ok_or_else(|| MediaError::truncated("vorbis comment", offset + 4, buf.len()))?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// A parsed Vorbis comment block.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VorbisComment {
    pub vendor: String,
    pub entries: Vec<(String, String)>,
}

/// Parses a Vorbis comment block.
///
/// Layout: 4-byte vendor length, vendor string, 4-byte count, then for each
/// comment a 4-byte length and `KEY=value`.
pub fn parse_comment_block(buf: &[u8]) -> MediaResult<VorbisComment> {
    let vendor_length = read_u32_le(buf, 0)? as usize;
    let vendor_end = 4usize
        .checked_add(vendor_length)
        .ok_or_else(|| MediaError::malformed("vorbis comment", "vendor length overflows"))?;
    let vendor_bytes = buf
        .get(4..vendor_end)
        .ok_or_else(|| MediaError::truncated("vorbis comment", vendor_end, buf.len()))?;

    let mut cursor = vendor_end;
    let count = read_u32_le(buf, cursor)?;
    cursor += 4;

    let mut entries = Vec::new();
    for _ in 0..count {
        let length = read_u32_le(buf, cursor)? as usize;
        cursor += 4;
        let end = cursor
            .checked_add(length)
            .ok_or_else(|| MediaError::malformed("vorbis comment", "entry length overflows"))?;
        let raw = buf
            .get(cursor..end)
            .ok_or_else(|| MediaError::truncated("vorbis comment", end, buf.len()))?;
        cursor = end;

        if let Some(separator) = raw.iter().position(|&byte| byte == b'=') {
            if separator == 0 {
                continue;
            }
            let key = decode_utf8_lossy(&raw[..separator]).trim().to_ascii_uppercase();
            let value = decode_utf8_lossy(&raw[separator + 1..]);
            if !value.is_empty() {
                entries.push((key, value));
            }
        }
    }

    Ok(VorbisComment {
        vendor: decode_utf8_lossy(vendor_bytes),
        entries,
    })
}

/// Parses `"3/12"` or `"3"` into the leading number.
fn parse_index(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    let leading = trimmed.split('/').next().unwrap_or_default().trim();
    leading.parse::<u32>().ok().filter(|&number| number > 0)
}

fn parse_year(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    if trimmed.len() < 4 {
        return None;
    }
    let year = trimmed.get(..4)?.parse::<u32>().ok()?;
    (1..3000).contains(&year).then_some(year)
}

/// Converts comment entries into metadata fields.
pub fn tags_from_entries(entries: &[(String, String)], format: MediaFormat) -> MediaTags {
    let mut tags = empty_tags(format);

    for (key, value) in entries {
        match key.as_str() {
            "TITLE" => tags.title = Some(value.clone()),
            "ARTIST" => tags.artist = Some(value.clone()),
            "ALBUMARTIST" | "ALBUM ARTIST" => tags.album_artist = Some(value.clone()),
            "ALBUM" => tags.album = Some(value.clone()),
            "GENRE" => tags.genre = Some(value.clone()),
            "TRACKNUMBER" | "TRACKNUM" => tags.track = parse_index(value),
            "DISCNUMBER" | "DISCNUM" => tags.disc = parse_index(value),
            "DATE" | "YEAR" | "ORIGINALDATE" => tags.year = parse_year(value),
            METADATA_BLOCK_PICTURE if tags.artwork.is_none() => {
                tags.artwork = parse_metadata_block_picture(value);
            }
            _ => {}
        }
    }

    tags
}

/// Parses a Vorbis comment block at `offset` into tags.
pub fn parse_vorbis_comment(
    buf: &[u8],
    offset: usize,
    format: MediaFormat,
) -> MediaResult<MediaTags> {
    let slice = buf
        .get(offset..)
        .ok_or_else(|| MediaError::truncated("vorbis comment", offset, buf.len()))?;
    let comment = parse_comment_block(slice)?;
    Ok(tags_from_entries(&comment.entries, format))
}

/// Builds the comment entries for the non-null fields of `tags`.
///
/// `include_artwork` controls whether a `METADATA_BLOCK_PICTURE` entry is
/// emitted; FLAC writes its native picture block instead.
pub fn entries_for_tags(tags: &MediaTags, include_artwork: bool) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut push = |key: &str, value: &Option<String>| {
        if let Some(value) = value {
            if !value.is_empty() {
                entries.push((key.to_owned(), value.clone()));
            }
        }
    };

    push("TITLE", &tags.title);
    push("ARTIST", &tags.artist);
    push("ALBUMARTIST", &tags.album_artist);
    push("ALBUM", &tags.album);
    push("GENRE", &tags.genre);
    if let Some(track) = tags.track {
        entries.push(("TRACKNUMBER".to_owned(), track.to_string()));
    }
    if let Some(disc) = tags.disc {
        entries.push(("DISCNUMBER".to_owned(), disc.to_string()));
    }
    if let Some(year) = tags.year {
        entries.push(("DATE".to_owned(), year.to_string()));
    }
    if include_artwork {
        if let Some(artwork) = &tags.artwork {
            entries.push((
                METADATA_BLOCK_PICTURE.to_owned(),
                metadata_block_picture(artwork),
            ));
        }
    }
    entries
}

/// Encodes a Vorbis comment block.
pub fn encode_comment_block(vendor: &str, entries: &[(String, String)]) -> Vec<u8> {
    let vendor_bytes = vendor.as_bytes();
    let mut out = Vec::with_capacity(
        8 + vendor_bytes.len() + entries.iter().map(|(k, v)| k.len() + v.len() + 8).sum::<usize>(),
    );
    out.extend_from_slice(&(vendor_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(vendor_bytes);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (key, value) in entries {
        let pair = format!("{key}={value}");
        out.extend_from_slice(&(pair.len() as u32).to_le_bytes());
        out.extend_from_slice(pair.as_bytes());
    }
    out
}

/// Encodes a FLAC `METADATA_BLOCK_PICTURE` record (also the comment payload).
///
/// Layout: type, MIME length + MIME, description length + description,
/// width/height/depth/colours, data length + image.
pub fn encode_flac_picture(artwork: &Artwork) -> Vec<u8> {
    let mime = artwork.mime.as_str().as_bytes();
    let mut out = Vec::with_capacity(32 + mime.len() + artwork.data.len());
    out.extend_from_slice(&3u32.to_be_bytes()); // front cover
    out.extend_from_slice(&(mime.len() as u32).to_be_bytes());
    out.extend_from_slice(mime);
    out.extend_from_slice(&0u32.to_be_bytes()); // description
    out.extend_from_slice(&0u32.to_be_bytes()); // width
    out.extend_from_slice(&0u32.to_be_bytes()); // height
    out.extend_from_slice(&0u32.to_be_bytes()); // depth
    out.extend_from_slice(&0u32.to_be_bytes()); // colours
    out.extend_from_slice(&(artwork.data.len() as u32).to_be_bytes());
    out.extend_from_slice(&artwork.data);
    out
}

fn read_u32_be(buf: &[u8], offset: usize) -> MediaResult<u32> {
    let bytes = buf
        .get(offset..offset + 4)
        .ok_or_else(|| MediaError::truncated("flac picture", offset + 4, buf.len()))?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Decodes a FLAC picture record. `Ok(None)` means the record is well-formed
/// but carries no usable image.
pub fn decode_flac_picture(buf: &[u8]) -> MediaResult<Option<Artwork>> {
    let mut cursor = 0usize;
    let _picture_type = read_u32_be(buf, cursor)?;
    cursor += 4;

    let mime_length = read_u32_be(buf, cursor)? as usize;
    cursor += 4;
    let mime_end = cursor
        .checked_add(mime_length)
        .ok_or_else(|| MediaError::malformed("flac picture", "MIME length overflows"))?;
    let mime_bytes = buf
        .get(cursor..mime_end)
        .ok_or_else(|| MediaError::truncated("flac picture", mime_end, buf.len()))?;
    let declared = ArtworkMime::parse(&decode_utf8_lossy(mime_bytes));
    cursor = mime_end;

    let description_length = read_u32_be(buf, cursor)? as usize;
    cursor = cursor
        .checked_add(4)
        .and_then(|value| value.checked_add(description_length))
        .ok_or_else(|| MediaError::malformed("flac picture", "description length overflows"))?;
    if cursor > buf.len() {
        return Err(MediaError::truncated("flac picture", cursor, buf.len()));
    }

    // width, height, depth, colours
    cursor = cursor
        .checked_add(16)
        .ok_or_else(|| MediaError::malformed("flac picture", "dimensions overflow"))?;
    if cursor > buf.len() {
        return Err(MediaError::truncated("flac picture", cursor, buf.len()));
    }

    let data_length = read_u32_be(buf, cursor)? as usize;
    cursor += 4;
    let data_end = cursor
        .checked_add(data_length)
        .ok_or_else(|| MediaError::malformed("flac picture", "data length overflows"))?;
    let data = buf
        .get(cursor..data_end)
        .ok_or_else(|| MediaError::truncated("flac picture", data_end, buf.len()))?;
    if data.is_empty() {
        return Ok(None);
    }

    let mime = match crate::artwork::sniff_image_mime(data).or(declared) {
        Some(mime) => mime,
        None => return Ok(None),
    };
    Ok(Some(Artwork {
        data: data.to_vec(),
        mime,
    }))
}

/// Encodes artwork as a base64 `METADATA_BLOCK_PICTURE` comment value.
pub fn metadata_block_picture(artwork: &Artwork) -> String {
    base64::engine::general_purpose::STANDARD.encode(encode_flac_picture(artwork))
}

/// Decodes a base64 `METADATA_BLOCK_PICTURE` comment value.
pub fn parse_metadata_block_picture(value: &str) -> Option<Artwork> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value.trim())
        .ok()?;
    decode_flac_picture(&bytes).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_block_round_trips() {
        let entries = vec![
            ("TITLE".to_owned(), "真夜中のドア".to_owned()),
            ("ARTIST".to_owned(), "Moth".to_owned()),
        ];
        let encoded = encode_comment_block("vendor", &entries);
        let parsed = parse_comment_block(&encoded).unwrap();
        assert_eq!(parsed.vendor, "vendor");
        assert_eq!(parsed.entries, entries);
    }

    #[test]
    fn truncated_comment_is_an_error() {
        assert!(matches!(
            parse_comment_block(&[1, 2]),
            Err(MediaError::Truncated { .. })
        ));
        let mut encoded = encode_comment_block("v", &[("A".into(), "b".into())]);
        encoded.truncate(encoded.len() - 1);
        assert!(parse_comment_block(&encoded).is_err());
    }

    #[test]
    fn picture_round_trips_through_base64() {
        let artwork = Artwork {
            data: vec![0xff, 0xd8, 0xff, 0xe0, 1, 2, 3],
            mime: ArtworkMime::Jpeg,
        };
        let encoded = metadata_block_picture(&artwork);
        assert_eq!(parse_metadata_block_picture(&encoded), Some(artwork));

        let direct = decode_flac_picture(&encode_flac_picture(&Artwork {
            data: vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a],
            mime: ArtworkMime::Png,
        }))
        .unwrap()
        .unwrap();
        assert_eq!(direct.mime, ArtworkMime::Png);
    }

    #[test]
    fn malformed_picture_is_an_error_or_none() {
        assert!(decode_flac_picture(&[]).is_err());
        assert!(decode_flac_picture(&[0, 0, 0, 3]).is_err());
        assert_eq!(parse_metadata_block_picture("not base64!!"), None);
    }
}
