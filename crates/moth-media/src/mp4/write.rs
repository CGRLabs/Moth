//! MP4/MOV tag writer.
//!
//! Updates the `moov/udta/meta/ilst` tree in place: an existing `ilst` is
//! replaced, a missing `ilst` is inserted into an existing `meta`, a missing
//! `meta` is inserted into an existing `udta`, and a missing `udta` is appended
//! to `moov`. Sizes of every enclosing box are extended to match, and absolute
//! chunk offsets (`stco`/`co64`) are shifted when the edit moves `mdat`.
//!
//! Only non-null fields are written: a null means "the user did not tell us",
//! not "delete what is there".
//!
//! The box layout written is the conventional one:
//!
//! ```text
//! moov
//! └─ udta
//!    └─ meta            (full box: version/flags + hdlr)
//!       └─ ilst
//!          ├─ ©nam > data
//!          ├─ ©ART > data
//!          └─ covr > data
//! ```
//!
//! This module only builds bytes; the non-destructive copy-verify-replace
//! cycle lives in `write.rs`, so the arithmetic here is testable without a
//! file.

use crate::error::{MediaError, MediaResult};
use crate::mp4::boxes::{Mp4Box, child_boxes, find_box, read_box};
use crate::types::{Artwork, ArtworkMime, MediaTags};

/// Wraps a payload in a box with the given type.
fn wrap(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

/// Builds a `data` box holding UTF-8 text.
fn data_box_text(value: &str) -> Vec<u8> {
    let payload = value.as_bytes();
    let mut inner = Vec::with_capacity(8 + payload.len());
    inner.extend_from_slice(&1u32.to_be_bytes()); // type 1 = text
    inner.extend_from_slice(&0u32.to_be_bytes()); // locale
    inner.extend_from_slice(payload);
    wrap(b"data", &inner)
}

/// Builds a `data` box holding raw image bytes.
fn data_box_image(artwork: &Artwork) -> Vec<u8> {
    let kind: u32 = match artwork.mime {
        ArtworkMime::Png => 14,
        ArtworkMime::Jpeg => 13,
        // GIF/WebP have no dedicated MP4 type; store as JPEG-marked binary.
        // Readers sniff the bytes, so the marker is only a hint.
        ArtworkMime::Gif | ArtworkMime::Webp => 13,
    };
    let mut inner = Vec::with_capacity(8 + artwork.data.len());
    inner.extend_from_slice(&kind.to_be_bytes());
    inner.extend_from_slice(&0u32.to_be_bytes());
    inner.extend_from_slice(&artwork.data);
    wrap(b"data", &inner)
}

/// Builds the `hdlr` box `meta` requires.
fn build_hdlr() -> Vec<u8> {
    let mut payload = vec![0u8; 24];
    payload[4..8].copy_from_slice(b"mdir");
    payload[8..12].copy_from_slice(b"appl");
    wrap(b"hdlr", &payload)
}

/// Builds a `meta` box containing `hdlr` and `ilst`.
fn build_meta(ilst: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + 32 + ilst.len());
    payload.extend_from_slice(&[0u8; 4]); // version/flags
    payload.extend_from_slice(&build_hdlr());
    payload.extend_from_slice(ilst);
    wrap(b"meta", &payload)
}

/// Builds a `trkn`/`disk` `data` box: type 0, locale, index, total.
fn data_box_index(index: u32) -> Vec<u8> {
    let mut inner = Vec::with_capacity(12);
    inner.extend_from_slice(&0u32.to_be_bytes()); // type 0 = binary
    inner.extend_from_slice(&0u32.to_be_bytes()); // locale
    inner.extend_from_slice(&(index.min(u32::from(u16::MAX)) as u16).to_be_bytes());
    inner.extend_from_slice(&0u16.to_be_bytes()); // total
    wrap(b"data", &inner)
}

/// Builds an `ilst` box from the non-null fields of `tags`.
pub fn build_ilst(tags: &MediaTags) -> Option<Vec<u8>> {
    let mut atoms: Vec<Vec<u8>> = Vec::new();

    let text_atoms: [(Option<&String>, &[u8; 4]); 5] = [
        (tags.title.as_ref(), b"\xa9nam"),
        (tags.artist.as_ref(), b"\xa9ART"),
        (tags.album_artist.as_ref(), b"aART"),
        (tags.album.as_ref(), b"\xa9alb"),
        (tags.genre.as_ref(), b"\xa9gen"),
    ];
    for (value, kind) in text_atoms {
        if let Some(value) = value {
            if !value.is_empty() {
                atoms.push(wrap(kind, &data_box_text(value)));
            }
        }
    }

    if let Some(track) = tags.track {
        atoms.push(wrap(b"trkn", &data_box_index(track)));
    }
    if let Some(disc) = tags.disc {
        atoms.push(wrap(b"disk", &data_box_index(disc)));
    }
    if let Some(year) = tags.year {
        atoms.push(wrap(b"\xa9day", &data_box_text(&year.to_string())));
    }
    if let Some(artwork) = &tags.artwork {
        atoms.push(wrap(b"covr", &data_box_image(artwork)));
    }

    if atoms.is_empty() {
        return None;
    }
    let payload: Vec<u8> = atoms.concat();
    Some(wrap(b"ilst", &payload))
}

/// Replaces `start..end` in `buf` with `replacement`.
fn replace_range(buf: &[u8], start: usize, end: usize, replacement: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(buf.len() - (end - start) + replacement.len());
    out.extend_from_slice(&buf[..start]);
    out.extend_from_slice(replacement);
    out.extend_from_slice(&buf[end..]);
    out
}

/// Adds `delta` to a box's declared size field.
///
/// A size of zero means "extends to the parent's end" and needs no update: the
/// box grows automatically when bytes are inserted inside it.
fn adjust_box_size(buf: &mut [u8], header_offset: usize, header_size: usize, delta: isize) -> MediaResult<()> {
    if delta == 0 {
        return Ok(());
    }
    let declared = read_u32_be(buf, header_offset)?;
    if declared == 0 {
        return Ok(());
    }
    if declared == 1 {
        // 64-bit extended size.
        let low = read_u32_be(buf, header_offset + 8)?;
        let high = read_u32_be(buf, header_offset + 12)?;
        let current = (u64::from(high) << 32) | u64::from(low);
        let updated = current
            .checked_add_signed(delta as i64)
            .filter(|&value| value >= header_size as u64)
            .ok_or(MediaError::SizeOverflow("mp4 box"))?;
        buf[header_offset + 8..header_offset + 16].copy_from_slice(&updated.to_be_bytes());
        return Ok(());
    }

    let updated = i64::from(declared) + delta as i64;
    if updated < header_size as i64 || updated > i64::from(u32::MAX) {
        return Err(MediaError::SizeOverflow("mp4 box"));
    }
    buf[header_offset..header_offset + 4].copy_from_slice(&(updated as u32).to_be_bytes());
    Ok(())
}

fn read_u32_be(buf: &[u8], offset: usize) -> MediaResult<u32> {
    let bytes = buf
        .get(offset..offset + 4)
        .ok_or_else(|| MediaError::malformed("mp4", "box header runs past the buffer"))?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// True when an `mdat` box starts at or after `moov_end`.
fn has_mdat_after_moov(buf: &[u8], moov_end: usize) -> bool {
    let mut offset = 0usize;
    while offset + 8 <= buf.len() {
        let Some(child) = read_box(buf, offset, buf.len()) else {
            return false;
        };
        if child.kind == *b"mdat" && child.header_offset >= moov_end {
            return true;
        }
        offset = child.end();
    }
    false
}

/// Shifts absolute chunk offsets that point past the old end of `moov`.
fn adjust_chunk_offsets(
    buf: &mut [u8],
    parent: &Mp4Box,
    old_moov_end: usize,
    delta: isize,
) -> MediaResult<()> {
    for child in child_boxes(buf, parent)? {
        match &child.kind {
            b"stco" | b"co64" => {
                let width = if child.kind == *b"stco" { 4 } else { 8 };
                if child.size < 8 {
                    return Err(MediaError::malformed("mp4", "chunk offset box is too small"));
                }
                let count = read_u32_be(buf, child.offset + 4)? as usize;
                let entries_start = child.offset + 8;
                let needed = count
                    .checked_mul(width)
                    .and_then(|bytes| bytes.checked_add(8))
                    .ok_or_else(|| MediaError::malformed("mp4", "chunk offset count overflows"))?;
                if needed > child.size {
                    return Err(MediaError::malformed(
                        "mp4",
                        "chunk offset table runs past its box",
                    ));
                }
                for index in 0..count {
                    let at = entries_start + index * width;
                    if width == 4 {
                        let value = u32::from_be_bytes([
                            buf[at],
                            buf[at + 1],
                            buf[at + 2],
                            buf[at + 3],
                        ]);
                        if usize::try_from(value).unwrap_or(usize::MAX) < old_moov_end {
                            continue;
                        }
                        let shifted = i64::from(value) + delta as i64;
                        if !(0..=i64::from(u32::MAX)).contains(&shifted) {
                            return Err(MediaError::SizeOverflow("stco entry"));
                        }
                        buf[at..at + 4].copy_from_slice(&(shifted as u32).to_be_bytes());
                    } else {
                        let mut raw = [0u8; 8];
                        raw.copy_from_slice(&buf[at..at + 8]);
                        let value = u64::from_be_bytes(raw);
                        if usize::try_from(value).unwrap_or(usize::MAX) < old_moov_end {
                            continue;
                        }
                        let shifted = value
                            .checked_add_signed(delta as i64)
                            .ok_or(MediaError::SizeOverflow("co64 entry"))?;
                        buf[at..at + 8].copy_from_slice(&shifted.to_be_bytes());
                    }
                }
            }
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"mvex" => {
                adjust_chunk_offsets(buf, &child, old_moov_end, delta)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Produces a new file buffer with the tags applied.
pub fn build_tagged_mp4(original: &[u8], tags: &MediaTags) -> MediaResult<Vec<u8>> {
    let ilst = build_ilst(tags).ok_or(MediaError::NothingToWrite)?;
    let moov = find_box(original, &[*b"moov"])?.ok_or(MediaError::NoMoovBox)?;
    let old_moov_end = moov.end();

    let udta = find_box(original, &[*b"moov", *b"udta"])?;
    let mut output = original.to_vec();

    match udta {
        Some(udta) => {
            let udta_children = child_boxes(original, &udta)?;
            match udta_children.iter().find(|child| child.kind == *b"meta") {
                Some(meta) => {
                    if meta.size < 4 {
                        return Err(MediaError::malformed("mp4", "meta box is shorter than its header"));
                    }
                    let meta_payload = Mp4Box {
                        offset: meta.offset + 4,
                        size: meta.size.saturating_sub(4),
                        ..*meta
                    };
                    let meta_children = child_boxes(original, &meta_payload)?;
                    match meta_children.iter().find(|child| child.kind == *b"ilst") {
                        Some(existing) => {
                            let delta = ilst.len() as isize - existing.total_size() as isize;
                            output = replace_range(
                                &output,
                                existing.header_offset,
                                existing.end(),
                                &ilst,
                            );
                            for ancestor in [&meta_payload, &udta, &moov] {
                                adjust_box_size(
                                    &mut output,
                                    ancestor.header_offset,
                                    ancestor.header_size,
                                    delta,
                                )?;
                            }
                        }
                        None => {
                            let mut inserted = Vec::new();
                            if !meta_children.iter().any(|child| child.kind == *b"hdlr") {
                                inserted.extend_from_slice(&build_hdlr());
                            }
                            inserted.extend_from_slice(&ilst);
                            let at = meta_payload.offset + meta_payload.size;
                            let delta = inserted.len() as isize;
                            output = replace_range(&output, at, at, &inserted);
                            for ancestor in [&meta_payload, &udta, &moov] {
                                adjust_box_size(
                                    &mut output,
                                    ancestor.header_offset,
                                    ancestor.header_size,
                                    delta,
                                )?;
                            }
                        }
                    }
                }
                None => {
                    let meta = build_meta(&ilst);
                    let at = udta.offset + udta.size;
                    let delta = meta.len() as isize;
                    output = replace_range(&output, at, at, &meta);
                    for ancestor in [&udta, &moov] {
                        adjust_box_size(
                            &mut output,
                            ancestor.header_offset,
                            ancestor.header_size,
                            delta,
                        )?;
                    }
                }
            }
        }
        None => {
            let udta = wrap(b"udta", &build_meta(&ilst));
            let at = moov.offset + moov.size;
            let delta = udta.len() as isize;
            output = replace_range(&output, at, at, &udta);
            adjust_box_size(&mut output, moov.header_offset, moov.header_size, delta)?;
        }
    }

    let delta = output.len() as isize - original.len() as isize;
    if delta != 0 && has_mdat_after_moov(original, old_moov_end) {
        let updated_moov = find_box(&output, &[*b"moov"])?
            .ok_or_else(|| MediaError::malformed("mp4", "moov disappeared during rewrite"))?;
        adjust_chunk_offsets(&mut output, &updated_moov, old_moov_end, delta)?;
    }

    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::read::parse_mp4;
    use crate::types::{MediaFormat, empty_tags};

    fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        wrap(kind, payload)
    }

    fn minimal_mp4(moov_payload: &[u8]) -> Vec<u8> {
        let mut out = boxed(b"ftyp", b"isom\x00\x00\x00\x00");
        out.extend_from_slice(&boxed(b"moov", moov_payload));
        out
    }

    #[test]
    fn nothing_to_write() {
        assert!(build_ilst(&empty_tags(MediaFormat::Mp4)).is_none());
    }

    #[test]
    fn inserts_udta_when_missing() {
        let original = minimal_mp4(&boxed(b"mvhd", &[0u8; 4]));
        let mut tags = empty_tags(MediaFormat::Mp4);
        tags.title = Some("Inserted".into());
        let tagged = build_tagged_mp4(&original, &tags).unwrap();
        assert_eq!(parse_mp4(&tagged).unwrap().title.as_deref(), Some("Inserted"));
        // The ftyp box at the front is untouched.
        assert_eq!(&tagged[4..8], b"ftyp");
    }

    #[test]
    fn replaces_ilst_in_place_and_keeps_one_udta() {
        let mut first = empty_tags(MediaFormat::Mp4);
        first.title = Some("Old".into());
        first.artist = Some("Artist".into());
        let ilst = build_ilst(&first).unwrap();
        let original = minimal_mp4(&boxed(b"udta", &build_meta(&ilst)));

        let mut second = empty_tags(MediaFormat::Mp4);
        second.title = Some("New".into());
        let tagged = build_tagged_mp4(&original, &second).unwrap();
        let parsed = parse_mp4(&tagged).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("New"));
        assert_eq!(parsed.artist, None, "old ilst is replaced, not merged");

        let moov = find_box(&tagged, &[*b"moov"]).unwrap().unwrap();
        let udtas = child_boxes(&tagged, &moov)
            .unwrap()
            .into_iter()
            .filter(|child| child.kind == *b"udta")
            .count();
        assert_eq!(udtas, 1);
    }

    #[test]
    fn inserts_ilst_into_existing_meta() {
        let hdlr = build_hdlr();
        let mut meta_payload = vec![0u8; 4];
        meta_payload.extend_from_slice(&hdlr);
        let original = minimal_mp4(&boxed(b"udta", &boxed(b"meta", &meta_payload)));

        let mut tags = empty_tags(MediaFormat::Mp4);
        tags.album = Some("Album".into());
        let tagged = build_tagged_mp4(&original, &tags).unwrap();
        assert_eq!(parse_mp4(&tagged).unwrap().album.as_deref(), Some("Album"));
    }

    #[test]
    fn preserves_the_audio_payload() {
        let audio = [0xff, 0xfb, 0x90, 0x00, 0xaa, 0xbb, 0xcc, 0xdd];
        let mut original = boxed(b"moov", &boxed(b"mvhd", &[0u8; 4]));
        original.extend_from_slice(&audio);

        let mut tags = empty_tags(MediaFormat::Mp4);
        tags.title = Some("Kept".into());
        let tagged = build_tagged_mp4(&original, &tags).unwrap();
        assert_eq!(&tagged[tagged.len() - audio.len()..], &audio);
    }

    #[test]
    fn shifts_chunk_offsets_when_moov_grows_before_mdat() {
        fn stco_moov(entry: u32) -> Vec<u8> {
            let mut stco_payload = Vec::new();
            stco_payload.extend_from_slice(&0u32.to_be_bytes()); // version/flags
            stco_payload.extend_from_slice(&1u32.to_be_bytes()); // one entry
            stco_payload.extend_from_slice(&entry.to_be_bytes());
            let stbl = boxed(b"stbl", &boxed(b"stco", &stco_payload));
            let minf = boxed(b"minf", &stbl);
            let mdia = boxed(b"mdia", &minf);
            let trak = boxed(b"trak", &mdia);
            let mut payload = boxed(b"mvhd", &[0u8; 4]);
            payload.extend_from_slice(&trak);
            boxed(b"moov", &payload)
        }

        fn read_stco(buf: &[u8]) -> u32 {
            let path = [*b"moov", *b"trak", *b"mdia", *b"minf", *b"stbl", *b"stco"];
            let stco = find_box(buf, &path).unwrap().unwrap();
            u32::from_be_bytes([
                buf[stco.offset + 8],
                buf[stco.offset + 9],
                buf[stco.offset + 10],
                buf[stco.offset + 11],
            ])
        }

        // Build once with a placeholder to learn the layout, then again with
        // the real offset of the mdat payload.
        let ftyp = boxed(b"ftyp", b"isom");
        let placeholder = stco_moov(0);
        let mdat_start = ftyp.len() + placeholder.len();
        let moov = stco_moov((mdat_start + 8) as u32);
        assert_eq!(moov.len(), placeholder.len());

        let mut original = ftyp;
        original.extend_from_slice(&moov);
        original.extend_from_slice(&boxed(b"mdat", &[0u8; 16]));

        let before = read_stco(&original);
        let mut tags = empty_tags(MediaFormat::Mp4);
        tags.title = Some("Grow".into());
        let tagged = build_tagged_mp4(&original, &tags).unwrap();
        let delta = (tagged.len() - original.len()) as u32;
        assert!(delta > 0);
        assert_eq!(read_stco(&tagged), before + delta);
    }
}
