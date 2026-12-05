//! `tern-theme` — tern's local CSS-based design system.
//!
//! A user can drop a `theme.css` into the global config directory and/or a
//! project's `.tern` directory. Tokens declared inside `:root` are layered
//! (global first, then project) and exposed to the TUI and to `tern serve`'s
//! web UI.
//!
//! Customizations live entirely in the user's own files, so they survive tern
//! updates. When tern introduces new design tokens or a newer schema version we
//! only warn about them; existing customizations always remain active.
//!
//! Ported from `internal/theme`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use tern_safepath::{SafePathError, read_regular_file_capped, read_workspace_file_capped};
use thiserror::Error;

/// The newest theme schema understood by this build.
pub const CURRENT_SCHEMA_VERSION: i64 = 1;

/// The file name used both globally and inside `<workdir>/.tern`.
pub const THEME_FILE_NAME: &str = "theme.css";

/// Maximum size of a single `theme.css` file (256 KiB).
const MAX_THEME_FILE_BYTES: u64 = 256 * 1024;

/// Describes one canonical design token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenSpec {
    /// Token name including the leading `--`.
    pub name: &'static str,
    /// Built-in value for the dark base theme.
    pub default_dark: &'static str,
    /// Built-in value for the light base theme.
    pub default_light: &'static str,
    /// Human-readable description emitted into the template.
    pub description: &'static str,
}

/// Every design token tern knows about, in the order [`default_css`] emits
/// them.
pub fn canonical_tokens() -> &'static [TokenSpec] {
    &[
        TokenSpec {
            name: "--bg",
            default_dark: "#14171c",
            default_light: "#faf9f5",
            description: "canvas background (web UI; TUI inherits terminal bg unless set)",
        },
        TokenSpec {
            name: "--surface",
            default_dark: "#1b1f27",
            default_light: "#f0eee6",
            description: "subtle card/code surface",
        },
        TokenSpec {
            name: "--border",
            default_dark: "#2e3440",
            default_light: "#b8b2a6",
            description: "hairline borders & dividers",
        },
        TokenSpec {
            name: "--text",
            default_dark: "#e6eaf0",
            default_light: "#16150f",
            description: "primary text",
        },
        TokenSpec {
            name: "--muted",
            default_dark: "#9aa3b2",
            default_light: "#4c4940",
            description: "secondary text",
        },
        TokenSpec {
            name: "--dim",
            default_dark: "#6c7586",
            default_light: "#767063",
            description: "dim metadata & timestamps",
        },
        TokenSpec {
            name: "--accent",
            default_dark: "#e6eaf0",
            default_light: "#16150f",
            description: "primary highlight",
        },
        TokenSpec {
            name: "--sage",
            default_dark: "#8fbc8f",
            default_light: "#2d6a4f",
            description: "success, additions, active prompt",
        },
        TokenSpec {
            name: "--amber",
            default_dark: "#d8b46a",
            default_light: "#9a6700",
            description: "warnings, active tools, approvals",
        },
        TokenSpec {
            name: "--blue",
            default_dark: "#88a9d3",
            default_light: "#2c5d8a",
            description: "info, links, slash commands",
        },
        TokenSpec {
            name: "--red",
            default_dark: "#d97a7a",
            default_light: "#b42318",
            description: "errors, deletions, YOLO alert",
        },
        TokenSpec {
            name: "--reasoning",
            default_dark: "#8e96a4",
            default_light: "#4c4940",
            description: "collapsed/expanded thinking rail",
        },
        TokenSpec {
            name: "--radius",
            default_dark: "8px",
            default_light: "8px",
            description: "corner radius (web UI)",
        },
        TokenSpec {
            name: "--font-mono",
            default_dark: r#"ui-monospace, "SF Mono", Menlo, Monaco, Consolas, "Liberation Mono", monospace"#,
            default_light: r#"ui-monospace, "SF Mono", Menlo, Monaco, Consolas, "Liberation Mono", monospace"#,
            description: "monospace font stack (web UI)",
        },
    ]
}

/// Returns the built-in value for `token` in the given `base` theme (`"dark"`
/// or `"light"`), or `None` for unknown tokens.
pub fn token_default(token: &str, base: &str) -> Option<&'static str> {
    let light = base.trim().eq_ignore_ascii_case("light");
    canonical_tokens()
        .iter()
        .find(|spec| spec.name == token)
        .map(|spec| {
            if light {
                spec.default_light
            } else {
                spec.default_dark
            }
        })
}

/// Renders a complete, readable `theme.css` template for `base` (`"dark"` or
/// `"light"`). Unknown base values fall back to dark.
pub fn default_css(base: &str) -> String {
    let light = base.trim().eq_ignore_ascii_case("light");
    let base_name = if light { "light" } else { "dark" };

    let mut out = String::new();
    let _ = writeln!(out, "/* tern-theme-version: {CURRENT_SCHEMA_VERSION} */");
    let _ = writeln!(
        out,
        "/* tern {base_name} theme. Edit any value below; your file is never overwritten"
    );
    out.push_str("   by updates. Run `tern theme check` after upgrading to see new tokens. */\n");
    out.push_str(":root {\n");
    for spec in canonical_tokens() {
        let value = if light {
            spec.default_light
        } else {
            spec.default_dark
        };
        let _ = writeln!(out, "  /* {} */", spec.description);
        let _ = writeln!(out, "  {}: {};", spec.name, value);
    }
    out.push_str("}\n");
    out
}

/// The result of layering the user's global and project themes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedTheme {
    /// Loaded `theme.css` paths in order: global, then project.
    pub files: Vec<PathBuf>,
    /// The oldest schema version found in the loaded files, or
    /// [`CURRENT_SCHEMA_VERSION`] when no custom file exists.
    pub schema_version: i64,
    /// Merged token declarations. Project values override global values.
    pub tokens: BTreeMap<String, String>,
    /// Sanitized CSS from all loaded files, ready to inject into `tern
    /// serve`'s `<style>` element.
    pub raw_css: String,
    /// Canonical tokens that a custom `theme.css` never declares. Those
    /// tokens keep using tern's built-in defaults.
    pub missing_tokens: Vec<String>,
    /// Schema drift, missing version headers, and missing tokens. Every
    /// warning notes that existing customizations stay active.
    pub warnings: Vec<String>,
}

impl LoadedTheme {
    /// Reports whether any custom theme file was loaded.
    pub fn has_custom(&self) -> bool {
        !self.files.is_empty()
    }

    /// Returns the value of `token` if it is a valid CSS hex color or ANSI
    /// color, otherwise `fallback`.
    pub fn color<'a>(&'a self, token: &str, fallback: &'a str) -> &'a str {
        match self.tokens.get(token) {
            Some(value) => {
                let value = value.trim();
                if is_color_value(value) {
                    value
                } else {
                    fallback
                }
            }
            None => fallback,
        }
    }
}

/// Errors returned while reading, creating, or writing theme files.
#[derive(Debug, Error)]
pub enum ThemeError {
    /// A theme file could not be read safely.
    #[error("read theme {path}: {source}")]
    ReadTheme {
        /// Path of the offending theme file.
        path: String,
        /// Underlying safe-path failure.
        #[source]
        source: SafePathError,
    },
    /// `init_file` refused to clobber an existing theme.
    #[error("theme file already exists: {0} (use --force to overwrite)")]
    AlreadyExists(String),
    /// Checking an existing theme file failed.
    #[error("stat theme file {path}: {source}")]
    Stat {
        /// Path of the offending theme file.
        path: String,
        /// Underlying I/O failure.
        #[source]
        source: std::io::Error,
    },
    /// Creating the parent directory failed.
    #[error("create theme directory: {0}")]
    CreateDir(#[source] std::io::Error),
    /// Writing the theme template failed.
    #[error("write theme file {path}: {source}")]
    Write {
        /// Path of the offending theme file.
        path: String,
        /// Underlying I/O failure.
        #[source]
        source: std::io::Error,
    },
}

/// Layers `<config_dir>/theme.css` and `<work_dir>/.tern/theme.css`. Either or
/// both files may be absent; absence is not an error.
///
/// The global file is read as a trusted regular file. The project file is
/// untrusted workspace input: symlinks, path escapes, non-regular files, and
/// oversized files are rejected, and only `:root` custom properties survive
/// into the merged CSS.
pub fn load(
    config_dir: impl AsRef<Path>,
    work_dir: impl AsRef<Path>,
) -> Result<LoadedTheme, ThemeError> {
    let config_dir = config_dir.as_ref();
    let work_dir = work_dir.as_ref();

    let mut loaded = LoadedTheme {
        schema_version: CURRENT_SCHEMA_VERSION,
        ..LoadedTheme::default()
    };

    let mut paths: Vec<(PathBuf, bool)> = Vec::new();
    if !config_dir.as_os_str().is_empty() {
        paths.push((config_dir.join(THEME_FILE_NAME), false));
    }
    if !work_dir.as_os_str().is_empty() {
        paths.push((work_dir.join(".tern").join(THEME_FILE_NAME), true));
    }

    let mut version_found = false;
    let mut min_version = CURRENT_SCHEMA_VERSION;
    let mut css_parts: Vec<String> = Vec::new();

    for (path, workspace) in paths {
        let Some(data) = read_theme_file(&path, work_dir, workspace)? else {
            continue;
        };
        loaded.files.push(path.clone());

        let raw = sanitize_theme_css(&String::from_utf8_lossy(&data));
        if workspace {
            css_parts.push(workspace_theme_variables(&raw));
        } else {
            css_parts.push(raw.clone());
        }

        // Read the version header before stripping comments, then strip
        // comments so commented-out tokens are ignored.
        match find_version_header(&raw) {
            VersionHeader::Parsed(version) => {
                version_found = true;
                if version < min_version {
                    min_version = version;
                }
            }
            VersionHeader::Unparseable => {}
            VersionHeader::Missing => {
                // A file without a header is treated as the oldest schema.
                version_found = true;
                if min_version > 0 {
                    min_version = 0;
                }
                loaded.warnings.push(format!(
                    "{} is missing the /* tern-theme-version: {CURRENT_SCHEMA_VERSION} */ header; treating it as schema version 0. Existing customizations remain active, and missing tokens use tern's built-in defaults.",
                    path.display()
                ));
            }
        }

        let stripped = strip_css_comments(&raw);
        for root in top_level_root_bodies(&stripped) {
            for (name, value) in token_matches(root) {
                let value = value.trim();
                if !value.is_empty() {
                    loaded.tokens.insert(format!("--{name}"), value.to_string());
                }
            }
        }
    }

    loaded.raw_css = css_parts.join("\n");
    if loaded.has_custom() {
        if version_found {
            loaded.schema_version = min_version;
        }
        if loaded.schema_version < CURRENT_SCHEMA_VERSION {
            loaded.warnings.push(format!(
                "theme schema version {} is older than the current version {CURRENT_SCHEMA_VERSION}. Existing customizations remain active; new design tokens use tern's built-in defaults. Add the missing tokens or run `tern theme reset` to adopt the new template.",
                loaded.schema_version
            ));
        }
        for spec in canonical_tokens() {
            if !loaded.tokens.contains_key(spec.name) {
                loaded.missing_tokens.push(spec.name.to_string());
            }
        }
        if !loaded.missing_tokens.is_empty() {
            loaded.missing_tokens.sort();
            loaded.warnings.push(format!(
                "{THEME_FILE_NAME} does not declare {} canonical token(s): {}. Existing customizations remain active; the missing tokens use tern's built-in defaults.",
                loaded.missing_tokens.len(),
                loaded.missing_tokens.join(", ")
            ));
        }
    }

    Ok(loaded)
}

/// Reads one theme file, mapping "not found" to `None`.
fn read_theme_file(
    path: &Path,
    work_dir: &Path,
    workspace: bool,
) -> Result<Option<Vec<u8>>, ThemeError> {
    // Workspace themes are untrusted input: reject symlinks (including
    // .tern/theme.css -> ~/.config/tern/credentials.toml), path escapes,
    // non-regular files, and oversized files.
    let result = if workspace {
        read_workspace_file_capped(work_dir, path, MAX_THEME_FILE_BYTES, false, true)
    } else {
        read_regular_file_capped(path, MAX_THEME_FILE_BYTES, false)
    };
    match result {
        Ok((data, _truncated)) => Ok(Some(data)),
        Err(SafePathError::Io(err)) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ThemeError::ReadTheme {
            path: path.display().to_string(),
            source,
        }),
    }
}

/// Writes [`default_css`]`(base)` to `path`. Refuses to overwrite an existing
/// file unless `force` is true.
pub fn init_file(path: impl AsRef<Path>, base: &str, force: bool) -> Result<(), ThemeError> {
    let path = path.as_ref();
    if !force {
        match fs::metadata(path) {
            Ok(_) => return Err(ThemeError::AlreadyExists(path.display().to_string())),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(source) => {
                return Err(ThemeError::Stat {
                    path: path.display().to_string(),
                    source,
                });
            }
        }
    }
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(ThemeError::CreateDir)?;
    }
    fs::write(path, default_css(base)).map_err(|source| ThemeError::Write {
        path: path.display().to_string(),
        source,
    })
}

// ---------------------------------------------------------------------------
// Color validation
// ---------------------------------------------------------------------------

/// Reports whether `value` is a CSS hex color (`#rgb` or `#rrggbb`) or an ANSI
/// color (a 0-255 index, a named ANSI color, or `ansi(N)`/`ansi256(N)`).
pub fn is_color_value(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    if is_hex_color(&lower) || is_ansi256(&lower) {
        return true;
    }
    if let Ok(index) = lower.parse::<i64>() {
        return (0..=255).contains(&index);
    }
    matches!(
        lower.as_str(),
        "black"
            | "red"
            | "green"
            | "yellow"
            | "blue"
            | "magenta"
            | "cyan"
            | "white"
            | "gray"
            | "grey"
            | "bright-black"
            | "bright-red"
            | "bright-green"
            | "bright-yellow"
            | "bright-blue"
            | "bright-magenta"
            | "bright-cyan"
            | "bright-white"
    )
}

/// `^#(?:[0-9a-f]{3}|[0-9a-f]{6})$`, case-insensitive.
fn is_hex_color(value: &str) -> bool {
    let Some(digits) = value.strip_prefix('#') else {
        return false;
    };
    matches!(digits.len(), 3 | 6) && digits.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `^ansi(?:256)?\(\s*(?:[0-9]{1,2}|1[0-9]{2}|2[0-4][0-9]|25[0-5])\s*\)$`,
/// case-insensitive.
fn is_ansi256(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("ansi") else {
        return false;
    };
    let rest = rest.strip_prefix("256").unwrap_or(rest);
    let Some(rest) = rest.strip_prefix('(') else {
        return false;
    };
    let rest = rest.trim_start_matches(is_go_ws_char);
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 3 {
        return false;
    }
    // Mirrors the alternation: 1-2 digits may be anything, three digits must
    // be 100..=255 (so `025` is rejected, exactly like the Go regexp).
    let index: u32 = match rest[..digits].parse() {
        Ok(index) => index,
        Err(_) => return false,
    };
    if index > 255 || (digits == 3 && rest.starts_with('0')) {
        return false;
    }
    let rest = rest[digits..].trim_start_matches(is_go_ws_char);
    rest == ")"
}

// ---------------------------------------------------------------------------
// Sanitization
// ---------------------------------------------------------------------------

/// Removes constructs that let a theme reach the network, execute script in
/// old engines, or break out of an injected `<style>` element. Plain CSS
/// variables and ordinary rules are preserved.
pub fn sanitize_theme_css(css: &str) -> String {
    if css.is_empty() {
        return String::new();
    }
    // Drop @import rules entirely (they load external stylesheets).
    let css = strip_import_rules(css);
    // Neutralise legacy expression() script execution.
    let css = neutralize_expression(&css);
    // Drop external url(...) references but keep fragments and local assets.
    let css = replace_external_urls(&css);
    // Prevent </style> from ending the surrounding style element and
    // neutralise any embedded script tag markers.
    let css = replace_fold(&css, "</style", r"<\/style");
    replace_fold(&css, "<script", r"\3c script")
}

/// `(?is)@import\b[^;]*;?`
fn strip_import_rules(css: &str) -> String {
    let bytes = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut last = 0;
    let mut search = 0;
    while search < css.len() {
        let Some(found) = find_ascii_case_insensitive(&css[search..], "@import") else {
            break;
        };
        let start = search + found;
        let after_keyword = start + "@import".len();
        let is_word_boundary = bytes.get(after_keyword).is_none_or(|&b| !is_word_byte(b));
        if !is_word_boundary {
            search = after_keyword;
            continue;
        }
        out.push_str(&css[last..start]);
        // An `@import` ends at its semicolon. If it is unterminated, stop at
        // the end of the line instead of swallowing the rest of the sheet.
        let tail = &css[after_keyword..];
        let semi = tail.find(';');
        let newline = tail.find('\n');
        search = match (semi, newline) {
            (Some(semi), Some(newline)) if newline < semi => after_keyword + newline,
            (Some(semi), _) => after_keyword + semi + 1,
            (None, Some(newline)) => after_keyword + newline,
            (None, None) => css.len(),
        };
        last = search;
    }
    out.push_str(&css[last..]);
    out
}

/// `(?i)expression\s*\(` replaced by `blocked(`.
fn neutralize_expression(css: &str) -> String {
    let bytes = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut last = 0;
    let mut search = 0;
    while search < css.len() {
        let Some(found) = find_ascii_case_insensitive(&css[search..], "expression") else {
            break;
        };
        let start = search + found;
        let paren = skip_go_ws(bytes, start + "expression".len());
        if bytes.get(paren) == Some(&b'(') {
            out.push_str(&css[last..start]);
            out.push_str("blocked(");
            search = paren + 1;
            last = search;
        } else {
            search = start + 1;
        }
    }
    out.push_str(&css[last..]);
    out
}

/// `(?is)url\s*\(\s*(['"]?)([^)'"]*)(['"]?)\s*\)`
fn replace_external_urls(css: &str) -> String {
    let bytes = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut last = 0;
    let mut search = 0;
    while search < css.len() {
        let Some(found) = find_ascii_case_insensitive(&css[search..], "url") else {
            break;
        };
        let start = search + found;
        let mut cursor = skip_go_ws(bytes, start + "url".len());
        if bytes.get(cursor) != Some(&b'(') {
            search = start + 1;
            continue;
        }
        cursor += 1;
        cursor = skip_go_ws(bytes, cursor);
        if matches!(bytes.get(cursor), Some(&b'\'') | Some(&b'"')) {
            cursor += 1;
        }
        let target_start = cursor;
        while let Some(&b) = bytes.get(cursor) {
            if matches!(b, b')' | b'\'' | b'"') {
                break;
            }
            cursor += 1;
        }
        let target = &css[target_start..cursor];
        if matches!(bytes.get(cursor), Some(&b'\'') | Some(&b'"')) {
            cursor += 1;
        }
        cursor = skip_go_ws(bytes, cursor);
        if bytes.get(cursor) != Some(&b')') {
            search = start + 1;
            continue;
        }
        cursor += 1;

        out.push_str(&css[last..start]);
        let target = target.trim();
        if target.is_empty() || is_external_url(target) {
            out.push_str("url(\"\")");
        } else {
            out.push_str(&css[start..cursor]);
        }
        search = cursor;
        last = cursor;
    }
    out.push_str(&css[last..]);
    out
}

/// `(?i)^\s*(?:[a-z][a-z0-9+.-]*:|//|\\)`
fn is_external_url(target: &str) -> bool {
    let bytes = target.as_bytes();
    let start = skip_go_ws(bytes, 0);
    let Some(&first) = bytes.get(start) else {
        return false;
    };
    if first == b'\\' {
        return true;
    }
    if first == b'/' && bytes.get(start + 1) == Some(&b'/') {
        return true;
    }
    if first.is_ascii_alphabetic() {
        let mut cursor = start + 1;
        while let Some(&b) = bytes.get(cursor) {
            if !(b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-')) {
                break;
            }
            cursor += 1;
        }
        if bytes.get(cursor) == Some(&b':') {
            return true;
        }
    }
    false
}

/// ASCII-case-insensitive literal replacement.
fn replace_fold(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    // ASCII lowercasing preserves byte offsets, so matches always land on
    // UTF-8 boundaries (the needles are pure ASCII).
    let lowered = haystack.to_ascii_lowercase();
    let needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut last = 0;
    while let Some(found) = lowered[last..].find(&needle) {
        let start = last + found;
        out.push_str(&haystack[last..start]);
        out.push_str(replacement);
        last = start + needle.len();
    }
    out.push_str(&haystack[last..]);
    out
}

// ---------------------------------------------------------------------------
// `:root` parsing
// ---------------------------------------------------------------------------

/// Returns the bodies of `:root { ... }` blocks that are not nested inside
/// another block (such as `@media`). This keeps a light-mode `@media` block
/// from clobbering the base dark tokens.
fn top_level_root_bodies(css: &str) -> Vec<&str> {
    let bytes = css.as_bytes();
    let mut bodies = Vec::new();
    let mut depth: usize = 0;
    let mut quote: u8 = 0;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if quote != 0 {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'\'' | b'"' => quote = c,
            b'{' => {
                if depth == 0 && is_root_selector(selector_before(css, i)) {
                    let Some(end) = matching_brace(css, i) else {
                        return bodies;
                    };
                    bodies.push(&css[i + 1..end]);
                    i = end + 1;
                    continue;
                }
                depth += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
        i += 1;
    }
    bodies
}

fn selector_before(css: &str, brace: usize) -> &str {
    let bytes = css.as_bytes();
    let mut start = brace;
    while start > 0 {
        start -= 1;
        if matches!(bytes[start], b'}' | b';' | b'{') {
            return css[start + 1..brace].trim();
        }
    }
    css[..brace].trim()
}

fn is_root_selector(selector: &str) -> bool {
    selector.trim().eq_ignore_ascii_case(":root")
}

fn matching_brace(css: &str, open: usize) -> Option<usize> {
    let bytes = css.as_bytes();
    let mut depth: usize = 0;
    let mut quote: u8 = 0;
    let mut escaped = false;
    let mut i = open;
    while i < bytes.len() {
        let c = bytes[i];
        if quote != 0 {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'\'' | b'"' => quote = c,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// `(?s)/\*.*?\*/`
fn strip_css_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut last = 0;
    let mut i = 0;
    while i + 1 < css.len() {
        if css.as_bytes()[i] == b'/' && css.as_bytes()[i + 1] == b'*' {
            let Some(end) = css[i + 2..].find("*/") else {
                break;
            };
            out.push_str(&css[last..i]);
            i += 2 + end + 2;
            last = i;
            continue;
        }
        i += 1;
    }
    out.push_str(&css[last..]);
    out
}

/// `--([A-Za-z0-9_-]+)\s*:\s*([^;\n]+);?` matches inside a `:root` body.
fn token_matches(body: &str) -> Vec<(&str, &str)> {
    let bytes = body.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i + 2 <= bytes.len() {
        if bytes[i] != b'-' || bytes[i + 1] != b'-' {
            i += 1;
            continue;
        }
        let name_start = i + 2;
        let mut cursor = name_start;
        while cursor < bytes.len() && is_token_name_byte(bytes[cursor]) {
            cursor += 1;
        }
        if cursor == name_start {
            i += 1;
            continue;
        }
        let name_end = cursor;
        cursor = skip_go_ws(bytes, cursor);
        if bytes.get(cursor) != Some(&b':') {
            i += 1;
            continue;
        }
        cursor = skip_go_ws(bytes, cursor + 1);
        let value_start = cursor;
        while let Some(&b) = bytes.get(cursor) {
            if b == b';' || b == b'\n' {
                break;
            }
            cursor += 1;
        }
        if cursor == value_start {
            i += 1;
            continue;
        }
        let value_end = cursor;
        if bytes.get(cursor) == Some(&b';') {
            cursor += 1;
        }
        tokens.push((&body[name_start..name_end], &body[value_start..value_end]));
        i = cursor;
    }
    tokens
}

/// Reduces a workspace theme to sanitized custom property declarations.
/// Workspace themes are untrusted, so they may set design tokens but may not
/// inject arbitrary selectors, at-rules, or external assets into the web UI.
fn workspace_theme_variables(css: &str) -> String {
    let stripped = strip_css_comments(css);
    let mut out = String::from(":root {\n");
    for root in top_level_root_bodies(&stripped) {
        for (name, value) in token_matches(root) {
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            let _ = writeln!(out, "  --{name}: {value};");
        }
    }
    out.push_str("}\n");
    out
}

// ---------------------------------------------------------------------------
// Version header
// ---------------------------------------------------------------------------

/// Outcome of scanning for the `/* tern-theme-version: N */` header.
enum VersionHeader {
    /// The header was found with a parseable version.
    Parsed(i64),
    /// The header was found but the version overflowed (the Go port ignores
    /// such files' versions without warning).
    Unparseable,
    /// No header was found at all.
    Missing,
}

/// `(?i)tern-theme-version\s*:\s*(\d+)`, taking the first match.
fn find_version_header(css: &str) -> VersionHeader {
    const NEEDLE: &str = "tern-theme-version";
    let bytes = css.as_bytes();
    let mut search = 0;
    while search < css.len() {
        let Some(found) = find_ascii_case_insensitive(&css[search..], NEEDLE) else {
            return VersionHeader::Missing;
        };
        let start = search + found;
        let mut cursor = skip_go_ws(bytes, start + NEEDLE.len());
        if bytes.get(cursor) == Some(&b':') {
            cursor = skip_go_ws(bytes, cursor + 1);
            let digits_start = cursor;
            while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
                cursor += 1;
            }
            if cursor > digits_start {
                return match css[digits_start..cursor].parse::<i64>() {
                    Ok(version) => VersionHeader::Parsed(version),
                    Err(_) => VersionHeader::Unparseable,
                };
            }
        }
        search = start + NEEDLE.len();
    }
    VersionHeader::Missing
}

// ---------------------------------------------------------------------------
// Small scanning helpers
// ---------------------------------------------------------------------------

/// Go's regexp `\s`: space, tab, newline, form feed, carriage return.
fn is_go_ws_char(b: char) -> bool {
    matches!(b, ' ' | '\t' | '\n' | '\r' | '\u{0c}')
}

fn is_go_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

fn skip_go_ws(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(|&b| is_go_ws(b)) {
        i += 1;
    }
    i
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_token_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len())
        .find(|&i| haystack[i..i + needle.len()].eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests;
