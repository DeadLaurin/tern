//! Virtual-workspace tool JSON schemas and execution engine.
//!
//! All 10 browser-edition tools (`read`, `write`, `edit`, `multi_edit`,
//! `delete_file`, `ls`, `glob`, `grep`, `todo`, `web_fetch`) operate purely on
//! [`VirtualFs`] with zero OS filesystem or shell calls. `web_fetch` returns a
//! delegation instruction so the JavaScript / Cloudflare Worker host can
//! execute the outbound fetch safely.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use globset::{GlobBuilder, GlobMatcher};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::vfs::{VirtualFs, count_lines, normalize_dir_prefix, normalize_path, unified_diff};

/// Default number of lines returned by `read` when `limit` is omitted.
pub const DEFAULT_READ_LIMIT: usize = 200;
/// Hard cap on lines returned by a single `read` call.
pub const MAX_READ_LIMIT: usize = 2_000;
/// Default cap on matches returned by `grep`.
pub const DEFAULT_GREP_MAX_RESULTS: usize = 200;
/// Hard cap on paths returned by `glob`.
pub const MAX_GLOB_MATCHES: usize = 500;
/// Default character cap for delegated `web_fetch`.
pub const DEFAULT_WEB_FETCH_MAX_CHARS: usize = 16_000;
/// Maximum character cap for delegated `web_fetch`.
pub const MAX_WEB_FETCH_CHARS: usize = 100_000;
/// Maximum output characters returned by any single tool invocation.
pub const DEFAULT_TOOL_OUTPUT_CAP: usize = 32_768;

/// Provider-agnostic tool schema definition.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// One structured task item managed by the `todo` tool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: String,
}

/// Result of executing one tool call against [`VirtualFs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolOutcome {
    Completed {
        output: String,
        is_error: bool,
        diff: Option<String>,
        files_changed: Vec<String>,
    },
    DelegateWebFetch {
        url: String,
        max_chars: usize,
    },
}

impl ToolOutcome {
    fn ok(output: impl Into<String>) -> Self {
        Self::Completed {
            output: truncate_output(&output.into(), DEFAULT_TOOL_OUTPUT_CAP),
            is_error: false,
            diff: None,
            files_changed: Vec::new(),
        }
    }

    fn ok_mutated(output: impl Into<String>, diff: String, files_changed: Vec<String>) -> Self {
        Self::Completed {
            output: truncate_output(&output.into(), DEFAULT_TOOL_OUTPUT_CAP),
            is_error: false,
            diff: if diff.is_empty() { None } else { Some(diff) },
            files_changed,
        }
    }

    fn err(message: impl Into<String>) -> Self {
        Self::Completed {
            output: message.into(),
            is_error: true,
            diff: None,
            files_changed: Vec::new(),
        }
    }
}

/// Returns `true` when `name` is a read-only tool that never mutates VFS files.
pub fn is_read_only(name: &str) -> bool {
    matches!(name, "read" | "ls" | "glob" | "grep" | "todo" | "web_fetch")
}

/// Returns the canonical tool definitions exposed to models in the browser
/// edition.
pub fn tool_schemas() -> Vec<ToolSchema> {
    vec![
        ToolSchema {
            name: "read".into(),
            description: "Read a file from the virtual workspace with 1-based line numbers. Supports optional offset and limit.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path to the file inside the workspace."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based starting line number (default 1)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_READ_LIMIT,
                        "description": "Maximum number of lines to return (default 200)."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolSchema {
            name: "write".into(),
            description: "Create or overwrite a file in the virtual workspace with the given content.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path to create or overwrite."
                    },
                    "content": {
                        "type": "string",
                        "description": "Complete file contents."
                    }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        },
        ToolSchema {
            name: "edit".into(),
            description: "Replace an exact string in an existing workspace file. Fails if old_string is missing or ambiguous unless replace_all is true.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path to the file to edit."
                    },
                    "old_string": {
                        "type": "string",
                        "description": "Exact existing text to replace."
                    },
                    "new_string": {
                        "type": "string",
                        "description": "Replacement text."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "Replace every occurrence instead of requiring a unique match (default false)."
                    }
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }),
        },
        ToolSchema {
            name: "multi_edit".into(),
            description: "Apply multiple exact-match edits atomically to a single workspace file. If any edit fails, no changes are written.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path to the file to edit."
                    },
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_string": { "type": "string" },
                                "new_string": { "type": "string" },
                                "replace_all": { "type": "boolean" }
                            },
                            "required": ["old_string", "new_string"],
                            "additionalProperties": false
                        },
                        "description": "Ordered list of edits to apply sequentially."
                    }
                },
                "required": ["path", "edits"],
                "additionalProperties": false
            }),
        },
        ToolSchema {
            name: "delete_file".into(),
            description: "Delete a file from the virtual workspace.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path of the file to delete."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolSchema {
            name: "ls".into(),
            description: "List files and directories inside the virtual workspace with byte sizes and line counts.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Optional relative directory prefix (default workspace root)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolSchema {
            name: "glob".into(),
            description: "Find workspace file paths matching a glob pattern (e.g. '**/*.ts', 'src/*.rs').".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Glob pattern to match."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional relative directory prefix to restrict matching."
                    }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        },
        ToolSchema {
            name: "grep".into(),
            description: "Search file contents across the virtual workspace using a regular expression.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Regular expression pattern to search for."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional file path or directory prefix to restrict the search."
                    },
                    "glob": {
                        "type": "string",
                        "description": "Optional glob pattern to filter filenames (e.g. '*.ts')."
                    },
                    "ignore_case": {
                        "type": "boolean",
                        "description": "Case-insensitive matching (default false)."
                    },
                    "max_results": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "description": "Maximum matching lines to return (default 200)."
                    },
                    "context": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 10,
                        "description": "Number of context lines before and after each match (default 0)."
                    }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        },
        ToolSchema {
            name: "todo".into(),
            description: "Replace the current structured checklist of tasks for tracking multi-step work.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "content": { "type": "string" },
                                "status": {
                                    "type": "string",
                                    "enum": ["pending", "in_progress", "completed"]
                                }
                            },
                            "required": ["id", "content", "status"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["todos"],
                "additionalProperties": false
            }),
        },
        ToolSchema {
            name: "web_fetch".into(),
            description: "Fetch the text content of an HTTP(S) URL for documentation or reference lookup.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "HTTP or HTTPS URL to fetch."
                    },
                    "max_chars": {
                        "type": "integer",
                        "minimum": 256,
                        "maximum": MAX_WEB_FETCH_CHARS,
                        "description": "Maximum characters to return (default 16000)."
                    }
                },
                "required": ["url"],
                "additionalProperties": false
            }),
        },
    ]
}

/// Produces a concise human-readable summary for UI tool call cards.
pub fn summarize_tool_call(name: &str, args: &Value) -> String {
    let str_arg = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("");
    match name {
        "read" => format!("read {}", str_arg("path")),
        "write" => format!("write {}", str_arg("path")),
        "edit" => format!("edit {}", str_arg("path")),
        "multi_edit" => {
            let count = args
                .get("edits")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            format!("multi_edit {} ({count} edits)", str_arg("path"))
        }
        "delete_file" => format!("delete {}", str_arg("path")),
        "ls" => {
            let p = str_arg("path");
            if p.is_empty() {
                "ls .".to_string()
            } else {
                format!("ls {p}")
            }
        }
        "glob" => format!("glob {}", str_arg("pattern")),
        "grep" => format!("grep {:?}", str_arg("pattern")),
        "todo" => {
            let count = args
                .get("todos")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            format!("todo ({count} items)")
        }
        "web_fetch" => format!("web_fetch {}", str_arg("url")),
        other => other.to_string(),
    }
}

/// Computes a non-mutating unified diff preview for mutating tool calls so the
/// UI can render approval cards before execution.
pub fn preview_diff(vfs: &VirtualFs, name: &str, args: &Value) -> Option<String> {
    match name {
        "write" => {
            let path = args.get("path").and_then(Value::as_str)?;
            let content = args.get("content").and_then(Value::as_str)?;
            let norm = normalize_path(path).ok()?;
            let old = vfs.read(&norm).unwrap_or("");
            let diff = unified_diff(&norm, old, content);
            if diff.is_empty() { None } else { Some(diff) }
        }
        "edit" => {
            let parsed: EditArgs = serde_json::from_value(args.clone()).ok()?;
            let norm = normalize_path(&parsed.path).ok()?;
            let old = vfs.read(&norm).ok()?;
            let updated = apply_single_edit(
                old,
                &parsed.old_string,
                &parsed.new_string,
                parsed.replace_all,
            )
            .ok()?;
            let diff = unified_diff(&norm, old, &updated);
            if diff.is_empty() { None } else { Some(diff) }
        }
        "multi_edit" => {
            let parsed: MultiEditArgs = serde_json::from_value(args.clone()).ok()?;
            let norm = normalize_path(&parsed.path).ok()?;
            let old = vfs.read(&norm).ok()?;
            let mut current = old.to_string();
            for edit in &parsed.edits {
                current = apply_single_edit(
                    &current,
                    &edit.old_string,
                    &edit.new_string,
                    edit.replace_all,
                )
                .ok()?;
            }
            let diff = unified_diff(&norm, old, &current);
            if diff.is_empty() { None } else { Some(diff) }
        }
        "delete_file" => {
            let path = args.get("path").and_then(Value::as_str)?;
            let norm = normalize_path(path).ok()?;
            let old = vfs.read(&norm).ok()?;
            let diff = unified_diff(&norm, old, "");
            if diff.is_empty() { None } else { Some(diff) }
        }
        _ => None,
    }
}

/// Executes one tool call against `vfs` (and `todos`).
pub fn execute_tool(
    vfs: &mut VirtualFs,
    todos: &mut Vec<TodoItem>,
    name: &str,
    args: &Value,
) -> ToolOutcome {
    match name {
        "read" => exec_read(vfs, args),
        "write" => exec_write(vfs, args),
        "edit" => exec_edit(vfs, args),
        "multi_edit" => exec_multi_edit(vfs, args),
        "delete_file" => exec_delete_file(vfs, args),
        "ls" => exec_ls(vfs, args),
        "glob" => exec_glob(vfs, args),
        "grep" => exec_grep(vfs, args),
        "todo" => exec_todo(todos, args),
        "web_fetch" => exec_web_fetch(args),
        other => ToolOutcome::err(format!("unknown tool: {other}")),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

fn exec_read(vfs: &VirtualFs, args: &Value) -> ToolOutcome {
    let parsed: ReadArgs = match decode_args("read", args) {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::err(msg),
    };
    let norm = match normalize_path(&parsed.path) {
        Ok(p) => p,
        Err(err) => return ToolOutcome::err(err),
    };
    let content = match vfs.read(&norm) {
        Ok(c) => c,
        Err(err) => return ToolOutcome::err(err),
    };

    let lines = split_lines(content);
    let total = lines.len();
    if total == 0 {
        return ToolOutcome::ok(format!("[{norm}: empty file (0 lines)]"));
    }

    let offset = parsed.offset.unwrap_or(1).max(1);
    let limit = parsed
        .limit
        .unwrap_or(DEFAULT_READ_LIMIT)
        .clamp(1, MAX_READ_LIMIT);
    let start_idx = offset.saturating_sub(1);
    if start_idx >= total {
        return ToolOutcome::err(format!(
            "offset {offset} is beyond end of file ({total} lines)"
        ));
    }
    let end_idx = (start_idx + limit).min(total);
    let width = end_idx.to_string().len().max(4);

    let mut out = String::new();
    for (idx, line) in lines[start_idx..end_idx].iter().enumerate() {
        let line_no = start_idx + idx + 1;
        let _ = writeln!(out, "{line_no:>width$} | {line}");
    }
    if end_idx < total {
        let _ = writeln!(
            out,
            "... ({} more lines; use offset={} to continue)",
            total - end_idx,
            end_idx + 1
        );
    }
    ToolOutcome::ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}

fn exec_write(vfs: &mut VirtualFs, args: &Value) -> ToolOutcome {
    let parsed: WriteArgs = match decode_args("write", args) {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::err(msg),
    };
    match vfs.write(&parsed.path, parsed.content) {
        Ok(outcome) => {
            let verb = if outcome.created { "Created" } else { "Wrote" };
            let mut msg = format!(
                "{verb} {} ({} bytes, {} lines)",
                outcome.path, outcome.bytes, outcome.lines
            );
            if !outcome.diff.is_empty() {
                msg.push_str("\n\n");
                msg.push_str(&outcome.diff);
            }
            ToolOutcome::ok_mutated(msg, outcome.diff, vec![outcome.path])
        }
        Err(err) => ToolOutcome::err(err),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

fn exec_edit(vfs: &mut VirtualFs, args: &Value) -> ToolOutcome {
    let parsed: EditArgs = match decode_args("edit", args) {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::err(msg),
    };
    let norm = match normalize_path(&parsed.path) {
        Ok(p) => p,
        Err(err) => return ToolOutcome::err(err),
    };
    let old = match vfs.read(&norm) {
        Ok(c) => c.to_string(),
        Err(err) => return ToolOutcome::err(err),
    };
    let updated = match apply_single_edit(
        &old,
        &parsed.old_string,
        &parsed.new_string,
        parsed.replace_all,
    ) {
        Ok(text) => text,
        Err(err) => return ToolOutcome::err(err),
    };
    match vfs.write(&norm, updated) {
        Ok(outcome) => {
            let mut msg = format!(
                "Edited {} ({} bytes, {} lines)",
                outcome.path, outcome.bytes, outcome.lines
            );
            if !outcome.diff.is_empty() {
                msg.push_str("\n\n");
                msg.push_str(&outcome.diff);
            }
            ToolOutcome::ok_mutated(msg, outcome.diff, vec![outcome.path])
        }
        Err(err) => ToolOutcome::err(err),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SingleEditSpec {
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiEditArgs {
    path: String,
    edits: Vec<SingleEditSpec>,
}

fn exec_multi_edit(vfs: &mut VirtualFs, args: &Value) -> ToolOutcome {
    let parsed: MultiEditArgs = match decode_args("multi_edit", args) {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::err(msg),
    };
    if parsed.edits.is_empty() {
        return ToolOutcome::err("multi_edit requires at least one edit");
    }
    let norm = match normalize_path(&parsed.path) {
        Ok(p) => p,
        Err(err) => return ToolOutcome::err(err),
    };
    let original = match vfs.read(&norm) {
        Ok(c) => c.to_string(),
        Err(err) => return ToolOutcome::err(err),
    };

    // Atomic staged application: only write to VFS if every edit succeeds.
    let mut staged = original;
    for (idx, edit) in parsed.edits.iter().enumerate() {
        match apply_single_edit(
            &staged,
            &edit.old_string,
            &edit.new_string,
            edit.replace_all,
        ) {
            Ok(next) => staged = next,
            Err(err) => {
                return ToolOutcome::err(format!(
                    "multi_edit aborted at edit #{} (no changes written): {err}",
                    idx + 1
                ));
            }
        }
    }

    match vfs.write(&norm, staged) {
        Ok(outcome) => {
            let mut msg = format!(
                "Applied {} edits to {} ({} bytes, {} lines)",
                parsed.edits.len(),
                outcome.path,
                outcome.bytes,
                outcome.lines
            );
            if !outcome.diff.is_empty() {
                msg.push_str("\n\n");
                msg.push_str(&outcome.diff);
            }
            ToolOutcome::ok_mutated(msg, outcome.diff, vec![outcome.path])
        }
        Err(err) => ToolOutcome::err(err),
    }
}

fn apply_single_edit(
    source: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Result<String, String> {
    if old_string.is_empty() {
        return Err("old_string must not be empty".to_string());
    }
    if old_string == new_string {
        return Err("old_string and new_string are identical".to_string());
    }
    let count = source.matches(old_string).count();
    if count == 0 {
        return Err("old_string not found in file".to_string());
    }
    if !replace_all && count > 1 {
        return Err(format!(
            "old_string matched {count} times; provide more surrounding context or set replace_all: true"
        ));
    }
    if replace_all {
        Ok(source.replace(old_string, new_string))
    } else {
        Ok(source.replacen(old_string, new_string, 1))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteFileArgs {
    path: String,
}

fn exec_delete_file(vfs: &mut VirtualFs, args: &Value) -> ToolOutcome {
    let parsed: DeleteFileArgs = match decode_args("delete_file", args) {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::err(msg),
    };
    let norm = match normalize_path(&parsed.path) {
        Ok(p) => p,
        Err(err) => return ToolOutcome::err(err),
    };
    match vfs.delete(&norm) {
        Ok(Some(old)) => {
            let diff = unified_diff(&norm, &old, "");
            ToolOutcome::ok_mutated(format!("Deleted {norm}"), diff, vec![norm])
        }
        Ok(None) => ToolOutcome::err(format!("file not found: {norm}")),
        Err(err) => ToolOutcome::err(err),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LsArgs {
    #[serde(default)]
    path: Option<String>,
}

fn exec_ls(vfs: &VirtualFs, args: &Value) -> ToolOutcome {
    let parsed: LsArgs = match decode_args("ls", args) {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::err(msg),
    };
    let prefix = match normalize_dir_prefix(parsed.path.as_deref()) {
        Ok(p) => p,
        Err(err) => return ToolOutcome::err(err),
    };

    let mut dirs: BTreeMap<String, usize> = BTreeMap::new();
    let mut direct_files: Vec<(String, usize, usize)> = Vec::new();
    let prefix_slash = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };

    for (path, content) in vfs.files() {
        let rel = if prefix.is_empty() {
            path.as_str()
        } else if path == &prefix {
            // Exact file queried with ls.
            direct_files.push((path.clone(), content.len(), count_lines(content)));
            continue;
        } else if let Some(rest) = path.strip_prefix(&prefix_slash) {
            rest
        } else {
            continue;
        };

        if let Some((dir, _)) = rel.split_once('/') {
            *dirs.entry(dir.to_string()).or_insert(0) += 1;
        } else {
            direct_files.push((rel.to_string(), content.len(), count_lines(content)));
        }
    }

    if dirs.is_empty() && direct_files.is_empty() {
        if prefix.is_empty() {
            return ToolOutcome::ok("(workspace is empty)");
        }
        return ToolOutcome::err(format!("directory not found or empty: {prefix}"));
    }

    let mut out = String::new();
    for (dir, count) in dirs {
        let _ = writeln!(out, "{dir}/ ({count} files)");
    }
    for (name, bytes, lines) in direct_files {
        let _ = writeln!(out, "{name} ({bytes} bytes, {lines} lines)");
    }
    ToolOutcome::ok(out.trim_end_matches('\n').to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher, String> {
    GlobBuilder::new(pattern)
        .literal_separator(false)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|err| format!("invalid glob pattern '{pattern}': {err}"))
}

fn glob_matches_path(matcher: &GlobMatcher, raw_pattern: &str, rel: &str) -> bool {
    if matcher.is_match(rel) {
        return true;
    }
    // Convenience: allow `**/*.ext` to also match root-level `file.ext`.
    if let Some(stripped) = raw_pattern.strip_prefix("**/")
        && let Ok(alt) = compile_glob(stripped)
        && alt.is_match(rel)
    {
        return true;
    }
    false
}

fn exec_glob(vfs: &VirtualFs, args: &Value) -> ToolOutcome {
    let parsed: GlobArgs = match decode_args("glob", args) {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::err(msg),
    };
    let prefix = match normalize_dir_prefix(parsed.path.as_deref()) {
        Ok(p) => p,
        Err(err) => return ToolOutcome::err(err),
    };
    let matcher = match compile_glob(&parsed.pattern) {
        Ok(m) => m,
        Err(err) => return ToolOutcome::err(err),
    };
    let prefix_slash = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };

    let mut matches = Vec::new();
    let mut truncated = false;
    for path in vfs.files().keys() {
        let rel = if prefix.is_empty() {
            path.as_str()
        } else if let Some(rest) = path.strip_prefix(&prefix_slash) {
            rest
        } else {
            continue;
        };
        if glob_matches_path(&matcher, &parsed.pattern, rel) {
            if matches.len() >= MAX_GLOB_MATCHES {
                truncated = true;
                break;
            }
            matches.push(path.clone());
        }
    }

    if matches.is_empty() {
        return ToolOutcome::ok("No files matched.");
    }
    let mut out = matches.join("\n");
    if truncated {
        let _ = write!(out, "\n... (truncated at {MAX_GLOB_MATCHES} matches)");
    }
    ToolOutcome::ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default)]
    ignore_case: bool,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    context: Option<usize>,
}

fn exec_grep(vfs: &VirtualFs, args: &Value) -> ToolOutcome {
    let parsed: GrepArgs = match decode_args("grep", args) {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::err(msg),
    };
    let prefix = match normalize_dir_prefix(parsed.path.as_deref()) {
        Ok(p) => p,
        Err(err) => return ToolOutcome::err(err),
    };
    let regex = match RegexBuilder::new(&parsed.pattern)
        .case_insensitive(parsed.ignore_case)
        .size_limit(10 << 20)
        .build()
    {
        Ok(re) => re,
        Err(err) => return ToolOutcome::err(format!("invalid regex '{}': {err}", parsed.pattern)),
    };
    let file_glob = match parsed.glob.as_deref() {
        Some(g) if !g.trim().is_empty() => match compile_glob(g) {
            Ok(m) => Some((g.to_string(), m)),
            Err(err) => return ToolOutcome::err(err),
        },
        _ => None,
    };

    let max_results = parsed
        .max_results
        .unwrap_or(DEFAULT_GREP_MAX_RESULTS)
        .clamp(1, 1000);
    let context = parsed.context.unwrap_or(0).min(10);
    let prefix_slash = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };

    let mut out = String::new();
    let mut match_count = 0usize;
    let mut truncated = false;

    for (path, content) in vfs.files() {
        if !prefix.is_empty() && path != &prefix && !path.starts_with(&prefix_slash) {
            continue;
        }
        if let Some((raw_pat, matcher)) = &file_glob {
            let basename = path.rsplit('/').next().unwrap_or(path);
            if !glob_matches_path(matcher, raw_pat, path)
                && !glob_matches_path(matcher, raw_pat, basename)
            {
                continue;
            }
        }

        let lines = split_lines(content);
        let mut matched_indices: Vec<usize> = Vec::new();
        for (idx, line) in lines.iter().enumerate() {
            if regex.is_match(line) {
                if match_count >= max_results {
                    truncated = true;
                    break;
                }
                match_count += 1;
                matched_indices.push(idx);
            }
        }

        if matched_indices.is_empty() {
            continue;
        }

        let matched_set: BTreeSet<usize> = matched_indices.iter().copied().collect();
        let mut emit_indices: BTreeSet<usize> = BTreeSet::new();
        for &idx in &matched_indices {
            let start = idx.saturating_sub(context);
            let end = (idx + context).min(lines.len().saturating_sub(1));
            for i in start..=end {
                emit_indices.insert(i);
            }
        }

        let mut prev: Option<usize> = None;
        for idx in emit_indices {
            if context > 0
                && let Some(p) = prev
                && idx > p + 1
            {
                out.push_str("--\n");
            }
            let sep = if matched_set.contains(&idx) { ':' } else { '-' };
            let _ = writeln!(out, "{path}:{}{sep}{}", idx + 1, lines[idx]);
            prev = Some(idx);
        }

        if truncated {
            break;
        }
    }

    if match_count == 0 {
        return ToolOutcome::ok("No matches found.");
    }
    if truncated {
        let _ = writeln!(out, "... (truncated at {max_results} matches)");
    }
    ToolOutcome::ok(out.trim_end_matches('\n').to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TodoArgs {
    todos: Vec<TodoItem>,
}

fn exec_todo(todos: &mut Vec<TodoItem>, args: &Value) -> ToolOutcome {
    let parsed: TodoArgs = match decode_args("todo", args) {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::err(msg),
    };
    for item in &parsed.todos {
        if !matches!(
            item.status.as_str(),
            "pending" | "in_progress" | "completed"
        ) {
            return ToolOutcome::err(format!(
                "invalid todo status '{}' for item '{}' (expected pending, in_progress, or completed)",
                item.status, item.id
            ));
        }
    }
    *todos = parsed.todos;
    if todos.is_empty() {
        return ToolOutcome::ok("Todo list cleared.");
    }
    let mut out = String::from("Updated todo list:\n");
    for item in todos.iter() {
        let mark = match item.status.as_str() {
            "completed" => "[x]",
            "in_progress" => "[~]",
            _ => "[ ]",
        };
        let _ = writeln!(out, "{mark} {} — {}", item.id, item.content);
    }
    ToolOutcome::ok(out.trim_end_matches('\n').to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebFetchArgs {
    url: String,
    #[serde(default)]
    max_chars: Option<usize>,
}

fn exec_web_fetch(args: &Value) -> ToolOutcome {
    let parsed: WebFetchArgs = match decode_args("web_fetch", args) {
        Ok(v) => v,
        Err(msg) => return ToolOutcome::err(msg),
    };
    let trimmed = parsed.url.trim();
    let parsed_url = match Url::parse(trimmed) {
        Ok(u) => u,
        Err(err) => return ToolOutcome::err(format!("invalid URL '{trimmed}': {err}")),
    };
    if !matches!(parsed_url.scheme(), "http" | "https") {
        return ToolOutcome::err(format!(
            "web_fetch only supports http:// and https:// URLs (got '{}')",
            parsed_url.scheme()
        ));
    }
    let max_chars = parsed
        .max_chars
        .unwrap_or(DEFAULT_WEB_FETCH_MAX_CHARS)
        .clamp(256, MAX_WEB_FETCH_CHARS);
    ToolOutcome::DelegateWebFetch {
        url: parsed_url.to_string(),
        max_chars,
    }
}

fn decode_args<T: for<'de> Deserialize<'de>>(tool: &str, args: &Value) -> Result<T, String> {
    let value = if args.is_null() {
        json!({})
    } else {
        args.clone()
    };
    serde_json::from_value(value).map_err(|err| format!("invalid arguments for {tool}: {err}"))
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if text.ends_with('\n') && lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

fn truncate_output(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let prefix: String = text.chars().take(max_chars).collect();
    format!("{prefix}\n... [output truncated at {max_chars} chars]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_schemas_include_all_ten_tools() {
        let schemas = tool_schemas();
        let names: Vec<&str> = schemas.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "read",
                "write",
                "edit",
                "multi_edit",
                "delete_file",
                "ls",
                "glob",
                "grep",
                "todo",
                "web_fetch"
            ]
        );
        assert!(is_read_only("read"));
        assert!(is_read_only("grep"));
        assert!(!is_read_only("write"));
        assert!(!is_read_only("edit"));
        assert!(!is_read_only("multi_edit"));
        assert!(!is_read_only("delete_file"));
    }

    #[test]
    fn read_write_edit_multi_edit_delete_lifecycle() {
        let mut vfs = VirtualFs::new();
        let mut todos = Vec::new();

        // Write
        let out = execute_tool(
            &mut vfs,
            &mut todos,
            "write",
            &json!({"path": "src/demo.txt", "content": "alpha\nbeta\ngamma\nbeta\n"}),
        );
        match out {
            ToolOutcome::Completed {
                is_error,
                files_changed,
                diff,
                ..
            } => {
                assert!(!is_error);
                assert_eq!(files_changed, vec!["src/demo.txt"]);
                assert!(diff.unwrap().contains("+alpha"));
            }
            _ => panic!("expected completed"),
        }

        // Read with offset & limit
        let out = execute_tool(
            &mut vfs,
            &mut todos,
            "read",
            &json!({"path": "src/demo.txt", "offset": 2, "limit": 2}),
        );
        match out {
            ToolOutcome::Completed {
                output, is_error, ..
            } => {
                assert!(!is_error);
                assert!(output.contains("   2 | beta"));
                assert!(output.contains("   3 | gamma"));
                assert!(output.contains("1 more lines"));
            }
            _ => panic!("expected completed"),
        }

        // Ambiguous edit fails without replace_all
        let out = execute_tool(
            &mut vfs,
            &mut todos,
            "edit",
            &json!({"path": "src/demo.txt", "old_string": "beta", "new_string": "BETA"}),
        );
        assert!(matches!(out, ToolOutcome::Completed { is_error: true, .. }));

        // Preview diff works before mutating
        let preview = preview_diff(
            &vfs,
            "edit",
            &json!({"path": "src/demo.txt", "old_string": "alpha", "new_string": "ALPHA"}),
        )
        .expect("preview diff");
        assert!(preview.contains("-alpha"));
        assert!(preview.contains("+ALPHA"));

        // Atomic multi_edit rollback when second edit fails
        let out = execute_tool(
            &mut vfs,
            &mut todos,
            "multi_edit",
            &json!({
                "path": "src/demo.txt",
                "edits": [
                    {"old_string": "alpha", "new_string": "ALPHA"},
                    {"old_string": "does-not-exist", "new_string": "X"}
                ]
            }),
        );
        assert!(matches!(out, ToolOutcome::Completed { is_error: true, .. }));
        assert!(vfs.read("src/demo.txt").unwrap().starts_with("alpha\n"));

        // Atomic multi_edit succeeds when all edits match
        let out = execute_tool(
            &mut vfs,
            &mut todos,
            "multi_edit",
            &json!({
                "path": "src/demo.txt",
                "edits": [
                    {"old_string": "alpha", "new_string": "ALPHA"},
                    {"old_string": "beta", "new_string": "BETA", "replace_all": true}
                ]
            }),
        );
        assert!(matches!(
            out,
            ToolOutcome::Completed {
                is_error: false,
                ..
            }
        ));
        assert_eq!(
            vfs.read("src/demo.txt").unwrap(),
            "ALPHA\nBETA\ngamma\nBETA\n"
        );

        // Delete
        let out = execute_tool(
            &mut vfs,
            &mut todos,
            "delete_file",
            &json!({"path": "src/demo.txt"}),
        );
        assert!(matches!(
            out,
            ToolOutcome::Completed {
                is_error: false,
                ..
            }
        ));
        assert!(!vfs.exists("src/demo.txt").unwrap());
    }

    #[test]
    fn ls_glob_grep_todo_and_web_fetch() {
        let mut vfs = VirtualFs::new();
        vfs.load_template("ts-web").unwrap();
        let mut todos = Vec::new();

        // ls root
        let ToolOutcome::Completed {
            output, is_error, ..
        } = execute_tool(&mut vfs, &mut todos, "ls", &json!({}))
        else {
            panic!("expected completed");
        };
        assert!(!is_error);
        assert!(output.contains("src/ (3 files)"));
        assert!(output.contains("package.json"));

        // glob
        let ToolOutcome::Completed {
            output, is_error, ..
        } = execute_tool(&mut vfs, &mut todos, "glob", &json!({"pattern": "**/*.ts"}))
        else {
            panic!("expected completed");
        };
        assert!(!is_error);
        assert!(output.contains("src/counter.ts"));
        assert!(output.contains("src/main.ts"));

        // grep with context and case insensitivity
        let ToolOutcome::Completed {
            output, is_error, ..
        } = execute_tool(
            &mut vfs,
            &mut todos,
            "grep",
            &json!({"pattern": "createcounter", "ignore_case": true, "context": 1, "glob": "*.ts"}),
        )
        else {
            panic!("expected completed");
        };
        assert!(!is_error);
        assert!(output.contains("src/counter.ts:6:"));
        assert!(output.contains("src/main.ts:1:"));

        // todo
        let ToolOutcome::Completed {
            output, is_error, ..
        } = execute_tool(
            &mut vfs,
            &mut todos,
            "todo",
            &json!({
                "todos": [
                    {"id": "1", "content": "Inspect files", "status": "completed"},
                    {"id": "2", "content": "Edit counter", "status": "in_progress"}
                ]
            }),
        )
        else {
            panic!("expected completed");
        };
        assert!(!is_error);
        assert_eq!(todos.len(), 2);
        assert!(output.contains("[x] 1"));
        assert!(output.contains("[~] 2"));

        // web_fetch delegates valid http(s) URLs and rejects bad schemes
        let out = execute_tool(
            &mut vfs,
            &mut todos,
            "web_fetch",
            &json!({"url": "https://example.com/docs", "max_chars": 4096}),
        );
        assert_eq!(
            out,
            ToolOutcome::DelegateWebFetch {
                url: "https://example.com/docs".to_string(),
                max_chars: 4096,
            }
        );

        let bad = execute_tool(
            &mut vfs,
            &mut todos,
            "web_fetch",
            &json!({"url": "file:///etc/passwd"}),
        );
        assert!(matches!(bad, ToolOutcome::Completed { is_error: true, .. }));
    }
}
