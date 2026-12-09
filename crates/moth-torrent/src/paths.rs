//! Path containment helpers.
//!
//! Torrent names and sub-folders are remote-controlled input. Nothing derived
//! from them may resolve outside the engine's managed download directory.

use std::path::{Component, Path, PathBuf};

use crate::error::TorrentError;

/// Resolve `relative` under `root`, rejecting absolute paths and `..`.
///
/// The result is lexical: symlinks are handled separately by the caller with
/// [`ensure_contained`] once the directory exists.
pub fn resolve_within(root: &Path, relative: impl AsRef<Path>) -> Result<PathBuf, TorrentError> {
    let relative = relative.as_ref();
    let mut normalized = PathBuf::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(TorrentError::PathEscape(relative.display().to_string()));
            }
        }
    }
    let resolved = root.join(&normalized);
    if !resolved.starts_with(root) {
        return Err(TorrentError::PathEscape(relative.display().to_string()));
    }
    Ok(resolved)
}

/// Verify that an existing path really lives under `root`, following links.
pub fn ensure_contained(root: &Path, path: &Path) -> Result<(), TorrentError> {
    let root = std::fs::canonicalize(root)?;
    let path = std::fs::canonicalize(path)?;
    if !path.starts_with(&root) {
        return Err(TorrentError::PathEscape(path.display().to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_nested_relative_paths() {
        let root = Path::new("downloads");
        assert_eq!(resolve_within(root, "job").unwrap(), root.join("job"));
        assert_eq!(
            resolve_within(root, "job/sub").unwrap(),
            root.join("job").join("sub")
        );
        assert_eq!(resolve_within(root, ".").unwrap(), root);
        assert_eq!(resolve_within(root, "").unwrap(), root);
        assert_eq!(
            resolve_within(root, "job/./sub").unwrap(),
            root.join("job").join("sub")
        );
    }

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        let root = Path::new("downloads");
        assert!(resolve_within(root, "../escape").is_err());
        assert!(resolve_within(root, "job/../../escape").is_err());
        assert!(resolve_within(root, "/absolute").is_err());
        #[cfg(windows)]
        {
            assert!(resolve_within(root, r"C:\absolute").is_err());
            assert!(resolve_within(root, r"\rooted").is_err());
        }
    }

    #[test]
    fn rejects_symlink_that_leaves_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let link = root.path().join("link");
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_dir(outside.path(), &link).is_ok();
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(outside.path(), &link).is_ok();
        // Creating symlinks can require privileges (Windows developer mode);
        // only assert the containment check when the link was created.
        if created {
            assert!(ensure_contained(root.path(), &link).is_err());
            assert!(ensure_contained(root.path(), &root.path().join("link")).is_err());
        }
    }
}
