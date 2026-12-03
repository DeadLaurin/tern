//! Hierarchical instruction files (`AGENTS.md`, `TERN.md`, `CLAUDE.md`).

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tern_safepath::{
    SafePathError, clean_path, read_regular_file_capped, read_workspace_file_capped,
};

use crate::error::ContextError;
use crate::util::resolve_dir;

/// Instruction file names recognized at every directory level, in the order in
/// which they are included. `CLAUDE.md` is a compatibility fallback for
/// repositories that already use Claude's convention.
pub const INSTRUCTION_FILE_NAMES: [&str; 3] = ["AGENTS.md", "TERN.md", "CLAUDE.md"];

/// Maximum number of bytes read from a single instruction file.
pub const MAX_INSTRUCTION_BYTES: u64 = 1 << 20;

/// Where a context file came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// Loaded from the global configuration directory.
    #[default]
    Global,
    /// Loaded from the workspace hierarchy.
    Project,
}

impl Scope {
    /// Stable lowercase identifier used in rendered labels.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One loaded `AGENTS.md` / `TERN.md` / `CLAUDE.md` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionFile {
    /// Absolute path of the file.
    pub path: PathBuf,
    /// Base file name (`AGENTS.md`, `TERN.md`, or `CLAUDE.md`).
    pub name: String,
    /// Absolute directory containing the file.
    pub dir: PathBuf,
    /// Origin of the file.
    pub scope: Scope,
    /// Raw file contents.
    pub content: String,
}

/// Loads global instructions and then every instruction file between the git
/// root and `work_dir`.
///
/// Files are returned outermost-first: global config, then the repository root,
/// then each nested directory down to `work_dir`. Later files therefore refine
/// or override earlier ones when rendered by [`format_instructions`].
///
/// Project files are read with workspace containment applied to their own
/// directory, so a symlink inside the workspace cannot pull in a file from
/// outside it. Non-regular files (FIFOs, devices) are rejected and reads are
/// capped at [`MAX_INSTRUCTION_BYTES`].
pub fn load_project_instructions(
    work_dir: impl AsRef<Path>,
    global_config_dir: Option<&Path>,
) -> Result<Vec<InstructionFile>, ContextError> {
    let work_dir = resolve_dir(work_dir)?;

    let info = fs::metadata(&work_dir).map_err(|err| {
        ContextError::io(format!("stat work directory {}", work_dir.display()), err)
    })?;
    if !info.is_dir() {
        return Err(ContextError::Invalid(format!(
            "work directory {} is not a directory",
            work_dir.display()
        )));
    }

    let mut files = Vec::new();
    let mut seen = HashSet::new();

    if let Some(global_dir) = global_config_dir {
        // A blank or unresolvable global config directory is not fatal.
        if let Ok(global_dir) = resolve_dir(global_dir) {
            for name in INSTRUCTION_FILE_NAMES {
                append_instruction_file(
                    &mut files,
                    &mut seen,
                    &global_dir.join(name),
                    Scope::Global,
                )?;
            }
        }
    }

    for dir in ancestor_dirs(&work_dir) {
        for name in INSTRUCTION_FILE_NAMES {
            append_instruction_file(&mut files, &mut seen, &dir.join(name), Scope::Project)?;
        }
    }

    Ok(files)
}

fn append_instruction_file(
    files: &mut Vec<InstructionFile>,
    seen: &mut HashSet<PathBuf>,
    path: &Path,
    scope: Scope,
) -> Result<(), ContextError> {
    let path = clean_path(path);
    if seen.contains(&path) {
        return Ok(());
    }

    let read = match scope {
        Scope::Project => {
            let dir = path.parent().unwrap_or_else(|| Path::new("."));
            let name = path.file_name().unwrap_or_default();
            read_workspace_file_capped(dir, name, MAX_INSTRUCTION_BYTES, false, false)
        }
        Scope::Global => read_regular_file_capped(&path, MAX_INSTRUCTION_BYTES, false),
    };

    let data = match read {
        Ok((data, _truncated)) => data,
        Err(SafePathError::Io(err)) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(ContextError::safepath(
                format!("read instruction file {}", path.display()),
                err,
            ));
        }
    };

    seen.insert(path.clone());
    files.push(InstructionFile {
        name: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        dir: path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
        path,
        scope,
        content: String::from_utf8_lossy(&data).into_owned(),
    });
    Ok(())
}

/// Renders instruction files for injection into the first user message.
///
/// The supplied order is preserved (outermost first) so the repository's own
/// hierarchy is not flattened. Blank files are skipped, and an empty input or
/// all-blank input yields an empty string so callers never emit an empty
/// section.
pub fn format_instructions(files: &[InstructionFile]) -> String {
    let mut entries = Vec::new();
    for file in files {
        let content = file.content.trim();
        if content.is_empty() {
            continue;
        }

        let label = if file.path.as_os_str().is_empty() {
            file.name.clone()
        } else {
            file.path.display().to_string()
        };
        entries.push((format!("{label} ({})", file.scope), content.to_string()));
    }
    if entries.is_empty() {
        return String::new();
    }

    let mut out = String::from("# Project Instructions\n\n");
    out.push_str("These instruction files are listed from outermost to innermost. ");
    out.push_str("Later files refine and take precedence over earlier ones when they conflict.\n");

    for (label, content) in entries {
        out.push_str("\n## ");
        out.push_str(&label);
        out.push_str("\n\n");
        out.push_str(&content);
        out.push('\n');
    }
    out
}

/// Returns `work_dir` and its ancestors up to and including the git root, or
/// the filesystem root when `work_dir` is not inside a git repository.
///
/// The result is ordered root-to-leaf.
pub fn ancestor_dirs(work_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut dir = clean_path(work_dir);
    loop {
        dirs.push(dir.clone());
        if fs::metadata(dir.join(".git")).is_ok() {
            break;
        }
        let Some(parent) = dir.parent() else {
            break;
        };
        if parent == dir {
            break;
        }
        dir = parent.to_path_buf();
    }
    dirs.reverse();
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    use crate::testutil::{must_index, write_test_file};

    #[test]
    fn loads_hierarchy_outermost_first() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join(".git")).unwrap();

        let global = TempDir::new().unwrap();
        write_test_file(&global.path().join("AGENTS.md"), "global agents\n");
        write_test_file(&global.path().join("TERN.md"), "global tern\n");

        write_test_file(&root.path().join("AGENTS.md"), "root agents\n");
        write_test_file(&root.path().join("TERN.md"), "root tern\n");
        write_test_file(&root.path().join("sub/AGENTS.md"), "sub agents\n");
        write_test_file(&root.path().join("sub/deep/TERN.md"), "deep tern\n");

        let work_dir = root.path().join("sub/deep");
        let files = load_project_instructions(&work_dir, Some(global.path())).unwrap();

        let want_paths = [
            global.path().join("AGENTS.md"),
            global.path().join("TERN.md"),
            root.path().join("AGENTS.md"),
            root.path().join("TERN.md"),
            root.path().join("sub/AGENTS.md"),
            root.path().join("sub/deep/TERN.md"),
        ];
        let want_scopes = [
            Scope::Global,
            Scope::Global,
            Scope::Project,
            Scope::Project,
            Scope::Project,
            Scope::Project,
        ];

        assert_eq!(files.len(), want_paths.len(), "{files:#?}");
        for (index, file) in files.iter().enumerate() {
            assert_eq!(file.path, want_paths[index]);
            assert_eq!(file.scope, want_scopes[index]);
            assert_eq!(file.dir, want_paths[index].parent().unwrap());
            assert_eq!(
                file.name,
                want_paths[index].file_name().unwrap().to_string_lossy()
            );
            assert!(!file.content.trim().is_empty());
        }

        let formatted = format_instructions(&files);
        assert!(!formatted.is_empty());
        let mut last = None;
        for needle in [
            "global agents",
            "global tern",
            "root agents",
            "root tern",
            "sub agents",
            "deep tern",
        ] {
            let index = must_index(&formatted, needle);
            if let Some(last) = last {
                assert!(index > last, "instruction {needle} out of order");
            }
            last = Some(index);
        }
        must_index(&formatted, "# Project Instructions");
        must_index(&formatted, "(global)");
        must_index(&formatted, "(project)");
        assert_eq!(format_instructions(&files), formatted, "not deterministic");

        let again = load_project_instructions(&work_dir, Some(global.path())).unwrap();
        assert_eq!(format_instructions(&again), formatted);
    }

    #[test]
    fn loads_outside_git_repository() {
        let root = TempDir::new().unwrap();
        write_test_file(&root.path().join("AGENTS.md"), "outer agents\n");
        write_test_file(&root.path().join("child/TERN.md"), "inner tern\n");

        let files = load_project_instructions(root.path().join("child"), None).unwrap();
        assert!(files.len() >= 2, "{files:#?}");

        let outer = files
            .iter()
            .position(|f| f.path == root.path().join("AGENTS.md"));
        let inner = files
            .iter()
            .position(|f| f.path == root.path().join("child/TERN.md"));
        let (outer, inner) = (outer.expect("outer"), inner.expect("inner"));
        assert!(outer < inner, "outer {outer} must precede inner {inner}");
        assert_eq!(
            files.last().unwrap().path,
            root.path().join("child/TERN.md")
        );
    }

    #[test]
    fn reports_missing_work_dir_and_formats_empty_input() {
        let missing = TempDir::new().unwrap().path().join("does-not-exist");
        let err = load_project_instructions(&missing, None).unwrap_err();
        assert!(matches!(err, ContextError::Io { .. }), "{err:?}");

        assert_eq!(format_instructions(&[]), "");
        let blank = InstructionFile {
            path: PathBuf::from("x/AGENTS.md"),
            name: "AGENTS.md".into(),
            dir: PathBuf::from("x"),
            scope: Scope::Project,
            content: "  \n\t".into(),
        };
        assert_eq!(format_instructions(&[blank]), "");
    }

    #[test]
    fn ignores_blank_global_dir_and_duplicates() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join(".git")).unwrap();
        write_test_file(&root.path().join("AGENTS.md"), "root agents\n");

        let files = load_project_instructions(root.path(), Some(Path::new("  "))).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].scope, Scope::Project);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_escaping_symlink() {
        use std::os::unix::fs::symlink;
        use tern_safepath::SafePathError;

        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join(".git")).unwrap();
        let outside = TempDir::new().unwrap().path().join("outside.md");
        write_test_file(&outside, "secret instructions\n");
        if symlink(&outside, root.path().join("AGENTS.md")).is_err() {
            return;
        }

        let err = load_project_instructions(root.path(), None).unwrap_err();
        assert!(
            matches!(
                err.safe_path_error(),
                Some(SafePathError::OutsideWorkspace(_) | SafePathError::SymlinkEscape(_))
            ),
            "{err:?}"
        );
        assert!(err.is_containment_error());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_fifo() {
        use tern_safepath::SafePathError;

        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join(".git")).unwrap();
        let fifo = root.path().join("AGENTS.md");
        let created = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !created {
            return;
        }

        let err = load_project_instructions(root.path(), None).unwrap_err();
        assert!(
            matches!(
                err.safe_path_error(),
                Some(SafePathError::NotRegularFile(_))
            ),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_oversized_instruction_file() {
        use tern_safepath::SafePathError;

        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join(".git")).unwrap();
        write_test_file(
            &root.path().join("AGENTS.md"),
            &"x".repeat(MAX_INSTRUCTION_BYTES as usize + 1),
        );

        let err = load_project_instructions(root.path(), None).unwrap_err();
        assert!(
            matches!(err.safe_path_error(), Some(SafePathError::FileTooLarge(_))),
            "{err:?}"
        );
    }
}
