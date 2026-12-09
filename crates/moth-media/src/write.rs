//! Non-destructive tag writing and file-level tag reading.
//!
//! The rule this module exists to enforce: **a failed tag write must leave the
//! original file byte-identical.** Music files are irreplaceable, and the
//! failure mode of a bad write is nasty - a file that still plays for ten
//! seconds before desyncing, so it looks fine at first.
//!
//! The cycle is therefore:
//!
//! ```text
//! read original -> build new bytes in memory
//!               -> write to `<path>.mothtag`
//!               -> re-parse the temp file and compare the tags
//!               -> atomically rename over the original
//! ```
//!
//! Any failure before the rename deletes the temp and returns
//! [`MediaWriteResult`] with a reason. The original is never opened for
//! writing.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::artwork::validate_artwork;
use crate::detect::{detect_format, format_is_supported};
use crate::error::{MediaError, MediaResult};
use crate::id3::read::{parse_id3v1, parse_id3v2};
use crate::id3::write::{build_id3v2_tag_preserving, strip_id3v2};
use crate::id3::frame::read_syncsafe;
use crate::mp4::read::parse_mp4;
use crate::mp4::write::build_tagged_mp4;
use crate::types::{MediaFormat, MediaTags, MediaWriteResult, empty_tags};
use crate::vorbis::flac::{parse_flac, rewrite_flac};
use crate::vorbis::ogg::{parse_ogg, rewrite_ogg};

/// Bytes read when sniffing a format.
pub const SNIFF_BYTES: usize = 16;

/// ID3v1 is a fixed 128-byte block at the end of the file.
const ID3V1_BYTES: usize = 128;

/// A tag larger than this is almost certainly corrupt; refuse to allocate it.
const MAX_ID3_TAG_BYTES: usize = 64 * 1024 * 1024;

/// How a tag write behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteOptions {
    /// Re-parse the staged file and compare the requested fields before the
    /// rename. On by default: this is what makes the write safe.
    pub verify: bool,
    /// Keep unknown ID3v2.3 frames from an existing tag when rewriting it.
    pub preserve_unknown_id3_frames: bool,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            verify: true,
            preserve_unknown_id3_frames: true,
        }
    }
}

fn read_head(path: &Path, length: usize) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut buffer = Vec::with_capacity(length);
    file.take(length as u64).read_to_end(&mut buffer)?;
    Ok(buffer)
}

fn read_tail(path: &Path, length: usize) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let start = size.saturating_sub(length as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut buffer = Vec::with_capacity(length.min(size as usize));
    file.take(length as u64).read_to_end(&mut buffer)?;
    Ok(buffer)
}

fn read_whole(path: &Path) -> std::io::Result<Vec<u8>> {
    std::fs::read(path)
}

/// Reads the tags present in a file.
///
/// MP3 is read from the front (ID3v2) with an ID3v1 fallback from the tail;
/// MP4's `moov` and FLAC/Ogg metadata are not guaranteed to be at the front, so
/// those formats are read whole - same trade-off as the TypeScript app.
pub fn try_read_tags_from_file(path: &Path) -> MediaResult<MediaTags> {
    let head = read_head(path, SNIFF_BYTES)?;
    let format = detect_format(&head);

    match format {
        MediaFormat::Mp3 => {
            let mut tags = if head.starts_with(b"ID3") && head.len() >= 10 {
                let body = read_syncsafe(&head, 6) as usize;
                if body > MAX_ID3_TAG_BYTES {
                    return Err(MediaError::malformed("id3", "tag exceeds the size limit"));
                }
                let total = 10 + body;
                let tag = read_head(path, total)?;
                parse_id3v2(&tag)?
            } else {
                parse_id3v2(&head)?
            };
            if tags.has_any_tag() {
                return Ok(tags);
            }
            let size = std::fs::metadata(path)?.len() as usize;
            let tail = read_tail(path, size.min(ID3V1_BYTES))?;
            let v1 = parse_id3v1(&tail);
            if v1.has_any_tag() {
                tags = v1;
            }
            Ok(tags)
        }
        MediaFormat::Mp4 => parse_mp4(&read_whole(path)?),
        MediaFormat::Flac => parse_flac(&read_whole(path)?),
        MediaFormat::Ogg => parse_ogg(&read_whole(path)?),
        other => Ok(empty_tags(other)),
    }
}

/// Forgiving tag read for the download pipeline.
///
/// A metadata failure must never fail a download, so every error becomes an
/// empty result after a warning is logged.
pub fn read_tags_from_file(path: &Path) -> MediaTags {
    match try_read_tags_from_file(path) {
        Ok(tags) => tags,
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "could not read media tags; continuing without metadata"
            );
            empty_tags(MediaFormat::Unknown)
        }
    }
}

/// Appends the staging suffix to a path, next to the target.
fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".mothtag");
    PathBuf::from(name)
}

/// Flushes the directory entry after a rename where the platform allows it.
#[cfg(unix)]
fn sync_parent(path: &Path) {
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
}

#[cfg(not(unix))]
fn sync_parent(_path: &Path) {}

fn compare_text(
    field: &'static str,
    expected: Option<&String>,
    actual: Option<&String>,
) -> MediaResult<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    if actual.map(String::as_str) == Some(expected.as_str()) {
        return Ok(());
    }
    Err(MediaError::VerificationFailed {
        field,
        expected: expected.clone(),
        actual: actual.cloned().unwrap_or_default(),
    })
}

fn compare_number(
    field: &'static str,
    expected: Option<u32>,
    actual: Option<u32>,
) -> MediaResult<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    if actual == Some(expected) {
        return Ok(());
    }
    Err(MediaError::VerificationFailed {
        field,
        expected: expected.to_string(),
        actual: actual.map(|value| value.to_string()).unwrap_or_default(),
    })
}

/// Asserts that every field the caller asked for reads back from the staged
/// file. Fields left null are not checked: null means "not requested".
fn verify_expected(expected: &MediaTags, actual: &MediaTags) -> MediaResult<()> {
    compare_text("title", expected.title.as_ref(), actual.title.as_ref())?;
    compare_text("artist", expected.artist.as_ref(), actual.artist.as_ref())?;
    compare_text(
        "album_artist",
        expected.album_artist.as_ref(),
        actual.album_artist.as_ref(),
    )?;
    compare_text("album", expected.album.as_ref(), actual.album.as_ref())?;
    compare_text("genre", expected.genre.as_ref(), actual.genre.as_ref())?;
    compare_number("track", expected.track, actual.track)?;
    compare_number("disc", expected.disc, actual.disc)?;
    compare_number("year", expected.year, actual.year)?;

    if let Some(artwork) = &expected.artwork {
        match &actual.artwork {
            Some(read) if read.data == artwork.data => {}
            Some(read) => {
                return Err(MediaError::VerificationFailed {
                    field: "artwork",
                    expected: format!("{} bytes", artwork.data.len()),
                    actual: format!("{} bytes", read.data.len()),
                });
            }
            None => {
                return Err(MediaError::VerificationFailed {
                    field: "artwork",
                    expected: format!("{} bytes", artwork.data.len()),
                    actual: "none".to_owned(),
                });
            }
        }
    }

    Ok(())
}

/// Applies tags to a file non-destructively.
///
/// Returns a skipped result (never an error) when the format is unsupported,
/// there is nothing to write, the artwork is rejected, or the staging step
/// fails. In every skipped case the original file is untouched.
pub fn write_tags(path: &Path, tags: &MediaTags, options: &WriteOptions) -> MediaWriteResult {
    match write_tags_inner(path, tags, options) {
        Ok(result) => result,
        Err(error) => MediaWriteResult::skipped(error.to_string()),
    }
}

fn write_tags_inner(
    path: &Path,
    tags: &MediaTags,
    options: &WriteOptions,
) -> MediaResult<MediaWriteResult> {
    let head = read_head(path, SNIFF_BYTES)?;
    let format = detect_format(&head);
    if !format_is_supported(format) {
        return Ok(MediaWriteResult::skipped(format!(
            "Format {} does not support tags",
            format.as_str()
        )));
    }
    if !tags.has_any_tag() {
        return Ok(MediaWriteResult::skipped("Nothing to write"));
    }

    // The declared artwork type is a hint; the bytes are the authority. Write
    // the sniffed type so players that trust the tag header see the truth.
    let mut normalized = tags.clone();
    if let Some(artwork) = &mut normalized.artwork {
        artwork.mime = validate_artwork(&artwork.data)?;
    }
    let tags = &normalized;

    let original = read_whole(path)?;
    let tagged = match format {
        MediaFormat::Mp3 => {
            let tag = build_id3v2_tag_preserving(
                &original,
                tags,
                options.preserve_unknown_id3_frames,
            )?
            .ok_or(MediaError::NothingToWrite)?;
            let mut out = tag;
            out.extend_from_slice(strip_id3v2(&original));
            out
        }
        MediaFormat::Mp4 => build_tagged_mp4(&original, tags)?,
        MediaFormat::Flac => rewrite_flac(&original, tags)?,
        MediaFormat::Ogg => rewrite_ogg(&original, tags)?,
        _ => return Ok(MediaWriteResult::skipped("Format does not support tags")),
    };

    if tagged.is_empty() {
        return Ok(MediaWriteResult::skipped("Produced an empty file"));
    }

    // Stage, verify, then replace. The original is only touched by the rename.
    let temp = temp_path(path);
    let staged = (|| -> MediaResult<()> {
        {
            let mut file = File::create(&temp)?;
            file.write_all(&tagged)?;
            file.sync_all()?;
        }
        if options.verify {
            let verified = try_read_tags_from_file(&temp)?;
            verify_expected(tags, &verified)?;
        }
        std::fs::rename(&temp, path)?;
        sync_parent(path);
        Ok(())
    })();

    if let Err(error) = staged {
        let _ = std::fs::remove_file(&temp);
        tracing::error!(
            path = %path.display(),
            error = %error,
            "tag write failed; original untouched"
        );
        return Ok(MediaWriteResult::skipped(error.to_string()));
    }

    tracing::info!(path = %path.display(), format = format.as_str(), "wrote media tags");
    Ok(MediaWriteResult::success())
}
