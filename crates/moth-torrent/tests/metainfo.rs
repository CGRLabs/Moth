//! Metainfo parsing, validation and file-selection tests.

mod common;

use common::{FileSpec, build_torrent, tiny_multifile, tiny_single_file};
use moth_torrent::{
    MAX_METAINFO_BYTES, TorrentError, check_metainfo_len, parse_metainfo, validate_file_selection,
};

#[test]
fn parses_multifile_torrent() {
    let built = tiny_multifile();
    let meta = parse_metainfo(&built.bytes).unwrap();
    assert_eq!(meta.name, "tiny");
    assert_eq!(meta.info_hash, built.info_hash);
    assert_eq!(meta.total_size, 16);
    assert_eq!(meta.file_count(), 2);
    assert_eq!(meta.files[0].path, "a.txt");
    assert_eq!(meta.files[0].length, 8);
    assert_eq!(meta.files[1].path, "b.txt");
    assert_eq!(meta.files[1].index, 1);
    assert!(!meta.files[0].padding);
}

#[test]
fn parses_single_file_torrent() {
    let built = tiny_single_file();
    let meta = parse_metainfo(&built.bytes).unwrap();
    assert_eq!(meta.name, "one.bin");
    assert_eq!(meta.files.len(), 1);
    assert_eq!(meta.files[0].path, "one.bin");
    assert_eq!(meta.total_size, 8);
}

#[test]
fn marks_bep47_padding_files() {
    let built = build_torrent(
        "padded",
        16384,
        &[
            FileSpec::new("real.bin", b"12345678"),
            FileSpec::padding("pad", b"0000"),
        ],
    );
    let meta = parse_metainfo(&built.bytes).unwrap();
    assert_eq!(meta.files.len(), 2);
    assert!(!meta.files[0].padding);
    assert!(meta.files[1].padding);
}

#[test]
fn rejects_empty_oversized_and_garbage_metainfo() {
    assert!(matches!(
        parse_metainfo(&[]),
        Err(TorrentError::MetainfoTooLarge(_))
    ));
    let oversized = vec![0u8; MAX_METAINFO_BYTES + 1];
    assert!(matches!(
        parse_metainfo(&oversized),
        Err(TorrentError::MetainfoTooLarge(_))
    ));
    assert!(check_metainfo_len(&oversized).is_err());
    assert!(matches!(
        parse_metainfo(b"this is not bencode"),
        Err(TorrentError::InvalidMetainfo(_))
    ));
    // Truncated real torrent.
    let built = tiny_multifile();
    assert!(parse_metainfo(&built.bytes[..built.bytes.len() / 2]).is_err());
}

#[test]
fn rejects_path_traversal_in_file_names() {
    let built = build_torrent(
        "evil",
        16384,
        &[
            FileSpec::new("../escape.txt", b"1234"),
            FileSpec::new("ok.txt", b"5678"),
        ],
    );
    assert!(matches!(
        parse_metainfo(&built.bytes),
        Err(TorrentError::InvalidMetainfo(_))
    ));
}

#[test]
fn rejects_duplicate_file_names() {
    let built = build_torrent(
        "dupes",
        16384,
        &[
            FileSpec::new("same.txt", b"1234"),
            FileSpec::new("same.txt", b"5678"),
        ],
    );
    assert!(parse_metainfo(&built.bytes).is_err());
}

#[test]
fn rejects_zero_length_torrent() {
    let built = build_torrent(
        "empty",
        16384,
        &[FileSpec::new("a.txt", b""), FileSpec::new("b.txt", b"")],
    );
    assert!(parse_metainfo(&built.bytes).is_err());
}

#[test]
fn validates_file_selection() {
    let meta = parse_metainfo(&tiny_multifile().bytes).unwrap();

    assert_eq!(validate_file_selection(&meta.files, &[1]).unwrap(), 8);
    assert_eq!(validate_file_selection(&meta.files, &[0, 1]).unwrap(), 16);

    assert!(matches!(
        validate_file_selection(&meta.files, &[]),
        Err(TorrentError::InvalidFileSelection(_))
    ));
    assert!(matches!(
        validate_file_selection(&meta.files, &[0, 0]),
        Err(TorrentError::InvalidFileSelection(_))
    ));
    assert!(matches!(
        validate_file_selection(&meta.files, &[2]),
        Err(TorrentError::InvalidFileSelection(_))
    ));
}

#[test]
fn rejects_selection_with_no_bytes() {
    let built = build_torrent(
        "mixed",
        16384,
        &[
            FileSpec::new("empty.txt", b""),
            FileSpec::new("real.txt", b"1234"),
        ],
    );
    let meta = parse_metainfo(&built.bytes).unwrap();
    assert!(matches!(
        validate_file_selection(&meta.files, &[0]),
        Err(TorrentError::InvalidFileSelection(_))
    ));
    assert_eq!(validate_file_selection(&meta.files, &[0, 1]).unwrap(), 4);
}

#[test]
fn infohash_is_hex_sha1() {
    let built = tiny_multifile();
    let meta = parse_metainfo(&built.bytes).unwrap();
    assert_eq!(meta.info_hash, built.info_hash);
    assert_eq!(meta.info_hash.len(), 40);
    assert!(meta.info_hash.bytes().all(|b| b.is_ascii_hexdigit()));
}
