//! Integration tests for the media crate.
//!
//! These exercise the file-level API the way the download pipeline will:
//! real files in a temp directory, the format sniffers, the tag readers and
//! the non-destructive writer. The guarantee under test throughout is that a
//! failed write leaves the original byte-identical and no temp file behind.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use moth_media::{
    Artwork, ArtworkMime, MediaFormat, MediaTags, WriteOptions, empty_tags, has_any_tag,
    parse_flac, parse_id3v2, parse_mp4, parse_ogg, read_tags_from_file, try_read_tags_from_file,
    write_tags,
};
use moth_media::vorbis::encode_comment_block;

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A temp directory that cleans itself up.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "moth-media-it-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).expect("write fixture");
        path
    }

    fn entries(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.0)
            .expect("read temp dir")
            .map(|entry| entry.expect("dir entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn mp3_fixture() -> Vec<u8> {
    // A bare MPEG frame sync plus a few payload bytes: enough for detection.
    vec![0xff, 0xfb, 0x90, 0x00, 0x01, 0x02, 0x03, 0x04]
}

fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn mp4_fixture() -> Vec<u8> {
    let mut out = mp4_box(b"ftyp", b"isom\x00\x00\x00\x00");
    out.extend_from_slice(&mp4_box(b"moov", &mp4_box(b"mvhd", &[0u8; 4])));
    out
}

fn flac_block(kind: u8, payload: &[u8], last: bool) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(kind | if last { 0x80 } else { 0 });
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    out.extend_from_slice(payload);
    out
}

fn flac_fixture() -> Vec<u8> {
    let mut out = b"fLaC".to_vec();
    out.extend_from_slice(&flac_block(0, &[0u8; 34], false));
    out.extend_from_slice(&flac_block(
        4,
        &encode_comment_block("fixture vendor", &[("TITLE".into(), "Old".into())]),
        false,
    ));
    out.extend_from_slice(&flac_block(1, &[0u8; 4], true));
    out.extend_from_slice(&[0xff, 0xf8, 0x69, 0x00]); // fake audio frames
    out
}

/// Builds one Ogg page carrying the given whole packets.
fn ogg_page(
    header_type: u8,
    granule: u64,
    serial: u32,
    sequence: u32,
    packets: &[&[u8]],
) -> Vec<u8> {
    let mut segments = Vec::new();
    let mut payload = Vec::new();
    for packet in packets {
        segments.extend(std::iter::repeat_n(255u8, packet.len() / 255));
        segments.push((packet.len() % 255) as u8);
        payload.extend_from_slice(packet);
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"OggS");
    out.push(0); // version
    out.push(header_type);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&sequence.to_le_bytes());
    out.extend_from_slice(&[0u8; 4]); // checksum: readers here do not verify
    out.push(segments.len() as u8);
    out.extend_from_slice(&segments);
    out.extend_from_slice(&payload);
    out
}

fn ogg_fixture() -> Vec<u8> {
    const SERIAL: u32 = 0x0bad_cafe;
    let identification = b"\x01vorbis\x00\x00\x00\x00";
    let mut comment = b"\x03vorbis".to_vec();
    comment.extend_from_slice(&encode_comment_block(
        "fixture vendor",
        &[("TITLE".into(), "Old".into())],
    ));
    comment.push(1); // framing bit
    let setup = b"\x05vorbis\x00";

    let mut out = ogg_page(0x02, 0, SERIAL, 0, &[identification]);
    out.extend_from_slice(&ogg_page(0, 0, SERIAL, 1, &[&comment, setup]));
    out.extend_from_slice(&ogg_page(0, 100, SERIAL, 2, &[&[0xaa, 0xbb, 0xcc, 0xdd]]));
    out
}

fn sample_tags(format: MediaFormat) -> MediaTags {
    MediaTags {
        format,
        title: Some("Round Trip".into()),
        artist: Some("Moth".into()),
        album_artist: Some("Various".into()),
        album: Some("Test Album".into()),
        track: Some(3),
        disc: Some(1),
        year: Some(2024),
        genre: Some("Electronic".into()),
        artwork: None,
    }
}

fn png(bytes: u8) -> Artwork {
    Artwork {
        data: vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, bytes],
        mime: ArtworkMime::Png,
    }
}

// ---------------------------------------------------------------------------
// Round trips
// ---------------------------------------------------------------------------

fn round_trip(name: &str, fixture: Vec<u8>, format: MediaFormat) {
    let dir = TempDir::new(name);
    let path = dir.file(name, &fixture);
    let mut tags = sample_tags(format);
    tags.artwork = Some(png(1));

    let result = write_tags(&path, &tags, &WriteOptions::default());
    assert!(result.written, "write failed: {:?}", result.reason);

    let read = try_read_tags_from_file(&path).expect("read back");
    assert_eq!(read.title, tags.title);
    assert_eq!(read.artist, tags.artist);
    assert_eq!(read.album_artist, tags.album_artist);
    assert_eq!(read.album, tags.album);
    assert_eq!(read.track, tags.track);
    assert_eq!(read.disc, tags.disc);
    assert_eq!(read.year, tags.year);
    assert_eq!(read.genre, tags.genre);
    assert_eq!(read.artwork.expect("artwork").data, png(1).data);

    // Exactly the target file remains: the staging file was renamed away.
    assert_eq!(dir.entries(), vec![name.to_owned()]);
}

#[test]
fn mp3_round_trip() {
    round_trip("track.mp3", mp3_fixture(), MediaFormat::Mp3);
}

#[test]
fn mp4_round_trip() {
    round_trip("clip.mp4", mp4_fixture(), MediaFormat::Mp4);
}

#[test]
fn flac_round_trip() {
    round_trip("song.flac", flac_fixture(), MediaFormat::Flac);
}

#[test]
fn ogg_round_trip() {
    round_trip("song.ogg", ogg_fixture(), MediaFormat::Ogg);
}

#[test]
fn unicode_survives_every_format() {
    let cases: [(&str, Vec<u8>, MediaFormat); 4] = [
        ("unicode.mp3", mp3_fixture(), MediaFormat::Mp3),
        ("unicode.mp4", mp4_fixture(), MediaFormat::Mp4),
        ("unicode.flac", flac_fixture(), MediaFormat::Flac),
        ("unicode.ogg", ogg_fixture(), MediaFormat::Ogg),
    ];
    for (name, fixture, format) in cases {
        let dir = TempDir::new(name);
        let path = dir.file(name, &fixture);
        let mut tags = empty_tags(format);
        tags.title = Some("真夜中のドア".into());
        tags.artist = Some("Café del Mar 🎵".into());

        let result = write_tags(&path, &tags, &WriteOptions::default());
        assert!(result.written, "{name}: {:?}", result.reason);
        let read = try_read_tags_from_file(&path).unwrap();
        assert_eq!(read.title.as_deref(), Some("真夜中のドア"), "{name}");
        assert_eq!(read.artist.as_deref(), Some("Café del Mar 🎵"), "{name}");
    }
}

#[test]
fn rewriting_replaces_the_tag_instead_of_stacking() {
    let dir = TempDir::new("rewrite");
    let path = dir.file("track.mp3", &mp3_fixture());

    let mut first = empty_tags(MediaFormat::Mp3);
    first.title = Some("First".into());
    assert!(write_tags(&path, &first, &WriteOptions::default()).written);

    let mut second = empty_tags(MediaFormat::Mp3);
    second.title = Some("Second".into());
    assert!(write_tags(&path, &second, &WriteOptions::default()).written);

    assert_eq!(
        try_read_tags_from_file(&path).unwrap().title.as_deref(),
        Some("Second")
    );

    // Exactly one ID3v2 header: the tag fits inside the file and the byte
    // immediately after it is not the start of another tag.
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[..3], b"ID3");
    let total = 10 + moth_media::id3::read_syncsafe(&bytes, 6) as usize;
    assert!(total <= bytes.len());
    assert_ne!(bytes[total], b'I');
}

#[test]
fn preserves_unknown_id3_frames() {
    let dir = TempDir::new("preserve");
    // A hand-built v2.3 tag with one TXXX frame.
    let mut payload = vec![0u8]; // Latin-1
    payload.extend_from_slice(b"custom\0value");
    let mut frame = Vec::new();
    frame.extend_from_slice(b"TXXX");
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(&payload);

    let mut tag = b"ID3\x03\x00\x00".to_vec();
    tag.extend_from_slice(&moth_media::id3::encode_syncsafe(frame.len() as u32));
    tag.extend_from_slice(&frame);
    tag.extend_from_slice(&mp3_fixture());

    let path = dir.file("custom.mp3", &tag);
    let mut tags = empty_tags(MediaFormat::Mp3);
    tags.title = Some("New".into());
    assert!(write_tags(&path, &tags, &WriteOptions::default()).written);

    let bytes = std::fs::read(&path).unwrap();
    assert!(
        bytes.windows(4).any(|window| window == b"TXXX"),
        "unknown frame should survive the rewrite"
    );
    assert_eq!(
        try_read_tags_from_file(&path).unwrap().title.as_deref(),
        Some("New")
    );
}

// ---------------------------------------------------------------------------
// Refusals and failure safety
// ---------------------------------------------------------------------------

#[test]
fn empty_tags_do_nothing() {
    let dir = TempDir::new("empty");
    let original = mp3_fixture();
    let path = dir.file("track.mp3", &original);

    let result = write_tags(&path, &empty_tags(MediaFormat::Mp3), &WriteOptions::default());
    assert!(!result.written);
    assert!(result.reason.unwrap().contains("Nothing to write"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn unsupported_format_is_refused() {
    let dir = TempDir::new("unsupported");
    // Matroska magic.
    let path = dir.file("clip.mkv", &[0x1a, 0x45, 0xdf, 0xa3, 0x01, 0x00]);

    let mut tags = empty_tags(MediaFormat::Matroska);
    tags.title = Some("x".into());
    let result = write_tags(&path, &tags, &WriteOptions::default());
    assert!(!result.written);
    assert!(result.reason.unwrap().contains("does not support tags"));
}

#[test]
fn oversized_artwork_leaves_the_original_intact() {
    let dir = TempDir::new("oversized");
    let original = mp3_fixture();
    let path = dir.file("track.mp3", &original);

    let mut tags = empty_tags(MediaFormat::Mp3);
    tags.title = Some("x".into());
    let mut data = vec![0u8; moth_media::MAX_ARTWORK_BYTES + 1];
    data[..8].copy_from_slice(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    tags.artwork = Some(Artwork {
        data,
        mime: ArtworkMime::Png,
    });

    let result = write_tags(&path, &tags, &WriteOptions::default());
    assert!(!result.written);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(dir.entries(), vec!["track.mp3".to_owned()]);
}

#[test]
fn unrecognised_artwork_leaves_the_original_intact() {
    let dir = TempDir::new("bad-art");
    let original = mp3_fixture();
    let path = dir.file("track.mp3", &original);

    let mut tags = empty_tags(MediaFormat::Mp3);
    tags.title = Some("x".into());
    tags.artwork = Some(Artwork {
        data: vec![0x4d, 0x5a, 0x90, 0x00], // an executable, not an image
        mime: ArtworkMime::Png,
    });

    let result = write_tags(&path, &tags, &WriteOptions::default());
    assert!(!result.written);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(dir.entries(), vec!["track.mp3".to_owned()]);
}

#[test]
fn a_parse_failure_during_write_keeps_the_original() {
    let dir = TempDir::new("broken-write");
    // A FLAC whose metadata block claims more bytes than the file holds.
    let mut original = b"fLaC".to_vec();
    original.extend_from_slice(&[0x04, 0x00, 0x00, 0x10]);
    original.extend_from_slice(&[0u8; 4]);
    let path = dir.file("broken.flac", &original);

    let mut tags = empty_tags(MediaFormat::Flac);
    tags.title = Some("x".into());
    let result = write_tags(&path, &tags, &WriteOptions::default());
    assert!(!result.written);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(dir.entries(), vec!["broken.flac".to_owned()]);
}

// ---------------------------------------------------------------------------
// Malformed input
// ---------------------------------------------------------------------------

#[test]
fn truncated_inputs_error_without_panicking() {
    let truncated_mp3 = b"ID3\x03\x00\x00\x00\x00\x01\x00".to_vec();
    assert!(parse_id3v2(&truncated_mp3).is_err());

    let truncated_mp4 = {
        let mut buf = Vec::new();
        buf.extend_from_slice(&0xffff_ffffu32.to_be_bytes());
        buf.extend_from_slice(b"moov");
        buf
    };
    assert!(parse_mp4(&truncated_mp4).is_err());

    let mut truncated_flac = b"fLaC".to_vec();
    truncated_flac.extend_from_slice(&[0x84, 0x00, 0x00, 0x40]); // last block, 64 bytes
    assert!(parse_flac(&truncated_flac).is_err());

    let mut truncated_ogg = Vec::new();
    truncated_ogg.extend_from_slice(b"OggS");
    truncated_ogg.extend_from_slice(&[0u8; 23]);
    truncated_ogg.push(3); // three segments declared, none present
    assert!(parse_ogg(&truncated_ogg).is_err());

    // Random bytes are simply "no tags" for the sniffers that take them.
    assert!(parse_id3v2(&[0xde, 0xad, 0xbe, 0xef]).is_ok());
}

#[test]
fn forgiving_read_returns_empty_for_garbage() {
    let dir = TempDir::new("garbage");
    let path = dir.file("garbage.mp3", &[0x00, 0x01, 0x02, 0x03, 0x04, 0x05]);
    let tags = read_tags_from_file(&path);
    assert!(!has_any_tag(&tags));
    assert_eq!(tags.format, MediaFormat::Unknown);
}

#[test]
fn unknown_and_unreadable_formats_are_empty() {
    let dir = TempDir::new("unknown");
    // A WAV: detected, but not a tagged format.
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&[0, 0, 0, 0]);
    wav.extend_from_slice(b"WAVEfmt ");
    let path = dir.file("sound.wav", &wav);
    let tags = read_tags_from_file(&path);
    assert_eq!(tags.format, MediaFormat::Wav);
    assert!(!has_any_tag(&tags));

    // A missing file is an error for the strict read, empty for the forgiving one.
    let missing = dir.path().join("missing.mp3");
    assert!(try_read_tags_from_file(&missing).is_err());
    assert!(!has_any_tag(&read_tags_from_file(&missing)));
}
