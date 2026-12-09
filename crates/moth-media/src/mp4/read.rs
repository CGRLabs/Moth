//! MP4/MOV tag reader.
//!
//! Metadata lives in `moov/udta/meta/ilst`, where each value is a `data` box:
//! `[4-byte size]['data'][4-byte type=1][4-byte locale][payload]`. Type 1 is
//! UTF-8/UTF-16 text, type 13 is JPEG and type 14 is PNG.
//!
//! `moov` is not guaranteed to be near the front of the file, so callers must
//! hand this module the whole file rather than a window.

use crate::error::MediaResult;
use crate::mp4::boxes::{BoxType, Mp4Box, child_boxes, find_box};
use crate::text::{decode_utf16_be, decode_utf16_le, decode_utf8_lossy};
use crate::types::{Artwork, ArtworkMime, MediaFormat, MediaTags, empty_tags};

/// Text atoms mapped to metadata fields.
fn text_field(kind: BoxType) -> Option<fn(&mut MediaTags, String)> {
    match &kind {
        b"\xa9nam" => Some(|tags, value| tags.title = non_empty(value)),
        b"\xa9ART" => Some(|tags, value| tags.artist = non_empty(value)),
        b"aART" => Some(|tags, value| tags.album_artist = non_empty(value)),
        b"\xa9alb" => Some(|tags, value| tags.album = non_empty(value)),
        b"\xa9gen" => Some(|tags, value| tags.genre = non_empty(value)),
        _ => None,
    }
}

fn non_empty(value: String) -> Option<String> {
    let trimmed = value.trim_matches('\0').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// A parsed `data` atom: its type marker and the value that follows it.
struct DataBox {
    kind: u32,
    payload: Vec<u8>,
}

fn read_data_box(buf: &[u8], atom: &Mp4Box) -> MediaResult<Option<DataBox>> {
    let children = child_boxes(buf, atom)?;
    let Some(data) = children.into_iter().find(|child| child.kind == *b"data") else {
        return Ok(None);
    };
    if data.size < 8 {
        return Ok(None);
    }
    let kind = u32::from_be_bytes([
        buf[data.offset],
        buf[data.offset + 1],
        buf[data.offset + 2],
        buf[data.offset + 3],
    ]);
    // 0 is binary (trkn/disk), 1 text, 13 JPEG, 14 PNG.
    if !matches!(kind, 0 | 1 | 13 | 14) {
        return Ok(None);
    }
    Ok(Some(DataBox {
        kind,
        payload: buf[data.offset + 8..data.offset + data.size].to_vec(),
    }))
}

/// Decodes a `data` payload as text, honouring a UTF-16 BOM.
fn decode_data_text(payload: &[u8]) -> String {
    match payload {
        [0xff, 0xfe, rest @ ..] => decode_utf16_le(rest),
        [0xfe, 0xff, rest @ ..] => decode_utf16_be(rest),
        _ => decode_utf8_lossy(payload),
    }
}

fn parse_year(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    if trimmed.len() < 4 {
        return None;
    }
    let year = trimmed.get(..4)?.parse::<u32>().ok()?;
    (1..3000).contains(&year).then_some(year)
}

/// Parses the `ilst` box into metadata fields.
pub fn parse_ilst(buf: &[u8], ilst: &Mp4Box) -> MediaResult<MediaTags> {
    let mut tags = empty_tags(MediaFormat::Mp4);

    for atom in child_boxes(buf, ilst)? {
        let Some(data) = read_data_box(buf, &atom)? else {
            continue;
        };

        if let Some(apply) = text_field(atom.kind) {
            let value = decode_data_text(&data.payload);
            apply(&mut tags, value);
            continue;
        }

        match &atom.kind {
            b"trkn" | b"disk" => {
                if data.payload.len() >= 2 {
                    let index = u16::from_be_bytes([data.payload[0], data.payload[1]]) as u32;
                    if index > 0 {
                        if atom.kind == *b"trkn" {
                            tags.track = Some(index);
                        } else {
                            tags.disc = Some(index);
                        }
                    }
                }
            }
            b"\xa9day" => {
                tags.year = parse_year(&decode_data_text(&data.payload));
            }
            b"gnre" => {
                // ID3v1-style numeric genre, 1-based.
                if data.payload.len() >= 2 {
                    let index = u16::from_be_bytes([data.payload[0], data.payload[1]]);
                    if let Some(name) = index
                        .checked_sub(1)
                        .and_then(|value| u8::try_from(value).ok())
                        .and_then(crate::id3::read::genre_name)
                    {
                        tags.genre = Some(name.to_owned());
                    }
                }
            }
            b"covr" if !data.payload.is_empty() => {
                let declared = match data.kind {
                    14 => Some(ArtworkMime::Png),
                    13 => Some(ArtworkMime::Jpeg),
                    _ => None,
                };
                let mime = crate::artwork::sniff_image_mime(&data.payload).or(declared);
                if let Some(mime) = mime {
                    tags.artwork = Some(Artwork {
                        data: data.payload,
                        mime,
                    });
                }
            }
            _ => {}
        }
    }

    Ok(tags)
}

/// Parses MP4 tags from a buffer containing the whole file.
///
/// A file with no `moov/udta/meta/ilst` is simply untagged and yields an empty
/// result; corrupt box sizes are an error.
pub fn parse_mp4(buf: &[u8]) -> MediaResult<MediaTags> {
    match find_box(buf, &[*b"moov", *b"udta", *b"meta", *b"ilst"])? {
        Some(ilst) => parse_ilst(buf, &ilst),
        None => Ok(empty_tags(MediaFormat::Mp4)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::write::{build_ilst, build_tagged_mp4};

    fn moov_with(ilst_payload: &[u8]) -> Vec<u8> {
        fn wrap(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            out
        }
        let ilst = wrap(b"ilst", ilst_payload);
        let mut meta_payload = vec![0u8; 4];
        meta_payload.extend_from_slice(&wrap(b"hdlr", &[0u8; 24]));
        meta_payload.extend_from_slice(&ilst);
        let meta = wrap(b"meta", &meta_payload);
        let udta = wrap(b"udta", &meta);
        wrap(b"moov", &udta)
    }

    #[test]
    fn reads_text_numbers_and_artwork() {
        let mut tags = empty_tags(MediaFormat::Mp4);
        tags.title = Some("Big Buck Bunny".into());
        tags.artist = Some("Blender".into());
        tags.album = Some("Open Movies".into());
        tags.album_artist = Some("Blender Foundation".into());
        tags.genre = Some("Animation".into());
        tags.year = Some(2008);
        tags.track = Some(4);
        tags.disc = Some(1);
        tags.artwork = Some(Artwork {
            data: vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a],
            mime: ArtworkMime::Png,
        });

        let ilst = build_ilst(&tags).unwrap();
        let file = moov_with(&ilst[8..]); // payload of ilst
        let parsed = parse_mp4(&file).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("Big Buck Bunny"));
        assert_eq!(parsed.artist.as_deref(), Some("Blender"));
        assert_eq!(parsed.album.as_deref(), Some("Open Movies"));
        assert_eq!(parsed.album_artist.as_deref(), Some("Blender Foundation"));
        assert_eq!(parsed.genre.as_deref(), Some("Animation"));
        assert_eq!(parsed.year, Some(2008));
        assert_eq!(parsed.track, Some(4));
        assert_eq!(parsed.disc, Some(1));
        assert_eq!(parsed.artwork.unwrap().mime, ArtworkMime::Png);
    }

    #[test]
    fn untagged_file_is_empty_and_corrupt_boxes_error() {
        let untagged = moov_with(&[]);
        assert!(!parse_mp4(&untagged).unwrap().has_any_tag());

        let mut corrupt = Vec::new();
        corrupt.extend_from_slice(&0xffff_ffffu32.to_be_bytes());
        corrupt.extend_from_slice(b"moov");
        assert!(parse_mp4(&corrupt).is_err());
    }

    #[test]
    fn rewritten_file_reads_back() {
        let mut original = Vec::new();
        original.extend_from_slice(&[0, 0, 0, 16]);
        original.extend_from_slice(b"ftyp");
        original.extend_from_slice(b"isom");
        original.extend_from_slice(&[0, 0, 0, 0]);
        let moov = moov_with(&[]);
        original.extend_from_slice(&moov);

        let mut tags = empty_tags(MediaFormat::Mp4);
        tags.title = Some("Kept".into());
        let tagged = build_tagged_mp4(&original, &tags).unwrap();
        assert_eq!(parse_mp4(&tagged).unwrap().title.as_deref(), Some("Kept"));
    }
}
