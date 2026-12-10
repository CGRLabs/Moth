//! Filesystem helpers with hard containment guarantees.
//!
//! Everything this crate writes goes through [`resolve_within`]: a helper
//! archive, a downloaded binary, a transcoded file. A path that escapes its
//! configured root is an internal error, never a silent write elsewhere.

use std::path::{Component, Path, PathBuf};

use moth_core::{EngineError, ErrorCode};

/// Lexically normalises a path: removes `.` segments and folds `..` where it
/// can, without touching the filesystem (the target may not exist yet).
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_path(path)
    } else {
        match std::env::current_dir() {
            Ok(cwd) => normalize_path(&cwd.join(path)),
            Err(_) => normalize_path(path),
        }
    }
}

#[cfg(windows)]
fn component_eq(a: &Component<'_>, b: &Component<'_>) -> bool {
    a.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
}

#[cfg(not(windows))]
fn component_eq(a: &Component<'_>, b: &Component<'_>) -> bool {
    a == b
}

fn starts_with_components(base: &Path, candidate: &Path) -> bool {
    let mut base_components = base.components();
    for component in candidate.components() {
        match base_components.next() {
            Some(expected) if component_eq(&expected, &component) => {}
            Some(_) => return false,
            None => return true,
        }
    }
    base_components.next().is_none()
}

/// `true` when `child` is `parent` or lives underneath it.
///
/// Comparison is lexical and, on Windows, case-insensitive component by
/// component, so `C:\Work` and `c:\work\media.mp4` agree.
pub fn is_within(parent: &Path, child: &Path) -> bool {
    let parent = absolute(parent);
    let child = absolute(child);
    starts_with_components(&parent, &child)
}

/// Resolves `child` against `root` and refuses anything that escapes it.
///
/// Returns the normalised absolute path. An absolute `child` replaces the
/// root, so it is contained only when it genuinely points inside.
pub fn resolve_within(root: &Path, child: impl AsRef<Path>) -> Result<PathBuf, EngineError> {
    let root = absolute(root);
    let target = normalize_path(&root.join(child.as_ref()));
    if !starts_with_components(&root, &target) {
        return Err(EngineError::new(
            ErrorCode::Internal,
            format!(
                "Refusing to write outside the configured directory: {}",
                target.display()
            ),
        ));
    }
    Ok(target)
}

/// Strips directory components, illegal characters and Windows-reserved
/// names from an untrusted file name. Mirrors the TypeScript `sanitizeFilename`.
pub fn sanitize_filename(raw: &str, fallback: &str) -> String {
    // Defeat traversal and drive/UNC prefixes outright.
    let mut name = raw;
    let bytes = name.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        name = &name[2..];
    }
    let name = name.rsplit(['\\', '/']).next().unwrap_or(name).to_string();

    let mut cleaned = String::with_capacity(name.len());
    for ch in name.chars() {
        let illegal =
            ch <= '\u{1f}' || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\' | '/');
        cleaned.push(if illegal { '_' } else { ch });
    }
    let trimmed = cleaned.trim_end_matches(['.', ' ']);
    let trimmed = trimmed.trim_start_matches('.');
    let trimmed = trimmed.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }

    let upper = trimmed.to_ascii_uppercase();
    let stem = upper.split('.').next().unwrap_or("");
    let reserved = matches!(stem, "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0');
    let mut result = if reserved {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    };

    if result.chars().count() > 240 {
        let dot = result.rfind('.');
        let ext = match dot {
            Some(index) if result.len() - index <= 12 => result[index..].to_string(),
            _ => String::new(),
        };
        let stem: String = result.chars().take(200).collect();
        result = format!("{stem}{ext}");
    }
    result
}

/// Creates a directory (and parents), mapping I/O errors to `FILE_IO`.
pub async fn ensure_dir(path: &Path) -> Result<(), EngineError> {
    tokio::fs::create_dir_all(path)
        .await
        .map_err(EngineError::from)
}

/// Atomically replaces `destination` with `staged`, falling back to a copy
/// when the two are on different filesystems.
pub async fn promote_staged(
    staged: &Path,
    destination: &Path,
    overwrite: bool,
) -> Result<(), EngineError> {
    if overwrite {
        match tokio::fs::remove_file(destination).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(EngineError::from(error)),
        }
    }
    match tokio::fs::rename(staged, destination).await {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            // Cross-device moves (EXDEV) cannot rename; copy then unlink.
            tokio::fs::copy(staged, destination)
                .await
                .map_err(|copy_error| EngineError::from(copy_error).with_source(rename_error))?;
            let _ = tokio::fs::remove_file(staged).await;
            Ok(())
        }
    }
}

/// Best-effort executable bit; Windows ignores it harmlessly.
pub async fn make_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = tokio::fs::metadata(path).await {
            let mut permissions = metadata.permissions();
            permissions.set_mode(permissions.mode() | 0o111);
            if let Err(error) = tokio::fs::set_permissions(path, permissions).await {
                tracing::warn!(path = %path.display(), %error, "Could not set the executable bit on a helper");
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// `true` when the path exists (any file type).
pub async fn path_exists(path: &Path) -> bool {
    tokio::fs::try_exists(path).await.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(r"C:\work\moth")
        } else {
            PathBuf::from("/work/moth")
        }
    }

    #[test]
    fn accepts_paths_inside_the_root() {
        let root = base();
        assert_eq!(
            resolve_within(&root, "bin/yt-dlp.exe").unwrap(),
            root.join("bin").join("yt-dlp.exe")
        );
        assert_eq!(resolve_within(&root, ".").unwrap(), root);
    }

    #[test]
    fn refuses_traversal_and_absolute_escapes() {
        let root = base();
        assert!(resolve_within(&root, "../evil").is_err());
        assert!(resolve_within(&root, "bin/../../evil").is_err());
        let outside = if cfg!(windows) {
            PathBuf::from(r"D:\elsewhere")
        } else {
            PathBuf::from("/elsewhere")
        };
        assert!(resolve_within(&root, outside).is_err());
    }

    #[test]
    fn containment_is_component_wise_not_prefix_text() {
        let root = base();
        assert!(is_within(&root, &root.join("child")));
        assert!(is_within(&root, &root));
        assert!(!is_within(&root, &root.with_file_name("moth-other")));
    }

    #[cfg(windows)]
    #[test]
    fn containment_is_case_insensitive_on_windows() {
        assert!(is_within(
            Path::new(r"C:\Work\Moth"),
            Path::new(r"c:\work\moth\bin\file.exe")
        ));
    }

    #[test]
    fn sanitizes_untrusted_names() {
        assert_eq!(sanitize_filename("../../etc/passwd", "download"), "passwd");
        assert_eq!(
            sanitize_filename("C:\\Windows\\evil.exe", "download"),
            "evil.exe"
        );
        assert_eq!(
            sanitize_filename("a<b>c:d\"e|f?g*h", "download"),
            "a_b_c_d_e_f_g_h"
        );
        assert_eq!(sanitize_filename("   ...   ", "download"), "download");
        assert_eq!(sanitize_filename("CON.txt", "download"), "_CON.txt");
        assert_eq!(sanitize_filename("clip.mp4", "download"), "clip.mp4");
    }
}
