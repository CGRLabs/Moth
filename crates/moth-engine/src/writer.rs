//! Sparse-capable positional file writer.
//!
//! Because chunks arrive out of order and are written at absolute offsets, the
//! writer never relies on the file cursor: every write seeks to
//! `chunk_start + position_within_chunk` and writes there. The `&mut self`
//! contract serialises writes (the engine shares one writer behind a mutex),
//! which is what makes a shared seek + write safe across chunk workers.
//!
//! The file is preallocated to its final size so the filesystem can reserve
//! space, a short file is detectable by recovery, and sparse regions read back
//! as zeroes ("not downloaded").
//!
//! Durability contract: [`SparseFileWriter::sync`] must succeed before a chunk
//! is marked complete in the database. A failed sync is returned to the caller;
//! it must never be swallowed into a completed chunk.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use moth_core::{ChunkId, EngineError};
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

/// Bytes written for one chunk so far, used for checkpoint bookkeeping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteResult {
    pub bytes_written: u64,
}

/// How much of a partial file actually exists on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartialFileInspection {
    pub size: u64,
    pub complete: bool,
}

pub struct SparseFileWriter {
    handle: Option<File>,
    path: PathBuf,
    /// Per-chunk write cursor, so a resumed chunk continues where it stopped.
    cursors: HashMap<ChunkId, u64>,
}

impl SparseFileWriter {
    /// Opens (or creates) the partial file and preallocates it to `expected_size`.
    pub async fn open(target_path: impl AsRef<Path>, expected_size: u64) -> Result<Self, EngineError> {
        let path = target_path.as_ref().to_path_buf();
        let handle = match OpenOptions::new().read(true).write(true).open(&path).await {
            Ok(handle) => handle,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&path)
                .await
                .map_err(|error| EngineError::from(error).with_context_path(&path))?,
            Err(error) => return Err(EngineError::from(error).with_context_path(&path)),
        };

        let mut writer = Self {
            handle: Some(handle),
            path,
            cursors: HashMap::new(),
        };

        if expected_size > 0 {
            let size = writer.size().await?;
            if size != expected_size {
                // Extending creates a hole (sparse); trimming is required when
                // the remote file shrank so recovery sees the true length.
                let path_for_error = writer.path.clone();
                writer
                    .handle_mut()?
                    .set_len(expected_size)
                    .await
                    .map_err(|error| EngineError::from(error).with_context_path(&path_for_error))?;
            }
        }
        Ok(writer)
    }

    fn handle_mut(&mut self) -> Result<&mut File, EngineError> {
        self.handle
            .as_mut()
            .ok_or_else(|| EngineError::new(moth_core::ErrorCode::Internal, "Writer is closed"))
    }

    /// Writes `buffer` at `chunk_start + position_within_chunk`, advancing the
    /// chunk's cursor by the number of bytes actually written.
    pub async fn write_chunk(
        &mut self,
        chunk_id: &str,
        chunk_start: u64,
        position_within_chunk: u64,
        buffer: &[u8],
    ) -> Result<WriteResult, EngineError> {
        if buffer.is_empty() {
            return Ok(WriteResult {
                bytes_written: self.get_cursor(chunk_id),
            });
        }
        let absolute = chunk_start
            .checked_add(position_within_chunk)
            .ok_or_else(|| EngineError::new(moth_core::ErrorCode::Internal, "Chunk offset overflow"))?;
        let path = self.path.clone();
        let handle = self.handle_mut()?;
        handle
            .seek(std::io::SeekFrom::Start(absolute))
            .await
            .map_err(|error| EngineError::from(error).with_context_path(&path))?;
        handle
            .write_all(buffer)
            .await
            .map_err(|error| EngineError::from(error).with_context_path(&path))?;
        let cursor = position_within_chunk + buffer.len() as u64;
        self.cursors.insert(chunk_id.to_string(), cursor);
        Ok(WriteResult { bytes_written: cursor })
    }

    /// Seeds a cursor so a resumed chunk does not rewrite bytes already present.
    pub fn set_cursor(&mut self, chunk_id: &str, position: u64) {
        self.cursors.insert(chunk_id.to_string(), position);
    }

    pub fn get_cursor(&self, chunk_id: &str) -> u64 {
        self.cursors.get(chunk_id).copied().unwrap_or(0)
    }

    pub fn clear_cursor(&mut self, chunk_id: &str) {
        self.cursors.remove(chunk_id);
    }

    /// Flushes OS buffers to stable storage (`fsync`).
    ///
    /// Called before a chunk is committed as complete. A failure here means the
    /// bytes cannot be promised to the database, so it is returned, never
    /// ignored.
    pub async fn sync(&mut self) -> Result<(), EngineError> {
        let path = self.path.clone();
        let Some(handle) = self.handle.as_mut() else {
            return Ok(());
        };
        handle
            .sync_all()
            .await
            .map_err(|error| EngineError::from(error).with_context_path(&path))?;
        Ok(())
    }

    pub async fn size(&self) -> Result<u64, EngineError> {
        match &self.handle {
            Some(handle) => handle
                .metadata()
                .await
                .map(|metadata| metadata.len())
                .map_err(|error| EngineError::from(error).with_context_path(&self.path)),
            None => Ok(0),
        }
    }

    /// Syncs and closes. Returns whether the final sync succeeded, so the caller
    /// knows if checkpoint state may still be persisted.
    pub async fn close(&mut self) -> bool {
        let Some(handle) = self.handle.as_mut() else {
            return true;
        };
        let synced = handle.sync_all().await.is_ok();
        let _ = self.handle.take();
        synced
    }

    pub fn is_open(&self) -> bool {
        self.handle.is_some()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Reads a byte range from a file. Used by recovery/checksum to inspect a
/// partial file without keeping a handle open for the app's lifetime.
pub async fn read_range(file_path: &Path, start: u64, length: u64) -> Result<Vec<u8>, EngineError> {
    if length == 0 {
        return Ok(Vec::new());
    }
    let mut handle = File::open(file_path)
        .await
        .map_err(|error| EngineError::from(error).with_context_path(file_path))?;
    handle
        .seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(|error| EngineError::from(error).with_context_path(file_path))?;
    let mut buffer = vec![0_u8; usize::try_from(length).unwrap_or(usize::MAX)];
    let mut offset = 0_usize;
    while offset < buffer.len() {
        let read = handle
            .read(&mut buffer[offset..])
            .await
            .map_err(|error| EngineError::from(error).with_context_path(file_path))?;
        if read == 0 {
            break;
        }
        offset += read;
    }
    buffer.truncate(offset);
    Ok(buffer)
}

/// Reports how many bytes of the partial file are actually present on disk.
/// A file shorter than `file_size` is a hard signal that chunks were lost.
pub async fn inspect_partial_file(
    file_path: &Path,
    file_size: u64,
) -> Result<PartialFileInspection, EngineError> {
    match tokio::fs::metadata(file_path).await {
        Ok(metadata) => Ok(PartialFileInspection {
            size: metadata.len(),
            complete: metadata.len() >= file_size,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(PartialFileInspection { size: 0, complete: false })
        }
        Err(error) => Err(EngineError::from(error).with_context_path(file_path)),
    }
}

/// Adds the offending path to an otherwise generic filesystem error message.
trait WithContextPath {
    fn with_context_path(self, path: &Path) -> Self;
}

impl WithContextPath for EngineError {
    fn with_context_path(mut self, path: &Path) -> Self {
        if !self.message.contains(path.to_string_lossy().as_ref()) {
            self.message = format!("{}: {}", path.display(), self.message);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use uuid::Uuid;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("moth-writer-test-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn preallocates_a_new_file_to_the_expected_size() {
        let dir = TempDir::new();
        let path = dir.file("new.bin");
        let writer = SparseFileWriter::open(&path, 128 * 1024).await.expect("open");
        assert_eq!(writer.size().await.expect("size"), 128 * 1024);
        assert_eq!(std::fs::metadata(&path).expect("metadata").len(), 128 * 1024);
    }

    #[tokio::test]
    async fn trims_an_oversized_partial_file() {
        let dir = TempDir::new();
        let path = dir.file("big.bin");
        std::fs::write(&path, vec![7_u8; 4096]).expect("seed");
        let writer = SparseFileWriter::open(&path, 1024).await.expect("open");
        assert_eq!(writer.size().await.expect("size"), 1024);
    }

    #[tokio::test]
    async fn writes_out_of_order_chunks_at_their_absolute_offsets() {
        let dir = TempDir::new();
        let path = dir.file("out-of-order.bin");
        let mut writer = SparseFileWriter::open(&path, 300).await.expect("open");

        writer.write_chunk("later", 200, 0, &[9_u8; 100]).await.expect("write later");
        writer.write_chunk("first", 0, 0, &[1_u8; 100]).await.expect("write first");
        writer.write_chunk("middle", 100, 0, &[5_u8; 100]).await.expect("write middle");
        assert!(writer.close().await);

        let bytes = std::fs::read(&path).expect("read back");
        assert_eq!(bytes.len(), 300);
        assert!(bytes[..100].iter().all(|byte| *byte == 1));
        assert!(bytes[100..200].iter().all(|byte| *byte == 5));
        assert!(bytes[200..].iter().all(|byte| *byte == 9));
    }

    #[tokio::test]
    async fn a_resumed_chunk_continues_from_its_cursor() {
        let dir = TempDir::new();
        let path = dir.file("resume.bin");
        let mut writer = SparseFileWriter::open(&path, 64).await.expect("open");
        writer.write_chunk("c", 0, 0, &[1_u8; 16]).await.expect("first half");
        assert_eq!(writer.get_cursor("c"), 16);

        writer.set_cursor("c", 8);
        writer.write_chunk("c", 0, 8, &[2_u8; 16]).await.expect("resumed half");
        assert_eq!(writer.get_cursor("c"), 24);
        writer.clear_cursor("c");
        assert_eq!(writer.get_cursor("c"), 0);
    }

    #[tokio::test]
    async fn an_empty_write_is_a_no_op() {
        let dir = TempDir::new();
        let path = dir.file("empty.bin");
        let mut writer = SparseFileWriter::open(&path, 8).await.expect("open");
        let result = writer.write_chunk("c", 0, 0, &[]).await.expect("write");
        assert_eq!(result.bytes_written, 0);
        assert_eq!(writer.size().await.expect("size"), 8);
    }

    #[tokio::test]
    async fn writes_after_close_fail_instead_of_panicking() {
        let dir = TempDir::new();
        let path = dir.file("closed.bin");
        let mut writer = SparseFileWriter::open(&path, 8).await.expect("open");
        assert!(writer.close().await);
        assert!(!writer.is_open());
        let error = writer.write_chunk("c", 0, 0, &[1_u8]).await.expect_err("must fail");
        assert_eq!(error.code, moth_core::ErrorCode::Internal);
        // Closing twice is harmless.
        assert!(writer.close().await);
    }

    #[tokio::test]
    async fn read_range_returns_exactly_the_requested_bytes() {
        let dir = TempDir::new();
        let path = dir.file("read.bin");
        std::fs::write(&path, (0_u8..=99).collect::<Vec<u8>>()).expect("seed");
        assert_eq!(read_range(&path, 10, 5).await.expect("read"), vec![10, 11, 12, 13, 14]);
        assert_eq!(read_range(&path, 0, 0).await.expect("empty"), Vec::<u8>::new());
        // A short read near EOF is truncated, not zero-filled.
        assert_eq!(read_range(&path, 95, 50).await.expect("tail").len(), 5);
    }

    #[tokio::test]
    async fn inspect_partial_file_reports_size_and_completeness() {
        let dir = TempDir::new();
        let path = dir.file("inspect.bin");
        let missing = inspect_partial_file(&path, 10).await.expect("missing");
        assert_eq!(missing, PartialFileInspection { size: 0, complete: false });

        std::fs::write(&path, vec![0_u8; 10]).expect("seed");
        assert_eq!(
            inspect_partial_file(&path, 10).await.expect("full"),
            PartialFileInspection { size: 10, complete: true }
        );
        assert_eq!(
            inspect_partial_file(&path, 20).await.expect("short"),
            PartialFileInspection { size: 10, complete: false }
        );
    }
}
