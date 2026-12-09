//! Shared helpers for moth-torrent integration tests.
//!
//! Builds real, tiny bencoded `.torrent` files with correct piece hashes so
//! parsing, validation and file selection run against genuine metainfo.

#![allow(dead_code)]

use sha1::{Digest, Sha1};

pub struct FileSpec<'a> {
    pub path: &'a str,
    pub content: &'a [u8],
    pub padding: bool,
}

impl<'a> FileSpec<'a> {
    pub fn new(path: &'a str, content: &'a [u8]) -> Self {
        Self {
            path,
            content,
            padding: false,
        }
    }

    pub fn padding(path: &'a str, content: &'a [u8]) -> Self {
        Self {
            path,
            content,
            padding: true,
        }
    }
}

pub struct BuiltTorrent {
    pub bytes: Vec<u8>,
    pub info_hash: String,
    pub total_size: u64,
}

pub fn bencode_str(value: &[u8]) -> Vec<u8> {
    let mut out = format!("{}:", value.len()).into_bytes();
    out.extend_from_slice(value);
    out
}

pub fn bencode_int(value: u64) -> Vec<u8> {
    format!("i{value}e").into_bytes()
}

pub fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Build a v1 torrent. A single flat file uses single-file mode; anything else
/// is written as a multi-file torrent.
pub fn build_torrent(name: &str, piece_length: u64, files: &[FileSpec<'_>]) -> BuiltTorrent {
    let total: Vec<u8> = files
        .iter()
        .flat_map(|file| file.content.iter().copied())
        .collect();
    let mut pieces = Vec::new();
    for chunk in total.chunks(piece_length as usize) {
        pieces.extend_from_slice(&Sha1::digest(chunk));
    }

    let mut info = b"d".to_vec();
    let single_file_mode = files.len() == 1 && !files[0].path.contains('/') && !files[0].padding;
    if single_file_mode {
        info.extend(bencode_str(b"length"));
        info.extend(bencode_int(files[0].content.len() as u64));
        info.extend(bencode_str(b"name"));
        info.extend(bencode_str(files[0].path.as_bytes()));
    } else {
        info.extend(bencode_str(b"files"));
        info.push(b'l');
        for file in files {
            info.push(b'd');
            if file.padding {
                info.extend(bencode_str(b"attr"));
                info.extend(bencode_str(b"p"));
            }
            info.extend(bencode_str(b"length"));
            info.extend(bencode_int(file.content.len() as u64));
            info.extend(bencode_str(b"path"));
            info.push(b'l');
            for part in file.path.split('/') {
                info.extend(bencode_str(part.as_bytes()));
            }
            info.push(b'e');
            info.push(b'e');
        }
        info.push(b'e');
        info.extend(bencode_str(b"name"));
        info.extend(bencode_str(name.as_bytes()));
    }
    info.extend(bencode_str(b"piece length"));
    info.extend(bencode_int(piece_length));
    info.extend(bencode_str(b"pieces"));
    info.extend(bencode_str(&pieces));
    info.push(b'e');

    let info_hash = hex(Sha1::digest(&info));
    let mut torrent = b"d".to_vec();
    torrent.extend(bencode_str(b"info"));
    torrent.extend(info);
    torrent.push(b'e');

    BuiltTorrent {
        bytes: torrent,
        info_hash,
        total_size: total.len() as u64,
    }
}

/// Two 8-byte files, each in its own piece (piece length 8).
pub fn tiny_multifile() -> BuiltTorrent {
    build_torrent(
        "tiny",
        8,
        &[
            FileSpec::new("a.txt", b"12345678"),
            FileSpec::new("b.txt", b"abcdefgh"),
        ],
    )
}

/// One flat 8-byte file.
pub fn tiny_single_file() -> BuiltTorrent {
    build_torrent("one.bin", 16384, &[FileSpec::new("one.bin", b"12345678")])
}
