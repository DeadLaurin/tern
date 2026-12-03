//! Safe path resolution, workspace containment, and capped regular-file reading.
//!
//! Ported from `internal/safepath`.

use std::fs::{self, File, Metadata};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

/// Errors returned by safe path resolution and capped file reads.
#[derive(Debug, Error)]
pub enum SafePathError {
    /// Target resolves outside the workspace root.
    #[error("path resolves outside workspace: {0}")]
    OutsideWorkspace(String),
    /// Direct symlink is disallowed or escapes the allowed root.
    #[error("symlink escapes workspace: {0}")]
    SymlinkEscape(String),
    /// Target is a directory, FIFO, socket, or device rather than a regular file.
    #[error("not a regular file: {0}")]
    NotRegularFile(String),
    /// File exceeds the configured maximum byte cap.
    #[error("file exceeds maximum allowed size: {0}")]
    FileTooLarge(String),
    /// Empty or invalid input path.
    #[error("invalid path: {0}")]
    InvalidPath(String),
    /// Underlying filesystem I/O error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Lexically cleans a path (removing `.` and collapsing `..` where possible)
/// without touching the filesystem.
pub fn clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Converts a path to an absolute, lexically cleaned path.
fn to_absolute(path: &Path) -> Result<PathBuf, SafePathError> {
    if path.as_os_str().is_empty() {
        return Err(SafePathError::InvalidPath("empty path".into()));
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(clean_path(&abs))
}

/// Resolves symlinks for `path` as far as existing filesystem ancestors allow,
/// then re-attaches any non-existent trailing path components.
///
/// This prevents bypassing containment checks by creating a file through a
/// symlinked parent directory.
pub fn resolve_with_ancestors(path: impl AsRef<Path>) -> Result<PathBuf, SafePathError> {
    let abs = to_absolute(path.as_ref())?;

    // Fast path: full path exists.
    if let Ok(resolved) = fs::canonicalize(&abs) {
        return Ok(clean_path(&resolved));
    }

    // Walk upward until we find the deepest existing ancestor.
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    loop {
        let Some(parent) = cur.parent() else {
            return Ok(abs);
        };
        if parent == cur {
            return Ok(abs);
        }
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        cur = parent;
        if let Ok(resolved) = fs::canonicalize(cur) {
            let mut result = clean_path(&resolved);
            for part in tail.into_iter().rev() {
                result.push(part);
            }
            return Ok(clean_path(&result));
        }
    }
}

/// Normalizes a path for prefix/equality comparisons, folding case on
/// case-insensitive platforms (macOS, Windows).
pub fn normalize_for_comparison(path: impl AsRef<Path>) -> String {
    let cleaned = clean_path(path.as_ref()).to_string_lossy().into_owned();
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        cleaned.to_lowercase()
    } else {
        cleaned
    }
}

fn is_path_within(root: &Path, candidate: &Path) -> bool {
    let mut n_root = normalize_for_comparison(root);
    let n_cand = normalize_for_comparison(candidate);
    if n_cand == n_root {
        return true;
    }
    let sep = std::path::MAIN_SEPARATOR;
    if !n_root.ends_with(sep) {
        n_root.push(sep);
    }
    n_cand.starts_with(&n_root)
}

/// Reports whether `candidate` is equal to or strictly inside `root`, resolving
/// symlinks up to the deepest existing ancestor on both paths.
pub fn is_contained(
    root: impl AsRef<Path>,
    candidate: impl AsRef<Path>,
) -> Result<bool, SafePathError> {
    if root.as_ref().as_os_str().is_empty() || candidate.as_ref().as_os_str().is_empty() {
        return Err(SafePathError::InvalidPath(
            "root and candidate are required".into(),
        ));
    }
    let res_root = resolve_with_ancestors(root)?;
    let res_cand = resolve_with_ancestors(candidate)?;
    Ok(is_path_within(&res_root, &res_cand))
}

/// Resolves `target` (relative or absolute) against `work_dir`, verifies via
/// deepest-ancestor symlink resolution that it stays inside `work_dir`, and
/// returns the resolved absolute path.
pub fn resolve_workspace_path(
    work_dir: impl AsRef<Path>,
    target: impl AsRef<Path>,
) -> Result<PathBuf, SafePathError> {
    let work_dir = work_dir.as_ref();
    let target = target.as_ref();
    if work_dir.as_os_str().is_empty() {
        return Err(SafePathError::InvalidPath(
            "workspace directory is empty".into(),
        ));
    }
    if target.as_os_str().is_empty() {
        return Err(SafePathError::InvalidPath("target path is empty".into()));
    }
    let res_root = resolve_with_ancestors(work_dir)?;
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        work_dir.join(target)
    };
    let res_target = resolve_with_ancestors(&joined)?;
    if !is_path_within(&res_root, &res_target) {
        return Err(SafePathError::OutsideWorkspace(
            target.display().to_string(),
        ));
    }
    Ok(res_target)
}

/// Resolves `target` within `work_dir`, rejects escaping symlinks (and direct
/// symlinks when `disallow_symlink` is true), verifies the target is a regular
/// file (never a FIFO, device, socket, or directory), and returns the resolved
/// path and metadata.
pub fn resolve_existing_regular_file(
    work_dir: impl AsRef<Path>,
    target: impl AsRef<Path>,
    disallow_symlink: bool,
) -> Result<(PathBuf, Metadata), SafePathError> {
    let work_dir = work_dir.as_ref();
    let target = target.as_ref();
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        work_dir.join(target)
    };
    if disallow_symlink {
        let lmeta = fs::symlink_metadata(&joined)?;
        if lmeta.file_type().is_symlink() {
            return Err(SafePathError::SymlinkEscape(target.display().to_string()));
        }
    }
    let resolved = resolve_workspace_path(work_dir, target)?;
    let meta = fs::metadata(&resolved)?;
    if !meta.file_type().is_file() {
        return Err(SafePathError::NotRegularFile(target.display().to_string()));
    }
    Ok((resolved, meta))
}

/// Opens `path` after verifying it is a regular file (re-checking via fstat on
/// the open handle to avoid TOCTOU swaps) and reads at most `max_bytes`.
///
/// Returns `(bytes, truncated)`. If `max_bytes == 0`, reads the full file.
/// If the file exceeds `max_bytes` and `allow_truncate` is false, returns
/// `SafePathError::FileTooLarge`.
pub fn read_regular_file_capped(
    path: impl AsRef<Path>,
    max_bytes: u64,
    allow_truncate: bool,
) -> Result<(Vec<u8>, bool), SafePathError> {
    let path = path.as_ref();
    let meta = fs::metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(SafePathError::NotRegularFile(path.display().to_string()));
    }
    if max_bytes > 0 && !allow_truncate && meta.len() > max_bytes {
        return Err(SafePathError::FileTooLarge(format!(
            "{} > {}",
            meta.len(),
            max_bytes
        )));
    }

    let mut file = File::open(path)?;
    let fmeta = file.metadata()?;
    if !fmeta.file_type().is_file() {
        return Err(SafePathError::NotRegularFile(path.display().to_string()));
    }

    if max_bytes == 0 {
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        return Ok((data, false));
    }

    let mut data = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut data)?;
    if (data.len() as u64) > max_bytes {
        if !allow_truncate {
            return Err(SafePathError::FileTooLarge(format!(
                "exceeds {} bytes",
                max_bytes
            )));
        }
        data.truncate(max_bytes as usize);
        return Ok((data, true));
    }
    Ok((data, false))
}

/// Resolves `target` inside `work_dir`, rejects escaping symlinks (and direct
/// symlinks when `disallow_symlink` is true), verifies regular file status, and
/// reads up to `max_bytes`.
pub fn read_workspace_file_capped(
    work_dir: impl AsRef<Path>,
    target: impl AsRef<Path>,
    max_bytes: u64,
    allow_truncate: bool,
    disallow_symlink: bool,
) -> Result<(Vec<u8>, bool), SafePathError> {
    let (resolved, _) = resolve_existing_regular_file(work_dir, target, disallow_symlink)?;
    read_regular_file_capped(resolved, max_bytes, allow_truncate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn blocks_traversal_and_symlink_escape() {
        let ws = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();

        let secret = outside.path().join("secret.txt");
        fs::write(&secret, b"topsecret").unwrap();

        let ok_file = ws.path().join("ok.txt");
        fs::write(&ok_file, b"hello").unwrap();
        assert!(resolve_workspace_path(ws.path(), "ok.txt").is_ok());

        // Relative .. escape fails.
        assert!(matches!(
            resolve_workspace_path(ws.path(), "../outside.txt"),
            Err(SafePathError::OutsideWorkspace(_))
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // Direct symlink to outside file fails.
            let link_file = ws.path().join("link.txt");
            symlink(&secret, &link_file).unwrap();
            assert!(matches!(
                resolve_workspace_path(ws.path(), "link.txt"),
                Err(SafePathError::OutsideWorkspace(_))
            ));

            // Symlinked directory pointing outside with non-existent child fails.
            let link_dir = ws.path().join("escape_dir");
            symlink(outside.path(), &link_dir).unwrap();
            assert!(matches!(
                resolve_workspace_path(ws.path(), "escape_dir/new_file.txt"),
                Err(SafePathError::OutsideWorkspace(_))
            ));
        }
    }

    #[test]
    fn reads_workspace_file_capped() {
        let ws = TempDir::new().unwrap();
        let p = ws.path().join("data.txt");
        fs::write(&p, b"0123456789").unwrap();

        assert!(matches!(
            read_workspace_file_capped(ws.path(), "data.txt", 5, false, true),
            Err(SafePathError::FileTooLarge(_))
        ));

        let (data, trunc) =
            read_workspace_file_capped(ws.path(), "data.txt", 5, true, true).unwrap();
        assert!(trunc);
        assert_eq!(data, b"01234");

        // Reject directories.
        assert!(matches!(
            read_workspace_file_capped(ws.path(), ".", 100, false, false),
            Err(SafePathError::NotRegularFile(_))
        ));
    }

    #[test]
    fn disallow_direct_symlink_inside_workspace() {
        let ws = TempDir::new().unwrap();
        let real = ws.path().join("real.txt");
        fs::write(&real, b"abc").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = ws.path().join("link.txt");
            symlink(&real, &link).unwrap();

            assert!(matches!(
                read_workspace_file_capped(ws.path(), "link.txt", 100, false, true),
                Err(SafePathError::SymlinkEscape(_))
            ));

            let (data, trunc) =
                read_workspace_file_capped(ws.path(), "link.txt", 100, false, false).unwrap();
            assert!(!trunc);
            assert_eq!(data, b"abc");
        }
    }
}
