//! Artwork handling: signature sniffing, size limits and content-addressed
//! storage.
//!
//! Artwork arrives from three places - an embedded tag, a page's OpenGraph
//! image, or a user picking a file - and all three are untrusted. Two rules
//! follow:
//!
//! 1. **Never trust a declared MIME type.** A tag can claim `image/png` while
//!    carrying anything, and those bytes end up embedded in a media file. The
//!    magic bytes are the only authority.
//! 2. **Never store at a path derived from input.** The filename comes from a
//!    hash of the content, so a hostile string cannot escape the artwork
//!    directory or overwrite an unrelated file.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{MediaError, MediaResult};
use crate::types::ArtworkMime;

/// Anything larger is almost certainly not a cover image.
pub const MAX_ARTWORK_BYTES: usize = 5 * 1024 * 1024;

const PNG_SIGNATURE: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
const JPEG_SIGNATURE: &[u8] = &[0xff, 0xd8, 0xff];
const GIF_SIGNATURE: &[u8] = b"GIF8";
const RIFF_SIGNATURE: &[u8] = b"RIFF";

/// Identifies an image from its leading bytes.
///
/// WebP is `RIFF` + 4 bytes + `WEBP`, so the RIFF signature alone is not
/// enough - a plain WAV container would be misidentified.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<ArtworkMime> {
    if bytes.starts_with(PNG_SIGNATURE) {
        return Some(ArtworkMime::Png);
    }
    if bytes.starts_with(JPEG_SIGNATURE) {
        return Some(ArtworkMime::Jpeg);
    }
    if bytes.starts_with(GIF_SIGNATURE) {
        return Some(ArtworkMime::Gif);
    }
    if bytes.len() >= 12
        && bytes.starts_with(RIFF_SIGNATURE)
        && &bytes[8..12] == b"WEBP"
    {
        return Some(ArtworkMime::Webp);
    }
    None
}

/// Validates an image for embedding: size limit first, then magic bytes.
pub fn validate_artwork(bytes: &[u8]) -> MediaResult<ArtworkMime> {
    if bytes.len() > MAX_ARTWORK_BYTES {
        return Err(MediaError::ArtworkTooLarge {
            bytes: bytes.len(),
            limit: MAX_ARTWORK_BYTES,
        });
    }
    sniff_image_mime(bytes).ok_or(MediaError::UnsupportedArtwork)
}

/// Artwork persisted on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredArtwork {
    /// Absolute path inside the artwork directory.
    pub path: PathBuf,
    pub mime: ArtworkMime,
    pub bytes: usize,
}

/// Stores artwork under `dir`, named by a hash of its content.
///
/// Content addressing means the same image is stored once no matter how many
/// downloads reference it, and the on-disk name can never be influenced by a
/// filename, a URL or a tag.
///
/// `Ok(None)` means the bytes were rejected (not an image, or too large); an
/// [`Err`] means the directory or file could not be written.
pub fn store_artwork(bytes: &[u8], dir: &Path) -> MediaResult<Option<StoredArtwork>> {
    let mime = match validate_artwork(bytes) {
        Ok(mime) => mime,
        Err(MediaError::ArtworkTooLarge { .. } | MediaError::UnsupportedArtwork) => return Ok(None),
        Err(other) => return Err(other),
    };

    let digest = Sha256::digest(bytes);
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let name = format!("{}.{}", &hex[..32], mime.extension());

    std::fs::create_dir_all(dir)?;
    let path = dir.join(name);
    std::fs::write(&path, bytes)?;

    Ok(Some(StoredArtwork {
        path,
        mime,
        bytes: bytes.len(),
    }))
}

/// Removes stored artwork. Missing files are not an error.
pub fn remove_artwork(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_each_signature() {
        assert_eq!(
            sniff_image_mime(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
            Some(ArtworkMime::Png)
        );
        assert_eq!(
            sniff_image_mime(&[0xff, 0xd8, 0xff, 0xe0]),
            Some(ArtworkMime::Jpeg)
        );
        assert_eq!(sniff_image_mime(b"GIF89a"), Some(ArtworkMime::Gif));
        assert_eq!(
            sniff_image_mime(b"RIFF\x00\x00\x00\x00WEBP"),
            Some(ArtworkMime::Webp)
        );
    }

    #[test]
    fn rejects_lookalikes() {
        // A WAV file is RIFF too, but not WebP.
        assert_eq!(sniff_image_mime(b"RIFF\x00\x00\x00\x00WAVE"), None);
        // An executable that merely claims to be a PNG.
        assert_eq!(sniff_image_mime(&[0x4d, 0x5a, 0x90, 0x00]), None);
        assert_eq!(sniff_image_mime(&[]), None);
        assert_eq!(sniff_image_mime(&[0x89]), None);
    }

    #[test]
    fn validates_size_and_signature() {
        let png = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1];
        assert!(matches!(
            validate_artwork(&png),
            Ok(ArtworkMime::Png)
        ));

        let huge = vec![0u8; MAX_ARTWORK_BYTES + 1];
        assert!(matches!(
            validate_artwork(&huge),
            Err(MediaError::ArtworkTooLarge { .. })
        ));
        assert!(matches!(
            validate_artwork(&[0x4d, 0x5a]),
            Err(MediaError::UnsupportedArtwork)
        ));
        assert!(matches!(
            validate_artwork(&[]),
            Err(MediaError::UnsupportedArtwork)
        ));
    }

    #[test]
    fn stores_content_addressed_once() {
        let dir = std::env::temp_dir().join(format!("moth-art-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let png = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 7, 8, 9];

        let first = store_artwork(&png, &dir).unwrap().unwrap();
        let second = store_artwork(&png, &dir).unwrap().unwrap();
        assert_eq!(first.path, second.path);
        assert_eq!(first.mime, ArtworkMime::Png);
        assert!(first.path.starts_with(&dir));
        assert!(
            first
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(".png")
        );
        assert_eq!(std::fs::read(&first.path).unwrap(), png);

        // Rejections are Ok(None), not errors.
        assert!(store_artwork(&[0x4d, 0x5a], &dir).unwrap().is_none());
        assert!(
            store_artwork(&vec![0u8; MAX_ARTWORK_BYTES + 1], &dir)
                .unwrap()
                .is_none()
        );

        remove_artwork(&first.path).unwrap();
        remove_artwork(&first.path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
