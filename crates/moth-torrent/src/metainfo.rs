//! `.torrent` metainfo parsing and file selection.
//!
//! Metainfo is untrusted input, whether it arrives as an imported file or over
//! HTTP. Parsing is bounded (8 MiB), and librqbit's validator rejects the
//! dangerous shapes before anything reaches the engine: path traversal,
//! duplicate filenames, empty file names and zero-length torrents.

use std::collections::HashSet;

use librqbit::ValidatedTorrentMetaV1Info;
use librqbit::torrent_from_bytes;
use serde::Serialize;

use crate::error::TorrentError;

/// Maximum accepted `.torrent` size, matching the TypeScript engine.
pub const MAX_METAINFO_BYTES: usize = 8 * 1024 * 1024;

/// One file inside a torrent, in engine index order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TorrentFileEntry {
    /// Index used by file selection and by the engine's storage layer.
    pub index: usize,
    /// Relative path, `/`-separated for display.
    pub path: String,
    pub length: u64,
    /// BEP 47 padding file: part of the torrent, never materialized on disk.
    pub padding: bool,
}

/// Parsed and validated metainfo summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TorrentMetainfo {
    /// Hex v1 info hash.
    pub info_hash: String,
    pub name: String,
    pub files: Vec<TorrentFileEntry>,
    /// Sum of every file length, including padding.
    pub total_size: u64,
}

impl TorrentMetainfo {
    pub fn file_count(&self) -> usize {
        self.files.len()
    }
}

/// Enforce the 8 MiB bound before parsing.
pub fn check_metainfo_len(bytes: &[u8]) -> Result<(), TorrentError> {
    if bytes.is_empty() || bytes.len() > MAX_METAINFO_BYTES {
        return Err(TorrentError::MetainfoTooLarge(MAX_METAINFO_BYTES));
    }
    Ok(())
}

/// Parse and validate a `.torrent` byte string.
pub fn parse_metainfo(bytes: &[u8]) -> Result<TorrentMetainfo, TorrentError> {
    check_metainfo_len(bytes)?;
    let parsed = torrent_from_bytes(bytes)
        .map_err(|error| TorrentError::InvalidMetainfo(error.to_string()))?;
    let info_hash = parsed.info_hash.as_string();
    let validated = parsed
        .info
        .data
        .validate()
        .map_err(|error| TorrentError::InvalidMetainfo(error.to_string()))?;
    Ok(summarize(info_hash, &validated))
}

fn summarize<BufType: AsRef<[u8]>>(
    info_hash: String,
    info: &ValidatedTorrentMetaV1Info<BufType>,
) -> TorrentMetainfo {
    TorrentMetainfo {
        info_hash,
        name: info.name_or_else(|| "torrent").into_owned(),
        files: file_entries(info),
        total_size: info.lengths().total_length(),
    }
}

/// Project a validated info dictionary into the engine-facing file list.
pub(crate) fn file_entries<BufType: AsRef<[u8]>>(
    info: &ValidatedTorrentMetaV1Info<BufType>,
) -> Vec<TorrentFileEntry> {
    info.iter_file_details()
        .enumerate()
        .map(|(index, details)| TorrentFileEntry {
            index,
            path: details
                .filename
                .iter_components()
                .map(|component| component.into_owned())
                .collect::<Vec<_>>()
                .join("/"),
            length: details.len,
            padding: details.attrs().padding,
        })
        .collect()
}

/// Validate a saved file selection against the torrent's real file list.
///
/// Rejects empty selections, duplicates, out-of-range indexes and selections
/// that contain no bytes at all (which could never reach completion). Returns
/// the wanted size of the selection.
pub fn validate_file_selection(
    files: &[TorrentFileEntry],
    indexes: &[usize],
) -> Result<u64, TorrentError> {
    if indexes.is_empty() {
        return Err(TorrentError::InvalidFileSelection(
            "selection is empty".into(),
        ));
    }
    let mut seen = HashSet::with_capacity(indexes.len());
    let mut wanted = 0u64;
    for &index in indexes {
        let file = files.get(index).ok_or_else(|| {
            TorrentError::InvalidFileSelection(format!(
                "file index {index} is out of range for {} files",
                files.len()
            ))
        })?;
        if !seen.insert(index) {
            return Err(TorrentError::InvalidFileSelection(format!(
                "file index {index} is selected more than once"
            )));
        }
        wanted = wanted.checked_add(file.length).ok_or_else(|| {
            TorrentError::InvalidFileSelection("selection size overflows u64".into())
        })?;
    }
    if wanted == 0 {
        return Err(TorrentError::InvalidFileSelection(
            "selection contains no bytes".into(),
        ));
    }
    Ok(wanted)
}
