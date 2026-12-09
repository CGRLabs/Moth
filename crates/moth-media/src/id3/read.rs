//! ID3v2 (and v1) tag reader.
//!
//! Covers v2.2, v2.3 and v2.4 because all three are still in circulation and
//! the frame ids differ between them - a v2.2 tag uses `TT2` where v2.3 uses
//! `TIT2`, and reading the wrong one yields an empty title on a perfectly good
//! file.
//!
//! ID3v1 is read as a fallback: a fixed 128-byte block at the end of the file
//! with no artwork support, but a great many older MP3s carry only that.
//!
//! Nothing here panics. A tag that is truncated, corrupt or simply absent
//! yields either an empty result (absent) or a [`MediaError`] (corrupt), which
//! the file-level reader downgrades to "no metadata".

use crate::error::{MediaError, MediaResult};
use crate::id3::frame::{
    Frame, LATIN1, UTF16_BE, UTF16_BOM, decode_text, parse_frames, read_syncsafe, read_uint32,
};
use crate::text::{decode_latin1, trim_null};
use crate::types::{Artwork, ArtworkMime, MediaFormat, MediaTags, empty_tags};

/// The parsed ID3v2 header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Id3Header {
    pub version: u8,
    pub revision: u8,
    pub flags: u8,
    /// Offset of the first frame.
    pub body_start: usize,
    /// Offset one past the tag body.
    pub body_end: usize,
}

/// Reads the ID3v2 header.
///
/// `Ok(None)` means the buffer simply is not an ID3 tag. An [`Err`] means it
/// claims to be one but is truncated, of an unsupported version, or has an
/// extended header that does not fit.
pub fn read_header(buf: &[u8]) -> MediaResult<Option<Id3Header>> {
    if buf.len() < 3 || &buf[..3] != b"ID3" {
        return Ok(None);
    }
    if buf.len() < 10 {
        return Err(MediaError::truncated("id3", 10, buf.len()));
    }

    let version = buf[3];
    if !(2..=4).contains(&version) {
        return Err(MediaError::unsupported(
            "id3 version",
            format!("ID3v2.{version}"),
        ));
    }
    let revision = buf[4];
    let flags = buf[5];
    let body_length = read_syncsafe(buf, 6) as usize;
    let body_end = 10usize
        .checked_add(body_length)
        .ok_or_else(|| MediaError::malformed("id3", "tag size overflows"))?;
    if body_end > buf.len() {
        return Err(MediaError::truncated("id3", body_end, buf.len()));
    }

    let mut body_start = 10;
    if flags & 0x40 != 0 {
        // An extended header sits at the start of the tag body.
        if body_start + 4 > body_end {
            return Err(MediaError::truncated("id3", body_start + 4, buf.len()));
        }
        let extended = if version == 4 {
            // v2.4: syncsafe, and the size includes the four size bytes.
            read_syncsafe(buf, body_start) as usize
        } else if version == 3 {
            // v2.3: plain integer, and the size excludes the four size bytes.
            4 + read_uint32(buf, body_start) as usize
        } else {
            return Err(MediaError::unsupported(
                "id3 extended header",
                "ID3v2.2 extended headers are not supported",
            ));
        };
        body_start = body_start
            .checked_add(extended)
            .ok_or_else(|| MediaError::malformed("id3", "extended header size overflows"))?;
        if body_start > body_end {
            return Err(MediaError::malformed(
                "id3",
                "extended header runs past the tag body",
            ));
        }
    }

    Ok(Some(Id3Header {
        version,
        revision,
        flags,
        body_start,
        body_end,
    }))
}

/// Reverses ID3 unsynchronisation: every `0xFF 0x00` pair becomes `0xFF`.
fn deunsynchronise(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        out.push(byte);
        if byte == 0xff && bytes.get(index + 1) == Some(&0) {
            index += 2;
        } else {
            index += 1;
        }
    }
    out
}

/// A function that assigns one decoded text field.
type TextFrameSetter = fn(&mut MediaTags, String);

const TEXT_FRAMES: &[(&str, TextFrameSetter)] = &[
    ("TIT2", |tags, value| tags.title = non_empty(value)),
    ("TPE1", |tags, value| tags.artist = non_empty(value)),
    ("TPE2", |tags, value| tags.album_artist = non_empty(value)),
    ("TALB", |tags, value| tags.album = non_empty(value)),
    ("TCON", |tags, value| tags.genre = non_empty(value)),
    // v2.2
    ("TT2", |tags, value| tags.title = non_empty(value)),
    ("TP1", |tags, value| tags.artist = non_empty(value)),
    ("TP2", |tags, value| tags.album_artist = non_empty(value)),
    ("TAL", |tags, value| tags.album = non_empty(value)),
    ("TCO", |tags, value| tags.genre = non_empty(value)),
];

fn non_empty(value: String) -> Option<String> {
    let trimmed = trim_null(&value).trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Parses `"3/12"` or `"3"` into the leading number.
fn parse_index(value: &str) -> Option<u32> {
    let trimmed = trim_null(value).trim();
    let leading = trimmed.split('/').next().unwrap_or_default().trim();
    leading.parse::<u32>().ok().filter(|&number| number > 0)
}

fn parse_year(value: &str) -> Option<u32> {
    let trimmed = trim_null(value).trim();
    if trimmed.len() < 4 {
        return None;
    }
    let year = trimmed.get(..4)?.parse::<u32>().ok()?;
    (1..3000).contains(&year).then_some(year)
}

fn index_of_null(buf: &[u8], from: usize, limit: usize) -> Option<usize> {
    (from..limit.min(buf.len())).find(|&index| buf[index] == 0)
}

/// Skips a NUL-terminated description, honouring UTF-16's two-byte terminator.
fn skip_description(buf: &[u8], mut cursor: usize, limit: usize, encoding: u8) -> Option<usize> {
    let step = if encoding == UTF16_BOM || encoding == UTF16_BE {
        2
    } else {
        1
    };
    while cursor + step <= limit {
        let first = buf.get(cursor).copied().unwrap_or(0);
        let second = if step == 2 {
            buf.get(cursor + 1).copied().unwrap_or(0)
        } else {
            0
        };
        if first == 0 && second == 0 {
            return Some(cursor + step);
        }
        cursor += step;
    }
    None
}

/// Extracts image bytes from an APIC (v2.3/v2.4) frame payload.
fn read_apic(buf: &[u8], offset: usize, size: usize) -> Option<Artwork> {
    if size < 2 {
        return None;
    }
    let end = offset.checked_add(size)?.min(buf.len());
    let encoding = buf.get(offset).copied().unwrap_or(LATIN1);
    let mut cursor = offset + 1;

    let mime_end = index_of_null(buf, cursor, end)?;
    let mime = decode_latin1(&buf[cursor..mime_end]).to_ascii_lowercase();
    cursor = mime_end + 1;

    // Picture type byte, then the description in the frame's encoding.
    if cursor >= end {
        return None;
    }
    cursor += 1;
    cursor = skip_description(buf, cursor, end, encoding)?;
    if cursor >= end {
        return None;
    }

    let data = buf.get(cursor..end)?.to_vec();
    if data.is_empty() {
        return None;
    }
    artwork_from_parts(&data, ArtworkMime::parse(&mime))
}

/// Extracts image bytes from a v2.2 PIC frame (3-character format, not MIME).
fn read_pic(buf: &[u8], offset: usize, size: usize) -> Option<Artwork> {
    if size < 2 {
        return None;
    }
    let end = offset.checked_add(size)?.min(buf.len());
    let encoding = buf.get(offset).copied().unwrap_or(LATIN1);
    let mut cursor = offset + 1;

    let format_end = (cursor + 3).min(end);
    if format_end - cursor < 3 {
        return None;
    }
    let format = decode_latin1(&buf[cursor..format_end]).to_ascii_lowercase();
    cursor = format_end;

    if cursor >= end {
        return None;
    }
    cursor += 1; // picture type
    cursor = skip_description(buf, cursor, end, encoding)?;
    if cursor >= end {
        return None;
    }

    let data = buf.get(cursor..end)?.to_vec();
    if data.is_empty() {
        return None;
    }
    artwork_from_parts(&data, ArtworkMime::parse(&format))
}

/// Prefers the type sniffed from the bytes; a declared type is only a hint.
fn artwork_from_parts(data: &[u8], declared: Option<ArtworkMime>) -> Option<Artwork> {
    let mime = crate::artwork::sniff_image_mime(data).or(declared)?;
    Some(Artwork {
        data: data.to_vec(),
        mime,
    })
}

/// Parses an ID3v2 tag from the leading bytes of an MP3.
///
/// An absent tag is `Ok(empty)`; a tag that is present but corrupt is an
/// [`Err`].
pub fn parse_id3v2(buf: &[u8]) -> MediaResult<MediaTags> {
    let tags = empty_tags(MediaFormat::Mp3);
    let Some(header) = read_header(buf)? else {
        return Ok(tags);
    };

    let body = &buf[header.body_start..header.body_end];
    let deunsynced;
    let body = if header.flags & 0x80 != 0 && header.version != 4 {
        deunsynced = deunsynchronise(body);
        &deunsynced[..]
    } else {
        body
    };

    let frames = parse_frames(body, 0, body.len(), header.version)?;
    Ok(tags_from_frames(&frames, body, header.version))
}

fn tags_from_frames(frames: &[Frame], body: &[u8], version: u8) -> MediaTags {
    let mut tags = empty_tags(MediaFormat::Mp3);

    for frame in frames {
        if !frame.is_decodable(version) {
            continue;
        }
        let id = frame.id.as_str();

        if let Some((_, apply)) = TEXT_FRAMES.iter().find(|(name, _)| *name == id) {
            let value = decode_text(body, frame.offset, frame.size);
            apply(&mut tags, value);
            continue;
        }

        match id {
            "TRCK" | "TRK" => {
                tags.track = parse_index(&decode_text(body, frame.offset, frame.size));
            }
            "TPOS" | "TPA" => {
                tags.disc = parse_index(&decode_text(body, frame.offset, frame.size));
            }
            "TYER" | "TDRC" | "TYE" => {
                tags.year = parse_year(&decode_text(body, frame.offset, frame.size));
            }
            "APIC" => {
                if let Some(artwork) = read_apic(body, frame.offset, frame.size) {
                    tags.artwork = Some(artwork);
                }
            }
            "PIC" => {
                if let Some(artwork) = read_pic(body, frame.offset, frame.size) {
                    tags.artwork = Some(artwork);
                }
            }
            _ => {}
        }
    }

    tags
}

/// Standard ID3v1 genre names (the original 80 plus the Winamp extensions).
const ID3V1_GENRES: &[&str] = &[
    "Blues", "Classic Rock", "Country", "Dance", "Disco", "Funk", "Grunge", "Hip-Hop", "Jazz",
    "Metal", "New Age", "Oldies", "Other", "Pop", "R&B", "Rap", "Reggae", "Rock", "Techno",
    "Industrial", "Alternative", "Ska", "Death Metal", "Pranks", "Soundtrack", "Euro-Techno",
    "Ambient", "Trip-Hop", "Vocal", "Jazz+Funk", "Fusion", "Trance", "Classical", "Instrumental",
    "Acid", "House", "Game", "Sound Clip", "Gospel", "Noise", "AlternRock", "Bass", "Soul", "Punk",
    "Space", "Meditative", "Instrumental Pop", "Instrumental Rock", "Ethnic", "Gothic", "Darkwave",
    "Techno-Industrial", "Electronic", "Pop-Folk", "Eurodance", "Dream", "Southern Rock",
    "Comedy", "Cult", "Gangsta", "Top 40", "Christian Rap", "Pop/Funk", "Jungle",
    "Native American", "Cabaret", "New Wave", "Psychadelic", "Rave", "Showtunes", "Trailer",
    "Lo-Fi", "Tribal", "Acid Punk", "Acid Jazz", "Polka", "Retro", "Musical", "Rock & Roll",
    "Hard Rock", "Folk", "Folk-Rock", "National Folk", "Swing", "Fast Fusion", "Bebop", "Latin",
    "Revival", "Celtic", "Bluegrass", "Avantgarde", "Gothic Rock", "Progressive Rock",
    "Psychedelic Rock", "Symphonic Rock", "Slow Rock", "Big Band", "Chorus", "Easy Listening",
    "Acoustic", "Humour", "Speech", "Chanson", "Opera", "Chamber Music", "Sonata", "Symphony",
    "Booty Bass", "Primus", "Porn Groove", "Satire", "Slow Jam", "Club", "Tango", "Samba",
    "Folklore", "Ballad", "Power Ballad", "Rhythmic Soul", "Freestyle", "Duet", "Punk Rock",
    "Drum Solo", "A Cappella", "Euro-House", "Dance Hall", "Goa", "Drum & Bass", "Club-House",
    "Hardcore", "Terror", "Indie", "BritPop", "Negerpunk", "Polsk Punk", "Beat",
    "Christian Gangsta Rap", "Heavy Metal", "Black Metal", "Crossover",
    "Contemporary Christian", "Christian Rock", "Merengue", "Salsa", "Thrash Metal", "Anime",
    "JPop", "Synthpop",
];

/// Looks up a standard ID3v1 genre name by index.
pub fn genre_name(index: u8) -> Option<&'static str> {
    ID3V1_GENRES.get(index as usize).copied()
}

/// Parses an ID3v1 tag from the trailing 128 bytes of an MP3.
pub fn parse_id3v1(tail: &[u8]) -> MediaTags {
    let mut tags = empty_tags(MediaFormat::Mp3);
    if tail.len() < 128 || &tail[..3] != b"TAG" {
        return tags;
    }

    let field = |from: usize, length: usize| -> String {
        let text = decode_latin1(&tail[from..from + length]);
        trim_null(&text).trim().to_owned()
    };

    let title = field(3, 30);
    let artist = field(33, 30);
    let album = field(63, 30);
    let year = field(93, 4);
    let genre = tail[127];

    tags.title = non_empty(title);
    tags.artist = non_empty(artist);
    tags.album = non_empty(album);
    tags.year = parse_year(&year);
    tags.genre = genre_name(genre).map(str::to_owned);
    tags
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id3::write::build_id3v2_tag;

    fn tag_with(tags: &MediaTags) -> Vec<u8> {
        build_id3v2_tag(tags).expect("tag")
    }

    #[test]
    fn absent_tag_is_empty() {
        let tags = parse_id3v2(b"\xff\xfb\x90\x00").unwrap();
        assert!(!tags.has_any_tag());
        assert!(parse_id3v2(&[]).unwrap().title.is_none());
    }

    #[test]
    fn round_trips_text_and_numbers() {
        let mut source = empty_tags(MediaFormat::Mp3);
        source.title = Some("Night Drive".into());
        source.artist = Some("Kavinsky".into());
        source.album = Some("OutRun".into());
        source.album_artist = Some("Kavinsky".into());
        source.genre = Some("Synthwave".into());
        source.year = Some(2011);
        source.track = Some(3);
        source.disc = Some(1);

        let parsed = parse_id3v2(&tag_with(&source)).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("Night Drive"));
        assert_eq!(parsed.artist.as_deref(), Some("Kavinsky"));
        assert_eq!(parsed.album.as_deref(), Some("OutRun"));
        assert_eq!(parsed.album_artist.as_deref(), Some("Kavinsky"));
        assert_eq!(parsed.genre.as_deref(), Some("Synthwave"));
        assert_eq!(parsed.year, Some(2011));
        assert_eq!(parsed.track, Some(3));
        assert_eq!(parsed.disc, Some(1));
    }

    #[test]
    fn truncated_tag_is_an_error_not_a_panic() {
        // Header claims a 100-byte body but only two bytes follow.
        let mut buf = b"ID3\x03\x00\x00\x00\x00\x00\x64".to_vec();
        buf.extend_from_slice(&[0, 0]);
        assert!(matches!(parse_id3v2(&buf), Err(MediaError::Truncated { .. })));
        assert!(matches!(
            parse_id3v2(b"ID3\x03"),
            Err(MediaError::Truncated { .. })
        ));
    }

    #[test]
    fn unsupported_version_is_an_error() {
        let mut buf = b"ID3\x05\x00\x00\x00\x00\x00\x00".to_vec();
        buf.extend_from_slice(&[0; 10]);
        assert!(matches!(
            parse_id3v2(&buf),
            Err(MediaError::Unsupported { .. })
        ));
    }

    #[test]
    fn frame_running_past_the_body_is_an_error() {
        let mut buf = b"ID3\x03\x00\x00\x00\x00\x00\x10".to_vec();
        buf.extend_from_slice(b"TIT2");
        buf.extend_from_slice(&[0x00, 0x00, 0xff, 0xff]); // absurd size
        buf.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(buf.len(), 10 + 16);
        assert!(matches!(parse_id3v2(&buf), Err(MediaError::Malformed { .. })));
    }

    #[test]
    fn id3v1_fields_and_genre() {
        let mut tail = vec![0u8; 128];
        tail[..3].copy_from_slice(b"TAG");
        tail[3..8].copy_from_slice(b"Title");
        tail[33..39].copy_from_slice(b"Artist");
        tail[63..68].copy_from_slice(b"Album");
        tail[93..97].copy_from_slice(b"1999");
        tail[127] = 17; // Rock
        let tags = parse_id3v1(&tail);
        assert_eq!(tags.title.as_deref(), Some("Title"));
        assert_eq!(tags.artist.as_deref(), Some("Artist"));
        assert_eq!(tags.album.as_deref(), Some("Album"));
        assert_eq!(tags.year, Some(1999));
        assert_eq!(tags.genre.as_deref(), Some("Rock"));
        assert!(!parse_id3v1(&[0u8; 10]).has_any_tag());
    }
}
