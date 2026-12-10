//! Helper archive extraction: minimal ZIP and TAR readers plus a `tar`
//! fallback for `.tar.xz`, which the standard library cannot decompress.
//!
//! Vendor FFmpeg builds ship as archives, not bare binaries:
//!   - Windows (Gyan) and macOS (evermeet): `.zip`
//!   - Linux (johnvansickle): `.tar.xz`
//!
//! Security discipline:
//!   - an archive entry name is never used as an output path; only the
//!     requested binary's base name is, resolved with [`resolve_within`];
//!   - symlink entries are skipped;
//!   - declared sizes are capped before decompression;
//!   - recursive searches never follow symlinks.
//!
//! `.tar.xz` is handed to the system `tar` in a staged directory (the same
//! fallback the TypeScript app uses), and the staged tree is searched for the
//! binary with containment checks.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::{DeflateDecoder, GzDecoder};
use moth_core::{EngineError, ErrorCode};

use crate::paths::{ensure_dir, promote_staged, resolve_within};
use crate::process::{ProcessRequest, ProcessRunner};

/// Largest single decompressed binary accepted (FFmpeg is ~30-80 MB).
pub const MAX_ENTRY_BYTES: u64 = 300 * 1024 * 1024;
/// Largest archive read into memory.
pub const MAX_ARCHIVE_BYTES: u64 = 600 * 1024 * 1024;
const MAX_CENTRAL_ENTRIES: usize = 10_000;
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(120);

fn fail(message: impl Into<String>) -> EngineError {
    EngineError::new(ErrorCode::Internal, message)
}

fn corrupt() -> EngineError {
    fail("The helper archive is corrupt")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipEntry {
    pub file_name: String,
    pub method: u16,
    pub compressed_size: u32,
    pub uncompressed_size: u32,
    pub local_header_offset: u32,
    pub is_directory: bool,
    pub is_symlink: bool,
}

fn read_u16(buffer: &[u8], at: usize) -> Result<u16, EngineError> {
    buffer
        .get(at..at + 2)
        .map(|slice| u16::from_le_bytes([slice[0], slice[1]]))
        .ok_or_else(corrupt)
}

fn read_u32(buffer: &[u8], at: usize) -> Result<u32, EngineError> {
    buffer
        .get(at..at + 4)
        .map(|slice| u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
        .ok_or_else(corrupt)
}

fn find_eocd(buffer: &[u8]) -> Option<usize> {
    if buffer.len() < 22 {
        return None;
    }
    let min_start = buffer.len().saturating_sub(22 + 65_536);
    (min_start..=buffer.len() - 22)
        .rev()
        .find(|index| buffer[*index..*index + 4] == [0x50, 0x4b, 0x05, 0x06])
}

/// Parses the ZIP central directory (stored and deflated entries).
pub fn parse_zip_central_directory(buffer: &[u8]) -> Result<Vec<ZipEntry>, EngineError> {
    let eocd =
        find_eocd(buffer).ok_or_else(|| fail("The helper archive is not a readable zip file"))?;
    let central_count = read_u16(buffer, eocd + 10)? as usize;
    let central_offset = read_u32(buffer, eocd + 16)? as usize;
    if central_count > MAX_CENTRAL_ENTRIES {
        return Err(fail("The helper archive lists too many files"));
    }
    if central_offset >= buffer.len() {
        return Err(corrupt());
    }

    let mut entries = Vec::with_capacity(central_count);
    let mut offset = central_offset;
    for _ in 0..central_count {
        if read_u32(buffer, offset)? != 0x0201_4b50 {
            return Err(corrupt());
        }
        let method = read_u16(buffer, offset + 10)?;
        let compressed_size = read_u32(buffer, offset + 20)?;
        let uncompressed_size = read_u32(buffer, offset + 24)?;
        let file_name_len = read_u16(buffer, offset + 28)? as usize;
        let extra_len = read_u16(buffer, offset + 30)? as usize;
        let comment_len = read_u16(buffer, offset + 32)? as usize;
        let external_attrs = read_u32(buffer, offset + 38)?;
        let local_header_offset = read_u32(buffer, offset + 42)?;
        let name_bytes = buffer
            .get(offset + 46..offset + 46 + file_name_len)
            .ok_or_else(corrupt)?;
        let file_name = String::from_utf8_lossy(name_bytes).into_owned();
        let unix_mode = (external_attrs >> 16) & 0o170000;
        entries.push(ZipEntry {
            is_directory: file_name.ends_with('/'),
            is_symlink: unix_mode == 0o120000,
            file_name,
            method,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
        offset = offset
            .checked_add(46 + file_name_len + extra_len + comment_len)
            .ok_or_else(corrupt)?;
    }
    Ok(entries)
}

fn inflate_zip_entry(buffer: &[u8], entry: &ZipEntry) -> Result<Vec<u8>, EngineError> {
    if u64::from(entry.uncompressed_size) > MAX_ENTRY_BYTES {
        return Err(fail(format!(
            "The helper archive entry is too large ({})",
            entry.file_name
        )));
    }
    if entry.method != 0 && entry.method != 8 {
        return Err(fail(format!(
            "Unsupported compression in the helper archive ({})",
            entry.file_name
        )));
    }
    let header_at = entry.local_header_offset as usize;
    if read_u32(buffer, header_at)? != 0x0403_4b50 {
        return Err(corrupt());
    }
    let file_name_len = read_u16(buffer, header_at + 26)? as usize;
    let extra_len = read_u16(buffer, header_at + 28)? as usize;
    let data_start = header_at
        .checked_add(30 + file_name_len + extra_len)
        .ok_or_else(corrupt)?;
    let data_end = data_start
        .checked_add(entry.compressed_size as usize)
        .ok_or_else(corrupt)?;
    let compressed = buffer.get(data_start..data_end).ok_or_else(corrupt)?;

    if entry.method == 0 {
        return Ok(compressed.to_vec());
    }
    let mut output = Vec::new();
    DeflateDecoder::new(compressed)
        .take(MAX_ENTRY_BYTES + 1)
        .read_to_end(&mut output)
        .map_err(|error| {
            fail(format!(
                "Could not decompress the helper archive ({})",
                entry.file_name
            ))
            .with_source(error)
        })?;
    if output.len() as u64 > MAX_ENTRY_BYTES {
        return Err(fail(format!(
            "The helper archive entry is too large ({})",
            entry.file_name
        )));
    }
    Ok(output)
}

/// Basename match; case-insensitive only for `.exe` names, which Windows
/// vendors sometimes capitalise.
fn is_binary_name(entry_name: &str, binary_name: &str) -> bool {
    let normalised = entry_name.replace('\\', "/");
    let base = normalised.rsplit('/').next().unwrap_or(&normalised);
    base == binary_name
        || (binary_name.to_ascii_lowercase().ends_with(".exe")
            && base.eq_ignore_ascii_case(binary_name))
}

fn binary_destination(dest_dir: &Path, binary_name: &str) -> Result<PathBuf, EngineError> {
    let base = Path::new(binary_name)
        .file_name()
        .ok_or_else(|| fail("The helper binary name is invalid"))?;
    resolve_within(dest_dir, base)
}

/// Extracts the single `binary_name` file from a `.zip` buffer into
/// `dest_dir`, returning the absolute path written.
pub async fn extract_binary_from_zip_buffer(
    buffer: &[u8],
    binary_name: &str,
    dest_dir: &Path,
) -> Result<PathBuf, EngineError> {
    let entries = parse_zip_central_directory(buffer)?;
    let mut candidates: Vec<&ZipEntry> = entries
        .iter()
        .filter(|entry| {
            !entry.is_directory
                && !entry.is_symlink
                && is_binary_name(&entry.file_name, binary_name)
        })
        .collect();
    if candidates.is_empty() {
        return Err(fail(format!(
            "The helper archive does not contain {binary_name}"
        )));
    }
    // Prefer the shallowest match (root-level vendor zips over nested extras).
    candidates.sort_by_key(|entry| entry.file_name.len());
    let entry = candidates[0];
    let bytes = inflate_zip_entry(buffer, entry)?;
    let dest = binary_destination(dest_dir, binary_name)?;
    ensure_dir(dest_dir).await?;
    tokio::fs::write(&dest, bytes)
        .await
        .map_err(EngineError::from)?;
    Ok(dest)
}

// ---------------------------------------------------------------------------
// Minimal TAR reader (ustar + GNU long name + pax path)
// ---------------------------------------------------------------------------

fn tar_string(field: &[u8]) -> String {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).trim().to_string()
}

fn tar_octal(field: &[u8]) -> Option<u64> {
    let text = tar_string(field);
    if text.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(&text, 8).ok()
}

fn pax_path(data: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(data);
    for record in text.split('\n') {
        let Some((_, kv)) = record.split_once(' ') else {
            continue;
        };
        if let Some(value) = kv.strip_prefix("path=") {
            return Some(value.to_string());
        }
    }
    None
}

/// Extracts the single `binary_name` file from an uncompressed TAR buffer.
pub async fn extract_binary_from_tar_buffer(
    buffer: &[u8],
    binary_name: &str,
    dest_dir: &Path,
) -> Result<PathBuf, EngineError> {
    let mut offset = 0usize;
    let mut long_name: Option<String> = None;
    let mut pax_name: Option<String> = None;
    while offset + 512 <= buffer.len() {
        let header = &buffer[offset..offset + 512];
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let size = tar_octal(&header[124..136]).ok_or_else(corrupt)?;
        let typeflag = header[156];
        let data_start = offset + 512;
        let data_end = data_start
            .checked_add(size as usize)
            .filter(|end| *end <= buffer.len())
            .ok_or_else(corrupt)?;
        let data = &buffer[data_start..data_end];
        let name = tar_string(&header[0..100]);
        let prefix = tar_string(&header[345..500]);
        let full_name = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };

        match typeflag {
            b'L' => long_name = Some(tar_string(data)),
            b'x' => pax_name = pax_path(data),
            b'0' | 0 | b' ' => {
                let entry_name = long_name
                    .take()
                    .or_else(|| pax_name.take())
                    .unwrap_or(full_name);
                if is_binary_name(&entry_name, binary_name) {
                    if size > MAX_ENTRY_BYTES {
                        return Err(fail(format!(
                            "The helper archive entry is too large ({entry_name})"
                        )));
                    }
                    let dest = binary_destination(dest_dir, binary_name)?;
                    ensure_dir(dest_dir).await?;
                    tokio::fs::write(&dest, data)
                        .await
                        .map_err(EngineError::from)?;
                    return Ok(dest);
                }
            }
            _ => {
                long_name = None;
                pax_name = None;
            }
        }
        offset = data_start + ((size as usize).div_ceil(512) * 512);
    }
    Err(fail(format!(
        "The helper archive does not contain {binary_name}"
    )))
}

// ---------------------------------------------------------------------------
// Archive files
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct ExtractOptions {
    pub timeout: Option<Duration>,
    /// Override the system `tar` binary (tests).
    pub tar_binary: Option<PathBuf>,
}

fn looks_like_zip(archive: &[u8]) -> bool {
    archive.starts_with(&[0x50, 0x4b, 0x03, 0x04])
}

fn looks_like_gzip(archive: &[u8]) -> bool {
    archive.starts_with(&[0x1f, 0x8b])
}

fn looks_like_xz(archive: &[u8]) -> bool {
    archive.starts_with(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00])
}

fn gunzip(archive: &[u8]) -> Result<Vec<u8>, EngineError> {
    let mut output = Vec::new();
    GzDecoder::new(archive)
        .take(MAX_ARCHIVE_BYTES + 1)
        .read_to_end(&mut output)
        .map_err(|error| fail("The helper archive is not readable gzip").with_source(error))?;
    if output.len() as u64 > MAX_ARCHIVE_BYTES {
        return Err(fail("The helper archive is too large"));
    }
    Ok(output)
}

fn random_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}{:x}", std::process::id())
}

async fn find_binary_recursive(
    dir: &Path,
    binary_name: &str,
) -> Result<Option<PathBuf>, EngineError> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(EngineError::from(error)),
    };
    let mut directories = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(EngineError::from)? {
        let file_type = entry.file_type().await.map_err(EngineError::from)?;
        if file_type.is_symlink() {
            continue;
        }
        let path = resolve_within(dir, entry.file_name())?;
        if file_type.is_dir() {
            directories.push(path);
        } else if file_type.is_file()
            && is_binary_name(&entry.file_name().to_string_lossy(), binary_name)
        {
            return Ok(Some(path));
        }
    }
    for directory in directories {
        if let Some(found) = Box::pin(find_binary_recursive(&directory, binary_name)).await? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

async fn extract_with_system_tar<R: ProcessRunner>(
    runner: &R,
    archive_path: &Path,
    bin_dir: &Path,
    binary_name: &str,
    options: &ExtractOptions,
) -> Result<PathBuf, EngineError> {
    let staged = resolve_within(bin_dir, format!(".extract-{}", random_suffix()))?;
    ensure_dir(&staged).await?;
    let result = async {
        let tar = options
            .tar_binary
            .clone()
            .unwrap_or_else(|| PathBuf::from("tar"));
        let request = ProcessRequest::new(tar)
            .args(vec![
                "-xf".to_string(),
                archive_path.to_string_lossy().into_owned(),
                "-C".to_string(),
                staged.to_string_lossy().into_owned(),
            ])
            .timeout(options.timeout.unwrap_or(EXTRACT_TIMEOUT));
        let output = runner.run(request).await?;
        if !output.success() {
            return Err(fail(format!(
                "Could not extract {binary_name} from the helper archive{}",
                output
                    .stderr_tail()
                    .map(|line| format!(": {line}"))
                    .unwrap_or_default()
            )));
        }
        let found = find_binary_recursive(&staged, binary_name)
            .await?
            .ok_or_else(|| fail(format!("The helper archive does not contain {binary_name}")))?;
        let dest = binary_destination(bin_dir, binary_name)?;
        promote_staged(&found, &dest, true).await?;
        Ok(dest)
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&staged).await;
    result
}

/// Extracts `binary_name` from `archive_path` into `bin_dir/binary_name`.
pub async fn extract_ffmpeg_archive<R: ProcessRunner>(
    runner: &R,
    archive_path: &Path,
    bin_dir: &Path,
    binary_name: &str,
    options: &ExtractOptions,
) -> Result<PathBuf, EngineError> {
    let metadata = tokio::fs::metadata(archive_path)
        .await
        .map_err(EngineError::from)?;
    if metadata.len() > MAX_ARCHIVE_BYTES {
        return Err(fail("The helper archive is too large"));
    }
    let archive = tokio::fs::read(archive_path)
        .await
        .map_err(EngineError::from)?;
    let lower = archive_path.to_string_lossy().to_ascii_lowercase();

    if looks_like_zip(&archive) || lower.ends_with(".zip") {
        return extract_binary_from_zip_buffer(&archive, binary_name, bin_dir).await;
    }
    if looks_like_xz(&archive) || lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        return extract_with_system_tar(runner, archive_path, bin_dir, binary_name, options).await;
    }
    let tar_bytes =
        if looks_like_gzip(&archive) || lower.ends_with(".gz") || lower.ends_with(".tgz") {
            gunzip(&archive)?
        } else {
            archive
        };
    extract_binary_from_tar_buffer(&tar_bytes, binary_name, bin_dir).await
}

/// Smoke-checks the extracted binary: it must be non-empty and `-version`
/// must exit 0.
pub async fn verify_ffmpeg_binary<R: ProcessRunner>(
    runner: &R,
    ffmpeg_path: &Path,
    timeout: Duration,
) -> Result<(), EngineError> {
    let metadata = tokio::fs::metadata(ffmpeg_path)
        .await
        .map_err(|_| fail("The extracted helper is empty"))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(fail("The extracted helper is empty"));
    }
    let output = runner
        .run(
            ProcessRequest::new(ffmpeg_path)
                .arg("-version")
                .timeout(timeout),
        )
        .await?;
    if !output.success() {
        return Err(fail("The extracted helper does not run"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use crate::process::ProcessOutput;

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    struct ZipInput<'a> {
        name: &'a str,
        data: &'a [u8],
        method: u16,
        external_attrs: u32,
    }

    fn build_zip(files: &[ZipInput<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for file in files {
            let name = file.name.as_bytes();
            let compressed = if file.method == 0 {
                file.data.to_vec()
            } else {
                deflate(file.data)
            };
            let local_start = out.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0x0800u16.to_le_bytes());
            out.extend_from_slice(&file.method.to_le_bytes());
            out.extend_from_slice(&[0u8; 8]);
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&(file.data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name);
            out.extend_from_slice(&compressed);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&63u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0x0800u16.to_le_bytes());
            central.extend_from_slice(&file.method.to_le_bytes());
            central.extend_from_slice(&[0u8; 8]);
            central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            central.extend_from_slice(&(file.data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0u8; 8]);
            central.extend_from_slice(&file.external_attrs.to_le_bytes());
            central.extend_from_slice(&local_start.to_le_bytes());
            central.extend_from_slice(name);
        }
        let central_start = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&central_start.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn tar_header(name: &str, size: usize, typeflag: u8) -> [u8; 512] {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..108].copy_from_slice(b"0000755\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_field = format!("{:011o}\0", size);
        header[124..136].copy_from_slice(size_field.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = typeflag;
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        let checksum_field = format!("{:06o}\0 ", checksum);
        header[148..156].copy_from_slice(checksum_field.as_bytes());
        header
    }

    fn build_tar(entries: &[(&str, &[u8], u8)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, data, typeflag) in entries {
            out.extend_from_slice(&tar_header(name, data.len(), *typeflag));
            out.extend_from_slice(data);
            let padding = (512 - data.len() % 512) % 512;
            out.extend(std::iter::repeat_n(0u8, padding));
        }
        out.extend_from_slice(&[0u8; 1024]);
        out
    }

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[tokio::test]
    async fn extracts_a_nested_deflated_zip_binary() {
        let dir = tempdir();
        let zip = build_zip(&[
            ZipInput {
                name: "notes.txt",
                data: b"hi",
                method: 0,
                external_attrs: 0,
            },
            ZipInput {
                name: "ffmpeg-7.1-essentials/bin/ffmpeg.exe",
                data: b"MZ-fake-binary",
                method: 8,
                external_attrs: 0,
            },
        ]);
        let out = extract_binary_from_zip_buffer(&zip, "ffmpeg.exe", dir.path())
            .await
            .unwrap();
        assert_eq!(out, dir.path().join("ffmpeg.exe"));
        assert_eq!(tokio::fs::read(&out).await.unwrap(), b"MZ-fake-binary");
    }

    #[tokio::test]
    async fn extracts_stored_entries() {
        let dir = tempdir();
        let zip = build_zip(&[ZipInput {
            name: "ffmpeg",
            data: b"elf-bytes",
            method: 0,
            external_attrs: 0,
        }]);
        let out = extract_binary_from_zip_buffer(&zip, "ffmpeg", dir.path())
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&out).await.unwrap(), b"elf-bytes");
    }

    #[tokio::test]
    async fn a_zip_slip_entry_still_lands_inside_the_destination() {
        let dir = tempdir();
        let zip = build_zip(&[ZipInput {
            name: "../../ffmpeg",
            data: b"contained",
            method: 8,
            external_attrs: 0,
        }]);
        let out = extract_binary_from_zip_buffer(&zip, "ffmpeg", dir.path())
            .await
            .unwrap();
        assert_eq!(out, dir.path().join("ffmpeg"));
        assert_eq!(tokio::fs::read(&out).await.unwrap(), b"contained");
    }

    #[tokio::test]
    async fn skips_symlink_entries() {
        let dir = tempdir();
        let zip = build_zip(&[
            ZipInput {
                name: "ffmpeg",
                data: b"/elsewhere",
                method: 8,
                external_attrs: (0o120777u32) << 16,
            },
            ZipInput {
                name: "real/ffmpeg",
                data: b"real-binary",
                method: 8,
                external_attrs: 0,
            },
        ]);
        let entries = parse_zip_central_directory(&zip).unwrap();
        assert!(entries[0].is_symlink);
        let out = extract_binary_from_zip_buffer(&zip, "ffmpeg", dir.path())
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&out).await.unwrap(), b"real-binary");
    }

    #[tokio::test]
    async fn missing_binary_and_garbage_zip_fail_clearly() {
        let dir = tempdir();
        let zip = build_zip(&[ZipInput {
            name: "readme.txt",
            data: b"nope",
            method: 0,
            external_attrs: 0,
        }]);
        let error = extract_binary_from_zip_buffer(&zip, "ffmpeg", dir.path())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("does not contain"));
        assert!(parse_zip_central_directory(b"not a zip").is_err());
    }

    #[tokio::test]
    async fn extracts_a_tar_binary_and_skips_symlinks() {
        let dir = tempdir();
        let tar = build_tar(&[
            ("ffmpeg-7.1/bin/ffmpeg-link", b"/etc/passwd", b'2'),
            ("ffmpeg-7.1/bin/notes.txt", b"hi", b'0'),
            ("ffmpeg-7.1/bin/ffmpeg", b"elf-tar-binary", b'0'),
        ]);
        let out = extract_binary_from_tar_buffer(&tar, "ffmpeg", dir.path())
            .await
            .unwrap();
        assert_eq!(out, dir.path().join("ffmpeg"));
        assert_eq!(tokio::fs::read(&out).await.unwrap(), b"elf-tar-binary");
    }

    #[tokio::test]
    async fn a_tar_slip_entry_still_lands_inside_the_destination() {
        let dir = tempdir();
        let tar = build_tar(&[("../../ffmpeg", b"contained", b'0')]);
        let out = extract_binary_from_tar_buffer(&tar, "ffmpeg", dir.path())
            .await
            .unwrap();
        assert_eq!(out, dir.path().join("ffmpeg"));
        assert_eq!(tokio::fs::read(&out).await.unwrap(), b"contained");
    }

    #[tokio::test]
    async fn a_truncated_tar_fails_instead_of_writing_partial_bytes() {
        let dir = tempdir();
        let tar = build_tar(&[("ffmpeg", b"full-binary", b'0')]);
        let truncated = &tar[..515];
        assert!(
            extract_binary_from_tar_buffer(truncated, "ffmpeg", dir.path())
                .await
                .is_err()
        );
        assert!(!dir.path().join("ffmpeg").exists());
    }

    #[tokio::test]
    async fn extracts_a_gzipped_tar_archive_from_disk() {
        let dir = tempdir();
        let tar = build_tar(&[("pkg/bin/ffmpeg", b"gz-binary", b'0')]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&tar).unwrap();
        let gz = encoder.finish().unwrap();
        let archive = dir.path().join("ffmpeg.tar.gz");
        tokio::fs::write(&archive, gz).await.unwrap();

        let bin = dir.path().join("bin");
        let runner = ScriptedRunner::new(vec![ProcessOutput::default()]);
        let out = extract_ffmpeg_archive(
            &runner,
            &archive,
            &bin,
            "ffmpeg",
            &ExtractOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(out, bin.join("ffmpeg"));
        assert_eq!(tokio::fs::read(&out).await.unwrap(), b"gz-binary");
    }

    struct ScriptedRunner {
        outputs: Mutex<Vec<ProcessOutput>>,
        requests: Mutex<Vec<ProcessRequest>>,
        on_run: Option<Arc<dyn Fn(&ProcessRequest) + Send + Sync>>,
    }

    impl ScriptedRunner {
        fn new(outputs: Vec<ProcessOutput>) -> Self {
            Self {
                outputs: Mutex::new(outputs),
                requests: Mutex::new(Vec::new()),
                on_run: None,
            }
        }

        fn with_side_effect(mut self, effect: Arc<dyn Fn(&ProcessRequest) + Send + Sync>) -> Self {
            self.on_run = Some(effect);
            self
        }
    }

    impl ProcessRunner for ScriptedRunner {
        async fn run(&self, request: ProcessRequest) -> Result<ProcessOutput, EngineError> {
            if let Some(effect) = &self.on_run {
                effect(&request);
            }
            self.requests.lock().unwrap().push(request);
            let mut outputs = self.outputs.lock().unwrap();
            if outputs.is_empty() {
                return Ok(ProcessOutput {
                    code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            Ok(outputs.remove(0))
        }
    }

    #[tokio::test]
    async fn tar_xz_uses_the_system_tar_in_a_staged_directory() {
        let dir = tempdir();
        let archive = dir.path().join("ffmpeg.tar.xz");
        tokio::fs::write(&archive, [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0, 0])
            .await
            .unwrap();
        let bin = dir.path().join("bin");
        let runner = ScriptedRunner::new(vec![ProcessOutput {
            code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        }])
        .with_side_effect(Arc::new(|request: &ProcessRequest| {
            let staged = PathBuf::from(
                request
                    .args
                    .get(request.args.iter().position(|arg| arg == "-C").unwrap() + 1)
                    .unwrap(),
            );
            std::fs::create_dir_all(staged.join("ffmpeg-7.1/bin")).unwrap();
            std::fs::write(staged.join("ffmpeg-7.1/bin/ffmpeg"), b"xz-binary").unwrap();
        }));
        let out = extract_ffmpeg_archive(
            &runner,
            &archive,
            &bin,
            "ffmpeg",
            &ExtractOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(out, bin.join("ffmpeg"));
        assert_eq!(tokio::fs::read(&out).await.unwrap(), b"xz-binary");
    }
}
