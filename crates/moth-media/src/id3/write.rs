//! ID3v2.3 tag writer.
//!
//! Emits a complete, self-contained v2.3 tag that can be prepended to an MP3.
//! v2.3 is chosen over v2.4 because it is the version every player in
//! existence understands, and v2.4's relative timestamps buy us nothing.
//!
//! Frame sizes in v2.3 are **plain** big-endian 32-bit integers; only the tag
//! header size is syncsafe. The TypeScript implementation wrote syncsafe frame
//! sizes here, which its own reader accepted but other players misread for any
//! frame over 127 bytes (artwork, most notably). This writer follows the spec.
//!
//! Unknown v2.3 frames can be preserved when an existing tag is rewritten, as
//! long as the old tag has no unsynchronisation or extended header (those make
//! the raw frame bytes non-transferable). v2.2 and v2.4 frames are not
//! preserved: their frame headers are a different shape.

use crate::error::MediaResult;
use crate::id3::frame::{encode_syncsafe, encode_text, read_syncsafe};
use crate::id3::read::read_header;
use crate::types::{Artwork, MediaTags};

/// Frame ids this writer owns; an old copy of any of them is dropped so the
/// new tag cannot contain a stale duplicate.
fn owned_frame_id(id: &str) -> bool {
    matches!(
        id,
        "TIT2" | "TPE1" | "TPE2" | "TALB" | "TRCK" | "TPOS" | "TYER" | "TCON" | "APIC"
    )
}

/// Builds a text frame: `[id][size][flags][encoding][text]`.
fn text_frame(id: &str, value: &str) -> Vec<u8> {
    let encoded = encode_text(value);
    let mut payload = Vec::with_capacity(1 + encoded.data.len());
    payload.push(encoded.encoding);
    payload.extend_from_slice(&encoded.data);
    frame_bytes(id, 0, &payload)
}

/// Wraps a payload in a v2.3 frame header.
fn frame_bytes(id: &str, flags: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + payload.len());
    out.extend_from_slice(id.as_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Builds an APIC frame holding the cover image.
fn apic_frame(artwork: &Artwork) -> Vec<u8> {
    let mime = artwork.mime.as_str();
    let mut payload = Vec::with_capacity(1 + mime.len() + 1 + 1 + 1 + artwork.data.len());
    payload.push(0); // Latin-1 for the (empty) description
    payload.extend_from_slice(mime.as_bytes());
    payload.push(0); // MIME terminator
    payload.push(0x03); // picture type: front cover
    payload.push(0); // empty description terminator
    payload.extend_from_slice(&artwork.data);
    frame_bytes("APIC", 0, &payload)
}

/// Builds a TRCK/TPOS frame from a numeric index.
fn index_frame(id: &str, index: u32) -> Vec<u8> {
    text_frame(id, &index.clamp(1, 9999).to_string())
}

/// Builds the frames for the non-null fields of `tags`.
fn build_frames(tags: &MediaTags) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    if let Some(value) = &tags.title {
        frames.push(text_frame("TIT2", value));
    }
    if let Some(value) = &tags.artist {
        frames.push(text_frame("TPE1", value));
    }
    if let Some(value) = &tags.album_artist {
        frames.push(text_frame("TPE2", value));
    }
    if let Some(value) = &tags.album {
        frames.push(text_frame("TALB", value));
    }
    if let Some(value) = &tags.genre {
        frames.push(text_frame("TCON", value));
    }
    if let Some(value) = tags.year {
        frames.push(text_frame("TYER", &value.to_string()));
    }
    if let Some(value) = tags.track {
        frames.push(index_frame("TRCK", value));
    }
    if let Some(value) = tags.disc {
        frames.push(index_frame("TPOS", value));
    }
    if let Some(artwork) = &tags.artwork {
        frames.push(apic_frame(artwork));
    }
    frames
}

/// Wraps frames in a v2.3 header (syncsafe body size, no padding).
fn assemble(frames: &[Vec<u8>]) -> Option<Vec<u8>> {
    if frames.is_empty() {
        return None;
    }
    let body_length: usize = frames.iter().map(Vec::len).sum();
    if body_length > 0x0fff_ffff {
        return None;
    }
    let mut out = Vec::with_capacity(10 + body_length);
    out.extend_from_slice(b"ID3");
    out.push(3); // v2.3
    out.push(0); // revision
    out.push(0); // flags
    out.extend_from_slice(&encode_syncsafe(body_length as u32));
    for frame in frames {
        out.extend_from_slice(frame);
    }
    Some(out)
}

/// Builds a complete ID3v2.3 tag, or `None` when there is nothing to write.
pub fn build_id3v2_tag(tags: &MediaTags) -> Option<Vec<u8>> {
    assemble(&build_frames(tags))
}

/// Builds a v2.3 tag, keeping unknown frames from an existing v2.3 tag.
///
/// Preservation is skipped (with the old tag still stripped) when the existing
/// tag uses unsynchronisation or an extended header, because raw frame bytes
/// are not valid outside that framing.
pub fn build_id3v2_tag_preserving(
    existing: &[u8],
    tags: &MediaTags,
    preserve_unknown: bool,
) -> MediaResult<Option<Vec<u8>>> {
    let mut frames = Vec::new();

    if preserve_unknown {
        if let Some(header) = read_header(existing)? {
            let clean = header.version == 3 && header.flags & 0xc0 == 0;
            if clean {
                let body = &existing[header.body_start..header.body_end];
                for frame in crate::id3::frame::parse_frames(body, 0, body.len(), 3)? {
                    if !owned_frame_id(&frame.id) {
                        // Re-encode the header so the size is a plain v2.3
                        // integer even if the source tag used a syncsafe one.
                        frames.push(frame_bytes(
                            &frame.id,
                            frame.flags,
                            &body[frame.offset..frame.end()],
                        ));
                    }
                }
            }
        }
    }

    frames.extend(build_frames(tags));
    Ok(assemble(&frames))
}

/// Strips an existing ID3v2 tag from the front of `buf`.
///
/// Without this, writing a tag to an already-tagged file stacks two tags and
/// most players read only the first - the new metadata would be silently
/// ignored while the old artwork stayed.
pub fn strip_id3v2(buf: &[u8]) -> &[u8] {
    if buf.len() < 10 || &buf[..3] != b"ID3" {
        return buf;
    }
    let size = read_syncsafe(buf, 6) as usize;
    let footer = if buf[5] & 0x10 != 0 { 10 } else { 0 };
    let total = 10usize.saturating_add(size).saturating_add(footer);
    if total > buf.len() {
        return buf;
    }
    &buf[total..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id3::read::parse_id3v2;
    use crate::types::{ArtworkMime, MediaFormat, empty_tags};

    #[test]
    fn nothing_to_write_returns_none() {
        assert!(build_id3v2_tag(&empty_tags(MediaFormat::Mp3)).is_none());
    }

    #[test]
    fn tag_starts_with_a_v23_header() {
        let mut tags = empty_tags(MediaFormat::Mp3);
        tags.title = Some("x".into());
        let tag = build_id3v2_tag(&tags).unwrap();
        assert_eq!(&tag[..3], b"ID3");
        assert_eq!(tag[3], 3);
        assert_eq!(read_syncsafe(&tag, 6) as usize, tag.len() - 10);
    }

    #[test]
    fn strips_only_a_real_tag() {
        let bare = [0xff, 0xfb, 0x90, 0x00, 0x00];
        assert_eq!(strip_id3v2(&bare), &bare);

        let mut tags = empty_tags(MediaFormat::Mp3);
        tags.title = Some("Old".into());
        let mut file = build_id3v2_tag(&tags).unwrap();
        file.extend_from_slice(&[0xff, 0xfb]);
        let stripped = strip_id3v2(&file);
        assert_eq!(stripped, &[0xff, 0xfb]);

        // A tag that claims more bytes than the file has is left alone.
        let broken = b"ID3\x03\x00\x00\x7f\x7f\x7f\x7f";
        assert_eq!(strip_id3v2(broken), broken);
    }

    #[test]
    fn preserves_unknown_frames() {
        // Build a tag with a TXXX frame the writer does not own.
        let mut txxx_payload = vec![0u8]; // Latin-1
        txxx_payload.extend_from_slice(b"custom\0value");
        let txxx = frame_bytes("TXXX", 0, &txxx_payload);
        let tag = assemble(std::slice::from_ref(&txxx)).unwrap();

        let mut tags = empty_tags(MediaFormat::Mp3);
        tags.title = Some("New".into());
        let rewritten = build_id3v2_tag_preserving(&tag, &tags, true)
            .unwrap()
            .unwrap();
        let parsed_frames = crate::id3::frame::parse_frames(&rewritten[10..], 0, rewritten.len() - 10, 3)
            .unwrap();
        let ids: Vec<&str> = parsed_frames.iter().map(|f| f.id.as_str()).collect();
        assert!(ids.contains(&"TXXX"));
        assert!(ids.contains(&"TIT2"));

        // Without preservation, only the owned frames remain.
        let plain = build_id3v2_tag_preserving(&tag, &tags, false)
            .unwrap()
            .unwrap();
        let parsed_frames = crate::id3::frame::parse_frames(&plain[10..], 0, plain.len() - 10, 3)
            .unwrap();
        assert_eq!(parsed_frames.len(), 1);
        assert_eq!(parsed_frames[0].id, "TIT2");
    }

    #[test]
    fn artwork_round_trips_through_the_reader() {
        let png = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
        let mut tags = empty_tags(MediaFormat::Mp3);
        tags.artwork = Some(Artwork {
            data: png.clone(),
            mime: ArtworkMime::Png,
        });
        let tag = build_id3v2_tag(&tags).unwrap();
        let parsed = parse_id3v2(&tag).unwrap();
        let artwork = parsed.artwork.unwrap();
        assert_eq!(artwork.data, png);
        assert_eq!(artwork.mime, ArtworkMime::Png);
    }
}
