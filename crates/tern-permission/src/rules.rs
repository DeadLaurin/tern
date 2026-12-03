//! Permission rules: glob matching, path globs and the built-in deny rules.
//!
//! Ported from `internal/permission/rules.go`. Two kinds of patterns exist:
//!
//! * shell-style wildcards (`*` and `?` match anything, including `/`), used
//!   for tool names, whole command segments and built-in deny patterns, and
//! * path globs, where `*` does not cross a path separator and `**` does.
//!
//! Evaluation is deny-first everywhere: a broad allow rule can never override a
//! deny rule or a built-in safety guard.

use std::collections::HashMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use regex::Regex;
use tern_safepath as safepath;

use crate::shellparse::{
    allow_command_texts, collapse_spaces, command_texts_for_deny, strip_command_prefixes,
};

/// Path globs that may never be written to, even in yolo mode, unless
/// [`Policy::disable_default_deny`](crate::Policy::disable_default_deny) is
/// set. Reading them is still permitted.
pub const DEFAULT_DENY_WRITE_PATHS: &[&str] = &[
    "~/.ssh/*",
    "~/.ssh/**",
    "~/.gnupg/*",
    "~/.gnupg/**",
    "~/.aws/credentials",
    "~/.aws/config",
    "~/.netrc",
    "~/.docker/config.json",
    "~/.kube/config",
    "~/.config/gh/hosts.yml",
    "~/.config/tern/credentials.toml",
    "/etc/passwd",
    "/etc/shadow",
    "/etc/sudoers",
    "/etc/sudoers.d/**",
    "/etc/ssh/**",
];

/// Command globs that are always denied unless
/// [`Policy::disable_default_deny`](crate::Policy::disable_default_deny) is set.
///
/// Each pattern is matched against individual command segments (split on `;`,
/// `&&`, `||`, `|` and newlines) with leading `sudo`-style wrappers removed and
/// whitespace collapsed. `*` matches any sequence of characters, including
/// spaces and slashes, so these describe whole commands rather than paths.
pub const DEFAULT_DENY_BASH_PATTERNS: &[&str] = &[
    "rm -rf /",
    "rm -fr /",
    "rm -rf ~*",
    "rm -fr ~*",
    "rm -rf $HOME*",
    "rm -rf ${HOME}*",
    "mkfs*",
    "mkfs.*",
    "wipefs*",
    "dd if=* of=/dev/*",
    "dd of=/dev/*",
    "chmod -R 777 /",
    "chmod -R 777 /*",
    "chmod 777 -R /*",
    "chown -R * /*",
    "shutdown*",
    "reboot*",
    "halt*",
    "poweroff*",
    "> /dev/sd*",
    "> /dev/disk*",
    "> /dev/nvme*",
];

/// Paths whose recursive forced deletion is always denied.
const PROTECTED_ROOTS: &[&str] = &[
    "",
    "/",
    "*",
    "~",
    "$HOME",
    "${HOME}",
    "~/*",
    "$HOME/*",
    "${HOME}/*",
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/home",
    "/lib",
    "/lib64",
    "/opt",
    "/proc",
    "/root",
    "/sbin",
    "/sys",
    "/System",
    "/Library",
    "/Users",
    "/usr",
    "/var",
    "/Applications",
];

/// Top-level directories where any recursive forced delete is denied, including
/// nested paths such as `/etc/passwd`.
const PROTECTED_PREFIXES: &[&str] = &[
    "/bin", "/boot", "/dev", "/etc", "/lib", "/lib64", "/proc", "/root", "/sbin", "/sys", "/usr",
    "/var", "/System", "/Library",
];

// --- regex compilation ------------------------------------------------------

/// Compiled globs are cached, because rule sets are evaluated on every tool
/// call and patterns repeat across calls.
fn regex_cache() -> &'static RwLock<HashMap<String, Regex>> {
    static CACHE: OnceLock<RwLock<HashMap<String, Regex>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn compiled_glob(kind: &str, pattern: &str, path_mode: bool) -> Option<Regex> {
    let key = format!("{kind}\u{0}{pattern}");
    if let Ok(cache) = regex_cache().read() {
        if let Some(regex) = cache.get(&key) {
            return Some(regex.clone());
        }
    }
    let source = if path_mode {
        path_glob_source(pattern)
    } else {
        wildcard_source(pattern)
    };
    let regex = Regex::new(&source).ok()?;
    if let Ok(mut cache) = regex_cache().write() {
        cache.insert(key, regex.clone());
    }
    Some(regex)
}

/// Builds the regex source for a shell-style wildcard, where `*` matches any
/// sequence of characters and `?` matches exactly one.
fn wildcard_source(pattern: &str) -> String {
    let mut source = String::with_capacity(pattern.len() + 4);
    source.push('^');
    for c in pattern.chars() {
        match c {
            '*' => source.push_str(".*"),
            '?' => source.push('.'),
            c => source.push_str(&regex::escape(&c.to_string())),
        }
    }
    source.push('$');
    source
}

/// Builds the regex source for a path glob, where `*` does not cross a path
/// separator and `**/` optionally matches zero directories.
fn path_glob_source(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut source = String::with_capacity(pattern.len() + 8);
    source.push('^');
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '*' => {
                if index + 1 < chars.len() && chars[index + 1] == '*' {
                    while index + 1 < chars.len() && chars[index + 1] == '*' {
                        index += 1;
                    }
                    if index + 1 < chars.len() && chars[index + 1] == '/' {
                        source.push_str("(?:.*/)?");
                        index += 1;
                    } else {
                        source.push_str(".*");
                    }
                } else {
                    source.push_str("[^/]*");
                }
            }
            '?' => source.push_str("[^/]"),
            c => source.push_str(&regex::escape(&c.to_string())),
        }
        index += 1;
    }
    source.push('$');
    source
}

// --- wildcard matching ------------------------------------------------------

/// Matches `s` against `pattern`, where `*` matches any sequence of characters
/// (including separators) and `?` matches exactly one character. Matching is
/// case-sensitive.
pub fn wildcard_match(pattern: &str, s: &str) -> bool {
    if pattern.is_empty() {
        return s.is_empty();
    }
    if !pattern.contains(['*', '?']) {
        return pattern == s;
    }
    match compiled_glob("bash", pattern, false) {
        Some(regex) => regex.is_match(s),
        None => false,
    }
}

/// Matches `s` against the first matching pattern, returning that pattern.
pub fn match_any_glob<S: AsRef<str>>(patterns: &[S], s: &str) -> Option<String> {
    for pattern in patterns {
        let pattern = pattern.as_ref();
        if wildcard_match(pattern, s) {
            return Some(pattern.to_string());
        }
    }
    None
}

// --- path globs -------------------------------------------------------------

fn normalize_path_glob(path: &str) -> String {
    let slashed = path.replace('\\', "/");
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        let normalized = safepath::normalize_for_comparison(&slashed);
        normalized.replace('\\', "/")
    } else {
        slashed
    }
}

/// Matches `path` against a path glob where `*` does not cross path separators
/// and `**` does. Matching is case-insensitive on case-insensitive platforms.
pub fn path_glob_match(pattern: &str, path: &str) -> bool {
    let pattern = normalize_path_glob(pattern);
    let path = normalize_path_glob(path);
    if pattern == path {
        return true;
    }
    if !pattern.contains(['*', '?']) {
        return false;
    }
    match compiled_glob("path", &pattern, true) {
        Some(regex) => regex.is_match(&path),
        None => false,
    }
}

// --- home expansion ---------------------------------------------------------

/// The current user's home directory, used to expand a leading `~`.
fn home_dir() -> Option<String> {
    std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok())
        .filter(|home| !home.is_empty())
}

/// Expands a leading `~` using the current user's home directory.
pub fn expand_home(path: &str) -> String {
    let home = home_dir();
    expand_home_with(path, home.as_deref())
}

/// Expands a leading `~` using an explicit home directory.
pub fn expand_home_with(path: &str, home: Option<&str>) -> String {
    if path != "~" && !path.starts_with("~/") {
        return path.to_string();
    }
    let Some(home) = home.filter(|home| !home.is_empty()) else {
        return path.to_string();
    };
    if path == "~" {
        return home.to_string();
    }
    format!("{}/{}", home.trim_end_matches('/'), &path[2..])
}

// --- path helpers -----------------------------------------------------------

fn clean_path_str(path: &str) -> String {
    to_slash(
        &safepath::clean_path(Path::new(path))
            .to_string_lossy()
            .into_owned(),
    )
}

fn to_slash(path: &str) -> String {
    path.replace(std::path::MAIN_SEPARATOR, "/")
}

/// Reports whether `path` is absolute (`/...` on Unix, drive-qualified on
/// Windows).
pub fn is_path_abs(path: &str) -> bool {
    path.starts_with('/') || Path::new(path).is_absolute()
}

/// Resolves symlinks component by component, preserving the meaning of `..` as
/// the operating system sees it: a `..` after a symlink goes to the symlink
/// target's parent, not to the lexical parent. Non-existent trailing components
/// are re-attached unchanged so new files are handled too.
pub fn resolve_path_symlink_aware(path: &Path) -> io::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty path"));
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    let mut current = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir => current.push(std::path::MAIN_SEPARATOR.to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                current.pop();
            }
            Component::Normal(name) => {
                let next = current.join(name);
                current = std::fs::canonicalize(&next).unwrap_or(next);
            }
        }
    }
    Ok(safepath::clean_path(&current))
}

/// macOS firmlinks map `/home` to `/System/Volumes/Data/home` and `/etc` to
/// `/private/etc`. Both spellings must compare equal, while genuine
/// `/System` targets stay visible.
fn strip_private_alias(path: &str) -> String {
    if !cfg!(target_os = "macos") {
        return path.to_string();
    }
    let lower = path.to_lowercase();
    for prefix in ["/private", "/system/volumes/data"] {
        if lower == prefix {
            return "/".to_string();
        }
        if lower.starts_with(&format!("{prefix}/")) {
            return path[prefix.len()..].to_string();
        }
    }
    path.to_string()
}

/// Renders `to` relative to `from` (both cleaned), like `filepath.Rel`.
fn relative_path(from: &str, to: &str) -> Option<String> {
    let from_abs = is_path_abs(from);
    if from_abs != is_path_abs(to) {
        return None;
    }
    let from_parts: Vec<&str> = from
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let to_parts: Vec<&str> = to
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();

    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }

    let mut parts: Vec<String> = Vec::new();
    for _ in common..from_parts.len() {
        parts.push("..".to_string());
    }
    parts.extend(to_parts[common..].iter().map(|part| part.to_string()));
    if parts.is_empty() {
        Some(".".to_string())
    } else {
        Some(parts.join("/"))
    }
}

/// Returns the cleaned slash-normalized forms of `path` that path globs are
/// matched against: as given (with `~` expanded), absolute, symlink-resolved
/// and workspace-relative.
pub fn path_candidates(path: &str, work_dir: &str) -> Vec<String> {
    let input = expand_home(path.trim());
    if input.is_empty() {
        return Vec::new();
    }
    let work_dir = work_dir.trim();

    let mut out: Vec<String> = Vec::new();
    fn add(out: &mut Vec<String>, value: &str) {
        if value.is_empty() {
            return;
        }
        let value = to_slash(&clean_path_str(value));
        if !out.iter().any(|existing| *existing == value) {
            out.push(value);
        }
    }

    add(&mut out, &input);

    let mut absolute = input.clone();
    if !is_path_abs(&absolute) {
        if work_dir.is_empty() {
            return out;
        }
        absolute = format!(
            "{}/{}",
            work_dir.trim_end_matches(std::path::MAIN_SEPARATOR),
            absolute
        );
    }
    add(&mut out, &absolute);
    add(&mut out, &strip_private_alias(&clean_path_str(&absolute)));

    let resolved = match resolve_path_symlink_aware(Path::new(&absolute)) {
        Ok(resolved) => resolved.to_string_lossy().into_owned(),
        Err(_) => clean_path_str(&absolute),
    };
    add(&mut out, &resolved);
    add(&mut out, &strip_private_alias(&resolved));

    if let Ok(ancestor) = safepath::resolve_with_ancestors(&resolved) {
        let ancestor = ancestor.to_string_lossy().into_owned();
        add(&mut out, &ancestor);
        add(&mut out, &strip_private_alias(&ancestor));
    }

    if !work_dir.is_empty() {
        if let Ok(work_dir_resolved) = resolve_path_symlink_aware(Path::new(work_dir)) {
            let work_dir_resolved = work_dir_resolved.to_string_lossy().into_owned();
            if let Some(relative) = relative_path(&work_dir_resolved, &resolved) {
                add(&mut out, &relative);
            }
            let work_dir_alias = strip_private_alias(&work_dir_resolved);
            let resolved_alias = strip_private_alias(&resolved);
            if let Some(relative) = relative_path(&work_dir_alias, &resolved_alias) {
                add(&mut out, &relative);
            }
        }
        if let Some(relative) = relative_path(&clean_path_str(work_dir), &clean_path_str(&absolute))
        {
            add(&mut out, &relative);
        }
    }

    out
}

/// Matches `path` against path globs, resolving `~` and relative paths against
/// `work_dir`. Returns the matching pattern.
pub fn match_any_path<S: AsRef<str>>(patterns: &[S], path: &str, work_dir: &str) -> Option<String> {
    if patterns.is_empty() {
        return None;
    }
    let candidates = path_candidates(path, work_dir);
    for pattern in patterns {
        let pattern = pattern.as_ref();
        let expanded = expand_home(pattern);
        for candidate in &candidates {
            if path_glob_match(&expanded, candidate) {
                return Some(pattern.to_string());
            }
        }
    }
    None
}

/// Reports whether `path` resolves to `work_dir` or one of its descendants.
///
/// Symlinks are resolved component by component, so a symlinked parent
/// directory cannot smuggle a new file outside the workspace.
pub fn is_inside_workspace(path: &str, work_dir: &str) -> bool {
    if work_dir.trim().is_empty() {
        return false;
    }
    let target = expand_home(path.trim());
    if target.is_empty() {
        return false;
    }
    let target = if is_path_abs(&target) {
        target
    } else {
        format!(
            "{}/{}",
            work_dir.trim_end_matches(std::path::MAIN_SEPARATOR),
            target
        )
    };

    let Ok(root) = resolve_path_symlink_aware(Path::new(work_dir)) else {
        return false;
    };
    let Ok(resolved) = resolve_path_symlink_aware(Path::new(&target)) else {
        return false;
    };
    let Ok(resolved) = safepath::resolve_with_ancestors(&resolved) else {
        return false;
    };
    let Ok(root) = safepath::resolve_with_ancestors(&root) else {
        return false;
    };
    matches!(safepath::is_contained(&root, &resolved), Ok(true))
}

// --- built-in deny rules ----------------------------------------------------

/// Returns a human-readable reason when `command` must be denied by the
/// built-in destructive-command rules.
pub fn default_bash_deny_reason(command: &str) -> Option<String> {
    // Fork bombs contain their own separators (`;`, `|`, `&`), so inspect the
    // whole command before segment analysis. Check both the raw text and the
    // prefix-stripped form so sudo/wrapper prefixes cannot hide the pattern.
    let raw = collapse_spaces(command);
    let stripped = collapse_spaces(&strip_command_prefixes(command));
    if is_fork_bomb(&raw) || is_fork_bomb(&stripped) {
        return Some(format!("fork bomb pattern detected in {raw:?}"));
    }
    for segment in command_texts_for_deny(command) {
        if let Some(reason) = segment_deny_reason(&segment) {
            return Some(reason);
        }
    }
    None
}

fn segment_deny_reason(segment: &str) -> Option<String> {
    let norm = collapse_spaces(segment);
    if norm.is_empty() {
        return None;
    }
    let base = strip_command_prefixes(&norm);
    if is_fork_bomb(&base) {
        return Some(format!("fork bomb pattern detected in {norm:?}"));
    }
    for pattern in DEFAULT_DENY_BASH_PATTERNS {
        if wildcard_match(pattern, &base) {
            return Some(format!(
                "destructive command {norm:?} matches built-in rule {pattern:?}"
            ));
        }
    }
    if let Some(target) = dangerous_rm_target(&base) {
        return Some(format!(
            "refusing recursive forced delete of protected path {target:?}"
        ));
    }
    None
}

/// Detects `rm -rf <protected>` structurally, so that `rm -rf /tmp/build` stays
/// legal while `rm -rf /` and `rm -rf /tmp/../etc` are denied.
fn dangerous_rm_target(norm: &str) -> Option<String> {
    let fields: Vec<&str> = norm.split_whitespace().collect();
    if fields.len() < 2 || base_name(fields[0]) != "rm" {
        return None;
    }

    let mut recursive = false;
    let mut force = false;
    let mut end_of_flags = false;
    let mut targets: Vec<&str> = Vec::new();

    for field in &fields[1..] {
        if !end_of_flags && *field == "--" {
            end_of_flags = true;
            continue;
        }
        if end_of_flags {
            targets.push(field);
            continue;
        }
        if field.starts_with("--recursive") {
            recursive = true;
        } else if field.starts_with("--force") {
            force = true;
        } else if field.starts_with("--") {
            // Other long options do not affect recursion or force.
        } else if field.starts_with('-') && *field != "-" {
            if field.contains('r') || field.contains('R') {
                recursive = true;
            }
            if field.contains('f') {
                force = true;
            }
        } else {
            targets.push(field);
        }
    }

    if !recursive || !force {
        return None;
    }
    targets
        .into_iter()
        .find(|target| is_protected_target(target))
        .map(|target| target.to_string())
}

fn base_name(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(index) => &trimmed[index + 1..],
        None => trimmed,
    }
}

/// Reports whether `raw` names a path whose recursive forced deletion must be
/// denied, e.g. `/`, `~`, `/etc`, `/tmp/../etc` or `/usr/local/bin`.
pub fn is_protected_target(raw: &str) -> bool {
    let target = raw.trim().trim_matches(['"', '\'']);
    if target.is_empty() {
        return false;
    }

    // Handle shell-level roots and globs before filesystem cleaning.
    let trimmed = target.trim_end_matches('/');
    if trimmed.is_empty() {
        // "", "/", "//" and friends all mean the filesystem root.
        return true;
    }
    if is_protected_root(trimmed) {
        return true;
    }
    if let Some(root) = protected_glob_root(trimmed) {
        if is_protected_root(&root) {
            return true;
        }
    }

    if !is_path_abs(target) {
        return false;
    }

    for candidate in protected_path_candidates(target) {
        let candidate = clean_path_str(&candidate);
        if candidate.is_empty() {
            continue;
        }
        if is_protected_root(&candidate) {
            return true;
        }
        if let Some(root) = protected_glob_root(&candidate) {
            if is_protected_root(&root) {
                return true;
            }
        }
        if is_protected_prefix(&candidate) {
            return true;
        }
    }
    false
}

fn protected_path_candidates(target: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    fn add(out: &mut Vec<String>, path: &str) {
        if path.is_empty() {
            return;
        }
        let path = clean_path_str(path);
        if !out.iter().any(|existing| *existing == path) {
            out.push(path);
        }
    }

    let cleaned = clean_path_str(target);
    add(&mut out, &cleaned);
    add(&mut out, &strip_private_alias(&cleaned));

    if let Ok(resolved) = safepath::resolve_with_ancestors(&cleaned) {
        add(&mut out, &strip_private_alias(&resolved.to_string_lossy()));
    }
    // Resolve the original, uncleaned path component by component so that
    // "link/.." is interpreted as the OS does (the symlink target's parent)
    // instead of being collapsed lexically before the symlink is followed.
    if let Ok(resolved) = resolve_path_symlink_aware(Path::new(target)) {
        add(&mut out, &strip_private_alias(&resolved.to_string_lossy()));
    }
    out
}

fn protected_glob_root(path: &str) -> Option<String> {
    let cleaned = clean_path_str(path);
    for suffix in ["/**", "/*"] {
        if let Some(root) = cleaned.strip_suffix(suffix) {
            return Some(root.to_string());
        }
    }
    None
}

fn is_protected_root(path: &str) -> bool {
    let normalized = to_slash(&safepath::normalize_for_comparison(path));
    PROTECTED_ROOTS.iter().any(|root| {
        if root.is_empty() || path.is_empty() {
            *root == path
        } else {
            to_slash(&safepath::normalize_for_comparison(root)) == normalized
        }
    })
}

fn is_protected_prefix(path: &str) -> bool {
    let normalized = to_slash(&safepath::normalize_for_comparison(path));
    PROTECTED_PREFIXES.iter().any(|prefix| {
        let normalized_prefix = to_slash(&safepath::normalize_for_comparison(prefix));
        normalized == normalized_prefix || normalized.starts_with(&format!("{normalized_prefix}/"))
    })
}

/// Recognises the classic shell fork bomb and its close variants, e.g.
/// `:(){ :|:& };:`.
fn is_fork_bomb(norm: &str) -> bool {
    let compact: String = norm.chars().filter(|c| *c != ' ').collect();
    if !compact.contains("(){") {
        return false;
    }
    if !compact.contains('|') || !compact.contains('&') {
        return false;
    }
    compact.contains(";:") || compact.contains("};") || compact.contains("&}")
}

// --- command matching -------------------------------------------------------

/// Matches every executable segment of a command against deny patterns.
///
/// Nested commands in substitutions and wrapper payloads (`sh -c`, `eval`,
/// `xargs`, `find -exec`) are inspected too; a match on any segment denies the
/// whole command.
pub fn match_any_bash<S: AsRef<str>>(patterns: &[S], command: &str) -> Option<String> {
    if patterns.is_empty() {
        return None;
    }
    for text in command_texts_for_deny(command) {
        let mut candidates = vec![text.clone()];
        let stripped = strip_command_prefixes(&text);
        if stripped != text {
            candidates.push(stripped);
        }
        for candidate in candidates {
            if candidate.is_empty() {
                continue;
            }
            if let Some(pattern) = match_any_glob(patterns, &candidate) {
                return Some(pattern);
            }
        }
    }
    None
}

/// Matches a command against allow patterns, but only when *every* executable
/// segment matches.
///
/// Wrapper prefixes such as `sudo`, `doas` and `env` are never stripped here,
/// so an allow rule for `git status` cannot be used to run `sudo git status` or
/// `git status && rm -rf /`. Redirections, background jobs and dynamic words
/// fail closed.
pub fn match_allow_bash<S: AsRef<str>>(patterns: &[S], command: &str) -> Option<String> {
    if patterns.is_empty() {
        return None;
    }
    let texts = allow_command_texts(command)?;
    if texts.is_empty() {
        return None;
    }
    let mut matched: Option<String> = None;
    for text in &texts {
        let pattern = match_any_glob(patterns, text)?;
        if matched.is_none() {
            matched = Some(pattern);
        }
    }
    matched
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_matching() {
        assert!(wildcard_match("rm -rf /", "rm -rf /"));
        assert!(wildcard_match("mcp_*", "mcp_github"));
        assert!(!wildcard_match("mcp_*", "mcp"));
        assert!(wildcard_match("curl ?", "curl x"));
        assert!(!wildcard_match("curl ?", "curl xy"));
        assert!(wildcard_match("", ""));
        assert!(!wildcard_match("", "x"));
    }

    #[test]
    fn path_glob_matching() {
        let home = Some("/home/tester");
        let cases: &[(&str, &str, bool)] = &[
            ("~/.ssh/*", "/home/tester/.ssh/id_rsa", true),
            ("~/.ssh/*", "/home/tester/.ssh/keys/id_rsa", false),
            ("~/.ssh/**", "/home/tester/.ssh/keys/id_rsa", true),
            ("**/credentials.toml", "/a/b/credentials.toml", true),
            ("**/credentials.toml", "credentials.toml", true),
            ("/etc/passwd", "/etc/passwd", true),
            ("/etc/passwd", "/etc/passwd2", false),
            ("docs/*.md", "docs/a.md", true),
            ("docs/*.md", "docs/sub/a.md", false),
        ];
        for (pattern, path, want) in cases {
            let expanded = expand_home_with(pattern, home);
            assert_eq!(
                path_glob_match(&expanded, path),
                *want,
                "path_glob_match({pattern:?}, {path:?})"
            );
        }
    }

    #[test]
    fn home_expansion() {
        assert_eq!(
            expand_home_with("~/x", Some("/home/tester")),
            "/home/tester/x"
        );
        assert_eq!(expand_home_with("~", Some("/home/tester")), "/home/tester");
        assert_eq!(expand_home_with("~x", Some("/home/tester")), "~x");
        assert_eq!(expand_home_with("~/x", None), "~/x");
        assert_eq!(expand_home_with("a/b", Some("/home/tester")), "a/b");
    }

    #[test]
    fn protected_targets() {
        let protected = [
            "/",
            "//",
            "/.",
            "/./",
            "/tmp/../etc",
            "/tmp/../etc/passwd",
            "/tmp/../",
            "~",
            "~/",
            "~/*",
            "$HOME",
            "${HOME}",
            "$HOME/*",
            "/etc",
            "/etc/*",
            "/etc/**",
            "/usr/local/bin",
            "/var/log/system.log",
        ];
        for path in protected {
            assert!(
                is_protected_target(path),
                "expected {path:?} to be protected"
            );
        }

        for path in ["/tmp/build", "/home/user/project", "~/code", "$HOME/code"] {
            assert!(
                !is_protected_target(path),
                "expected {path:?} to be allowed"
            );
        }
    }

    #[test]
    fn dangerous_rm_detection() {
        assert!(dangerous_rm_target("rm -rf /").is_some());
        assert!(dangerous_rm_target("rm -rf /tmp/../etc").is_some());
        assert!(dangerous_rm_target("rm -rf /tmp/build").is_none());
        assert!(dangerous_rm_target("rm -f /etc/passwd").is_none());
        assert!(dangerous_rm_target("rm -rf ./build").is_none());
    }

    #[test]
    fn default_deny_reasons() {
        for command in [
            "rm -rf /",
            "sudo rm -rf /",
            "rm -rf ~",
            "rm -rf ~/code",
            "rm -rf $HOME",
            "rm -rf ${HOME}/code",
            "rm -rf /etc/passwd",
            "rm -rf /Users",
            "mkfs.ext4 /dev/sda1",
            "dd if=/dev/zero of=/dev/sda",
            "dd of=/dev/nvme0n1",
            "chmod -R 777 /",
            "chmod -R 777 /usr",
            "shutdown -h now",
            "reboot",
            ":(){ :|:& };:",
            "bomb(){ bomb|bomb& }; bomb",
            "echo hi && rm -rf /",
            "echo hi; rm -rf /etc",
            "true || rm -rf /",
            "cat x | rm -rf /",
            "  rm   -rf   /  ",
            "sudo -u root rm -rf /",
            "sudo --user=root rm -rf /",
            "doas -u root rm -rf /",
            "env VAR=1 rm -rf /",
            "env -u VAR rm -rf /",
            "env sh -c 'rm -rf /'",
            "exec -c rm -rf /",
            "exec -a fake rm -rf /",
            "command -p rm -rf /",
            "nohup -- rm -rf /",
            "sudo sh -c 'rm -rf /'",
            "sh -lc 'rm -rf /'",
            "bash --noprofile --norc -c 'rm -rf /'",
            "sh -o pipefail -c 'rm -rf /'",
            "eval 'rm -rf /'",
            "xargs -n 1 rm -rf /",
            "find . -exec rm -rf / {} \\;",
            "busybox rm -rf /",
            "/bin/busybox rm -rf /",
            "rm -rf /.",
            "rm -rf /tmp/../etc/passwd",
            "rm -rf //",
            "echo x > /dev/sda",
        ] {
            let reason = default_bash_deny_reason(command);
            assert!(reason.is_some(), "expected {command:?} to be denied");
            assert!(
                !reason.unwrap().is_empty(),
                "expected a non-empty reason for {command:?}"
            );
        }

        for command in [
            "rm -rf /tmp/build",
            "rm -rf ./build",
            "rm -rf /home/user/project/dist",
            "rm -f /tmp/x",
            "rm file.txt",
            "echo hi",
            "ls -la",
            "git status",
            "chmod 777 file.txt",
            "chmod -R 777 ./dist",
            "go test ./...",
            "dd if=/dev/zero of=/tmp/disk.img",
            "sudo ls /root",
            "sudo -u root rm -rf /tmp/build",
        ] {
            if let Some(reason) = default_bash_deny_reason(command) {
                panic!("expected {command:?} to be allowed, got deny: {reason}");
            }
        }
    }

    #[test]
    fn deny_bash_inspects_nested_commands() {
        let patterns = ["curl *", "evil *"];
        let cases: &[(&str, bool)] = &[
            ("curl x", true),
            ("sudo curl x", true),
            ("sudo -u root curl x", true),
            ("env VAR=1 curl x", true),
            ("env -u VAR curl x", true),
            ("echo ok && curl x", true),
            ("sh -c 'curl x'", true),
            ("bash -lc 'curl x'", true),
            ("eval 'curl x'", true),
            ("xargs curl x", true),
            ("xargs -n 1 curl x", true),
            ("xargs -I{} curl x", true),
            ("find . -exec curl x {} \\;", true),
            ("echo ok", false),
            ("sudo echo ok", false),
        ];
        for (command, want) in cases {
            assert_eq!(
                match_any_bash(&patterns, command).is_some(),
                *want,
                "match_any_bash({command:?})"
            );
        }
    }

    #[test]
    fn allow_bash_requires_every_segment() {
        let cases: &[(&[&str], &str, bool)] = &[
            (&["git status"], "git status", true),
            (&["git status", "git diff"], "git status && git diff", true),
            (&["git status"], "git status && id", false),
            (&["git status"], "git status; id", false),
            (&["git status"], "git status | id", false),
            (&["git status"], "sudo git status", false),
            (&["git status"], "doas git status", false),
            (&["git status"], "env git status", false),
            (&["git status && id"], "git status && id", false),
            (&["git status*"], "git status && id", false),
            (&["git status"], "git status > /tmp/out", false),
            (&["git status"], "git status >> /tmp/out", false),
            (&["git status"], "git status &", false),
            (&["git status"], "git status $(id)", false),
            (&["git status"], "git status `id`", false),
            (&["git status"], "git status <(id)", false),
            (&["git *"], "git $FLAG status", false),
            (&["git status"], "\"git\" \"status\"", true),
            (&["sh -c *"], "sh -c 'id'", false),
            (&["sh -c *", "id"], "sh -c 'id'", true),
        ];
        for (patterns, command, want) in cases {
            assert_eq!(
                match_allow_bash(patterns, command).is_some(),
                *want,
                "match_allow_bash({patterns:?}, {command:?})"
            );
        }
    }

    #[test]
    fn path_candidates_resolve_relative_paths() {
        let candidates = path_candidates("docs/readme.md", "/work/project");
        assert!(candidates.contains(&"docs/readme.md".to_string()));
        assert!(candidates.contains(&"/work/project/docs/readme.md".to_string()));
        assert!(path_candidates("", "/work/project").is_empty());
    }

    #[test]
    fn match_any_path_expands_home_in_patterns() {
        let home = expand_home("~");
        let pattern = "~/.ssh/*".to_string();
        let path = format!("{home}/.ssh/id_rsa");
        assert!(match_any_path(&[pattern], &path, "").is_some());
    }

    #[test]
    fn workspace_containment() {
        let temp = tempfile::TempDir::new().unwrap();
        let work_dir = temp.path().to_string_lossy().into_owned();
        assert!(is_inside_workspace(&work_dir, &work_dir));
        assert!(is_inside_workspace("a/b.txt", &work_dir));
        assert!(is_inside_workspace("../escape.txt", &work_dir) == false);
        assert!(!is_inside_workspace("/etc/passwd", &work_dir));
        assert!(!is_inside_workspace("a.txt", ""));
    }
}
