//! FLAC metadata block reader/writer.
//!
//! FLAC metadata blocks are `[1-byte last/type][3-byte length][payload]`,
//! immediately after the `fLaC` magic, followed by the audio frames. The
//! comment is type 4 and the picture is type 6.
//!
//! Reading walks the blocks and stops at the last one, so a 100 MB FLAC costs
//! only its metadata. Writing keeps every unrelated block (streaminfo,
//! seektable, cuesheet, application, padding) in order, replaces the comment
//! and picture blocks, and re-flags the final block.

use crate::error::{MediaError, MediaResult};
use crate::types::{MediaFormat, MediaTags, empty_tags};
use crate::vorbis::{
    DEFAULT_VENDOR, decode_flac_picture, encode_comment_block, encode_flac_picture,
    entries_for_tags, parse_comment_block, tags_from_entries,
};

/// Maximum payload a metadata block header can describe.
const MAX_BLOCK_BYTES: usize = 0x00ff_ffff;

fn read_u24(buf: &[u8], offset: usize) -> u32 {
    let a = u32::from(buf.get(offset).copied().unwrap_or(0));
    let b = u32::from(buf.get(offset + 1).copied().unwrap_or(0));
    let c = u32::from(buf.get(offset + 2).copied().unwrap_or(0));
    (a << 16) | (b << 8) | c
}

/// A metadata block: type and the range of its payload in the file buffer.
struct Block {
    kind: u8,
    start: usize,
    end: usize,
}

/// Walks the metadata blocks. Returns them plus the offset where audio starts.
fn read_blocks(buf: &[u8]) -> MediaResult<(Vec<Block>, usize)> {
    if buf.len() < 4 || &buf[..4] != b"fLaC" {
        return Err(MediaError::malformed("flac", "missing fLaC stream marker"));
    }

    let mut blocks = Vec::new();
    let mut cursor = 4usize;
    loop {
        let header = *buf
            .get(cursor)
            .ok_or_else(|| MediaError::truncated("flac", cursor + 4, buf.len()))?;
        if cursor + 4 > buf.len() {
            return Err(MediaError::truncated("flac", cursor + 4, buf.len()));
        }
        let last = header & 0x80 != 0;
        let kind = header & 0x7f;
        let size = read_u24(buf, cursor + 1) as usize;
        let start = cursor + 4;
        let end = start
            .checked_add(size)
            .ok_or_else(|| MediaError::malformed("flac", "metadata block length overflows"))?;
        if end > buf.len() {
            return Err(MediaError::truncated("flac", end, buf.len()));
        }
        blocks.push(Block { kind, start, end });
        cursor = end;
        if last {
            break;
        }
    }

    Ok((blocks, cursor))
}

/// Parses tags from a FLAC stream.
pub fn parse_flac(buf: &[u8]) -> MediaResult<MediaTags> {
    let (blocks, _) = read_blocks(buf)?;
    let mut tags = empty_tags(MediaFormat::Flac);

    for block in blocks {
        match block.kind {
            4 => {
                let comment = parse_comment_block(&buf[block.start..block.end])?;
                tags.fill_missing_from(&tags_from_entries(
                    &comment.entries,
                    MediaFormat::Flac,
                ));
            }
            6 if tags.artwork.is_none() => {
                if let Some(artwork) = decode_flac_picture(&buf[block.start..block.end])? {
                    tags.artwork = Some(artwork);
                }
            }
            _ => {}
        }
    }

    Ok(tags)
}

/// Rewrites the FLAC metadata blocks with `tags` applied.
pub fn rewrite_flac(original: &[u8], tags: &MediaTags) -> MediaResult<Vec<u8>> {
    let (blocks, audio_start) = read_blocks(original)?;
    if blocks.is_empty() {
        return Err(MediaError::malformed("flac", "no metadata blocks"));
    }
    let audio = &original[audio_start..];

    // Keep the stream's own vendor string when it has one.
    let vendor = blocks
        .iter()
        .find(|block| block.kind == 4)
        .and_then(|block| parse_comment_block(&original[block.start..block.end]).ok())
        .map(|comment| comment.vendor)
        .filter(|vendor| !vendor.is_empty())
        .unwrap_or_else(|| DEFAULT_VENDOR.to_owned());

    let comment = encode_comment_block(&vendor, &entries_for_tags(tags, false));
    let picture = tags.artwork.as_ref().map(encode_flac_picture);

    // Drop the old comment and picture; keep everything else byte-for-byte.
    let mut kept: Vec<(u8, &[u8])> = blocks
        .iter()
        .filter(|block| block.kind != 4 && block.kind != 6)
        .map(|block| (block.kind, &original[block.start..block.end]))
        .collect();

    // STREAMINFO must stay first.
    let insert_at = if kept.first().map(|(kind, _)| *kind) == Some(0) {
        1
    } else {
        0
    };
    kept.insert(insert_at, (4, &comment));
    if let Some(picture) = &picture {
        kept.insert(insert_at + 1, (6, picture));
    }

    let mut out = Vec::with_capacity(original.len() + comment.len());
    out.extend_from_slice(b"fLaC");
    let total = kept.len();
    for (index, (kind, payload)) in kept.iter().enumerate() {
        if payload.len() > MAX_BLOCK_BYTES {
            return Err(MediaError::SizeOverflow("flac metadata block"));
        }
        let last = index + 1 == total;
        out.push(kind | if last { 0x80 } else { 0 });
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        out.extend_from_slice(payload);
    }
    out.extend_from_slice(audio);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Artwork, ArtworkMime, empty_tags};

    fn block(kind: u8, payload: &[u8], last: bool) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(kind | if last { 0x80 } else { 0 });
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        out.extend_from_slice(payload);
        out
    }

    fn fixture() -> Vec<u8> {
        let mut out = b"fLaC".to_vec();
        out.extend_from_slice(&block(0, &[0u8; 34], false)); // streaminfo
        out.extend_from_slice(&block(
            4,
            &encode_comment_block(
                "test vendor",
                &[("TITLE".to_owned(), "Old".to_owned())],
            ),
            false,
        ));
        out.extend_from_slice(&block(1, &[0u8; 8], true)); // padding
        out.extend_from_slice(&[0xff, 0xf8, 0x69, 0x00]); // fake audio frames
        out
    }

    #[test]
    fn parses_comment_and_keeps_format() {
        let tags = parse_flac(&fixture()).unwrap();
        assert_eq!(tags.format, MediaFormat::Flac);
        assert_eq!(tags.title.as_deref(), Some("Old"));
    }

    #[test]
    fn rewrites_and_round_trips_with_artwork() {
        let original = fixture();
        let mut tags = empty_tags(MediaFormat::Flac);
        tags.title = Some("新タイトル".into());
        tags.artist = Some("Moth".into());
        tags.track = Some(2);
        tags.artwork = Some(Artwork {
            data: vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 4, 5, 6],
            mime: ArtworkMime::Png,
        });

        let rewritten = rewrite_flac(&original, &tags).unwrap();
        let parsed = parse_flac(&rewritten).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("新タイトル"));
        assert_eq!(parsed.artist.as_deref(), Some("Moth"));
        assert_eq!(parsed.track, Some(2));
        assert_eq!(
            parsed.artwork.unwrap().data,
            tags.artwork.as_ref().unwrap().data
        );

        // Audio bytes survive untouched at the end.
        assert!(rewritten.ends_with(&[0xff, 0xf8, 0x69, 0x00]));

        // Rewriting again does not accumulate blocks.
        let again = rewrite_flac(&rewritten, &tags).unwrap();
        let (blocks, _) = read_blocks(&again).unwrap();
        assert_eq!(blocks.iter().filter(|b| b.kind == 4).count(), 1);
        assert_eq!(blocks.iter().filter(|b| b.kind == 6).count(), 1);
    }

    #[test]
    fn malformed_input_is_an_error() {
        assert!(parse_flac(b"not flac").is_err());
        assert!(parse_flac(b"fLaC").is_err());
        let mut truncated = b"fLaC".to_vec();
        truncated.extend_from_slice(&[0x04, 0x00, 0x00, 0x10]); // claims 16 bytes
        assert!(matches!(
            parse_flac(&truncated),
            Err(MediaError::Truncated { .. })
        ));
    }
}
