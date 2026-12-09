//! File and range digests.
//!
//! Two distinct jobs, mirroring the TypeScript `util/checksum.ts`:
//!
//! - **Integrity against a known value** (`verify_file`): the user or provider
//!   supplied an expected digest, and a mismatch must fail the download.
//! - **Fingerprinting** (`hash_range`): no expected value exists, but recording
//!   what the bytes hashed to lets a later recovery pass detect silent rot.
//!
//! A fingerprint is not proof. Only a digest compared against an expected
//! value verifies anything.

use std::path::Path;

use md5::Md5;
use moth_core::{ChecksumAlgorithm, ChecksumSpec, EngineError, ErrorCode};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const BUFFER_SIZE: usize = 64 * 1024;

enum Hasher {
    Fast(crc32fast::Hasher),
    Md5(Md5),
    Sha1(Sha1),
    Sha256(Sha256),
    Sha512(Sha512),
}

impl Hasher {
    fn new(algorithm: ChecksumAlgorithm) -> Self {
        match algorithm {
            ChecksumAlgorithm::Fast => Self::Fast(crc32fast::Hasher::new()),
            ChecksumAlgorithm::Md5 => Self::Md5(Md5::new()),
            ChecksumAlgorithm::Sha1 => Self::Sha1(Sha1::new()),
            ChecksumAlgorithm::Sha256 => Self::Sha256(Sha256::new()),
            ChecksumAlgorithm::Sha512 => Self::Sha512(Sha512::new()),
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Fast(hasher) => hasher.update(data),
            Self::Md5(hasher) => hasher.update(data),
            Self::Sha1(hasher) => hasher.update(data),
            Self::Sha256(hasher) => hasher.update(data),
            Self::Sha512(hasher) => hasher.update(data),
        }
    }

    fn finish(self) -> String {
        match self {
            Self::Fast(hasher) => format!("{:08x}", hasher.finalize()),
            Self::Md5(hasher) => hex::encode(hasher.finalize()),
            Self::Sha1(hasher) => hex::encode(hasher.finalize()),
            Self::Sha256(hasher) => hex::encode(hasher.finalize()),
            Self::Sha512(hasher) => hex::encode(hasher.finalize()),
        }
    }
}

/// Digest of an in-memory buffer.
pub fn hash_bytes(data: &[u8], algorithm: ChecksumAlgorithm) -> String {
    let mut hasher = Hasher::new(algorithm);
    hasher.update(data);
    hasher.finish()
}

/// Digest of `[start, end]` (inclusive) in a file.
///
/// Reads through the file on disk rather than trusting anything in memory: the
/// point is to check what actually landed on the platter.
pub async fn hash_range(
    path: impl AsRef<Path>,
    start: u64,
    end: u64,
    algorithm: ChecksumAlgorithm,
) -> Result<String, EngineError> {
    if end < start {
        return Err(EngineError::new(
            ErrorCode::Internal,
            format!("Invalid checksum range: {start}..{end}"),
        ));
    }
    let mut file = tokio::fs::File::open(path.as_ref())
        .await
        .map_err(EngineError::from)?;
    file.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(EngineError::from)?;

    let mut hasher = Hasher::new(algorithm);
    let mut remaining = end - start + 1;
    let mut buffer = vec![0_u8; BUFFER_SIZE];
    while remaining > 0 {
        let want = usize::try_from(remaining.min(BUFFER_SIZE as u64)).unwrap_or(BUFFER_SIZE);
        let read = file.read(&mut buffer[..want]).await.map_err(EngineError::from)?;
        if read == 0 {
            return Err(EngineError::new(
                ErrorCode::FileIo,
                format!("File ended before the requested checksum range: {} bytes missing", remaining),
            ));
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    Ok(hasher.finish())
}

/// Digest of a whole file. A zero-length file is valid.
pub async fn hash_file(path: impl AsRef<Path>, algorithm: ChecksumAlgorithm) -> Result<String, EngineError> {
    let mut file = tokio::fs::File::open(path.as_ref())
        .await
        .map_err(EngineError::from)?;
    let mut hasher = Hasher::new(algorithm);
    let mut buffer = vec![0_u8; BUFFER_SIZE];
    loop {
        let read = file.read(&mut buffer).await.map_err(EngineError::from)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finish())
}

/// Case-insensitive hex comparison that tolerates surrounding whitespace.
/// A user pasting `A1B2...` from a website must match a lowercase digest.
pub fn digest_matches(actual: &str, expected: &str) -> bool {
    actual.trim().eq_ignore_ascii_case(expected.trim())
}

pub struct ChecksumVerification {
    pub ok: bool,
    pub algorithm: ChecksumAlgorithm,
    pub expected: String,
    pub actual: String,
}

/// Verifies a file against a caller-supplied digest and algorithm.
pub async fn verify_file(
    path: impl AsRef<Path>,
    spec: &ChecksumSpec,
) -> Result<ChecksumVerification, EngineError> {
    let actual = hash_file(path, spec.algorithm).await?;
    Ok(ChecksumVerification {
        ok: digest_matches(&actual, &spec.value),
        algorithm: spec.algorithm,
        expected: spec.value.clone(),
        actual,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_file(name: &str) -> PathBuf {
        let path = std::env::temp_dir()
            .join(format!("moth-checksum-{}-{name}", uuid::Uuid::new_v4()))
            .join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        path
    }

    #[test]
    fn known_digests_match_the_reference_vectors() {
        // "abc" vectors, standard for every algorithm here.
        assert_eq!(
            hash_bytes(b"abc", ChecksumAlgorithm::Sha256),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hash_bytes(b"abc", ChecksumAlgorithm::Md5),
            "900150983cd24fb0d6963f7d28e17f72"
        );
        assert_eq!(
            hash_bytes(b"abc", ChecksumAlgorithm::Sha1),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hash_bytes(b"", ChecksumAlgorithm::Sha256),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // CRC-32 of "abc" is well known.
        assert_eq!(hash_bytes(b"abc", ChecksumAlgorithm::Fast), "352441c2");
    }

    #[tokio::test]
    async fn range_digest_equals_whole_file_digest_when_the_range_is_the_file() {
        let path = temp_file("range.bin");
        let data: Vec<u8> = (0..10_000_u32).map(|value| value as u8).collect();
        tokio::fs::write(&path, &data).await.unwrap();

        let whole = hash_file(&path, ChecksumAlgorithm::Sha256).await.unwrap();
        let ranged = hash_range(&path, 0, data.len() as u64 - 1, ChecksumAlgorithm::Sha256)
            .await
            .unwrap();
        assert_eq!(whole, ranged);

        let slice = hash_range(&path, 100, 199, ChecksumAlgorithm::Sha256).await.unwrap();
        assert_eq!(slice, hash_bytes(&data[100..200], ChecksumAlgorithm::Sha256));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn a_range_past_the_end_of_the_file_fails() {
        let path = temp_file("short.bin");
        tokio::fs::write(&path, b"12345").await.unwrap();
        let error = hash_range(&path, 0, 9, ChecksumAlgorithm::Sha256)
            .await
            .expect_err("must fail");
        assert_eq!(error.code, ErrorCode::FileIo);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn digest_comparison_ignores_case_and_whitespace() {
        assert!(digest_matches("abc123", " ABC123 "));
        assert!(!digest_matches("abc123", "abc124"));
    }

    #[tokio::test]
    async fn verify_file_reports_mismatch_without_panicking() {
        let path = temp_file("verify.bin");
        tokio::fs::write(&path, b"def").await.unwrap();
        let spec = ChecksumSpec {
            algorithm: ChecksumAlgorithm::Sha256,
            value: hash_bytes(b"abc", ChecksumAlgorithm::Sha256),
        };
        let result = verify_file(&path, &spec).await.unwrap();
        assert!(!result.ok);
        assert_eq!(result.expected, spec.value);
        assert_eq!(result.actual, hash_bytes(b"def", ChecksumAlgorithm::Sha256));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
