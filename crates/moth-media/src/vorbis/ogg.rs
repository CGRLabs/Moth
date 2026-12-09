//! Ogg page reader/writer for Vorbis comments.
//!
//! An Ogg stream is a sequence of pages, each carrying a segment table that
//! describes how its payload splits into packets. The comment packet is the
//! second packet of the first logical stream (`\x03vorbis` + comment block +
//! framing bit for Vorbis, `OpusTags` + comment block for Opus).
//!
//! Reading assembles packets across page boundaries. Writing rebuilds only the
//! header pages (identification, comment, setup), keeps every audio page's
//! payload untouched, renumbers sequence numbers and recomputes CRCs. That
//! preserves the audio bitstream exactly - re-paginating audio would require
//! per-packet granule positions, which only the codec knows.

use crate::error::{MediaError, MediaResult};
use crate::types::{MediaFormat, MediaTags};
use crate::vorbis::{
    DEFAULT_VENDOR, encode_comment_block, entries_for_tags, parse_comment_block,
    tags_from_entries,
};

fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    let a = u32::from(buf.get(offset).copied().unwrap_or(0));
    let b = u32::from(buf.get(offset + 1).copied().unwrap_or(0));
    let c = u32::from(buf.get(offset + 2).copied().unwrap_or(0));
    let d = u32::from(buf.get(offset + 3).copied().unwrap_or(0));
    a | (b << 8) | (c << 16) | (d << 24)
}

fn read_u64_le(buf: &[u8], offset: usize) -> u64 {
    let mut value = 0u64;
    for index in 0..8 {
        value |= u64::from(buf.get(offset + index).copied().unwrap_or(0)) << (8 * index);
    }
    value
}

/// One Ogg page.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OggPage {
    header_type: u8,
    granule: u64,
    serial: u32,
    sequence: u32,
    segments: Vec<u8>,
    payload: Vec<u8>,
}

/// The Ogg CRC-32: polynomial 0x04c11db7, no reflection, initial value 0.
fn ogg_crc(bytes: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &byte in bytes {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04c1_1db7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Serialises a page, recomputing its checksum.
fn serialize_page(page: &OggPage) -> Vec<u8> {
    let mut out = Vec::with_capacity(27 + page.segments.len() + page.payload.len());
    out.extend_from_slice(b"OggS");
    out.push(0); // version
    out.push(page.header_type);
    out.extend_from_slice(&page.granule.to_le_bytes());
    out.extend_from_slice(&page.serial.to_le_bytes());
    out.extend_from_slice(&page.sequence.to_le_bytes());
    out.extend_from_slice(&[0u8; 4]); // checksum placeholder
    out.push(page.segments.len() as u8);
    out.extend_from_slice(&page.segments);
    out.extend_from_slice(&page.payload);
    let crc = ogg_crc(&out);
    out[22..26].copy_from_slice(&crc.to_le_bytes());
    out
}

/// Parses every page in the buffer.
fn parse_pages(buf: &[u8]) -> MediaResult<Vec<OggPage>> {
    let mut pages = Vec::new();
    let mut offset = 0usize;

    while offset < buf.len() {
        if offset + 27 > buf.len() {
            return Err(MediaError::truncated("ogg", offset + 27, buf.len()));
        }
        if &buf[offset..offset + 4] != b"OggS" {
            return Err(MediaError::malformed(
                "ogg",
                format!("missing OggS capture pattern at offset {offset}"),
            ));
        }
        if buf[offset + 4] != 0 {
            return Err(MediaError::unsupported(
                "ogg page version",
                format!("version {}", buf[offset + 4]),
            ));
        }

        let header_type = buf[offset + 5];
        let granule = read_u64_le(buf, offset + 6);
        let serial = read_u32_le(buf, offset + 14);
        let sequence = read_u32_le(buf, offset + 18);
        let segment_count = buf[offset + 26] as usize;

        let table_start = offset + 27;
        let table_end = table_start + segment_count;
        if table_end > buf.len() {
            return Err(MediaError::truncated("ogg", table_end, buf.len()));
        }
        let segments = buf[table_start..table_end].to_vec();
        let payload_len: usize = segments.iter().map(|&value| value as usize).sum();
        let payload_start = table_end;
        let payload_end = payload_start
            .checked_add(payload_len)
            .ok_or_else(|| MediaError::malformed("ogg", "page payload length overflows"))?;
        if payload_end > buf.len() {
            return Err(MediaError::truncated("ogg", payload_end, buf.len()));
        }

        pages.push(OggPage {
            header_type,
            granule,
            serial,
            sequence,
            segments,
            payload: buf[payload_start..payload_end].to_vec(),
        });
        offset = payload_end;
    }

    Ok(pages)
}

/// A packet assembled across one or more pages.
struct Packet {
    data: Vec<u8>,
    /// Index of the page where the packet ended.
    end_page: usize,
    /// Index of the terminating lacing value within that page's segment table.
    end_segment: usize,
}

/// Assembles the packets of one logical stream (pages of other streams are
/// skipped, which is only safe when streams are not interleaved - the normal
/// case).
fn assemble_packets(pages: &[OggPage], serial: u32) -> Vec<Packet> {
    let mut packets = Vec::new();
    let mut current = Vec::new();

    for (index, page) in pages.iter().enumerate() {
        if page.serial != serial {
            continue;
        }
        let mut cursor = 0usize;
        for (segment_index, &segment) in page.segments.iter().enumerate() {
            let end = cursor + segment as usize;
            if end > page.payload.len() {
                break;
            }
            current.extend_from_slice(&page.payload[cursor..end]);
            cursor = end;
            if segment < 255 {
                packets.push(Packet {
                    data: std::mem::take(&mut current),
                    end_page: index,
                    end_segment: segment_index,
                });
            }
        }
    }

    packets
}

/// Codecs whose comment packet layout we understand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Codec {
    Vorbis,
    Opus,
}

impl Codec {
    fn detect(identification: &[u8]) -> MediaResult<Self> {
        if identification.starts_with(b"\x01vorbis") {
            Ok(Self::Vorbis)
        } else if identification.starts_with(b"OpusHead") {
            Ok(Self::Opus)
        } else {
            Err(MediaError::unsupported(
                "ogg codec",
                "only Vorbis and Opus comment headers are supported",
            ))
        }
    }

    fn header_packets(self) -> usize {
        match self {
            Self::Vorbis => 3, // identification, comment, setup
            Self::Opus => 2,   // OpusHead, OpusTags
        }
    }

    fn comment_payload(self, packet: &[u8]) -> MediaResult<&[u8]> {
        match self {
            Self::Vorbis => packet
                .strip_prefix(b"\x03vorbis")
                .ok_or_else(|| MediaError::malformed("ogg", "missing Vorbis comment header")),
            Self::Opus => packet
                .strip_prefix(b"OpusTags")
                .ok_or_else(|| MediaError::malformed("ogg", "missing OpusTags header")),
        }
    }

    fn wrap_comment(self, block: &[u8]) -> Vec<u8> {
        match self {
            Self::Vorbis => {
                let mut out = b"\x03vorbis".to_vec();
                out.extend_from_slice(block);
                out.push(1); // framing bit
                out
            }
            Self::Opus => {
                let mut out = b"OpusTags".to_vec();
                out.extend_from_slice(block);
                out
            }
        }
    }
}

/// Parses tags from an Ogg Vorbis/Opus stream.
pub fn parse_ogg(buf: &[u8]) -> MediaResult<MediaTags> {
    let pages = parse_pages(buf)?;
    let first = pages
        .first()
        .ok_or_else(|| MediaError::malformed("ogg", "empty stream"))?;
    let packets = assemble_packets(&pages, first.serial);
    if packets.len() < 2 {
        return Err(MediaError::truncated("ogg", 2, packets.len()));
    }
    let codec = Codec::detect(&packets[0].data)?;
    let payload = codec.comment_payload(&packets[1].data)?;
    let comment = parse_comment_block(payload)?;
    let mut tags = tags_from_entries(&comment.entries, MediaFormat::Ogg);
    tags.format = MediaFormat::Ogg;
    Ok(tags)
}

/// Lacing values for a packet: a run of 255s, then the remainder (a final 0
/// when the length is an exact multiple of 255, which terminates the packet).
fn lacing_for(packet: &[u8]) -> Vec<u8> {
    let mut out = vec![255u8; packet.len() / 255];
    out.push((packet.len() % 255) as u8);
    out
}

/// Rebuilds pages for a list of packets, starting a fresh sequence.
fn paginate(packets: &[Vec<u8>], serial: u32) -> Vec<OggPage> {
    struct Builder {
        pages: Vec<OggPage>,
        segments: Vec<u8>,
        payload: Vec<u8>,
        sequence: u32,
        bos: bool,
        continuation: bool,
        serial: u32,
    }

    impl Builder {
        fn flush(&mut self) {
            if self.segments.is_empty() {
                return;
            }
            let header_type = if self.bos {
                0x02
            } else if self.continuation {
                0x01
            } else {
                0
            };
            let continues = self.segments.last() == Some(&255);
            self.pages.push(OggPage {
                header_type,
                granule: 0,
                serial: self.serial,
                sequence: self.sequence,
                segments: std::mem::take(&mut self.segments),
                payload: std::mem::take(&mut self.payload),
            });
            self.sequence += 1;
            self.bos = false;
            self.continuation = continues;
        }

        fn push_segment(&mut self, value: u8, bytes: &[u8]) {
            if self.segments.len() == 255 {
                self.flush();
            }
            self.segments.push(value);
            self.payload.extend_from_slice(bytes);
        }
    }

    let mut builder = Builder {
        pages: Vec::new(),
        segments: Vec::new(),
        payload: Vec::new(),
        sequence: 0,
        bos: true,
        continuation: false,
        serial,
    };

    for (index, packet) in packets.iter().enumerate() {
        let mut consumed = 0usize;
        for value in lacing_for(packet) {
            let end = consumed + value as usize;
            builder.push_segment(value, &packet[consumed..end.min(packet.len())]);
            consumed = end;
        }
        // The first page of an Ogg stream carries only the identification
        // header.
        if index == 0 {
            builder.flush();
        }
    }
    builder.flush();
    builder.pages
}

/// Rewrites the comment packet of an Ogg Vorbis/Opus stream.
pub fn rewrite_ogg(original: &[u8], tags: &MediaTags) -> MediaResult<Vec<u8>> {
    let pages = parse_pages(original)?;
    let first = pages
        .first()
        .ok_or_else(|| MediaError::malformed("ogg", "empty stream"))?;
    let serial = first.serial;
    let packets = assemble_packets(&pages, serial);
    if packets.len() < 2 {
        return Err(MediaError::truncated("ogg", 2, packets.len()));
    }
    let codec = Codec::detect(&packets[0].data)?;
    let header_count = codec.header_packets();
    if packets.len() < header_count {
        return Err(MediaError::truncated("ogg", header_count, packets.len()));
    }
    let header_pages_end = packets[header_count - 1].end_page;
    // If the page ending the last header packet also carries audio data, the
    // rebuild below would drop it. Refuse rather than corrupt the stream.
    if packets[header_count - 1].end_segment + 1 < pages[header_pages_end].segments.len() {
        return Err(MediaError::unsupported(
            "ogg layout",
            "audio packets share a page with the header packets",
        ));
    }

    let vendor = codec
        .comment_payload(&packets[1].data)
        .ok()
        .and_then(|payload| parse_comment_block(payload).ok())
        .map(|comment| comment.vendor)
        .filter(|vendor| !vendor.is_empty())
        .unwrap_or_else(|| DEFAULT_VENDOR.to_owned());

    let mut header_packets: Vec<Vec<u8>> =
        packets[..header_count].iter().map(|p| p.data.clone()).collect();
    let block = encode_comment_block(&vendor, &entries_for_tags(tags, true));
    header_packets[1] = codec.wrap_comment(&block);

    let mut output = paginate(&header_packets, serial);
    let mut sequence = output.len() as u32;
    let mut first_audio_page = true;

    for page in &pages[header_pages_end + 1..] {
        let mut page = page.clone();
        if page.serial == serial {
            page.sequence = sequence;
            sequence += 1;
            if first_audio_page {
                // Header pages now end exactly on a packet boundary.
                page.header_type &= !0x01;
                first_audio_page = false;
            }
        }
        output.push(page);
    }

    Ok(output.iter().flat_map(serialize_page).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Artwork, ArtworkMime, MediaFormat, empty_tags};

    /// Builds a minimal Ogg Vorbis stream: identification, comment, setup and
    /// one audio page.
    fn fixture(title: &str, artwork: Option<Artwork>) -> Vec<u8> {
        let mut comment = encode_comment_block(
            "test vendor",
            &entries_for_tags(
                &{
                    let mut tags = empty_tags(MediaFormat::Ogg);
                    tags.title = Some(title.to_owned());
                    tags.artwork = artwork;
                    tags
                },
                true,
            ),
        );
        let mut comment_packet = b"\x03vorbis".to_vec();
        comment_packet.append(&mut comment);
        comment_packet.push(1);

        let packets = vec![
            b"\x01vorbis\x00\x00\x00\x00".to_vec(),
            comment_packet,
            b"\x05vorbis\x00".to_vec(),
        ];
        let mut pages = paginate(&packets, 0x1234);
        pages.push(OggPage {
            header_type: 0,
            granule: 100,
            serial: 0x1234,
            sequence: pages.len() as u32,
            segments: vec![4],
            payload: vec![0xaa, 0xbb, 0xcc, 0xdd],
        });
        pages.iter().flat_map(serialize_page).collect()
    }

    #[test]
    fn parses_comment_packet() {
        let tags = parse_ogg(&fixture("Old", None)).unwrap();
        assert_eq!(tags.format, MediaFormat::Ogg);
        assert_eq!(tags.title.as_deref(), Some("Old"));
    }

    #[test]
    fn rewrites_and_keeps_audio_page() {
        let original = fixture("Old", None);
        let mut tags = empty_tags(MediaFormat::Ogg);
        tags.title = Some("新しい".into());
        tags.artist = Some("Moth".into());
        tags.artwork = Some(Artwork {
            data: vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 9],
            mime: ArtworkMime::Png,
        });

        let rewritten = rewrite_ogg(&original, &tags).unwrap();
        let parsed = parse_ogg(&rewritten).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("新しい"));
        assert_eq!(parsed.artist.as_deref(), Some("Moth"));
        assert_eq!(parsed.artwork.unwrap().mime, ArtworkMime::Png);

        // The audio packet survives verbatim.
        assert!(rewritten.windows(4).any(|window| window == [0xaa, 0xbb, 0xcc, 0xdd]));

        // Pages have sequential numbers and valid checksums.
        let pages = parse_pages(&rewritten).unwrap();
        for (index, page) in pages.iter().enumerate() {
            assert_eq!(page.sequence, index as u32);
        }
    }

    #[test]
    fn refuses_when_audio_shares_a_header_page() {
        let mut comment = b"\x03vorbis".to_vec();
        comment.extend_from_slice(&encode_comment_block("vendor", &[]));
        comment.push(1);
        let packets = vec![
            b"\x01vorbis\x00".to_vec(),
            comment,
            b"\x05vorbis\x00".to_vec(),
            vec![0xaa, 0xbb],
        ];
        let bytes: Vec<u8> = paginate(&packets, 7).iter().flat_map(serialize_page).collect();

        let mut tags = empty_tags(MediaFormat::Ogg);
        tags.title = Some("x".into());
        assert!(matches!(
            rewrite_ogg(&bytes, &tags),
            Err(MediaError::Unsupported { .. })
        ));
    }

    #[test]
    fn malformed_pages_error_without_panicking() {
        assert!(parse_ogg(&[]).is_err());
        assert!(parse_ogg(b"OggS").is_err());
        let mut buf = Vec::new();
        buf.extend_from_slice(b"OggS");
        buf.extend_from_slice(&[0u8; 23]);
        buf.push(5); // five segments declared but none present
        assert!(matches!(
            parse_ogg(&buf),
            Err(MediaError::Truncated { .. })
        ));
    }
}
