//! Definition discovery: built-in agents plus custom markdown definitions.
//!
//! Ported from `internal/subagent/loader.go`.
//!
//! Custom agents are markdown files with optional YAML-like frontmatter:
//!
//! ```text
//! ---
//! name: docs
//! description: Write documentation
//! tools: read, grep, write
//! model: deepseek-flash
//! max_steps: 20
//! permission: ask
//! ---
//! You are the documentation sub-agent...
//! ```
//!
//! Files are loaded from `<global_config_dir>/agents/*.md` and then, only when
//! the workspace is trusted, `<work_dir>/.tern/agents/*.md`. Later definitions
//! (project) override earlier ones (global, then built-in) with the same name.
//!
//! Security properties:
//!
//! * project agent files are executable configuration and are only discovered
//!   in an explicitly trusted workspace; every trust error is treated as
//!   "untrusted" (fail closed);
//! * project files are resolved through [`tern_safepath`], so symlink escapes,
//!   FIFOs and oversized files are rejected before anything is parsed;
//! * built-in read-only agents can never be replaced by a custom file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use thiserror::Error;

use tern_safepath::{read_regular_file_capped, resolve_existing_regular_file};

use crate::types::{Definition, builtin_definitions, normalize_tool_names};

/// Caps how much of an agent markdown file is read.
///
/// Agent files are prompts, not data files; anything larger is rejected rather
/// than risking unbounded memory use from a hostile workspace.
pub const MAX_AGENT_FILE_BYTES: u64 = 1 << 20;

/// Trust evaluation used before loading project `.tern/agents` files.
///
/// It exists so tests and embedders with their own trust UI can supply a policy
/// without changing the on-disk trust store. The error type is deliberately
/// dynamic (as in the Go original, which returns a plain `error`) so an embedder
/// can propagate its own error types with `?`.
pub type TrustCheck = Arc<dyn Fn(&Path) -> anyhow::Result<bool> + Send + Sync>;

/// Errors returned while discovering agent definitions.
#[derive(Debug, Error)]
pub enum LoaderError {
    /// An agents directory could not be listed.
    #[error("subagent: read agents dir {path}: {source}")]
    ReadDir {
        /// Directory that could not be read.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// A project agent file failed safe-path validation.
    #[error("subagent: refusing agent file {path}: {reason}")]
    UnsafeFile {
        /// File that was rejected.
        path: PathBuf,
        /// Why it was rejected.
        reason: String,
    },
    /// An agent file could not be read.
    #[error("subagent: read agent {path}: {reason}")]
    ReadFile {
        /// File that could not be read.
        path: PathBuf,
        /// Why it could not be read.
        reason: String,
    },
    /// An agent file declared an unusable name.
    #[error("subagent: invalid agent name {name:?} in {path}")]
    InvalidName {
        /// The rejected name.
        name: String,
        /// File the name came from.
        path: PathBuf,
    },
}

/// Discovers built-in and custom agent definitions.
#[derive(Clone, Default)]
pub struct Loader {
    /// Directory holding the global `agents/*.md` files.
    pub global_config_dir: PathBuf,
    /// Workspace root; `.tern/agents/*.md` is read from here.
    pub work_dir: PathBuf,
    /// Optional trust override; defaults to
    /// [`tern_config::is_workspace_trusted`].
    pub trust_check: Option<TrustCheck>,
}

impl std::fmt::Debug for Loader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Loader")
            .field("global_config_dir", &self.global_config_dir)
            .field("work_dir", &self.work_dir)
            .field("trust_check", &self.trust_check.is_some())
            .finish()
    }
}

impl Loader {
    /// Returns a loader rooted at the given config and work directories.
    pub fn new(global_config_dir: impl Into<PathBuf>, work_dir: impl Into<PathBuf>) -> Self {
        Self {
            global_config_dir: global_config_dir.into(),
            work_dir: work_dir.into(),
            trust_check: None,
        }
    }

    /// Installs a trust override.
    pub fn with_trust_check(mut self, check: TrustCheck) -> Self {
        self.trust_check = Some(check);
        self
    }

    /// Loads every definition, sorted deterministically by name.
    pub fn load(&self) -> Result<Vec<Definition>, LoaderError> {
        let mut by_name: BTreeMap<String, Definition> = BTreeMap::new();
        for def in builtin_definitions() {
            by_name.insert(def.name.clone(), def);
        }

        if !path_text(&self.global_config_dir).is_empty() {
            let defs = load_dir(&self.global_config_dir.join("agents"), None, false)?;
            apply(&mut by_name, defs);
        }

        if !path_text(&self.work_dir).is_empty() && self.workspace_trusted() {
            // Project agent files are executable configuration: only discover
            // them in an explicitly trusted workspace.
            let defs = load_dir(
                &self.work_dir.join(".tern").join("agents"),
                Some(&self.work_dir),
                true,
            )?;
            apply(&mut by_name, defs);
        }

        Ok(by_name.into_values().collect())
    }

    /// Alias for [`Loader::load`].
    pub fn list(&self) -> Result<Vec<Definition>, LoaderError> {
        self.load()
    }

    /// Returns one definition by name.
    pub fn get(&self, name: &str) -> Result<Option<Definition>, LoaderError> {
        let name = name.trim();
        Ok(self
            .load()?
            .into_iter()
            .find(|definition| definition.name == name))
    }

    /// Reports whether project agent files may be loaded.
    ///
    /// Any trust-store or manifest error is treated as untrusted (fail closed).
    fn workspace_trusted(&self) -> bool {
        match &self.trust_check {
            Some(check) => matches!(check(&self.work_dir), Ok(true)),
            None => matches!(tern_config::is_workspace_trusted(&self.work_dir), Ok(true)),
        }
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().trim().to_string()
}

/// Loads built-in plus global and project agent definitions.
pub fn load_definitions(
    global_config_dir: impl Into<PathBuf>,
    work_dir: impl Into<PathBuf>,
) -> Result<Vec<Definition>, LoaderError> {
    Loader::new(global_config_dir, work_dir).load()
}

/// Loads every definition from an agents directory.
fn load_dir(
    dir: &Path,
    workspace_root: Option<&Path>,
    secure: bool,
) -> Result<Vec<Definition>, LoaderError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(LoaderError::ReadDir {
                path: dir.to_path_buf(),
                source: err,
            });
        }
    };

    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        if is_dir || !name.to_ascii_lowercase().ends_with(".md") {
            continue;
        }
        names.push(name);
    }
    names.sort();

    let mut defs = Vec::with_capacity(names.len());
    for name in names {
        defs.push(load_file(&dir.join(name), workspace_root, secure)?);
    }
    Ok(defs)
}

/// Merges custom definitions into `by_name`.
///
/// Built-in read-only agents are security boundaries: a project or global
/// markdown file may never replace them, regardless of what it declares.
fn apply(by_name: &mut BTreeMap<String, Definition>, defs: Vec<Definition>) {
    for def in defs {
        if let Some(base) = by_name.get(&def.name)
            && base.builtin
            && base.read_only
        {
            continue;
        }
        by_name.insert(def.name.clone(), def);
    }
}

#[derive(Debug, Default)]
pub(crate) struct AgentFrontMatter {
    name: String,
    description: String,
    tools: Vec<String>,
    model: String,
    max_steps: usize,
    permission: String,
}

fn load_file(
    path: &Path,
    workspace_root: Option<&Path>,
    secure: bool,
) -> Result<Definition, LoaderError> {
    let resolved = if secure {
        let root = workspace_root.unwrap_or_else(|| Path::new("."));
        match resolve_existing_regular_file(root, path, false) {
            Ok((resolved, _)) => resolved,
            Err(err) => {
                return Err(LoaderError::UnsafeFile {
                    path: path.to_path_buf(),
                    reason: err.to_string(),
                });
            }
        }
    } else {
        path.to_path_buf()
    };

    let (data, _) =
        read_regular_file_capped(&resolved, MAX_AGENT_FILE_BYTES, false).map_err(|err| {
            LoaderError::ReadFile {
                path: path.to_path_buf(),
                reason: err.to_string(),
            }
        })?;
    let content = String::from_utf8_lossy(&data);
    let (front_matter, body) = parse_agent_front_matter(&content);

    let mut name = front_matter.name.trim().to_string();
    if name.is_empty() {
        name = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    if name.is_empty() || name.contains([' ', '\t', '/', '\\']) {
        return Err(LoaderError::InvalidName {
            name,
            path: path.to_path_buf(),
        });
    }

    let mut body = body.trim().to_string();
    let mut description = front_matter.description.trim().to_string();
    if description.is_empty() {
        description = first_paragraph(&body);
    }
    if description.is_empty() {
        description = format!("Custom sub-agent {name}");
    }
    if body.is_empty() {
        body = format!("You are the {name} sub-agent. {description}");
    }

    let mut tools = normalize_tool_names(&front_matter.tools);
    let permission = front_matter.permission.trim().to_string();
    let mut read_only = permission == "plan" || !has_mutating_tools(&tools);
    if tools.is_empty() {
        // Custom agents default to the read-only exploration tool set unless
        // they explicitly ask for mutating tools.
        tools = normalize_tool_names(["bash", "glob", "grep", "ls", "read"]);
        read_only = true;
    }

    Ok(Definition {
        name,
        description,
        system_prompt: body,
        tools,
        model: front_matter.model.trim().to_string(),
        max_steps: front_matter.max_steps,
        permission,
        read_only,
        builtin: false,
        source: path.display().to_string(),
    })
}

/// Reports whether a tool set can mutate the workspace.
pub fn has_mutating_tools(names: &[String]) -> bool {
    names
        .iter()
        .any(|name| matches!(name.as_str(), "write" | "edit" | "multi_edit"))
}

/// Parses the small frontmatter dialect used by custom agents.
///
/// It intentionally does not depend on a YAML library.
pub(crate) fn parse_agent_front_matter(content: &str) -> (AgentFrontMatter, String) {
    let content = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n");
    let lines: Vec<&str> = content.split('\n').collect();
    let Some(first) = lines.first() else {
        return (AgentFrontMatter::default(), content);
    };
    if first.trim() != "---" {
        return (AgentFrontMatter::default(), content);
    }

    let mut end = None;
    for (index, line) in lines.iter().enumerate().skip(1) {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            end = Some(index);
            break;
        }
    }
    let Some(end) = end else {
        return (AgentFrontMatter::default(), content);
    };

    let mut front_matter = AgentFrontMatter::default();
    let mut list_key = "";
    for raw in &lines[1..end] {
        let line = raw.trim_end_matches([' ', '\t']);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !list_key.is_empty() && trimmed.starts_with('-') {
            let value = clean_yaml(&trimmed[1..]);
            if list_key == "tools" {
                front_matter.tools.push(value);
            }
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            list_key = "";
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        list_key = "";
        match key.as_str() {
            "name" => front_matter.name = clean_yaml(value),
            "description" => front_matter.description = clean_yaml(value),
            "tools" => {
                if value.is_empty() {
                    list_key = "tools";
                    continue;
                }
                front_matter.tools.extend(parse_yaml_list(value));
            }
            "model" => front_matter.model = clean_yaml(value),
            "max_steps" => {
                if let Ok(steps) = clean_yaml(value).parse::<usize>() {
                    front_matter.max_steps = steps;
                }
            }
            "permission" => front_matter.permission = clean_yaml(value),
            _ => {}
        }
    }

    (front_matter, lines[end + 1..].join("\n"))
}

fn parse_yaml_list(value: &str) -> Vec<String> {
    let mut value = value.trim();
    if value.starts_with('[') && value.ends_with(']') {
        value = value[1..value.len() - 1].trim();
    }
    if value.is_empty() {
        return Vec::new();
    }
    value
        .split(',')
        .map(clean_yaml)
        .filter(|item| !item.is_empty())
        .collect()
}

fn clean_yaml(value: &str) -> String {
    let value = value.trim();
    let chars: Vec<char> = value.chars().collect();
    let cleaned: String = if chars.len() >= 2 {
        match (chars[0], chars[chars.len() - 1]) {
            ('"', '"') => {
                let inner: String = chars[1..chars.len() - 1].iter().collect();
                inner.replace("\\\"", "\"").replace("\\\\", "\\")
            }
            ('\'', '\'') => {
                let inner: String = chars[1..chars.len() - 1].iter().collect();
                inner.replace("''", "'")
            }
            _ => value.to_string(),
        }
    } else {
        value.to_string()
    };
    cleaned.trim().to_string()
}

fn first_paragraph(body: &str) -> String {
    for paragraph in body.trim().split("\n\n") {
        let paragraph = paragraph.trim();
        if paragraph.is_empty() {
            continue;
        }
        let line = paragraph.split('\n').next().unwrap_or("").trim();
        let mut chars: Vec<char> = line.chars().collect();
        if chars.len() > 160 {
            chars.truncate(160);
            let mut out: String = chars.into_iter().collect();
            out.push('…');
            return out.trim().to_string();
        }
        return line.to_string();
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_front_matter_and_body() {
        let content = "---\nname: docs\ndescription: \"Write docs\"\ntools: [read, grep]\nmodel: deepseek-flash\nmax_steps: 7\npermission: plan\n---\nYou are the docs agent.\n";
        let (front_matter, body) = parse_agent_front_matter(content);
        assert_eq!(front_matter.name, "docs");
        assert_eq!(front_matter.description, "Write docs");
        assert_eq!(front_matter.tools, vec!["read", "grep"]);
        assert_eq!(front_matter.model, "deepseek-flash");
        assert_eq!(front_matter.max_steps, 7);
        assert_eq!(front_matter.permission, "plan");
        assert_eq!(body, "You are the docs agent.\n");
    }

    #[test]
    fn parses_block_tool_lists_and_comments() {
        let content = "---\n# comment\nname: audit\ntools:\n  - read\n  - 'grep'\n---\nbody\n";
        let (front_matter, body) = parse_agent_front_matter(content);
        assert_eq!(front_matter.tools, vec!["read", "grep"]);
        assert_eq!(body, "body\n");
    }

    #[test]
    fn ignores_unterminated_front_matter() {
        let content = "---\nname: docs\n";
        let (front_matter, body) = parse_agent_front_matter(content);
        assert!(front_matter.name.is_empty());
        assert_eq!(body, content);
    }

    #[test]
    fn strips_bom_and_crlf() {
        let content = "\u{feff}---\r\nname: docs\r\n---\r\nhi\r\n";
        let (front_matter, body) = parse_agent_front_matter(content);
        assert_eq!(front_matter.name, "docs");
        assert_eq!(body, "hi\n");
    }

    #[test]
    fn clean_yaml_unquotes_values() {
        assert_eq!(clean_yaml("\"a \\\"b\\\"\""), "a \"b\"");
        assert_eq!(clean_yaml("'it''s'"), "it's");
        assert_eq!(clean_yaml("plain"), "plain");
        assert_eq!(clean_yaml("\""), "\"");
    }

    #[test]
    fn first_paragraph_takes_first_line() {
        assert_eq!(
            first_paragraph("\n\nAudit the code.\nMore.\n\nSecond."),
            "Audit the code."
        );
        assert_eq!(first_paragraph(""), "");
        let long = "x".repeat(200);
        let got = first_paragraph(&long);
        assert_eq!(got.chars().count(), 161);
        assert!(got.ends_with('…'));
    }

    #[test]
    fn mutating_tool_detection() {
        assert!(has_mutating_tools(&["read".into(), "write".into()]));
        assert!(!has_mutating_tools(&["read".into(), "grep".into()]));
    }
}
