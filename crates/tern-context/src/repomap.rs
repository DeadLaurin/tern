//! A cheap, deterministic repository map: file list plus optional symbols.
//!
//! The walk respects `.gitignore` files at every level (using the `ignore`
//! crate's walker), skips VCS metadata and dependency directories, and caps
//! both traversal depth and the number of recorded entries so the block stays
//! cheap in tokens.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use ignore::WalkBuilder;
use regex::Regex;
use serde::Serialize;
use tern_safepath::read_workspace_file_capped;

use crate::error::ContextError;
use crate::util::{resolve_dir, to_slash};

/// Default number of repository entries recorded in an index.
pub const DEFAULT_MAX_ENTRIES: usize = 80;

/// Default traversal depth. Directory levels deeper than this are not visited.
pub const DEFAULT_MAX_DEPTH: usize = 12;

/// Maximum bytes read from one file while extracting symbols.
pub const MAX_SYMBOL_FILE_BYTES: u64 = 64 * 1024;

/// Maximum symbols recorded per file.
pub const MAX_SYMBOLS_PER_FILE: usize = 24;

/// Directories that never contribute to a repository index. VCS metadata is
/// never useful as context, `node_modules` is almost always enormous, and
/// `.tern` stores internal agent state.
const ALWAYS_SKIPPED_DIRS: [&str; 9] = [
    ".git",
    ".hg",
    ".svn",
    ".bzr",
    ".jj",
    "_darcs",
    "CVS",
    "node_modules",
    ".tern",
];

/// Options controlling [`index_repo_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexOptions {
    /// Maximum number of entries kept after sorting; `0` uses
    /// [`DEFAULT_MAX_ENTRIES`].
    pub max_entries: usize,
    /// Maximum directory depth; `0` means unlimited.
    pub max_depth: usize,
    /// Whether to extract declared symbols from source files.
    pub include_symbols: bool,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_depth: DEFAULT_MAX_DEPTH,
            include_symbols: false,
        }
    }
}

/// A symbol declared in a source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Symbol {
    /// Declaration kind such as `fn`, `struct`, `class`, or `func`.
    pub kind: &'static str,
    /// Declared name.
    pub name: String,
    /// One-based line number.
    pub line: usize,
}

/// Symbols extracted from one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileSymbols {
    /// Repository-relative path with `/` separators.
    pub path: String,
    /// Symbols in declaration order.
    pub symbols: Vec<Symbol>,
}

/// A cheap snapshot of a working tree.
#[derive(Debug, Clone, Serialize)]
pub struct RepoIndex {
    /// Absolute repository root.
    pub root: PathBuf,
    /// Number of indexed files.
    pub file_count: usize,
    /// Number of traversed directories (excluding the root and skipped ones).
    pub dir_count: usize,
    /// Number of ignored files and directories encountered.
    pub ignored_count: usize,
    /// Time spent building the index.
    pub duration: Duration,
    /// Sorted, capped repository-relative paths.
    pub entries: Vec<String>,
    /// Whether entries or directories were dropped by a cap.
    pub truncated: bool,
    /// Symbols per file; empty unless [`IndexOptions::include_symbols`] is set.
    pub symbols: Vec<FileSymbols>,
}

/// Walks `work_dir` and builds a [`RepoIndex`].
///
/// `max_entries` caps the number of recorded entries; values `<= 0` mean
/// [`DEFAULT_MAX_ENTRIES`] (here: `0`).
pub fn index_repo(
    work_dir: impl AsRef<Path>,
    max_entries: usize,
) -> Result<RepoIndex, ContextError> {
    let options = IndexOptions {
        max_entries,
        ..IndexOptions::default()
    };
    index_repo_with(work_dir, &options)
}

/// Walks `work_dir` with explicit [`IndexOptions`].
pub fn index_repo_with(
    work_dir: impl AsRef<Path>,
    options: &IndexOptions,
) -> Result<RepoIndex, ContextError> {
    let started = Instant::now();
    let root = resolve_dir(work_dir)?;

    let info = fs::metadata(&root).map_err(|err| ContextError::io("index repository", err))?;
    if !info.is_dir() {
        return Err(ContextError::Invalid(format!(
            "index repository: {} is not a directory",
            root.display()
        )));
    }

    let options = IndexOptions {
        max_entries: if options.max_entries == 0 {
            DEFAULT_MAX_ENTRIES
        } else {
            options.max_entries
        },
        max_depth: if options.max_depth == 0 {
            usize::MAX
        } else {
            options.max_depth
        },
        include_symbols: options.include_symbols,
    };

    let mut files = Vec::new();
    let mut file_count = 0;
    let mut dir_count = 0;
    let mut truncated = false;

    // The traversal disables the walker's own ignore handling because ignored
    // entries must still be counted. Ignore decisions are made in a filter
    // entry predicate backed by the walker's incremental matchers, which keep
    // nested `.gitignore` files, global ignores, and `info/exclude` semantics
    // identical to a normal `ignore` walk.
    let matcher_builder = walk_builder(&root, &options);
    let matcher = matcher_builder
        .build_matchers()
        .into_iter()
        .next()
        .expect("one matcher per walk root");
    let matcher = Arc::new(Mutex::new(matcher));

    let stats = Arc::new(Mutex::new(WalkStats::default()));
    let filter_stats = Arc::clone(&stats);
    let filter_matcher = Arc::clone(&matcher);
    let filter_root = root.clone();

    let mut builder = walk_builder(&root, &options);
    builder
        .ignore(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            let Some(file_type) = entry.file_type() else {
                lock(&filter_stats).ignored += 1;
                return false;
            };
            let is_dir = file_type.is_dir();
            if is_dir {
                let name = entry.file_name().to_string_lossy();
                if ALWAYS_SKIPPED_DIRS.contains(&name.as_ref()) {
                    lock(&filter_stats).ignored += 1;
                    return false;
                }
            }
            let relative = entry
                .path()
                .strip_prefix(&filter_root)
                .unwrap_or_else(|_| entry.path());
            if lock(&filter_matcher).matched(relative, is_dir).is_ignore() {
                lock(&filter_stats).ignored += 1;
                return false;
            }
            true
        });

    for result in builder.build() {
        let entry = match result {
            Ok(entry) => entry,
            Err(err) => {
                if err.depth() == Some(0) {
                    return Err(ContextError::Invalid(format!("index repository: {err}")));
                }
                lock(&stats).ignored += 1;
                continue;
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        let Some(file_type) = entry.file_type() else {
            lock(&stats).ignored += 1;
            continue;
        };
        let relative = entry
            .path()
            .strip_prefix(&root)
            .unwrap_or_else(|_| entry.path());
        if file_type.is_dir() {
            dir_count += 1;
            if options.max_depth != usize::MAX && entry.depth() >= options.max_depth {
                truncated = true;
            }
        } else {
            file_count += 1;
            files.push(to_slash(relative));
        }
    }

    files.sort();
    truncated |= files.len() > options.max_entries;

    let mut index = RepoIndex {
        root,
        file_count,
        dir_count,
        ignored_count: lock(&stats).ignored,
        duration: Duration::ZERO,
        entries: cap_entries(&files, options.max_entries),
        truncated,
        symbols: Vec::new(),
    };

    if options.include_symbols {
        index.symbols = collect_symbols(&index.root, &index.entries);
    }

    index.duration = started.elapsed();
    Ok(index)
}

/// A walk honoring every ignore source: nested `.gitignore` files, global git
/// ignores, and `.git/info/exclude`. Parents are not consulted so indexing a
/// temporary directory never inherits rules from an enclosing repository, and
/// `require_git(false)` keeps `.gitignore` working outside git checkouts.
fn walk_builder(root: &Path, options: &IndexOptions) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(false)
        .require_git(false)
        .max_depth(if options.max_depth == usize::MAX {
            None
        } else {
            Some(options.max_depth)
        });
    builder
}

#[derive(Default)]
struct WalkStats {
    ignored: usize,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Returns at most `max_entries` paths. When entries are omitted, the final
/// slot describes the directory that was collapsed so the preview signals that
/// its contents are not exhaustive.
fn cap_entries(files: &[String], max_entries: usize) -> Vec<String> {
    if files.len() <= max_entries {
        return files.to_vec();
    }
    if max_entries == 0 {
        return Vec::new();
    }
    if max_entries == 1 {
        return vec![files[0].clone()];
    }

    let mut kept: Vec<String> = files[..max_entries - 1].to_vec();
    let next = &files[max_entries];
    match posix_parent(next) {
        Some(dir) if dir != "." && dir != "/" => kept.push(format!("{dir}/")),
        _ => kept.push(files[max_entries - 1].clone()),
    }
    kept.sort();
    kept
}

fn posix_parent(path: &str) -> Option<&str> {
    let (parent, _name) = path.rsplit_once('/')?;
    Some(if parent.is_empty() { "/" } else { parent })
}

fn collect_symbols(root: &Path, entries: &[String]) -> Vec<FileSymbols> {
    let mut symbols = Vec::new();
    for entry in entries {
        let extension = Path::new(entry)
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if rules_for(&extension).is_none() {
            continue;
        }
        // Files are read through the workspace helpers so a repository cannot
        // point the indexer at an oversized or non-regular file via a symlink.
        let Ok((data, _truncated)) =
            read_workspace_file_capped(root, entry, MAX_SYMBOL_FILE_BYTES, true, false)
        else {
            continue;
        };
        let source = String::from_utf8_lossy(&data);
        let found = extract_symbols(entry, &source);
        if !found.is_empty() {
            symbols.push(FileSymbols {
                path: entry.clone(),
                symbols: found,
            });
        }
    }
    symbols
}

/// Extracts declared symbols from `source`, using the rules for the language
/// implied by `file_name`'s extension.
pub fn extract_symbols(file_name: &str, source: &str) -> Vec<Symbol> {
    let extension = Path::new(file_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let Some(rules) = rules_for(&extension) else {
        return Vec::new();
    };

    let mut symbols = Vec::new();
    'lines: for (index, line) in source.lines().enumerate() {
        for rule in rules {
            let Some(captures) = rule.regex.captures(line) else {
                continue;
            };
            let Some(name) = captures.get(1) else {
                continue;
            };
            symbols.push(Symbol {
                kind: rule.kind,
                name: name.as_str().to_string(),
                line: index + 1,
            });
            if symbols.len() >= MAX_SYMBOLS_PER_FILE {
                break 'lines;
            }
            // Only the first matching rule per line is recorded.
            break;
        }
    }
    symbols
}

struct SymbolRule {
    kind: &'static str,
    regex: Regex,
}

impl SymbolRule {
    fn new(kind: &'static str, pattern: &str) -> Self {
        Self {
            kind,
            regex: Regex::new(pattern).expect("valid symbol regex"),
        }
    }
}

fn rules_for(extension: &str) -> Option<&'static [SymbolRule]> {
    static RUST: OnceLock<Vec<SymbolRule>> = OnceLock::new();
    static GO: OnceLock<Vec<SymbolRule>> = OnceLock::new();
    static PYTHON: OnceLock<Vec<SymbolRule>> = OnceLock::new();
    static SCRIPT: OnceLock<Vec<SymbolRule>> = OnceLock::new();

    let rules = match extension {
        "rs" => RUST.get_or_init(|| {
            vec![
                SymbolRule::new(
                    "fn",
                    r#"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+(?:"[^"]*"\s+)?)?fn\s+([A-Za-z_][A-Za-z0-9_]*)"#,
                ),
                SymbolRule::new(
                    "struct",
                    r"^\s*(?:pub(?:\([^)]*\))?\s+)?struct\s+([A-Za-z_][A-Za-z0-9_]*)",
                ),
                SymbolRule::new(
                    "enum",
                    r"^\s*(?:pub(?:\([^)]*\))?\s+)?enum\s+([A-Za-z_][A-Za-z0-9_]*)",
                ),
                SymbolRule::new(
                    "trait",
                    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?trait\s+([A-Za-z_][A-Za-z0-9_]*)",
                ),
                SymbolRule::new(
                    "mod",
                    r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)",
                ),
            ]
        }),
        "go" => GO.get_or_init(|| {
            vec![
                SymbolRule::new(
                    "func",
                    r"^func\s+(?:\([^)]*\)\s*)?([A-Za-z_][A-Za-z0-9_]*)",
                ),
                SymbolRule::new("type", r"^type\s+([A-Za-z_][A-Za-z0-9_]*)"),
            ]
        }),
        "py" | "pyi" => PYTHON.get_or_init(|| {
            vec![
                SymbolRule::new(
                    "def",
                    r"^\s*(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)",
                ),
                SymbolRule::new("class", r"^\s*class\s+([A-Za-z_][A-Za-z0-9_]*)"),
            ]
        }),
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" => SCRIPT.get_or_init(|| {
            vec![
                SymbolRule::new(
                    "function",
                    r"^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s*\*?\s*([A-Za-z_$][A-Za-z0-9_$]*)",
                ),
                SymbolRule::new(
                    "class",
                    r"^\s*(?:export\s+)?(?:default\s+)?(?:abstract\s+)?class\s+([A-Za-z_$][A-Za-z0-9_$]*)",
                ),
                SymbolRule::new(
                    "const",
                    r"^\s*(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*=",
                ),
            ]
        }),
        _ => return None,
    };
    Some(rules)
}

impl RepoIndex {
    /// Concise one-line description of the index.
    pub fn summary(&self) -> String {
        format!(
            "indexed {} files · {} · .gitignore respected",
            self.file_count,
            format_duration(self.duration)
        )
    }

    /// Renders a compact block suitable for one-time injection into the first
    /// user message.
    ///
    /// Returns an empty string when there is nothing to show, so callers never
    /// emit an empty section.
    pub fn format(&self) -> String {
        if self.file_count == 0 {
            return String::new();
        }

        let mut out = String::from("<repo-map>\n");
        out.push_str(&self.summary());
        out.push('\n');
        for entry in &self.entries {
            out.push_str(entry);
            out.push('\n');
        }
        if self.truncated {
            out.push_str(&format!("... ({} files total)\n", self.file_count));
        }
        if !self.symbols.is_empty() {
            out.push_str("Symbols:\n");
            for file in &self.symbols {
                let list = file
                    .symbols
                    .iter()
                    .map(|symbol| format!("{}:{}", symbol.kind, symbol.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                out.push_str(&format!("  {} — {list}\n", file.path));
            }
        }
        out.push_str("</repo-map>");
        out
    }
}

/// Rounds to whole milliseconds with a one millisecond floor, matching the Go
/// implementation's duration formatting closely enough for a status line.
fn format_duration(duration: Duration) -> String {
    let millis = duration.as_millis().max(1);
    if millis < 1_000 {
        return format!("{millis}ms");
    }
    format_seconds(millis)
}

fn format_seconds(millis: u128) -> String {
    let whole = millis / 1_000;
    let fraction = millis % 1_000;
    if fraction == 0 {
        return format!("{whole}s");
    }
    let fraction = format!("{fraction:03}");
    format!("{whole}.{}s", fraction.trim_end_matches('0'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{must_index, write_test_file};
    use tempfile::TempDir;

    fn gitignore_fixture() -> TempDir {
        let root = TempDir::new().unwrap();
        write_test_file(
            &root.path().join(".gitignore"),
            "# dependencies\nnode_modules/\n\n# logs and env files\n*.log\n.env.local\ndist/\nbuild/*\n!keep.log\n",
        );

        // Included files.
        write_test_file(&root.path().join("main.go"), "package main\n");
        write_test_file(&root.path().join("README.md"), "# readme\n");
        write_test_file(&root.path().join("keep.log"), "keep me\n");
        write_test_file(&root.path().join(".env"), "A=1\n");
        write_test_file(&root.path().join("src/main.go"), "package src\n");

        // Ignored files and directories.
        write_test_file(&root.path().join("app.log"), "ignored\n");
        write_test_file(&root.path().join(".env.local"), "SECRET=1\n");
        write_test_file(&root.path().join("node_modules/pkg/index.js"), "ignored\n");
        write_test_file(&root.path().join("src/app.log"), "ignored\n");
        write_test_file(&root.path().join("build/out.js"), "ignored\n");
        write_test_file(&root.path().join("dist/bundle.js"), "ignored\n");

        // Always-skipped VCS and internal directories.
        write_test_file(&root.path().join(".git/config"), "[core]\n");
        write_test_file(&root.path().join(".tern/state.json"), "{}\n");
        write_test_file(&root.path().join(".hg/store"), "ignored\n");
        root
    }

    #[test]
    fn respects_gitignore() {
        let root = gitignore_fixture();
        let index = index_repo(root.path(), 0).unwrap();

        assert_eq!(index.root, tern_safepath::clean_path(root.path()));
        assert_eq!(index.file_count, 6, "entries: {:?}", index.entries);
        assert_eq!(index.dir_count, 2);
        assert_eq!(index.ignored_count, 9);
        assert!(!index.truncated);
        assert!(index.duration < Duration::from_secs(30));

        let want = vec![
            ".env",
            ".gitignore",
            "README.md",
            "keep.log",
            "main.go",
            "src/main.go",
        ];
        assert_eq!(index.entries, want);

        for unwanted in [
            "app.log",
            ".env.local",
            "node_modules",
            "build/out.js",
            "dist/",
            ".tern",
            ".git/",
            ".hg/",
        ] {
            for entry in &index.entries {
                assert!(
                    !entry.contains(unwanted),
                    "ignored path {unwanted:?} leaked into entries: {:?}",
                    index.entries
                );
            }
        }

        let summary = index.summary();
        must_index(&summary, "indexed 6 files");
        must_index(&summary, ".gitignore respected");

        let formatted = index.format();
        must_index(&formatted, "<repo-map>");
        must_index(&formatted, "</repo-map>");
        must_index(&formatted, "keep.log");
        assert!(!formatted.contains("app.log"), "{formatted}");
    }

    #[test]
    fn respects_nested_gitignore_files() {
        let root = TempDir::new().unwrap();
        write_test_file(&root.path().join("sub/.gitignore"), "*.gen.rs\n");
        write_test_file(&root.path().join("sub/keep.rs"), "fn keep() {}\n");
        write_test_file(&root.path().join("sub/drop.gen.rs"), "fn drop() {}\n");
        write_test_file(&root.path().join("sub/deep/drop.gen.rs"), "fn drop() {}\n");
        write_test_file(&root.path().join("sub/deep/keep.rs"), "fn keep() {}\n");
        write_test_file(&root.path().join("top.gen.rs"), "fn outside() {}\n");

        let index = index_repo(root.path(), 0).unwrap();
        assert_eq!(index.file_count, 4, "entries: {:?}", index.entries);
        assert_eq!(
            index.entries,
            [
                "sub/.gitignore",
                "sub/deep/keep.rs",
                "sub/keep.rs",
                "top.gen.rs",
            ]
        );
        assert!(
            !index
                .entries
                .iter()
                .any(|entry| entry.ends_with(".gen.rs") && entry.starts_with("sub/"))
        );
    }

    #[test]
    fn index_is_deterministic_and_sorted() {
        let root = TempDir::new().unwrap();
        write_test_file(&root.path().join(".gitignore"), "*.tmp\n");
        for name in [
            "b.go",
            "a.go",
            "z.go",
            "sub/c.go",
            "sub/a.go",
            "sub/deep/x.go",
            "drop.tmp",
        ] {
            write_test_file(&root.path().join(name), "x\n");
        }

        let mut first = None;
        for _ in 0..5 {
            let index = index_repo(root.path(), 80).unwrap();
            match &first {
                None => first = Some(index),
                Some(first) => {
                    assert_eq!(index.entries, first.entries);
                    assert_eq!(index.file_count, first.file_count);
                    assert_eq!(index.dir_count, first.dir_count);
                    assert_eq!(index.ignored_count, first.ignored_count);
                }
            }
        }

        let first = first.unwrap();
        let mut sorted = first.entries.clone();
        sorted.sort();
        assert_eq!(first.entries, sorted);
        assert_eq!(first.file_count, 7, "entries: {:?}", first.entries);
    }

    #[test]
    fn truncation_marker_collapses_the_next_directory() {
        let root = TempDir::new().unwrap();
        for index in 0..10 {
            write_test_file(
                &root.path().join(format!("src/f{index}.go")),
                "package src\n",
            );
        }

        let index = index_repo(root.path(), 4).unwrap();
        assert!(index.truncated);
        assert_eq!(index.file_count, 10);
        assert_eq!(
            index.entries,
            ["src/", "src/f0.go", "src/f1.go", "src/f2.go"]
        );
        must_index(&index.format(), "src/");
        must_index(&index.format(), "10 files total");
    }

    #[test]
    fn empty_and_invalid_repositories() {
        let index = index_repo(TempDir::new().unwrap().path(), 80).unwrap();
        assert_eq!(index.file_count, 0);
        assert_eq!(index.dir_count, 0);
        assert!(!index.truncated);
        assert_eq!(index.format(), "");

        let missing = TempDir::new().unwrap().path().join("missing");
        assert!(index_repo(&missing, 80).is_err());

        let file = TempDir::new().unwrap().path().join("file.txt");
        write_test_file(&file, "not a directory\n");
        assert!(index_repo(&file, 80).is_err());
    }

    #[test]
    fn skip_markers_are_not_entries() {
        let root = TempDir::new().unwrap();
        write_test_file(&root.path().join(".git/HEAD"), "ref: refs/heads/main\n");
        write_test_file(&root.path().join("ok.txt"), "ok\n");

        let index = index_repo(root.path(), 80).unwrap();
        assert_eq!(index.entries, ["ok.txt"]);
        assert_eq!(index.ignored_count, 1);
    }

    #[test]
    fn caps_depth_without_failing() {
        let root = TempDir::new().unwrap();
        write_test_file(&root.path().join("a/b/c/d/deep.txt"), "x\n");
        write_test_file(&root.path().join("top.txt"), "x\n");

        let options = IndexOptions {
            max_depth: 2,
            ..IndexOptions::default()
        };
        let index = index_repo_with(root.path(), &options).unwrap();
        assert!(index.truncated);
        assert_eq!(index.entries, ["top.txt"]);
        assert_eq!(index.dir_count, 2);
    }

    #[test]
    fn extracts_symbols_per_language() {
        let rust = "pub struct Widget;\n\nimpl Widget {\n    pub async fn render(&self) {}\n}\npub enum Kind { A }\n";
        let symbols = extract_symbols("src/widget.rs", rust);
        let found: Vec<(&str, &str, usize)> = symbols
            .iter()
            .map(|symbol| (symbol.kind, symbol.name.as_str(), symbol.line))
            .collect();
        assert_eq!(
            found,
            vec![
                ("struct", "Widget", 1),
                ("fn", "render", 4),
                ("enum", "Kind", 6),
            ]
        );

        let go = "package main\n\nfunc (s *Server) Run() {}\ntype Config struct{}\n";
        let go_symbols = extract_symbols("main.go", go);
        let found: Vec<(&str, &str)> = go_symbols
            .iter()
            .map(|symbol| (symbol.kind, symbol.name.as_str()))
            .collect();
        assert_eq!(found, vec![("func", "Run"), ("type", "Config")]);

        let python = "class Thing:\n    async def go(self):\n        pass\n";
        let python_symbols = extract_symbols("thing.py", python);
        let found: Vec<(&str, &str)> = python_symbols
            .iter()
            .map(|symbol| (symbol.kind, symbol.name.as_str()))
            .collect();
        assert_eq!(found, vec![("class", "Thing"), ("def", "go")]);

        let script =
            "export class App {}\nexport const config = 1;\nexport default function main() {}\n";
        let script_symbols = extract_symbols("app.ts", script);
        let found: Vec<(&str, &str)> = script_symbols
            .iter()
            .map(|symbol| (symbol.kind, symbol.name.as_str()))
            .collect();
        assert_eq!(
            found,
            vec![("class", "App"), ("const", "config"), ("function", "main")]
        );

        assert!(extract_symbols("notes.txt", "fn ignored() {}").is_empty());
    }

    #[test]
    fn optional_symbol_map_is_included() {
        let root = TempDir::new().unwrap();
        write_test_file(
            &root.path().join("src/lib.rs"),
            "pub fn alpha() {}\npub struct Beta;\n",
        );
        write_test_file(&root.path().join("README.md"), "# docs\n");

        let options = IndexOptions {
            include_symbols: true,
            ..IndexOptions::default()
        };
        let index = index_repo_with(root.path(), &options).unwrap();
        assert_eq!(index.symbols.len(), 1);
        assert_eq!(index.symbols[0].path, "src/lib.rs");
        assert_eq!(index.symbols[0].symbols.len(), 2);

        let formatted = index.format();
        must_index(&formatted, "Symbols:");
        must_index(&formatted, "fn:alpha");

        let plain = index_repo(root.path(), 0).unwrap();
        assert!(plain.symbols.is_empty());
        assert!(!plain.format().contains("Symbols:"));
    }

    #[test]
    fn caps_symbols_per_file() {
        let source = (0..100)
            .map(|index| format!("pub fn f{index}() {{}}\n"))
            .collect::<String>();
        assert_eq!(
            extract_symbols("many.rs", &source).len(),
            MAX_SYMBOLS_PER_FILE
        );
    }

    #[test]
    fn environment_block_includes_repo_map() {
        use chrono::TimeZone;

        let root = TempDir::new().unwrap();
        write_test_file(&root.path().join(".gitignore"), "ignored.log\n");
        write_test_file(&root.path().join("main.go"), "package main\n");
        write_test_file(&root.path().join("src/util.go"), "package src\n");
        write_test_file(&root.path().join("ignored.log"), "noise\n");
        write_test_file(&root.path().join("node_modules/dep/index.js"), "noise\n");

        let now = chrono::Utc.with_ymd_and_hms(2025, 6, 7, 8, 9, 10).unwrap();
        let out = crate::env::build_initial_context(root.path(), now);

        must_index(&out, "<environment>");
        must_index(&out, "<repo-map>");
        must_index(&out, "indexed 3 files");
        must_index(&out, ".gitignore respected");
        must_index(&out, "main.go");
        must_index(&out, "src/util.go");
        must_index(&out, "</repo-map>");
        must_index(&out, "</environment>");

        assert!(!out.contains("ignored.log\n"), "{out}");
        assert!(!out.contains("node_modules"), "{out}");

        // The repo map must live inside the one-time environment block, which is
        // what keeps the system prompt stable and prefix-cache-safe.
        assert!(
            out.find("<repo-map>") < out.find("</environment>"),
            "repo map is outside the environment block:\n{out}"
        );
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(Duration::from_millis(0)), "1ms");
        assert_eq!(format_duration(Duration::from_millis(7)), "7ms");
        assert_eq!(format_duration(Duration::from_millis(1_500)), "1.5s");
        assert_eq!(format_duration(Duration::from_millis(2_000)), "2s");
        assert_eq!(format_duration(Duration::from_millis(61_000)), "61s");
    }
}
