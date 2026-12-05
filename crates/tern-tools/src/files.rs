//! File, directory, and search tools.
//!
//! Ported from `internal/tools/files.go`. Every path is resolved through
//! [`tern_safepath`], so traversal outside the workspace, symlinked escapes,
//! FIFOs, and oversized files are rejected before a tool opens anything.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use similar::TextDiff;

use tern_safepath::{
    SafePathError, read_regular_file_capped, resolve_with_ancestors, resolve_workspace_path,
};

use crate::error::ToolError;
use crate::registry::{
    DEFAULT_GREP_MAX_RESULTS, DEFAULT_READ_LIMIT, MAX_GLOB_MATCHES, TOOL_EDIT, TOOL_GLOB,
    TOOL_GREP, TOOL_LS, TOOL_MULTI_EDIT, TOOL_READ, TOOL_WRITE, Tool, ToolContext, ToolResult,
    string_list,
};

/// Maximum number of bytes the read tool will load.
pub const MAX_READ_FILE_BYTES: u64 = 20 << 20;
/// Maximum number of bytes the edit tools will load.
pub const MAX_EDIT_FILE_BYTES: u64 = 10 << 20;
/// Maximum number of bytes grep will load per file.
pub const MAX_GREP_FILE_BYTES: u64 = 20 << 20;
/// Maximum number of candidate files grep collects before it stops walking.
/// This bounds memory on very large trees; matches from the first files found
/// are still returned.
pub const MAX_GREP_CANDIDATES: usize = 50_000;
/// Maximum number of bytes of unified diff attached to a result.
pub const MAX_DIFF_BYTES: usize = 256 << 10;

/// Decodes strict tool arguments, rejecting unknown fields so that the
/// published schemas stay honest. `Null` and empty arguments decode to the
/// default value.
pub(crate) fn parse_args<T: DeserializeOwned>(tool: &str, args: &Value) -> Result<T, ToolError> {
    let value = if args.is_null() {
        json!({})
    } else {
        args.clone()
    };
    serde_json::from_value(value).map_err(|err| ToolError::invalid_arguments(tool, err))
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

/// Resolves a user-supplied path against the workspace root, expanding a
/// leading `~` and verifying containment.
fn resolve_path(tool: &str, ctx: &ToolContext, raw: &str) -> Result<PathBuf, ToolError> {
    let trimmed = raw.trim();
    let candidate = if trimmed.is_empty() {
        PathBuf::from(".")
    } else if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        let home = home_dir().ok_or_else(|| {
            ToolError::new(tool, "resolve home directory: home directory is not set")
        })?;
        let rest = trimmed[1..].trim_start_matches(['/', '\\']);
        if rest.is_empty() {
            home
        } else {
            home.join(rest)
        }
    } else {
        PathBuf::from(trimmed)
    };
    let work_dir = ctx.working_dir();
    resolve_workspace_path(&work_dir, &candidate).map_err(|err| match err {
        SafePathError::Io(io) => ToolError::new(tool, format!("{}: {io}", candidate.display())),
        other => ToolError::new(tool, other),
    })
}

fn slash(path: &Path) -> String {
    let mut out = String::new();
    for component in path.components() {
        let part = component.as_os_str().to_string_lossy();
        if part.is_empty() {
            continue;
        }
        if component == std::path::Component::RootDir {
            out.push('/');
            continue;
        }
        if !out.is_empty() && !out.ends_with('/') {
            out.push('/');
        }
        out.push_str(&part);
    }
    if out.is_empty() { ".".to_string() } else { out }
}

/// Renders `absolute` relative to the workspace when possible.
/// Appends language-server diagnostics to a successful edit result.
///
/// Diagnostics are best-effort: a missing language server, a timeout, or a
/// server crash leaves the result untouched.
async fn append_lsp_diagnostics(ctx: &ToolContext, rel_path: &str, result: &mut ToolResult) {
    let Some(lsp) = &ctx.lsp else {
        return;
    };
    let timeout = std::time::Duration::from_millis(crate::lsp::DEFAULT_DIAGNOSTICS_TIMEOUT_MS);
    let Ok(diagnostics) = lsp.diagnostics(rel_path, timeout).await else {
        return;
    };
    if diagnostics.is_empty() {
        return;
    }
    result.output.push_str("\n\n[LSP diagnostics]\n");
    result
        .output
        .push_str(&crate::lsp::LspManager::format_diagnostics(&diagnostics));
}

fn display_path(ctx: &ToolContext, absolute: &Path) -> String {
    if let Ok(base) = resolve_with_ancestors(ctx.working_dir())
        && let Ok(rel) = absolute.strip_prefix(&base)
    {
        if rel.as_os_str().is_empty() {
            return ".".to_string();
        }
        return slash(rel);
    }
    slash(absolute)
}

fn read_bytes(tool: &str, path: &Path, max: u64) -> Result<Vec<u8>, ToolError> {
    read_regular_file_capped(path, max, false)
        .map(|(data, _)| data)
        .map_err(|err| ToolError::from_safepath(tool, path, err))
}

/// Decodes editable file content strictly.
///
/// Editing through `String::from_utf8_lossy` would silently rewrite every
/// invalid byte as U+FFFD and corrupt the file, so invalid UTF-8 is refused
/// with an actionable error instead.
fn decode_editable_text(tool: &str, data: &[u8]) -> Result<String, ToolError> {
    String::from_utf8(data.to_vec()).map_err(|_| {
        ToolError::new(
            tool,
            "file is not valid UTF-8; use bash or convert encoding before editing",
        )
    })
}

/// Detects binary content the same way Go's tools do: a NUL byte in the first
/// 8 KiB.
fn looks_binary(data: &[u8]) -> bool {
    let probe = &data[..data.len().min(8192)];
    probe.contains(&0)
}

/// Splits text into lines, accepting LF and CRLF endings and dropping the
/// trailing empty line produced by a final newline.
fn split_lines(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n");
    let mut lines: Vec<String> = normalized.split('\n').map(str::to_string).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

fn file_uses_crlf(text: &str) -> bool {
    text.contains("\r\n")
}

/// Converts line endings in `text` to the file's convention.
fn normalize_eol(text: &str, crlf: bool) -> String {
    let normalized = text.replace("\r\n", "\n");
    if crlf {
        normalized.replace('\n', "\r\n")
    } else {
        normalized
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn create_temp_file(dir: &Path) -> io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    for _ in 0..64 {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".tern-write-{pid}-{n}"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique temporary file",
    ))
}

fn write_and_replace(
    tmp: &Path,
    path: &Path,
    mut file: File,
    data: &[u8],
    permissions: Option<fs::Permissions>,
) -> io::Result<()> {
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    if let Some(permissions) = permissions {
        fs::set_permissions(tmp, permissions)?;
    }
    fs::rename(tmp, path)
}

/// Writes `data` to `path` through a temporary file in the same directory,
/// preserving the existing file mode.
fn write_file_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let permissions = fs::metadata(path).ok().map(|meta| meta.permissions());
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    fs::create_dir_all(&dir)?;
    let (tmp, file) = create_temp_file(&dir)?;
    let outcome = write_and_replace(&tmp, path, file, data, permissions);
    if outcome.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    outcome
}

/// Reads an existing regular text file for diffing, ignoring binary,
/// oversized, or unreadable files.
fn existing_text(path: &Path, max: u64) -> Option<String> {
    let (data, _) = read_regular_file_capped(path, max, true).ok()?;
    if looks_binary(&data) {
        return None;
    }
    String::from_utf8(data).ok()
}

/// Builds a unified diff between `old` and `new`, capped at
/// [`MAX_DIFF_BYTES`].
fn unified_diff(display: &str, old: &str, new: &str) -> Option<String> {
    if old == new {
        return None;
    }
    let text = TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{display}"), &format!("b/{display}"))
        .to_string();
    if text.len() > MAX_DIFF_BYTES {
        let capped: String = text.chars().take(MAX_DIFF_BYTES).collect();
        return Some(format!(
            "{capped}\n[... diff truncated at {MAX_DIFF_BYTES} chars ...]"
        ));
    }
    Some(text)
}

/// A compiled glob pattern that matches slash-separated relative paths.
///
/// `**` matches zero or more path segments while `*` and `?` stay inside one
/// segment, matching the semantics of Go's `matchGlob`.
#[derive(Debug, Clone, Default)]
pub(crate) struct GlobPattern {
    matchers: Vec<GlobMatcher>,
}

impl GlobPattern {
    /// Compiles `pattern`. Invalid glob syntax yields a pattern that never
    /// matches, mirroring `filepath.Match`'s error behaviour.
    pub(crate) fn new(pattern: &str) -> Self {
        let mut normalized = pattern.replace('\\', "/");
        while let Some(rest) = normalized.strip_prefix("./") {
            normalized = rest.to_string();
        }
        let trimmed = normalized.trim_start_matches('/').to_string();
        if trimmed.is_empty() {
            return Self::default();
        }
        let mut candidates = vec![trimmed.clone()];
        // `**/x` must also match `x` at the search root.
        if let Some(rest) = trimmed.strip_prefix("**/")
            && !rest.is_empty()
        {
            candidates.push(rest.to_string());
        }

        let mut matchers = Vec::new();
        for candidate in candidates {
            let Ok(glob) = GlobBuilder::new(&candidate).literal_separator(true).build() else {
                return Self::default();
            };
            matchers.push(glob.compile_matcher());
        }
        Self { matchers }
    }

    /// Reports whether `path` matches the pattern.
    pub(crate) fn is_match(&self, path: &str) -> bool {
        let mut normalized = path.replace('\\', "/");
        while let Some(rest) = normalized.strip_prefix("./") {
            normalized = rest.to_string();
        }
        self.matchers
            .iter()
            .any(|matcher| matcher.is_match(&normalized))
    }
}

/// Matches a slash-separated glob against a slash-separated path.
///
/// `**` matches zero or more path segments; `*` and `?` match within a single
/// segment. Invalid patterns never match.
pub fn match_glob(pattern: &str, path: &str) -> bool {
    GlobPattern::new(pattern).is_match(path)
}

// ---------------------------------------------------------------------------
// read
// ---------------------------------------------------------------------------

/// Reads a slice of a text file with line numbers.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReadTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    offset: i64,
    #[serde(default)]
    limit: i64,
}

impl ReadTool {
    /// Returns the read tool.
    pub fn new() -> Self {
        Self
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the workspace or absolute."},
                "offset": {"type": "integer", "description": "1-based line number to start reading from.", "minimum": 1},
                "limit": {"type": "integer", "description": "Maximum number of lines to read (default 200).", "minimum": 1}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }
}

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &'static str {
        TOOL_READ
    }

    fn description(&self) -> &'static str {
        "Read a text file and return its contents with line numbers. Use offset and limit to page through large files."
    }

    fn parameters_schema(&self) -> Value {
        Self::schema()
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_parallel_safe(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: ReadArgs = parse_args(TOOL_READ, &args)?;
        if args.path.trim().is_empty() {
            return Err(ToolError::new(
                TOOL_READ,
                "missing required argument \"path\"",
            ));
        }
        if args.limit < 0 {
            return Err(ToolError::new(TOOL_READ, "limit must be positive"));
        }
        ctx.check_cancelled(TOOL_READ)?;

        let absolute = resolve_path(TOOL_READ, ctx, &args.path)?;
        let data = read_bytes(TOOL_READ, &absolute, MAX_READ_FILE_BYTES)?;
        let display = display_path(ctx, &absolute);
        if looks_binary(&data) {
            return Err(ToolError::new(
                TOOL_READ,
                format!("{display} appears to be a binary file"),
            ));
        }

        let text = String::from_utf8_lossy(&data);
        let lines = split_lines(&text);
        let total = lines.len();
        let limit = if args.limit == 0 {
            DEFAULT_READ_LIMIT
        } else {
            args.limit as usize
        };
        let offset = if args.offset <= 0 {
            1
        } else {
            args.offset as usize
        };

        let metadata = Map::from_iter([
            (
                "files_read".to_string(),
                string_list([absolute.display().to_string()]),
            ),
            ("total_lines".to_string(), json!(total)),
        ]);

        if offset > total {
            return Ok(ToolResult {
                output: format!(
                    "({display} has {total} lines; offset {offset} is past end of file)"
                ),
                metadata,
                ..ToolResult::default()
            });
        }

        let end = (offset - 1 + limit).min(total);
        let mut out = String::new();
        for (index, line) in lines
            .iter()
            .enumerate()
            .take(end)
            .skip(offset.saturating_sub(1))
        {
            if index + 1 > offset {
                out.push('\n');
            }
            out.push_str(&format!("{} | {line}", index + 1));
        }

        Ok(ToolResult {
            output: ctx.truncate(&out),
            metadata,
            ..ToolResult::default()
        })
    }
}

// ---------------------------------------------------------------------------
// write
// ---------------------------------------------------------------------------

/// Writes or creates a file.
#[derive(Debug, Default, Clone, Copy)]
pub struct WriteTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}

impl WriteTool {
    /// Returns the write tool.
    pub fn new() -> Self {
        Self
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the workspace or absolute."},
                "content": {"type": "string", "description": "Full file content to write."}
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }
}

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &'static str {
        TOOL_WRITE
    }

    fn description(&self) -> &'static str {
        "Write content to a file, creating parent directories as needed. Overwrites the existing file atomically."
    }

    fn parameters_schema(&self) -> Value {
        Self::schema()
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: WriteArgs = parse_args(TOOL_WRITE, &args)?;
        if args.path.trim().is_empty() {
            return Err(ToolError::new(
                TOOL_WRITE,
                "missing required argument \"path\"",
            ));
        }
        ctx.check_cancelled(TOOL_WRITE)?;

        let absolute = resolve_path(TOOL_WRITE, ctx, &args.path)?;
        let display = display_path(ctx, &absolute);
        let previous = existing_text(&absolute, MAX_EDIT_FILE_BYTES).unwrap_or_default();
        ctx.record_checkpoint(TOOL_WRITE, &absolute)?;
        write_file_atomic(&absolute, args.content.as_bytes())
            .map_err(|err| ToolError::io(TOOL_WRITE, format!("write {display}"), err))?;

        let mut result =
            ToolResult::new(format!("wrote {} bytes to {display}", args.content.len()))
                .with_metadata(
                    "files_changed",
                    string_list([absolute.display().to_string()]),
                )
                .with_metadata("bytes_written", json!(args.content.len()));
        if let Some(diff) = unified_diff(&display, &previous, &args.content) {
            result.diff = Some(diff);
        }
        append_lsp_diagnostics(ctx, &display, &mut result).await;
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// edit
// ---------------------------------------------------------------------------

/// Replaces one exact string in a file.
#[derive(Debug, Default, Clone, Copy)]
pub struct EditTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

impl EditTool {
    /// Returns the edit tool.
    pub fn new() -> Self {
        Self
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the workspace or absolute."},
                "old_string": {"type": "string", "description": "Exact text to replace. Must match uniquely unless replace_all is true."},
                "new_string": {"type": "string", "description": "Replacement text."},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence instead of requiring a unique match."}
            },
            "required": ["path", "old_string", "new_string"],
            "additionalProperties": false
        })
    }
}

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &'static str {
        TOOL_EDIT
    }

    fn description(&self) -> &'static str {
        "Replace an exact string in a file. Fails when the text is missing or ambiguous unless replace_all is set. CRLF line endings are preserved."
    }

    fn parameters_schema(&self) -> Value {
        Self::schema()
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: EditArgs = parse_args(TOOL_EDIT, &args)?;
        if args.path.trim().is_empty() {
            return Err(ToolError::new(
                TOOL_EDIT,
                "missing required argument \"path\"",
            ));
        }
        if args.old_string.is_empty() {
            return Err(ToolError::new(TOOL_EDIT, "old_string must not be empty"));
        }
        ctx.check_cancelled(TOOL_EDIT)?;

        let absolute = resolve_path(TOOL_EDIT, ctx, &args.path)?;
        let original = read_bytes(TOOL_EDIT, &absolute, MAX_EDIT_FILE_BYTES)?;
        let content = decode_editable_text(TOOL_EDIT, &original)?;
        let crlf = file_uses_crlf(&content);
        let old = normalize_eol(&args.old_string, crlf);
        let new_text = normalize_eol(&args.new_string, crlf);
        let display = display_path(ctx, &absolute);

        let count = content.matches(&old).count();
        if count == 0 {
            return Err(ToolError::new(
                TOOL_EDIT,
                format!("old_string not found in {display}"),
            ));
        }
        if count > 1 && !args.replace_all {
            return Err(ToolError::new(
                TOOL_EDIT,
                format!(
                    "old_string matches {count} times in {display}; add more context or set replace_all"
                ),
            ));
        }

        let updated = if args.replace_all {
            content.replace(&old, &new_text)
        } else {
            content.replacen(&old, &new_text, 1)
        };
        if updated == content {
            return Ok(ToolResult::new(format!("no changes needed in {display}"))
                .with_metadata("files_changed", json!([]))
                .with_metadata("replacements", json!(0)));
        }

        ctx.record_checkpoint(TOOL_EDIT, &absolute)?;
        write_file_atomic(&absolute, updated.as_bytes())
            .map_err(|err| ToolError::io(TOOL_EDIT, format!("write {display}"), err))?;

        let mut result = ToolResult::new(format!("replaced {count} occurrence(s) in {display}"))
            .with_metadata(
                "files_changed",
                string_list([absolute.display().to_string()]),
            )
            .with_metadata("replacements", json!(count));
        if let Some(diff) = unified_diff(&display, &content, &updated) {
            result.diff = Some(diff);
        }
        append_lsp_diagnostics(ctx, &display, &mut result).await;
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// multi_edit
// ---------------------------------------------------------------------------

/// Applies an ordered list of exact replacements to one file atomically.
#[derive(Debug, Default, Clone, Copy)]
pub struct MultiEditTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiEditArgs {
    path: String,
    edits: Vec<MultiEditEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiEditEntry {
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

impl MultiEditTool {
    /// Returns the multi_edit tool.
    pub fn new() -> Self {
        Self
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the workspace or absolute."},
                "edits": {
                    "type": "array",
                    "description": "Ordered edits applied to the file content in memory before writing.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_string": {"type": "string"},
                            "new_string": {"type": "string"},
                            "replace_all": {"type": "boolean"}
                        },
                        "required": ["old_string", "new_string"],
                        "additionalProperties": false
                    },
                    "minItems": 1
                }
            },
            "required": ["path", "edits"],
            "additionalProperties": false
        })
    }
}

#[async_trait]
impl Tool for MultiEditTool {
    fn name(&self) -> &'static str {
        TOOL_MULTI_EDIT
    }

    fn description(&self) -> &'static str {
        "Apply several exact string replacements to one file atomically. If any edit fails, the file is left untouched."
    }

    fn parameters_schema(&self) -> Value {
        Self::schema()
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: MultiEditArgs = parse_args(TOOL_MULTI_EDIT, &args)?;
        if args.path.trim().is_empty() {
            return Err(ToolError::new(
                TOOL_MULTI_EDIT,
                "missing required argument \"path\"",
            ));
        }
        if args.edits.is_empty() {
            return Err(ToolError::new(
                TOOL_MULTI_EDIT,
                "edits must contain at least one edit",
            ));
        }
        ctx.check_cancelled(TOOL_MULTI_EDIT)?;

        let absolute = resolve_path(TOOL_MULTI_EDIT, ctx, &args.path)?;
        let original = read_bytes(TOOL_MULTI_EDIT, &absolute, MAX_EDIT_FILE_BYTES)?;
        let original_text = decode_editable_text(TOOL_MULTI_EDIT, &original)?;
        let crlf = file_uses_crlf(&original_text);
        let display = display_path(ctx, &absolute);
        let mut content = original_text.clone();
        let mut total_replacements = 0usize;

        for (index, edit) in args.edits.iter().enumerate() {
            let number = index + 1;
            if edit.old_string.is_empty() {
                return Err(ToolError::new(
                    TOOL_MULTI_EDIT,
                    format!("edit {number}: old_string must not be empty"),
                ));
            }
            let old = normalize_eol(&edit.old_string, crlf);
            let new_text = normalize_eol(&edit.new_string, crlf);
            let count = content.matches(&old).count();
            if count == 0 {
                return Err(ToolError::new(
                    TOOL_MULTI_EDIT,
                    format!(
                        "edit {number}: old_string not found in {display}; file was not modified"
                    ),
                ));
            }
            if count > 1 && !edit.replace_all {
                return Err(ToolError::new(
                    TOOL_MULTI_EDIT,
                    format!(
                        "edit {number}: old_string matches {count} times in {display}; add more context or set replace_all; file was not modified"
                    ),
                ));
            }
            if edit.replace_all {
                total_replacements += count;
                content = content.replace(&old, &new_text);
            } else {
                total_replacements += 1;
                content = content.replacen(&old, &new_text, 1);
            }
        }

        if content == original_text {
            return Ok(ToolResult::new(format!("no changes needed in {display}"))
                .with_metadata("files_changed", json!([]))
                .with_metadata("replacements", json!(0)));
        }

        ctx.record_checkpoint(TOOL_MULTI_EDIT, &absolute)?;
        write_file_atomic(&absolute, content.as_bytes())
            .map_err(|err| ToolError::io(TOOL_MULTI_EDIT, format!("write {display}"), err))?;

        let mut result =
            ToolResult::new(format!("applied {} edit(s) to {display}", args.edits.len()))
                .with_metadata(
                    "files_changed",
                    string_list([absolute.display().to_string()]),
                )
                .with_metadata("replacements", json!(total_replacements));
        if let Some(diff) = unified_diff(&display, &original_text, &content) {
            result.diff = Some(diff);
        }
        append_lsp_diagnostics(ctx, &display, &mut result).await;
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// ls
// ---------------------------------------------------------------------------

/// Lists a directory.
#[derive(Debug, Default, Clone, Copy)]
pub struct LSTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LSArgs {
    #[serde(default)]
    path: String,
    #[serde(default)]
    all: bool,
    #[serde(default)]
    include_git: bool,
}

impl LSTool {
    /// Returns the ls tool.
    pub fn new() -> Self {
        Self
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Directory (or file) to list. Defaults to the workspace root."},
                "all": {"type": "boolean", "description": "Include hidden entries (names starting with a dot)."},
                "include_git": {"type": "boolean", "description": "Include the .git directory (skipped by default)."}
            },
            "additionalProperties": false
        })
    }
}

#[async_trait]
impl Tool for LSTool {
    fn name(&self) -> &'static str {
        TOOL_LS
    }

    fn description(&self) -> &'static str {
        "List directory entries sorted by name. Directories end with '/', files show their size. Hidden files and .git are skipped unless requested."
    }

    fn parameters_schema(&self) -> Value {
        Self::schema()
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_parallel_safe(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: LSArgs = parse_args(TOOL_LS, &args)?;
        ctx.check_cancelled(TOOL_LS)?;

        let absolute = resolve_path(TOOL_LS, ctx, &args.path)?;
        let display = display_path(ctx, &absolute);
        let metadata = fs::metadata(&absolute)
            .map_err(|err| ToolError::io(TOOL_LS, format!("stat {display}"), err))?;

        if !metadata.is_dir() {
            return Ok(ToolResult::new(format!("{display}  {}B", metadata.len()))
                .with_metadata("path", json!(absolute.display().to_string()))
                .with_metadata("entries", json!(1)));
        }

        let entries = fs::read_dir(&absolute)
            .map_err(|err| ToolError::io(TOOL_LS, format!("read directory {display}"), err))?;
        let mut rows: Vec<(String, bool, u64)> = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" && !args.include_git {
                continue;
            }
            if !args.all && name.starts_with('.') {
                continue;
            }
            let mut is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            let mut size = 0u64;
            if let Ok(meta) = entry.metadata() {
                size = meta.len();
                is_dir = is_dir || meta.is_dir();
            }
            rows.push((name, is_dir, size));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));

        let mut out = String::new();
        for (index, (name, is_dir, size)) in rows.iter().enumerate() {
            if index > 0 {
                out.push('\n');
            }
            if *is_dir {
                out.push_str(name);
                out.push('/');
            } else {
                out.push_str(&format!("{name}  {size}B"));
            }
        }

        Ok(ToolResult {
            output: ctx.truncate(&out),
            metadata: Map::from_iter([
                ("path".to_string(), json!(absolute.display().to_string())),
                ("entries".to_string(), json!(rows.len())),
            ]),
            ..ToolResult::default()
        })
    }
}

// ---------------------------------------------------------------------------
// glob
// ---------------------------------------------------------------------------

/// Matches paths recursively.
#[derive(Debug, Default, Clone, Copy)]
pub struct GlobTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    #[serde(default)]
    path: String,
}

impl GlobTool {
    /// Returns the glob tool.
    pub fn new() -> Self {
        Self
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Glob pattern. '**' matches zero or more directories, '*' and '?' match within a path segment."},
                "path": {"type": "string", "description": "Directory to search under. Defaults to the workspace root."}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }
}

fn walk_builder(base: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(base);
    // Honour every ignore source, exactly like `tern_context::index_repo` and
    // the documented grep/glob behaviour. `require_git(false)` keeps
    // `.gitignore` rules effective outside a real checkout, so ignored build
    // output such as `target/` is never searched.
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .parents(false)
        .require_git(false)
        .follow_links(false);
    builder.filter_entry(|entry| {
        entry.depth() == 0 || !matches!(entry.file_name().to_str(), Some(".git" | "node_modules"))
    });
    builder
}

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &'static str {
        TOOL_GLOB
    }

    fn description(&self) -> &'static str {
        "Find files by glob pattern under the workspace. Supports '**', '*' and '?', skips .git and node_modules, and returns sorted matches."
    }

    fn parameters_schema(&self) -> Value {
        Self::schema()
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_parallel_safe(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: GlobArgs = parse_args(TOOL_GLOB, &args)?;
        let mut pattern = args.pattern.trim().replace('\\', "/");
        if pattern.is_empty() {
            return Err(ToolError::new(
                TOOL_GLOB,
                "missing required argument \"pattern\"",
            ));
        }
        let dirs_only = pattern.ends_with('/');
        while pattern.ends_with('/') {
            pattern.pop();
        }
        if pattern.is_empty() {
            return Err(ToolError::new(TOOL_GLOB, "pattern must not be empty"));
        }
        ctx.check_cancelled(TOOL_GLOB)?;

        let base = resolve_path(TOOL_GLOB, ctx, &args.path)?;
        let metadata = fs::metadata(&base).map_err(|err| {
            ToolError::io(TOOL_GLOB, format!("stat {}", display_path(ctx, &base)), err)
        })?;
        let matcher = GlobPattern::new(&pattern);

        let mut matches: Vec<String> = Vec::new();
        let mut truncated = false;

        if !metadata.is_dir() {
            let name = base
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if matcher.is_match(&name) && !dirs_only {
                matches.push(display_path(ctx, &base));
            }
        } else {
            for entry in walk_builder(&base).build() {
                ctx.check_cancelled(TOOL_GLOB)?;
                let Ok(entry) = entry else { continue };
                if entry.depth() == 0 {
                    continue;
                }
                let path = entry.path();
                let Ok(relative) = path.strip_prefix(&base) else {
                    continue;
                };
                let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
                if dirs_only && !is_dir {
                    continue;
                }
                if !matcher.is_match(&slash(relative)) {
                    continue;
                }
                if matches.len() >= MAX_GLOB_MATCHES {
                    truncated = true;
                    break;
                }
                let mut display = display_path(ctx, path);
                if is_dir {
                    display.push('/');
                }
                matches.push(display);
            }
        }
        matches.sort();

        let metadata = Map::from_iter([
            ("matches".to_string(), json!(matches.len())),
            ("truncated".to_string(), json!(truncated)),
        ]);
        if matches.is_empty() {
            return Ok(ToolResult {
                output: format!("no files matched pattern {:?}", args.pattern),
                metadata,
                ..ToolResult::default()
            });
        }

        let mut out = matches.join("\n");
        if truncated {
            out.push_str(&format!(
                "\n[... glob capped at {MAX_GLOB_MATCHES} matches ...]"
            ));
        }
        Ok(ToolResult {
            output: ctx.truncate(&out),
            metadata,
            ..ToolResult::default()
        })
    }
}

// ---------------------------------------------------------------------------
// grep
// ---------------------------------------------------------------------------

/// Paths whose extension a `type` filter accepts.
fn type_matches(type_name: &str, path: &Path) -> bool {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let accepted: &[&str] = match type_name.to_ascii_lowercase().as_str() {
        "go" => &["go"],
        "rust" | "rs" => &["rs"],
        "python" | "py" => &["py", "pyi"],
        "javascript" | "js" => &["js", "mjs", "cjs", "jsx"],
        "typescript" | "ts" => &["ts", "tsx", "mts", "cts"],
        "json" => &["json", "jsonc"],
        "markdown" | "md" => &["md", "markdown"],
        "toml" => &["toml"],
        "yaml" | "yml" => &["yaml", "yml"],
        "html" => &["html", "htm"],
        "css" => &["css", "scss", "sass"],
        "shell" | "sh" => &["sh", "bash", "zsh"],
        "c" => &["c", "h"],
        "cpp" | "c++" => &["cc", "cpp", "cxx", "hpp", "hh", "hxx"],
        "java" => &["java"],
        "ruby" | "rb" => &["rb"],
        "sql" => &["sql"],
        other => return extension == other,
    };
    accepted.contains(&extension.as_str())
}

/// Searches file contents with a regular expression.
#[derive(Debug, Default, Clone, Copy)]
pub struct GrepTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    glob: String,
    #[serde(default)]
    ignore_case: bool,
    #[serde(default)]
    max_results: i64,
    #[serde(default)]
    context: i64,
    #[serde(rename = "type", default)]
    file_type: String,
}

impl GrepTool {
    /// Returns the grep tool.
    pub fn new() -> Self {
        Self
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Regular expression to search for."},
                "path": {"type": "string", "description": "File or directory to search. Defaults to the workspace root."},
                "glob": {"type": "string", "description": "Only search files matching this glob, for example '*.rs' or 'src/**/*.ts'."},
                "ignore_case": {"type": "boolean", "description": "Case-insensitive matching."},
                "max_results": {"type": "integer", "description": "Maximum number of matching lines to return (default 200).", "minimum": 1},
                "context": {"type": "integer", "description": "Number of context lines to show before and after each match.", "minimum": 0},
                "type": {"type": "string", "description": "Only search files of this type, for example 'rust', 'go', 'py', or a bare extension."}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }

    fn collect_candidates(
        ctx: &ToolContext,
        base: &Path,
        args: &GrepArgs,
    ) -> Result<Vec<PathBuf>, ToolError> {
        let metadata = fs::metadata(base).map_err(|err| {
            ToolError::io(TOOL_GREP, format!("stat {}", display_path(ctx, base)), err)
        })?;

        if !metadata.is_dir() {
            if !metadata.is_file() {
                return Err(ToolError::new(
                    TOOL_GREP,
                    format!("not a regular file: {}", base.display()),
                ));
            }
            return Ok(vec![base.to_path_buf()]);
        }

        let glob = if args.glob.trim().is_empty() {
            None
        } else {
            Some((GlobPattern::new(args.glob.trim()), args.glob.contains('/')))
        };
        let type_name = args.file_type.trim();
        let mut files = Vec::new();
        for entry in walk_builder(base).build() {
            ctx.check_cancelled(TOOL_GREP)?;
            let Ok(entry) = entry else { continue };
            if entry.depth() == 0 {
                continue;
            }
            let Some(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            let path = entry.path();
            let Ok(relative) = path.strip_prefix(base) else {
                continue;
            };
            let relative = slash(relative);
            if let Some((matcher, match_full_path)) = &glob {
                let target = if *match_full_path {
                    relative.as_str()
                } else {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or_default()
                };
                if !matcher.is_match(target) {
                    continue;
                }
            }
            if !type_name.is_empty() && !type_matches(type_name, path) {
                continue;
            }
            files.push(path.to_path_buf());
            if files.len() >= MAX_GREP_CANDIDATES {
                break;
            }
        }
        files.sort();
        Ok(files)
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &'static str {
        TOOL_GREP
    }

    fn description(&self) -> &'static str {
        "Search files for a regular expression, returning file:line:content matches. Skips .git and node_modules and honours ignore files."
    }

    fn parameters_schema(&self) -> Value {
        Self::schema()
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_parallel_safe(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: GrepArgs = parse_args(TOOL_GREP, &args)?;
        if args.pattern.is_empty() {
            return Err(ToolError::new(
                TOOL_GREP,
                "missing required argument \"pattern\"",
            ));
        }
        if args.max_results < 0 {
            return Err(ToolError::new(TOOL_GREP, "max_results must be positive"));
        }
        if args.context < 0 {
            return Err(ToolError::new(TOOL_GREP, "context must not be negative"));
        }
        let max_results = if args.max_results == 0 {
            DEFAULT_GREP_MAX_RESULTS
        } else {
            args.max_results as usize
        };
        let context = args.context as usize;
        ctx.check_cancelled(TOOL_GREP)?;

        let regex = RegexBuilder::new(&args.pattern)
            .case_insensitive(args.ignore_case)
            .build()
            .map_err(|err| ToolError::new(TOOL_GREP, format!("invalid pattern: {err}")))?;

        let base = resolve_path(TOOL_GREP, ctx, &args.path)?;
        let base_is_dir = fs::metadata(&base)
            .map_err(|err| {
                ToolError::io(TOOL_GREP, format!("stat {}", display_path(ctx, &base)), err)
            })?
            .is_dir();
        let files = Self::collect_candidates(ctx, &base, &args)?;

        let mut lines: Vec<String> = Vec::new();
        let mut matches = 0usize;
        'files: for file in files {
            ctx.check_cancelled(TOOL_GREP)?;
            let Ok(data) = read_bytes(TOOL_GREP, &file, MAX_GREP_FILE_BYTES) else {
                continue;
            };
            if looks_binary(&data) {
                continue;
            }
            let text = String::from_utf8_lossy(&data);
            let file_lines = split_lines(&text);
            let display = if base_is_dir {
                file.strip_prefix(&base)
                    .map(slash)
                    .unwrap_or_else(|_| slash(&file))
            } else {
                file.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| slash(&file))
            };

            let hits: Vec<usize> = file_lines
                .iter()
                .enumerate()
                .filter(|(_, line)| regex.is_match(line))
                .map(|(index, _)| index)
                .collect();
            if hits.is_empty() {
                continue;
            }

            if context == 0 {
                for index in hits {
                    lines.push(format!("{display}:{}:{}", index + 1, file_lines[index]));
                    matches += 1;
                    if matches >= max_results {
                        break 'files;
                    }
                }
                continue;
            }

            let hit_set: BTreeSet<usize> = hits.iter().copied().collect();
            let mut groups: Vec<(usize, usize)> = Vec::new();
            for &hit in &hits {
                let start = hit.saturating_sub(context);
                let end = (hit + context).min(file_lines.len() - 1);
                match groups.last_mut() {
                    Some(last) if start <= last.1 + 1 => last.1 = last.1.max(end),
                    _ => groups.push((start, end)),
                }
            }
            for (group_index, (start, end)) in groups.iter().enumerate() {
                if group_index > 0 {
                    lines.push("--".to_string());
                }
                for (index, line) in file_lines.iter().enumerate().take(*end + 1).skip(*start) {
                    let is_hit = hit_set.contains(&index);
                    let separator = if is_hit { ':' } else { '-' };
                    lines.push(format!(
                        "{display}{separator}{}{separator}{line}",
                        index + 1
                    ));
                    if is_hit {
                        matches += 1;
                        if matches >= max_results {
                            break 'files;
                        }
                    }
                }
            }
        }

        let metadata = Map::from_iter([
            ("matches".to_string(), json!(matches)),
            ("max_results".to_string(), json!(max_results)),
            ("engine".to_string(), json!("builtin")),
        ]);
        if lines.is_empty() {
            return Ok(ToolResult {
                output: format!("no matches for pattern {:?}", args.pattern),
                metadata,
                ..ToolResult::default()
            });
        }
        let mut out = lines.join("\n");
        if matches >= max_results {
            out.push_str(&format!("\n[... limited to {max_results} results ...]"));
        }
        Ok(ToolResult {
            output: ctx.truncate(&out),
            metadata,
            ..ToolResult::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use crate::registry::DEFAULT_READ_LIMIT;
    use crate::test_support::{ctx_for, run_tool, workspace, write_file};
    use serde_json::json;

    #[tokio::test]
    async fn read_whole_file_range_and_eof() {
        let dir = workspace();
        write_file(&dir.path().join("lines.txt"), "alpha\nbeta\ngamma\ndelta\n");
        write_file(&dir.path().join("crlf.txt"), "one\r\ntwo\r\nthree\r\n");
        fs::write(dir.path().join("binary.bin"), [b'a', 0, b'b']).unwrap();
        let many: Vec<String> = (1..=250).map(|n| format!("line{n}")).collect();
        write_file(&dir.path().join("many.txt"), &many.join("\n"));

        let ctx = ctx_for(dir.path());
        let tool = ReadTool::new();

        let res = run_tool(&tool, &ctx, json!({"path": "lines.txt"}))
            .await
            .unwrap();
        assert_eq!(res.output, "1 | alpha\n2 | beta\n3 | gamma\n4 | delta");

        let res = run_tool(
            &tool,
            &ctx,
            json!({"path": "lines.txt", "offset": 2, "limit": 2}),
        )
        .await
        .unwrap();
        assert_eq!(res.output, "2 | beta\n3 | gamma");

        let res = run_tool(
            &tool,
            &ctx,
            json!({"path": "lines.txt", "offset": 4, "limit": 10}),
        )
        .await
        .unwrap();
        assert_eq!(res.output, "4 | delta");

        let res = run_tool(&tool, &ctx, json!({"path": "crlf.txt"}))
            .await
            .unwrap();
        assert_eq!(res.output, "1 | one\n2 | two\n3 | three");

        let res = run_tool(&tool, &ctx, json!({"path": "lines.txt", "offset": 99}))
            .await
            .unwrap();
        assert!(res.output.contains("has 4 lines"), "{}", res.output);
        assert_eq!(res.output.lines().count(), 1);

        let res = run_tool(&tool, &ctx, json!({"path": "many.txt"}))
            .await
            .unwrap();
        assert_eq!(res.output.lines().count(), DEFAULT_READ_LIMIT);
        assert!(res.output.starts_with("1 | line1"));

        let res = run_tool(&tool, &ctx, json!({"path": "lines.txt"}))
            .await
            .unwrap();
        let canonical = std::fs::canonicalize(dir.path().join("lines.txt")).unwrap();
        assert_eq!(
            res.metadata["files_read"],
            json!([canonical.display().to_string()])
        );
        assert_eq!(res.metadata["total_lines"], json!(4));
    }

    #[tokio::test]
    async fn read_rejects_binary_missing_and_unknown_arguments() {
        let dir = workspace();
        write_file(&dir.path().join("lines.txt"), "alpha\n");
        fs::write(dir.path().join("binary.bin"), [b'a', 0, b'b']).unwrap();
        let ctx = ctx_for(dir.path());
        let tool = ReadTool::new();

        let err = run_tool(&tool, &ctx, json!({"path": "binary.bin"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("binary"), "{err}");

        let err = run_tool(&tool, &ctx, json!({})).await.unwrap_err();
        assert!(err.to_string().contains("path"), "{err}");

        let err = run_tool(&tool, &ctx, json!({"path": "lines.txt", "bogus": true}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");

        let err = run_tool(&tool, &ctx, json!({"path": "nope.txt"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("nope.txt"), "{err}");

        let err = run_tool(&tool, &ctx, json!({"path": "../escape.txt"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("outside workspace"), "{err}");

        let err = run_tool(&tool, &ctx, json!({"path": ".", "limit": -1}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("limit must be positive"), "{err}");
    }

    #[tokio::test]
    async fn write_creates_parents_and_records_checkpoint() {
        let dir = workspace();
        let edits = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&edits);
        let ctx = ctx_for(dir.path()).with_checkpoint(Arc::new(move |path: &Path| {
            sink.lock().unwrap().push(path.display().to_string());
            Ok(())
        }));

        let res = run_tool(
            &WriteTool::new(),
            &ctx,
            json!({"path": "nested/dir/file.txt", "content": "hello\nworld\n"}),
        )
        .await
        .unwrap();
        assert!(res.output.contains("wrote"), "{}", res.output);
        assert_eq!(
            fs::read_to_string(dir.path().join("nested/dir/file.txt")).unwrap(),
            "hello\nworld\n"
        );
        let recorded = edits.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert!(Path::new(&recorded[0]).is_absolute());
        let diff = res.diff.expect("diff");
        assert!(diff.contains("+hello"), "{diff}");
    }

    struct EditCase {
        name: &'static str,
        content: &'static str,
        args: Value,
        want: &'static str,
        want_err: Option<&'static str>,
        hook_err: bool,
        want_hook: bool,
    }

    #[tokio::test]
    async fn edit_cases() {
        let cases = vec![
            EditCase {
                name: "exact replace",
                content: "hello world",
                args: json!({"path": "f.txt", "old_string": "world", "new_string": "there"}),
                want: "hello there",
                want_err: None,
                hook_err: false,
                want_hook: true,
            },
            EditCase {
                name: "not found",
                content: "hello world",
                args: json!({"path": "f.txt", "old_string": "missing", "new_string": "x"}),
                want: "hello world",
                want_err: Some("not found"),
                hook_err: false,
                want_hook: false,
            },
            EditCase {
                name: "non unique",
                content: "aaa",
                args: json!({"path": "f.txt", "old_string": "a", "new_string": "b"}),
                want: "aaa",
                want_err: Some("matches 3 times"),
                hook_err: false,
                want_hook: false,
            },
            EditCase {
                name: "replace all",
                content: "a a a",
                args: json!({"path": "f.txt", "old_string": "a", "new_string": "bb", "replace_all": true}),
                want: "bb bb bb",
                want_err: None,
                hook_err: false,
                want_hook: true,
            },
            EditCase {
                name: "crlf preserved",
                content: "one\r\ntwo\r\nthree\r\n",
                args: json!({"path": "f.txt", "old_string": "two", "new_string": "TWO"}),
                want: "one\r\nTWO\r\nthree\r\n",
                want_err: None,
                hook_err: false,
                want_hook: true,
            },
            EditCase {
                name: "crlf multiline",
                content: "one\r\ntwo\r\nthree\r\n",
                args: json!({"path": "f.txt", "old_string": "one\ntwo\n", "new_string": "uno\ndos\n"}),
                want: "uno\r\ndos\r\nthree\r\n",
                want_err: None,
                hook_err: false,
                want_hook: true,
            },
            EditCase {
                name: "empty old string",
                content: "abc",
                args: json!({"path": "f.txt", "old_string": "", "new_string": "x"}),
                want: "abc",
                want_err: Some("must not be empty"),
                hook_err: false,
                want_hook: false,
            },
            EditCase {
                name: "hook aborts",
                content: "abc",
                args: json!({"path": "f.txt", "old_string": "abc", "new_string": "xyz"}),
                want: "abc",
                want_err: Some("rejected"),
                hook_err: true,
                want_hook: true,
            },
            EditCase {
                name: "unchanged content",
                content: "abc",
                args: json!({"path": "f.txt", "old_string": "abc", "new_string": "abc"}),
                want: "abc",
                want_err: None,
                hook_err: false,
                want_hook: false,
            },
        ];

        for case in cases {
            let dir = workspace();
            let path = dir.path().join("f.txt");
            write_file(&path, case.content);
            let calls = Arc::new(Mutex::new(0usize));
            let counter = Arc::clone(&calls);
            let hook_err = case.hook_err;
            let ctx = ctx_for(dir.path()).with_checkpoint(Arc::new(move |_: &Path| {
                *counter.lock().unwrap() += 1;
                if hook_err {
                    Err("permission denied".to_string())
                } else {
                    Ok(())
                }
            }));

            let result = run_tool(&EditTool::new(), &ctx, case.args).await;
            match case.want_err {
                Some(want) => {
                    let err = result.expect_err(case.name);
                    assert!(err.to_string().contains(want), "{}: {err}", case.name);
                }
                None => {
                    result.unwrap_or_else(|err| panic!("{}: {err}", case.name));
                }
            }
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                case.want,
                "{}: content",
                case.name
            );
            let observed = *calls.lock().unwrap();
            let want_calls = usize::from(case.want_hook);
            assert_eq!(observed, want_calls, "{}: checkpoint calls", case.name);
        }
    }

    #[tokio::test]
    async fn multi_edit_ordered_atomic_and_crlf() {
        // Ordered edits.
        let dir = workspace();
        let path = dir.path().join("f.txt");
        write_file(&path, "alpha beta gamma");
        let ctx = ctx_for(dir.path()).with_checkpoint(Arc::new(|_: &Path| Ok(())));
        let res = run_tool(
            &MultiEditTool::new(),
            &ctx,
            json!({"path": "f.txt", "edits": [
                {"old_string": "alpha", "new_string": "ALPHA"},
                {"old_string": "gamma", "new_string": "GAMMA"}
            ]}),
        )
        .await
        .unwrap();
        assert!(res.output.contains("applied 2 edit(s)"), "{}", res.output);
        assert_eq!(fs::read_to_string(&path).unwrap(), "ALPHA beta GAMMA");

        // Atomic rollback.
        let dir = workspace();
        let path = dir.path().join("f.txt");
        write_file(&path, "original content");
        let calls = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&calls);
        let ctx = ctx_for(dir.path()).with_checkpoint(Arc::new(move |_: &Path| {
            *counter.lock().unwrap() += 1;
            Ok(())
        }));
        let err = run_tool(
            &MultiEditTool::new(),
            &ctx,
            json!({"path": "f.txt", "edits": [
                {"old_string": "original", "new_string": "changed"},
                {"old_string": "does-not-exist", "new_string": "x"}
            ]}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("old_string not found"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "original content");
        assert_eq!(*calls.lock().unwrap(), 0);

        // CRLF preservation.
        let dir = workspace();
        let path = dir.path().join("f.txt");
        write_file(&path, "a\r\nb\r\nc\r\n");
        let ctx = ctx_for(dir.path());
        run_tool(
            &MultiEditTool::new(),
            &ctx,
            json!({"path": "f.txt", "edits": [
                {"old_string": "a\nb", "new_string": "A\nB"},
                {"old_string": "c", "new_string": "C"}
            ]}),
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "A\r\nB\r\nC\r\n");

        // Empty edit list.
        let err = run_tool(
            &MultiEditTool::new(),
            &ctx,
            json!({"path": "f.txt", "edits": []}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("at least one edit"), "{err}");
    }

    #[tokio::test]
    async fn edit_and_multi_edit_reject_non_utf8_files() {
        let dir = workspace();
        let path = dir.path().join("latin1.txt");
        // 0xFF is never a valid UTF-8 byte; lossy decoding would corrupt it.
        fs::write(&path, [b'c', b'a', b'f', 0xFF, b'\n']).unwrap();
        let original = fs::read(&path).unwrap();
        let ctx = ctx_for(dir.path());

        let err = run_tool(
            &EditTool::new(),
            &ctx,
            json!({"path": "latin1.txt", "old_string": "caf", "new_string": "CAF"}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not valid UTF-8"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), original);

        let err = run_tool(
            &MultiEditTool::new(),
            &ctx,
            json!({"path": "latin1.txt", "edits": [{"old_string": "caf", "new_string": "CAF"}]}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not valid UTF-8"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn ls_lists_sorts_and_filters() {
        let dir = workspace();
        write_file(&dir.path().join("b.txt"), "bbbbb");
        write_file(&dir.path().join("a.txt"), "aaa");
        write_file(&dir.path().join(".hidden"), "h");
        write_file(&dir.path().join("zdir/nested.txt"), "n");
        write_file(&dir.path().join(".git/config"), "git");
        let ctx = ctx_for(dir.path());
        let tool = LSTool::new();

        let res = run_tool(&tool, &ctx, json!({"path": "."})).await.unwrap();
        assert_eq!(res.output, "a.txt  3B\nb.txt  5B\nzdir/");

        let res = run_tool(&tool, &ctx, json!({"path": ".", "all": true}))
            .await
            .unwrap();
        assert!(res.output.contains(".hidden  1B"), "{}", res.output);
        assert!(!res.output.contains(".git"), "{}", res.output);

        let res = run_tool(
            &tool,
            &ctx,
            json!({"path": ".", "all": true, "include_git": true}),
        )
        .await
        .unwrap();
        assert!(res.output.contains(".git/"), "{}", res.output);

        let res = run_tool(&tool, &ctx, json!({"path": "a.txt"}))
            .await
            .unwrap();
        assert!(res.output.contains("a.txt  3B"), "{}", res.output);

        assert!(
            run_tool(&tool, &ctx, json!({"path": "missing"}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn glob_recursive_and_capped() {
        let dir = workspace();
        write_file(&dir.path().join("a.go"), "");
        write_file(&dir.path().join("b.txt"), "");
        write_file(&dir.path().join("sub/c.go"), "");
        write_file(&dir.path().join("sub/deep/d.go"), "");
        write_file(&dir.path().join("node_modules/e.go"), "");
        write_file(&dir.path().join(".git/f.go"), "");
        let ctx = ctx_for(dir.path());

        let cases = [
            (
                json!({"pattern": "**/*.go"}),
                "a.go\nsub/c.go\nsub/deep/d.go",
            ),
            (json!({"pattern": "*.go"}), "a.go"),
            (json!({"pattern": "sub/*.go"}), "sub/c.go"),
            (
                json!({"pattern": "**/*.go", "path": "sub"}),
                "sub/c.go\nsub/deep/d.go",
            ),
            (json!({"pattern": "**/"}), "sub/\nsub/deep/"),
        ];
        for (args, want) in cases {
            let res = run_tool(&GlobTool::new(), &ctx, args.clone())
                .await
                .unwrap();
            assert_eq!(res.output, want, "args: {args}");
        }

        let res = run_tool(&GlobTool::new(), &ctx, json!({"pattern": "**/*.rs"}))
            .await
            .unwrap();
        assert!(res.output.contains("no files matched"), "{}", res.output);

        assert!(run_tool(&GlobTool::new(), &ctx, json!({})).await.is_err());
        assert!(
            run_tool(&GlobTool::new(), &ctx, json!({"pattern": "  "}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn read_and_edit_reject_oversized_files() {
        let dir = workspace();
        let ctx = ctx_for(dir.path());

        let big_read = dir.path().join("big-read.txt");
        let file = File::create(&big_read).unwrap();
        file.set_len(MAX_READ_FILE_BYTES + 1).unwrap();
        drop(file);
        let err = run_tool(&ReadTool::new(), &ctx, json!({"path": "big-read.txt"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("maximum allowed size"), "{err}");

        let big_edit = dir.path().join("big-edit.txt");
        let file = File::create(&big_edit).unwrap();
        file.set_len(MAX_EDIT_FILE_BYTES + 1).unwrap();
        drop(file);
        let err = run_tool(
            &EditTool::new(),
            &ctx,
            json!({"path": "big-edit.txt", "old_string": "x", "new_string": "y"}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("maximum allowed size"), "{err}");
        let err = run_tool(
            &MultiEditTool::new(),
            &ctx,
            json!({"path": "big-edit.txt", "edits": [{"old_string": "x", "new_string": "y"}]}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("maximum allowed size"), "{err}");
    }

    #[tokio::test]
    async fn glob_grep_and_read_honour_cancellation() {
        let dir = workspace();
        for index in 0..50 {
            let letter = (b'a' + (index % 26) as u8) as char;
            write_file(
                &dir.path().join("sub").join(format!("f{letter}.txt")),
                "needle\n",
            );
        }
        let ctx = ctx_for(dir.path()).with_cancellation(tokio_util::sync::CancellationToken::new());
        ctx.cancellation.cancel();

        let err = run_tool(&GlobTool::new(), &ctx, json!({"pattern": "**/*.txt"}))
            .await
            .unwrap_err();
        assert!(err.is_cancelled(), "{err}");

        let err = run_tool(&GrepTool::new(), &ctx, json!({"pattern": "needle"}))
            .await
            .unwrap_err();
        assert!(err.is_cancelled(), "{err}");

        let err = run_tool(&ReadTool::new(), &ctx, json!({"path": "any.txt"}))
            .await
            .unwrap_err();
        assert!(err.is_cancelled(), "{err}");

        let err = run_tool(
            &WriteTool::new(),
            &ctx,
            json!({"path": "any.txt", "content": "x"}),
        )
        .await
        .unwrap_err();
        assert!(err.is_cancelled(), "{err}");
    }

    #[tokio::test]
    async fn read_returns_promptly_with_a_live_token() {
        let dir = workspace();
        write_file(&dir.path().join("f.txt"), "hello\n");
        let ctx = ctx_for(dir.path());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_tool(&ReadTool::new(), &ctx, json!({"path": "f.txt"})),
        )
        .await
        .expect("read blocked");
        assert_eq!(result.unwrap().output, "1 | hello");
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) -> bool {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c_path` is a valid NUL-terminated path.
        unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) == 0 }
    }

    #[tokio::test]
    async fn read_and_edit_reject_fifos() {
        #[cfg(not(unix))]
        {
            // Named pipes are a Unix concept; nothing to check elsewhere.
        }
        #[cfg(unix)]
        {
            let dir = workspace();
            let fifo = dir.path().join("pipe");
            if !make_fifo(&fifo) {
                return;
            }
            let ctx = ctx_for(dir.path());
            let deadline = std::time::Duration::from_secs(2);

            let read = tokio::time::timeout(
                deadline,
                run_tool(&ReadTool::new(), &ctx, json!({"path": "pipe"})),
            )
            .await
            .expect("read hung on a FIFO")
            .unwrap_err();
            assert!(read.to_string().contains("not a regular file"), "{read}");

            let edit = tokio::time::timeout(
                deadline,
                run_tool(
                    &EditTool::new(),
                    &ctx,
                    json!({"path": "pipe", "old_string": "x", "new_string": "y"}),
                ),
            )
            .await
            .expect("edit hung on a FIFO")
            .unwrap_err();
            assert!(edit.to_string().contains("not a regular file"), "{edit}");

            let multi = tokio::time::timeout(
                deadline,
                run_tool(
                    &MultiEditTool::new(),
                    &ctx,
                    json!({"path": "pipe", "edits": [{"old_string": "x", "new_string": "y"}]}),
                ),
            )
            .await
            .expect("multi_edit hung on a FIFO")
            .unwrap_err();
            assert!(multi.to_string().contains("not a regular file"), "{multi}");

            // grep may reject the FIFO, but it must return instead of blocking.
            let grep = tokio::time::timeout(
                deadline,
                run_tool(
                    &GrepTool::new(),
                    &ctx,
                    json!({"pattern": "x", "path": "pipe"}),
                ),
            )
            .await
            .expect("grep hung on a FIFO");
            assert!(grep.is_err());
        }
    }

    #[test]
    fn match_glob_cases() {
        let cases = [
            ("*.go", "a.go", true),
            ("*.go", "sub/a.go", false),
            ("**/*.go", "a.go", true),
            ("**/*.go", "sub/deep/a.go", true),
            ("**", "sub/deep/a.go", true),
            ("sub/**/a.go", "sub/a.go", true),
            ("sub/**/a.go", "sub/x/y/a.go", true),
            ("sub/**/a.go", "other/a.go", false),
            ("a?c", "abc", true),
            ("abc", "abd", false),
            ("sub/*.go", "sub/c.go", true),
            ("sub/*.go", "sub/deep/c.go", false),
        ];
        for (pattern, path, want) in cases {
            assert_eq!(match_glob(pattern, path), want, "{pattern} vs {path}");
        }
    }

    #[tokio::test]
    async fn grep_matches_filters_and_caps() {
        let dir = workspace();
        write_file(
            &dir.path().join("main.go"),
            "package main\nfunc Hello() {}\n",
        );
        write_file(
            &dir.path().join("sub/other.go"),
            "func hello() {} // TODO\n",
        );
        write_file(&dir.path().join("sub/notes.txt"), "TODO nothing\n");
        write_file(&dir.path().join(".git/config"), "TODO hidden\n");
        let ctx = ctx_for(dir.path());
        let tool = GrepTool::new();

        let res = run_tool(&tool, &ctx, json!({"pattern": "TODO"}))
            .await
            .unwrap();
        assert!(
            res.output
                .contains("sub/other.go:1:func hello() {} // TODO"),
            "{}",
            res.output
        );
        assert!(
            res.output.contains("sub/notes.txt:1:TODO nothing"),
            "{}",
            res.output
        );
        assert!(!res.output.contains(".git"), "{}", res.output);
        assert_eq!(res.metadata["engine"], json!("builtin"));

        let res = run_tool(&tool, &ctx, json!({"pattern": "TODO", "glob": "*.go"}))
            .await
            .unwrap();
        assert!(res.output.contains("sub/other.go"), "{}", res.output);
        assert!(!res.output.contains("notes.txt"), "{}", res.output);

        let res = run_tool(
            &tool,
            &ctx,
            json!({"pattern": "TODO", "glob": "sub/**/*.go"}),
        )
        .await
        .unwrap();
        assert!(res.output.contains("sub/other.go"), "{}", res.output);

        let res = run_tool(&tool, &ctx, json!({"pattern": "TODO", "type": "go"}))
            .await
            .unwrap();
        assert!(res.output.contains("sub/other.go"), "{}", res.output);
        assert!(!res.output.contains("notes.txt"), "{}", res.output);

        let res = run_tool(
            &tool,
            &ctx,
            json!({"pattern": "hello", "ignore_case": true}),
        )
        .await
        .unwrap();
        assert!(res.output.contains("func Hello()"), "{}", res.output);
        assert!(res.output.contains("func hello()"), "{}", res.output);

        let res = run_tool(&tool, &ctx, json!({"pattern": "TODO", "max_results": 1}))
            .await
            .unwrap();
        assert!(
            res.output.contains("[... limited to 1 results ...]"),
            "{}",
            res.output
        );

        let res = run_tool(&tool, &ctx, json!({"pattern": "ZZZ"}))
            .await
            .unwrap();
        assert!(res.output.contains("no matches"), "{}", res.output);

        let res = run_tool(
            &tool,
            &ctx,
            json!({"pattern": "func Hello", "path": "main.go"}),
        )
        .await
        .unwrap();
        assert!(
            res.output.contains("main.go:2:func Hello() {}"),
            "{}",
            res.output
        );

        let res = run_tool(&tool, &ctx, json!({"pattern": "package", "context": 1}))
            .await
            .unwrap();
        assert!(
            res.output.contains("main.go:1:package main"),
            "{}",
            res.output
        );
        assert!(
            res.output.contains("main.go-2-func Hello"),
            "{}",
            res.output
        );

        assert!(
            run_tool(&tool, &ctx, json!({"pattern": "("}))
                .await
                .is_err()
        );
        assert!(run_tool(&tool, &ctx, json!({})).await.is_err());
        assert!(
            run_tool(&tool, &ctx, json!({"pattern": "x", "max_results": -1}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn grep_and_glob_skip_gitignored_directories() {
        let dir = workspace();
        write_file(&dir.path().join(".gitignore"), "/target/\n");
        write_file(
            &dir.path().join("target/foo.rs"),
            "needle in build output\n",
        );
        write_file(&dir.path().join("src/main.rs"), "needle in source\n");
        let ctx = ctx_for(dir.path());

        let res = run_tool(&GrepTool::new(), &ctx, json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert!(res.output.contains("src/main.rs"), "{}", res.output);
        assert!(!res.output.contains("target/"), "{}", res.output);
        assert!(!res.output.contains("build output"), "{}", res.output);

        let res = run_tool(&GlobTool::new(), &ctx, json!({"pattern": "**/*.rs"}))
            .await
            .unwrap();
        assert!(res.output.contains("src/main.rs"), "{}", res.output);
        assert!(!res.output.contains("target/"), "{}", res.output);
    }
}
