//! Small path helpers shared by the context loaders.

use std::path::{MAIN_SEPARATOR, Path, PathBuf};

use tern_safepath::{clean_path, normalize_for_comparison};

use crate::error::ContextError;

/// Returns an absolute, lexically cleaned directory path, defaulting to the
/// current working directory when `dir` is empty.
pub(crate) fn resolve_dir(dir: impl AsRef<Path>) -> Result<PathBuf, ContextError> {
    let raw = dir.as_ref();
    let base = if is_blank(raw) {
        std::env::current_dir()
            .map_err(|err| ContextError::io("determine working directory", err))?
    } else {
        raw.to_path_buf()
    };

    let absolute = if base.is_absolute() {
        base
    } else {
        std::env::current_dir()
            .map_err(|err| ContextError::io("determine working directory", err))?
            .join(base)
    };
    Ok(clean_path(&absolute))
}

/// Reports whether a path is empty or only whitespace.
pub(crate) fn is_blank(path: &Path) -> bool {
    path.as_os_str().is_empty() || path.to_string_lossy().trim().is_empty()
}

/// Reports whether `path` is equal to or nested inside `parent`, comparing
/// lexically and case-insensitively on case-insensitive platforms.
pub(crate) fn is_path_inside(path: &Path, parent: &Path) -> bool {
    if is_blank(path) || is_blank(parent) {
        return false;
    }
    let candidate = normalize_for_comparison(path);
    let mut root = normalize_for_comparison(parent);
    if candidate == root {
        return true;
    }
    if !root.ends_with(MAIN_SEPARATOR) {
        root.push(MAIN_SEPARATOR);
    }
    candidate.starts_with(&root)
}

/// Renders a relative path with `/` separators for stable, platform-neutral
/// output.
pub(crate) fn to_slash(path: &Path) -> String {
    let text = path.to_string_lossy();
    if MAIN_SEPARATOR == '/' {
        text.into_owned()
    } else {
        text.replace(MAIN_SEPARATOR, "/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_inside_is_lexical_and_prefix_safe() {
        let root = Path::new("/work/repo");
        assert!(is_path_inside(Path::new("/work/repo"), root));
        assert!(is_path_inside(Path::new("/work/repo/src/main.rs"), root));
        assert!(!is_path_inside(Path::new("/work/repository"), root));
        assert!(!is_path_inside(Path::new("/work"), root));
        assert!(!is_path_inside(Path::new(""), root));
        assert!(!is_path_inside(Path::new("/work/repo"), Path::new("")));
    }

    #[test]
    fn blank_paths_are_recognized() {
        assert!(is_blank(Path::new("")));
        assert!(is_blank(Path::new("   ")));
        assert!(!is_blank(Path::new(" /tmp ")));
    }

    #[test]
    fn resolve_dir_defaults_to_cwd() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(resolve_dir("").unwrap(), clean_path(&cwd));
        assert_eq!(resolve_dir(".").unwrap(), clean_path(&cwd));
    }
}
