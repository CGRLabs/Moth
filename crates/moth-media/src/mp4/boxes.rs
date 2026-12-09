//! ISO-BMFF (MP4/MOV) box traversal.
//!
//! A box is `[4-byte size][4-byte type][payload]`. Two size encodings exist and
//! getting either wrong produces a parser that reads garbage or loops forever:
//!
//! - `size == 1` means a 64-bit extended size follows the type.
//! - `size == 0` means the box extends to the end of its parent.
//!
//! `moov` is frequently past the first 256 KB - it sits after `mdat` on
//! non-faststart files - so callers that need it must page through the file
//! rather than assuming it is near the front.

use crate::error::{MediaError, MediaResult};

/// A four-character box type, kept as raw bytes so any atom name round-trips.
pub type BoxType = [u8; 4];

/// A box located inside a buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp4Box {
    pub kind: BoxType,
    /// Offset of the payload.
    pub offset: usize,
    /// Payload length in bytes.
    pub size: usize,
    /// Offset of the box header itself.
    pub header_offset: usize,
    /// 8, or 16 for a 64-bit extended size.
    pub header_size: usize,
}

impl Mp4Box {
    /// Total bytes the box occupies, header included.
    pub fn total_size(&self) -> usize {
        self.header_size + self.size
    }

    /// Offset one past the box.
    pub fn end(&self) -> usize {
        self.header_offset + self.total_size()
    }

    /// The type as a lossy string, for diagnostics.
    pub fn kind_str(&self) -> String {
        self.kind.iter().map(|&byte| byte as char).collect()
    }

    /// Raw box bytes (header and payload).
    pub fn bytes<'a>(&self, buf: &'a [u8]) -> &'a [u8] {
        let end = self.end().min(buf.len());
        buf.get(self.header_offset..end).unwrap_or(&[])
    }
}

fn read_uint32(buf: &[u8], offset: usize) -> u32 {
    let a = u32::from(buf.get(offset).copied().unwrap_or(0));
    let b = u32::from(buf.get(offset + 1).copied().unwrap_or(0));
    let c = u32::from(buf.get(offset + 2).copied().unwrap_or(0));
    let d = u32::from(buf.get(offset + 3).copied().unwrap_or(0));
    (a << 24) | (b << 16) | (c << 8) | d
}

fn read_uint64(buf: &[u8], offset: usize) -> u64 {
    (u64::from(read_uint32(buf, offset)) << 32) | u64::from(read_uint32(buf, offset + 4))
}

fn type_at(buf: &[u8], offset: usize) -> BoxType {
    [
        buf.get(offset).copied().unwrap_or(0),
        buf.get(offset + 1).copied().unwrap_or(0),
        buf.get(offset + 2).copied().unwrap_or(0),
        buf.get(offset + 3).copied().unwrap_or(0),
    ]
}

/// Reads a box header at `offset`, refusing anything that would run past
/// `limit` (the end of the parent box).
pub fn read_box(buf: &[u8], offset: usize, limit: usize) -> Option<Mp4Box> {
    if offset.checked_add(8)? > limit || limit > buf.len() {
        return None;
    }

    let declared = read_uint32(buf, offset);
    let kind = type_at(buf, offset + 4);
    let mut header_size = 8;
    let mut total = u64::from(declared);

    if declared == 1 {
        if offset.checked_add(16)? > limit {
            return None;
        }
        total = read_uint64(buf, offset + 8);
        header_size = 16;
    } else if declared == 0 {
        total = (limit - offset) as u64;
    }

    if total < header_size as u64 {
        return None;
    }
    let total = usize::try_from(total).ok()?;
    if offset.checked_add(total)? > limit {
        return None;
    }

    Some(Mp4Box {
        kind,
        offset: offset + header_size,
        size: total - header_size,
        header_offset: offset,
        header_size,
    })
}

/// Finds a box by path, e.g. `[b"moov", b"udta", b"meta", b"ilst"]`.
///
/// Each level scans only within its parent's payload. `meta` is a full box, so
/// its payload begins with a 4-byte version/flags field that is skipped before
/// its children.
///
/// `Ok(None)` means the path simply is not present. An [`Err`] means a box
/// header inside the scanned range was corrupt, which is different from a file
/// that legitimately has no metadata.
pub fn find_box(buf: &[u8], path: &[BoxType]) -> MediaResult<Option<Mp4Box>> {
    let mut parent_start = 0usize;
    let mut parent_end = buf.len();
    let mut current: Option<Mp4Box> = None;

    for wanted in path {
        let mut offset = parent_start;
        let mut found: Option<Mp4Box> = None;

        while offset + 8 <= parent_end {
            match read_box(buf, offset, parent_end) {
                Some(child) => {
                    if child.kind == *wanted {
                        found = Some(child);
                        break;
                    }
                    offset = child.end();
                }
                None => {
                    return Err(MediaError::malformed(
                        "mp4",
                        format!("invalid box header at offset {offset}"),
                    ));
                }
            }
        }

        let Some(found) = found else {
            return Ok(None);
        };

        // `meta` carries a version/flags prefix before its children.
        current = Some(if found.kind == *b"meta" {
            if found.size < 4 {
                return Err(MediaError::malformed("mp4", "meta box is shorter than its header"));
            }
            Mp4Box {
                offset: found.offset + 4,
                size: found.size - 4,
                ..found
            }
        } else {
            found
        });
        let current = current.expect("set above");
        parent_start = current.offset;
        parent_end = current.offset + current.size;
    }

    Ok(current)
}

/// Lists the immediate children of a container box.
///
/// A few trailing bytes shorter than a box header are treated as padding;
/// anything else that fails to parse is corruption.
pub fn child_boxes(buf: &[u8], parent: &Mp4Box) -> MediaResult<Vec<Mp4Box>> {
    let mut out = Vec::new();
    let mut offset = parent.offset;
    let end = parent.offset + parent.size;

    while offset + 8 <= end {
        match read_box(buf, offset, end) {
            Some(child) => {
                let next = child.end();
                if next <= offset {
                    return Err(MediaError::malformed("mp4", "zero-length box"));
                }
                out.push(child);
                offset = next;
            }
            None => {
                return Err(MediaError::malformed(
                    "mp4",
                    format!("invalid child box at offset {offset}"),
                ));
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrap(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn reads_plain_extended_and_to_end_sizes() {
        let plain = wrap(b"free", &[0u8; 4]);
        let found = read_box(&plain, 0, plain.len()).unwrap();
        assert_eq!(found.kind, *b"free");
        assert_eq!(found.size, 4);

        let mut extended = Vec::new();
        extended.extend_from_slice(&1u32.to_be_bytes());
        extended.extend_from_slice(b"free");
        extended.extend_from_slice(&48u64.to_be_bytes());
        extended.extend_from_slice(&[0u8; 32]);
        let found = read_box(&extended, 0, extended.len()).unwrap();
        assert_eq!(found.size, 32);
        assert_eq!(found.header_size, 16);

        let mut to_end = Vec::new();
        to_end.extend_from_slice(&0u32.to_be_bytes());
        to_end.extend_from_slice(b"free");
        to_end.extend_from_slice(&[0u8; 20]);
        let found = read_box(&to_end, 0, to_end.len()).unwrap();
        assert_eq!(found.size, 20);
    }

    #[test]
    fn rejects_sizes_past_the_parent() {
        let mut bad = Vec::new();
        bad.extend_from_slice(&0x00ff_ffffu32.to_be_bytes());
        bad.extend_from_slice(b"free");
        assert_eq!(read_box(&bad, 0, bad.len()), None);
        // Too short for a header.
        assert_eq!(read_box(&bad, 0, 4), None);
    }

    #[test]
    fn finds_nested_paths_and_skips_meta_prefix() {
        let ilst = wrap(b"ilst", &wrap(b"data", &[1, 2, 3]));
        let hdlr = wrap(b"hdlr", &[0u8; 24]);
        let mut meta_payload = vec![0u8; 4];
        meta_payload.extend_from_slice(&hdlr);
        meta_payload.extend_from_slice(&ilst);
        let meta = wrap(b"meta", &meta_payload);
        let udta = wrap(b"udta", &meta);
        let moov = wrap(b"moov", &udta);

        let found = find_box(&moov, &[*b"moov", *b"udta", *b"meta", *b"ilst"])
            .unwrap()
            .unwrap();
        assert_eq!(found.kind, *b"ilst");

        let missing = find_box(&wrap(b"moov", &[]), &[*b"moov", *b"udta"]).unwrap();
        assert!(missing.is_none());
    }

    #[test]
    fn corrupt_child_is_an_error() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0xffff_ffffu32.to_be_bytes());
        payload.extend_from_slice(b"junk");
        let moov = wrap(b"moov", &payload);
        let moov_box = read_box(&moov, 0, moov.len()).unwrap();
        assert!(matches!(
            child_boxes(&moov, &moov_box),
            Err(MediaError::Malformed { .. })
        ));
    }
}
