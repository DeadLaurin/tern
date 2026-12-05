//! Persistent project memory: small markdown notes kept across sessions.
//!
//! Memories live in two places: `<global_config_dir>/memory/` for notes shared
//! by every workspace, and `<work_dir>/.tern/memory/` for notes that belong to
//! one project. Both directories are scanned on every [`list_memories`] call;
//! a project note overrides a global note with the same name.
//!
//! Only single, sanitized `.md` file names are ever touched, so a memory name
//! can never address a path outside its memory directory.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tern_safepath::{read_regular_file_capped, read_workspace_file_capped};

use crate::agents::Scope;
use crate::error::ContextError;
use crate::util::resolve_dir;

/// Directory name used for memories, both globally and under `.tern`.
pub const MEMORY_DIR_NAME: &str = "memory";

/// Maximum bytes read from a single memory file.
pub const MAX_MEMORY_BYTES: u64 = 64 * 1024;

/// Maximum bytes in a rendered `<project-memory>` block.
pub const MAX_TOTAL_MEMORY_BYTES: usize = 256 * 1024;

/// File extension of memory files.
const MEMORY_EXTENSION: &str = "md";

/// One loaded memory note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    /// Sanitized memory name, without the `.md` extension.
    pub name: String,
    /// Raw markdown contents.
    pub content: String,
    /// Absolute path of the backing file.
    pub path: PathBuf,
    /// Origin of the memory.
    pub scope: Scope,
}

/// Validates and normalizes a memory name.
///
/// Surrounding whitespace and a trailing `.md` are stripped, and the result must
/// be non-empty and made up exclusively of `[A-Za-z0-9_-]`. Anything else,
/// including path separators and `.`/`..`, is rejected so a name can never
/// escape its memory directory.
pub fn sanitize_memory_name(name: &str) -> Result<String, ContextError> {
    let trimmed = name.trim();
    let stem = trimmed
        .strip_suffix(".md")
        .or_else(|| trimmed.strip_suffix(".MD"))
        .unwrap_or(trimmed);

    if stem.is_empty() {
        return Err(ContextError::Invalid(
            "memory name must not be empty".to_string(),
        ));
    }
    if stem == "." || stem == ".." {
        return Err(ContextError::Invalid(format!(
            "invalid memory name {stem:?}: relative path segments are not allowed"
        )));
    }
    if !stem
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(ContextError::Invalid(format!(
            "invalid memory name {stem:?}: only letters, digits, '_' and '-' are allowed"
        )));
    }
    Ok(stem.to_string())
}

/// Directory holding memories for `scope`, or `None` for a global scope when no
/// global configuration directory was provided.
fn memory_dir(work_dir: &Path, global_config_dir: Option<&Path>, scope: Scope) -> Option<PathBuf> {
    match scope {
        Scope::Project => Some(work_dir.join(".tern").join(MEMORY_DIR_NAME)),
        Scope::Global => global_config_dir.map(|dir| dir.join(MEMORY_DIR_NAME)),
    }
}

/// Path of the memory file for an already-sanitized `name`.
fn memory_file(
    work_dir: &Path,
    global_config_dir: Option<&Path>,
    scope: Scope,
    name: &str,
) -> Result<PathBuf, ContextError> {
    let dir = memory_dir(work_dir, global_config_dir, scope).ok_or_else(|| {
        ContextError::Invalid(format!(
            "global memory directory is required to access {name:?}"
        ))
    })?;
    Ok(dir.join(format!("{name}.{MEMORY_EXTENSION}")))
}

/// Workspace-relative path of a project memory file, for safe reads.
fn project_memory_rel_path(name: &str) -> String {
    format!(".tern/{MEMORY_DIR_NAME}/{name}.{MEMORY_EXTENSION}")
}

/// Reads one memory file, choosing the safe-path helper that matches `scope`.
fn read_memory_file(work_dir: &Path, path: &Path, scope: Scope) -> Option<String> {
    let buffer = match scope {
        Scope::Project => {
            let name = path.file_stem()?.to_str()?;
            let (data, _truncated) = read_workspace_file_capped(
                work_dir,
                project_memory_rel_path(name),
                MAX_MEMORY_BYTES,
                true,
                false,
            )
            .ok()?;
            data
        }
        Scope::Global => {
            let (data, _truncated) = read_regular_file_capped(path, MAX_MEMORY_BYTES, true).ok()?;
            data
        }
    };
    Some(String::from_utf8_lossy(&buffer).into_owned())
}

/// Scans one memory directory, mapping sanitized names to entries.
///
/// A missing directory is not an error: it simply contributes no memories.
/// Files whose names do not survive [`sanitize_memory_name`] are skipped.
fn scan_memories(
    work_dir: &Path,
    dir: Option<&Path>,
    scope: Scope,
    out: &mut BTreeMap<String, MemoryEntry>,
) {
    let Some(dir) = dir else {
        return;
    };
    if !dir.is_dir() {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };

    let mut names = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        if !entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(stem) = file_name.strip_suffix(&format!(".{MEMORY_EXTENSION}")) else {
            continue;
        };
        let Ok(name) = sanitize_memory_name(stem) else {
            continue;
        };
        names.push(name);
    }

    names.sort();
    for name in names {
        let path = dir.join(format!("{name}.{MEMORY_EXTENSION}"));
        let Some(content) = read_memory_file(work_dir, &path, scope) else {
            continue;
        };
        out.insert(
            name.clone(),
            MemoryEntry {
                name,
                content,
                path,
                scope,
            },
        );
    }
}

/// Loads every memory, sorted by name.
///
/// Global memories are read first, then project memories, which override
/// global ones with the same name. Missing directories yield an empty list.
pub fn list_memories(
    work_dir: &Path,
    global_config_dir: Option<&Path>,
) -> Result<Vec<MemoryEntry>, ContextError> {
    let work_dir = resolve_dir(work_dir)?;
    let global_dir = global_config_dir.map(resolve_dir).transpose()?;

    let mut memories = BTreeMap::new();
    scan_memories(
        &work_dir,
        memory_dir(&work_dir, global_dir.as_deref(), Scope::Global).as_deref(),
        Scope::Global,
        &mut memories,
    );
    // Project memories are scanned second so they override global ones.
    scan_memories(
        &work_dir,
        memory_dir(&work_dir, global_dir.as_deref(), Scope::Project).as_deref(),
        Scope::Project,
        &mut memories,
    );

    Ok(memories.into_values().collect())
}

/// Loads a single memory by name, preferring the project scope.
pub fn load_memory(
    work_dir: &Path,
    global_config_dir: Option<&Path>,
    name: &str,
) -> Result<MemoryEntry, ContextError> {
    let name = sanitize_memory_name(name)?;
    let entries = list_memories(work_dir, global_config_dir)?;
    entries
        .into_iter()
        .find(|entry| entry.name == name)
        .ok_or_else(|| ContextError::Invalid(format!("memory not found: {name:?}")))
}

/// Writes `content` to `<name>.md` in `scope`, creating the directory if needed.
pub fn save_memory(
    work_dir: &Path,
    global_config_dir: Option<&Path>,
    scope: Scope,
    name: &str,
    content: &str,
) -> Result<MemoryEntry, ContextError> {
    let name = sanitize_memory_name(name)?;
    let work_dir = resolve_dir(work_dir)?;
    let global_dir = global_config_dir.map(resolve_dir).transpose()?;
    let path = memory_file(&work_dir, global_dir.as_deref(), scope, &name)?;

    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|err| {
            ContextError::io(format!("create memory directory {}", dir.display()), err)
        })?;
    }
    fs::write(&path, content)
        .map_err(|err| ContextError::io(format!("write memory {}", path.display()), err))?;

    Ok(MemoryEntry {
        name,
        content: content.to_string(),
        path,
        scope,
    })
}

/// Deletes `<name>.md` in `scope`.
///
/// Returns `true` when a file was removed and `false` when it did not exist.
pub fn delete_memory(
    work_dir: &Path,
    global_config_dir: Option<&Path>,
    scope: Scope,
    name: &str,
) -> Result<bool, ContextError> {
    let name = sanitize_memory_name(name)?;
    let work_dir = resolve_dir(work_dir)?;
    let global_dir = global_config_dir.map(resolve_dir).transpose()?;
    let path = memory_file(&work_dir, global_dir.as_deref(), scope, &name)?;

    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ContextError::io(
            format!("delete memory {}", path.display()),
            err,
        )),
    }
}

/// Renders memories as a `<project-memory>` block for the first user message.
///
/// Returns an empty string when there is nothing to render, so callers never
/// emit an empty section. The result is capped to [`MAX_TOTAL_MEMORY_BYTES`];
/// content beyond the cap is dropped and marked as truncated.
pub fn format_memories(entries: &[MemoryEntry]) -> String {
    if entries.is_empty() {
        return String::new();
    }

    const CLOSING: &str = "</project-memory>";
    const MARKER: &str = "\n... (truncated)";

    let budget = MAX_TOTAL_MEMORY_BYTES.saturating_sub(CLOSING.len() + MARKER.len() + 1);
    let mut out = String::from("<project-memory>\n");
    let mut truncated = false;

    for entry in entries {
        if out.len() >= budget {
            truncated = true;
            break;
        }
        let block = format!(
            "## {} ({})\n{}\n",
            entry.name,
            entry.scope,
            entry.content.trim_end_matches('\n')
        );
        if out.len() + block.len() <= budget {
            out.push_str(&block);
            continue;
        }
        let mut room = budget - out.len();
        for ch in block.chars() {
            if ch.len_utf8() > room {
                break;
            }
            out.push(ch);
            room -= ch.len_utf8();
        }
        truncated = true;
        break;
    }

    if truncated {
        out.push_str(MARKER);
        out.push('\n');
    }
    out.push_str(CLOSING);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::write_test_file;
    use tempfile::TempDir;

    fn workspace() -> (TempDir, TempDir) {
        (TempDir::new().unwrap(), TempDir::new().unwrap())
    }

    #[test]
    fn sanitizes_and_rejects_dangerous_names() {
        assert_eq!(sanitize_memory_name("notes").unwrap(), "notes");
        assert_eq!(sanitize_memory_name("  notes.md  ").unwrap(), "notes");
        assert_eq!(
            sanitize_memory_name("build_plan-2").unwrap(),
            "build_plan-2"
        );

        for bad in [
            "",
            "   ",
            ".",
            "..",
            ".md",
            "../escape",
            "a/b",
            "a\\b",
            "with space",
            "notes.txt",
            "emoji-🙂",
            "..\0",
        ] {
            assert!(
                matches!(sanitize_memory_name(bad), Err(ContextError::Invalid(_))),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn list_of_missing_directories_is_empty() {
        let (work, global) = workspace();
        assert!(
            list_memories(work.path(), Some(global.path()))
                .unwrap()
                .is_empty()
        );
        assert!(list_memories(work.path(), None).unwrap().is_empty());
    }

    #[test]
    fn save_list_and_load_round_trip() {
        let (work, global) = workspace();

        let saved = save_memory(
            work.path(),
            Some(global.path()),
            Scope::Project,
            "project-notes",
            "# hello\n",
        )
        .unwrap();
        assert_eq!(saved.name, "project-notes");
        assert_eq!(saved.scope, Scope::Project);
        assert_eq!(saved.content, "# hello\n");
        assert_eq!(
            saved.path,
            work.path().join(".tern/memory/project-notes.md")
        );
        assert!(saved.path.is_file());

        let global_saved = save_memory(
            work.path(),
            Some(global.path()),
            Scope::Global,
            "shared",
            "global body\n",
        )
        .unwrap();
        assert_eq!(global_saved.path, global.path().join("memory/shared.md"));

        let listed = list_memories(work.path(), Some(global.path())).unwrap();
        let names: Vec<&str> = listed.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["project-notes", "shared"]);

        let loaded = load_memory(work.path(), Some(global.path()), "project-notes").unwrap();
        assert_eq!(loaded, saved);
        let loaded = load_memory(work.path(), Some(global.path()), "shared").unwrap();
        assert_eq!(loaded.content, "global body\n");
        assert_eq!(loaded.scope, Scope::Global);

        assert!(matches!(
            load_memory(work.path(), Some(global.path()), "missing"),
            Err(ContextError::Invalid(_))
        ));
        assert!(matches!(
            load_memory(work.path(), Some(global.path()), "../escape"),
            Err(ContextError::Invalid(_))
        ));
    }

    #[test]
    fn project_memory_overrides_global() {
        let (work, global) = workspace();
        save_memory(
            work.path(),
            Some(global.path()),
            Scope::Global,
            "shared",
            "global\n",
        )
        .unwrap();
        save_memory(
            work.path(),
            Some(global.path()),
            Scope::Project,
            "shared",
            "project\n",
        )
        .unwrap();

        let listed = list_memories(work.path(), Some(global.path())).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].scope, Scope::Project);
        assert_eq!(listed[0].content, "project\n");

        let loaded = load_memory(work.path(), Some(global.path()), "shared.md").unwrap();
        assert_eq!(loaded.content, "project\n");
    }

    #[test]
    fn delete_reports_whether_a_file_existed() {
        let (work, global) = workspace();
        save_memory(
            work.path(),
            Some(global.path()),
            Scope::Project,
            "temp",
            "body\n",
        )
        .unwrap();
        save_memory(
            work.path(),
            Some(global.path()),
            Scope::Global,
            "global-only",
            "body\n",
        )
        .unwrap();

        assert!(delete_memory(work.path(), Some(global.path()), Scope::Project, "temp").unwrap());
        assert!(!delete_memory(work.path(), Some(global.path()), Scope::Project, "temp").unwrap());
        assert!(!work.path().join(".tern/memory/temp.md").exists());
        let remaining = list_memories(work.path(), Some(global.path())).unwrap();
        let names: Vec<&str> = remaining.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["global-only"]);

        // A project delete must not touch the global note of the same name.
        assert!(
            !delete_memory(
                work.path(),
                Some(global.path()),
                Scope::Project,
                "global-only"
            )
            .unwrap()
        );
        assert!(global.path().join("memory/global-only.md").is_file());
        assert!(
            delete_memory(
                work.path(),
                Some(global.path()),
                Scope::Global,
                "global-only"
            )
            .unwrap()
        );
    }

    #[test]
    fn global_scope_requires_a_config_directory() {
        let work = TempDir::new().unwrap();
        assert!(matches!(
            save_memory(work.path(), None, Scope::Global, "note", "body"),
            Err(ContextError::Invalid(_))
        ));
        assert!(matches!(
            delete_memory(work.path(), None, Scope::Global, "note"),
            Err(ContextError::Invalid(_))
        ));
    }

    #[test]
    fn ignores_unsafe_and_non_markdown_files() {
        let (work, global) = workspace();
        let dir = work.path().join(".tern/memory");
        write_test_file(&dir.join("good.md"), "kept\n");
        write_test_file(&dir.join("notes.txt"), "ignored\n");
        write_test_file(&dir.join("bad name.md"), "ignored\n");
        write_test_file(&dir.join("..md"), "ignored\n");
        write_test_file(&dir.join("nested/inner.md"), "ignored\n");

        let listed = list_memories(work.path(), Some(global.path())).unwrap();
        let names: Vec<&str> = listed.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["good"]);
    }

    #[test]
    fn format_memories_renders_block() {
        assert_eq!(format_memories(&[]), "");

        let entries = vec![
            MemoryEntry {
                name: "alpha".into(),
                content: "first body\n".into(),
                path: PathBuf::from("/tmp/alpha.md"),
                scope: Scope::Global,
            },
            MemoryEntry {
                name: "beta".into(),
                content: "second body".into(),
                path: PathBuf::from("/tmp/beta.md"),
                scope: Scope::Project,
            },
        ];
        let formatted = format_memories(&entries);
        assert!(formatted.starts_with("<project-memory>\n"), "{formatted}");
        assert!(formatted.ends_with("</project-memory>"), "{formatted}");
        assert!(
            formatted.contains("## alpha (global)\nfirst body\n"),
            "{formatted}"
        );
        assert!(
            formatted.contains("## beta (project)\nsecond body\n"),
            "{formatted}"
        );
    }

    #[test]
    fn format_memories_caps_output() {
        let entries = vec![MemoryEntry {
            name: "huge".into(),
            content: "x".repeat(MAX_TOTAL_MEMORY_BYTES * 2),
            path: PathBuf::from("/tmp/huge.md"),
            scope: Scope::Project,
        }];
        let formatted = format_memories(&entries);
        assert!(
            formatted.len() <= MAX_TOTAL_MEMORY_BYTES,
            "{}",
            formatted.len()
        );
        assert!(
            formatted.ends_with("</project-memory>"),
            "{}",
            &formatted[formatted.len() - 64..]
        );
        assert!(formatted.contains("(truncated)"));

        // A multi-byte body must be cut on a character boundary.
        let entries = vec![MemoryEntry {
            name: "unicode".into(),
            content: "é".repeat(MAX_TOTAL_MEMORY_BYTES),
            path: PathBuf::from("/tmp/unicode.md"),
            scope: Scope::Global,
        }];
        let formatted = format_memories(&entries);
        assert!(formatted.len() <= MAX_TOTAL_MEMORY_BYTES);
        assert!(formatted.ends_with("</project-memory>"));
    }
}
