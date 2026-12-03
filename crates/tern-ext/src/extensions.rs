//! Plugins and legacy extensions.
//!
//! A plugin (formerly extension) is a directory containing a `plugin.toml`
//! manifest plus optional scripts and assets. This module discovers, validates,
//! installs and removes them, and exposes the tools, hooks and MCP servers they
//! contribute.
//!
//! Discovery order (later sources win on manifest-name collisions):
//! `~/.config/tern/extensions`, `<work>/.tern/extensions`,
//! `~/.config/tern/plugins`, `<work>/.tern/plugins`. Project-local sources are
//! executable code; callers must only pass a trusted workspace as `work_dir`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use crate::hooks::{HookConfig, HookError};
use crate::mcp::{McpError, ServerConfig};
use crate::process;

/// Preferred manifest filename inside a plugin directory.
pub const PLUGIN_MANIFEST_FILE: &str = "plugin.toml";
/// Legacy manifest filename, read when `plugin.toml` is absent.
pub const EXTENSION_MANIFEST_FILE: &str = "extension.toml";
/// Fallback manifest filename.
pub const ALT_MANIFEST_FILE: &str = "manifest.toml";
/// Directory (below a config/work directory) holding installed plugins.
pub const PLUGINS_DIR_NAME: &str = "plugins";
/// Project-relative plugins directory.
pub const PROJECT_PLUGINS_DIR: &str = ".tern/plugins";
/// Legacy directory holding installed extensions.
pub const EXTENSIONS_DIR_NAME: &str = "extensions";
/// Project-relative legacy extensions directory.
pub const PROJECT_EXTENSIONS_DIR: &str = ".tern/extensions";
/// Prefix namespacing tools contributed by extensions.
pub const EXTENSION_TOOL_PREFIX: &str = "ext_";
/// Default timeout for extension tools.
pub const DEFAULT_EXTENSION_TOOL_TIMEOUT: Duration = Duration::from_secs(30);
/// JSON schema used when a tool omits `parameters`.
pub const DEFAULT_TOOL_PARAMETERS: &str =
    r#"{"type":"object","properties":{},"additionalProperties":false}"#;
/// Source marker for globally installed extensions.
pub const EXTENSION_SOURCE_GLOBAL: &str = "global";
/// Source marker for project-local extensions.
pub const EXTENSION_SOURCE_PROJECT: &str = "project";

const COMMANDS_DIR: &str = "commands";
const SKILLS_DIR: &str = "skills";
const AGENTS_DIR: &str = "agents";
const CLONE_TIMEOUT: Duration = Duration::from_secs(120);

/// Where an extension was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionSource {
    /// Installed in the global config directory.
    Global,
    /// Found in the project tree.
    Project,
}

impl ExtensionSource {
    /// Source name as used in configurations and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => EXTENSION_SOURCE_GLOBAL,
            Self::Project => EXTENSION_SOURCE_PROJECT,
        }
    }
}

impl std::fmt::Display for ExtensionSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Errors returned by plugin/extension management.
#[derive(Debug, Error)]
pub enum ExtensionError {
    /// The directory has no recognized manifest.
    #[error("ext: extension manifest not found in {0}")]
    ManifestNotFound(String),
    /// A manifest could not be parsed.
    #[error("ext: parse {path}: {source}")]
    ManifestParse {
        /// Manifest path.
        path: String,
        /// TOML parse error.
        #[source]
        source: toml::de::Error,
    },
    /// A name is empty or escapes its parent directory.
    #[error("ext: invalid extension name {0:?}")]
    InvalidName(String),
    /// Any other extension failure.
    #[error("ext: {0}")]
    Message(String),
    /// Underlying I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Hook configuration error.
    #[error(transparent)]
    Hook(#[from] HookError),
    /// MCP configuration error.
    #[error(transparent)]
    Mcp(#[from] McpError),
}

impl ExtensionError {
    fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}

/// One tool contributed by an extension manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtensionToolConfig {
    /// Tool name; exposed as `ext_<extension>_<name>`.
    pub name: String,
    /// Tool description.
    pub description: String,
    /// Executable to run.
    pub command: String,
    /// Arguments appended to `command`.
    pub args: Vec<String>,
    /// JSON schema for the tool arguments.
    pub parameters: String,
    /// Whether the tool has no side effects.
    pub read_only: bool,
    /// Timeout in seconds; `0` selects the default.
    pub timeout_seconds: i64,
}

/// The parsed `plugin.toml` / `extension.toml` / `manifest.toml` file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtensionManifest {
    /// Unique manifest name.
    pub name: String,
    /// Manifest version.
    pub version: String,
    /// Human-readable description.
    pub description: String,
    /// Author.
    pub author: String,
    /// Explicit enable flag; extensions are enabled unless set to `false`.
    pub enabled: Option<bool>,
    /// Tools contributed by the extension.
    pub tools: Vec<ExtensionToolConfig>,
    /// Hooks contributed by the extension.
    pub hooks: Vec<HookConfig>,
    /// MCP servers contributed by the extension.
    pub mcp: Vec<ServerConfig>,
}

impl ExtensionManifest {
    /// Reports whether the extension should be loaded.
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Validates the manifest and applies path/default normalization.
    pub fn normalize(&mut self, dir: &Path) -> Result<(), ExtensionError> {
        self.name = self.name.trim().to_string();
        validate_extension_name(&self.name)?;
        for tool in &mut self.tools {
            tool.name = tool.name.trim().to_string();
            if tool.name.is_empty() {
                return Err(ExtensionError::message(format!(
                    "extension {:?} has a tool without a name",
                    self.name
                )));
            }
            if tool.command.trim().is_empty() {
                return Err(ExtensionError::message(format!(
                    "tool {:?} of extension {:?} has no command",
                    tool.name, self.name
                )));
            }
            if tool.timeout_seconds < 0 {
                return Err(ExtensionError::message(format!(
                    "tool {:?} of extension {:?} has a negative timeout",
                    tool.name, self.name
                )));
            }
            if tool.timeout_seconds == 0 {
                tool.timeout_seconds = DEFAULT_EXTENSION_TOOL_TIMEOUT.as_secs() as i64;
            }
            tool.parameters = tool.parameters.trim().to_string();
            if tool.parameters.is_empty() {
                tool.parameters = DEFAULT_TOOL_PARAMETERS.to_string();
            } else if serde_json::from_str::<Value>(&tool.parameters).is_err() {
                return Err(ExtensionError::message(format!(
                    "tool {:?} of extension {:?} has invalid parameters JSON",
                    tool.name, self.name
                )));
            }
        }
        for hook in &mut self.hooks {
            hook.command = resolve_extension_path(dir, &hook.command);
            hook.validate().map_err(|error| {
                ExtensionError::message(format!("extension {:?}: {error}", self.name))
            })?;
            hook.timeout = Some(hook.timeout());
        }
        for server in &mut self.mcp {
            let mut normalized = server.clone().normalized();
            if normalized.resolved_transport() == crate::mcp::Transport::Stdio {
                normalized.command = resolve_extension_path(dir, &normalized.command);
            }
            normalized.validate().map_err(|error| {
                ExtensionError::message(format!("extension {:?}: {error}", self.name))
            })?;
            *server = normalized;
        }
        Ok(())
    }
}

/// A discovered or installed extension.
#[derive(Debug, Clone)]
pub struct Extension {
    /// Parsed and normalized manifest.
    pub manifest: ExtensionManifest,
    /// Extension directory.
    pub dir: PathBuf,
    /// Where the extension was discovered.
    pub source: ExtensionSource,
    /// Conventional `commands/` directory, when present.
    pub commands_dir: Option<PathBuf>,
    /// Conventional `skills/` directory, when present.
    pub skills_dir: Option<PathBuf>,
    /// Conventional `agents/` directory, when present.
    pub agents_dir: Option<PathBuf>,
}

/// An executable tool contributed by an extension.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionTool {
    /// Namespaced tool name.
    pub name: String,
    /// Tool description.
    pub description: String,
    /// JSON schema for the tool arguments.
    pub parameters: Value,
    /// Whether the tool has no side effects.
    pub read_only: bool,
    /// Effective timeout.
    pub timeout: Duration,
    /// Resolved executable.
    pub command: String,
    /// Arguments appended to the executable.
    pub args: Vec<String>,
    /// Extension directory passed as `TERN_EXT_DIR`.
    pub ext_dir: PathBuf,
}

impl ExtensionTool {
    /// Runs the tool with `args` encoded as JSON on stdin.
    ///
    /// The process runs in `work_dir`, receives `TERN_EXT_DIR` and
    /// `TERN_WORK_DIR`, and is bounded by the tool timeout. stdout is returned
    /// trimmed; a non-zero exit or timeout produces a descriptive error that
    /// includes the captured stderr.
    pub async fn execute(
        &self,
        work_dir: &Path,
        args: Option<Value>,
    ) -> Result<String, ExtensionError> {
        if self.command.trim().is_empty() {
            return Err(ExtensionError::message(format!(
                "tool {:?} has no command",
                self.name
            )));
        }
        let payload = args.unwrap_or_else(|| json!({}));
        let payload = serde_json::to_vec(&payload)
            .map_err(|error| ExtensionError::message(format!("encode tool arguments: {error}")))?;
        let timeout = if self.timeout.is_zero() {
            DEFAULT_EXTENSION_TOOL_TIMEOUT
        } else {
            self.timeout
        };

        let mut command = tokio::process::Command::new(&self.command);
        command
            .args(&self.args)
            .current_dir(work_dir)
            .env("TERN_EXT_DIR", &self.ext_dir)
            .env("TERN_WORK_DIR", work_dir);

        let captured = process::run_captured(command, &payload, timeout)
            .await
            .map_err(|source| {
                ExtensionError::message(format!("run tool {:?}: {source}", self.name))
            })?;

        let stdout = captured.stdout.trim().to_string();
        let stderr = captured.stderr.trim().to_string();
        if captured.timed_out {
            let detail = if stderr.is_empty() {
                String::new()
            } else {
                format!(": {stderr}")
            };
            return Err(ExtensionError::message(format!(
                "tool {:?} timed out after {}{detail}",
                self.name,
                crate::duration::format_duration(timeout)
            )));
        }
        match captured.status {
            Some(status) if status.success() => Ok(stdout),
            Some(status) => {
                let mut code = status.code().unwrap_or(-1);
                if code == 0 {
                    code = -1;
                }
                let detail = if !stderr.is_empty() {
                    format!(": {stderr}")
                } else if !stdout.is_empty() {
                    format!(": {stdout}")
                } else {
                    String::new()
                };
                Err(ExtensionError::message(format!(
                    "tool {:?} exited with code {code}{detail}",
                    self.name
                )))
            }
            None => Err(ExtensionError::message(format!(
                "tool {:?} did not exit cleanly",
                self.name
            ))),
        }
    }
}

/// A collection of extensions with aggregate accessors.
#[derive(Debug, Clone, Default)]
pub struct ExtensionSet {
    extensions: Vec<Extension>,
}

impl ExtensionSet {
    /// Builds a set from discovered extensions.
    pub fn new(extensions: Vec<Extension>) -> Self {
        Self { extensions }
    }

    /// Returns the underlying extensions.
    pub fn extensions(&self) -> &[Extension] {
        &self.extensions
    }

    /// Returns every enabled extension tool in deterministic extension order.
    pub fn tools(&self) -> Vec<ExtensionTool> {
        let mut tools = Vec::new();
        for extension in &self.extensions {
            if !extension.manifest.is_enabled() {
                continue;
            }
            for config in &extension.manifest.tools {
                let parameters =
                    serde_json::from_str(&config.parameters).unwrap_or_else(|_| json!({}));
                let timeout = if config.timeout_seconds > 0 {
                    Duration::from_secs(config.timeout_seconds as u64)
                } else {
                    DEFAULT_EXTENSION_TOOL_TIMEOUT
                };
                tools.push(ExtensionTool {
                    name: extension_tool_name(&extension.manifest.name, &config.name),
                    description: config.description.clone(),
                    parameters,
                    read_only: config.read_only,
                    timeout,
                    command: resolve_extension_path(&extension.dir, &config.command),
                    args: config.args.clone(),
                    ext_dir: extension.dir.clone(),
                });
            }
        }
        tools
    }

    /// Returns every enabled extension hook in deterministic extension order.
    pub fn hooks(&self) -> Vec<HookConfig> {
        let mut hooks = Vec::new();
        for extension in &self.extensions {
            if !extension.manifest.is_enabled() {
                continue;
            }
            for config in &extension.manifest.hooks {
                let mut config = config.clone().with_defaults();
                config.command = resolve_extension_path(&extension.dir, &config.command);
                hooks.push(config);
            }
        }
        hooks
    }

    /// Returns every enabled extension MCP server in deterministic order.
    pub fn mcp_servers(&self) -> Vec<ServerConfig> {
        let mut servers = Vec::new();
        for extension in &self.extensions {
            if !extension.manifest.is_enabled() {
                continue;
            }
            for config in &extension.manifest.mcp {
                let mut config = config.clone().normalized();
                if config.resolved_transport() == crate::mcp::Transport::Stdio {
                    config.command = resolve_extension_path(&extension.dir, &config.command);
                }
                servers.push(config);
            }
        }
        servers
    }

    /// Returns existing conventional `commands/` directories.
    pub fn command_dirs(&self) -> Vec<PathBuf> {
        self.conventional_dirs(|extension| extension.commands_dir.as_ref())
    }

    /// Returns existing conventional `skills/` directories.
    pub fn skill_dirs(&self) -> Vec<PathBuf> {
        self.conventional_dirs(|extension| extension.skills_dir.as_ref())
    }

    /// Returns existing conventional `agents/` directories.
    pub fn agent_dirs(&self) -> Vec<PathBuf> {
        self.conventional_dirs(|extension| extension.agents_dir.as_ref())
    }

    fn conventional_dirs<'a>(
        &'a self,
        get: impl Fn(&'a Extension) -> Option<&'a PathBuf>,
    ) -> Vec<PathBuf> {
        self.extensions
            .iter()
            .filter(|extension| extension.manifest.is_enabled())
            .filter_map(get)
            .cloned()
            .collect()
    }
}

/// Scans global and project plugin directories (plus legacy `extensions/`
/// directories) and returns enabled plugins sorted by name, plus non-fatal
/// warnings for broken manifests.
pub fn discover_extensions(
    work_dir: Option<&Path>,
    global_config_dir: Option<&Path>,
) -> (Vec<Extension>, Vec<String>) {
    list_extensions(work_dir, global_config_dir, false)
}

/// Like [`discover_extensions`] but also returns disabled extensions.
pub fn list_all_extensions(
    work_dir: Option<&Path>,
    global_config_dir: Option<&Path>,
) -> (Vec<Extension>, Vec<String>) {
    list_extensions(work_dir, global_config_dir, true)
}

fn list_extensions(
    work_dir: Option<&Path>,
    global_config_dir: Option<&Path>,
    include_disabled: bool,
) -> (Vec<Extension>, Vec<String>) {
    let mut by_name: std::collections::BTreeMap<String, Extension> =
        std::collections::BTreeMap::new();
    let mut warnings = Vec::new();

    let mut add_source = |root: PathBuf, source: ExtensionSource| {
        let (extensions, warns) = scan_extension_dir(&root, source);
        warnings.extend(warns);
        for extension in extensions {
            if !include_disabled && !extension.manifest.is_enabled() {
                continue;
            }
            by_name.insert(extension.manifest.name.clone(), extension);
        }
    };

    // Legacy extensions/ directories are scanned first so plugins/ win the
    // name deduplication; within each kind, project overrides global.
    if let Some(config_dir) = global_config_dir {
        add_source(
            config_dir.join(EXTENSIONS_DIR_NAME),
            ExtensionSource::Global,
        );
    }
    if let Some(work_dir) = work_dir {
        add_source(
            work_dir.join(PROJECT_EXTENSIONS_DIR),
            ExtensionSource::Project,
        );
    }
    if let Some(config_dir) = global_config_dir {
        add_source(config_dir.join(PLUGINS_DIR_NAME), ExtensionSource::Global);
    }
    if let Some(work_dir) = work_dir {
        add_source(work_dir.join(PROJECT_PLUGINS_DIR), ExtensionSource::Project);
    }
    drop(add_source);

    let extensions = by_name.into_values().collect();
    (extensions, warnings)
}

fn scan_extension_dir(root: &Path, source: ExtensionSource) -> (Vec<Extension>, Vec<String>) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (Vec::new(), Vec::new());
        }
        Err(error) => {
            return (
                Vec::new(),
                vec![format!(
                    "ext: read extensions directory {}: {error}",
                    root.display()
                )],
            );
        }
    };

    let mut entries = entries.filter_map(|entry| entry.ok()).collect::<Vec<_>>();
    // `read_dir` has no defined order; sort for deterministic warnings.
    entries.sort_by_key(|entry| entry.file_name());

    let mut extensions = Vec::new();
    let mut warnings = Vec::new();
    for entry in entries {
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        if !is_dir {
            continue;
        }
        let dir = entry.path();
        match load_extension(&dir, source) {
            Ok(extension) => extensions.push(extension),
            Err(ExtensionError::ManifestNotFound(_)) => {}
            Err(error) => warnings.push(format!("ext: skip extension {}: {error}", dir.display())),
        }
    }
    (extensions, warnings)
}

/// Loads one extension directory, validating and normalizing its manifest.
pub fn load_extension(dir: &Path, source: ExtensionSource) -> Result<Extension, ExtensionError> {
    let mut manifest = read_extension_manifest(dir)?;
    manifest.normalize(dir)?;
    let mut extension = Extension {
        manifest,
        dir: dir.to_path_buf(),
        source,
        commands_dir: None,
        skills_dir: None,
        agents_dir: None,
    };
    for (name, slot) in [
        (COMMANDS_DIR, &mut extension.commands_dir),
        (SKILLS_DIR, &mut extension.skills_dir),
        (AGENTS_DIR, &mut extension.agents_dir),
    ] {
        let candidate = dir.join(name);
        if candidate.is_dir() {
            *slot = Some(candidate);
        }
    }
    Ok(extension)
}

/// Loads `plugin.toml` (or the legacy `extension.toml` / `manifest.toml`) from
/// `dir`.
pub fn read_extension_manifest(dir: &Path) -> Result<ExtensionManifest, ExtensionError> {
    let mut path = None;
    for name in [
        PLUGIN_MANIFEST_FILE,
        EXTENSION_MANIFEST_FILE,
        ALT_MANIFEST_FILE,
    ] {
        let candidate = dir.join(name);
        if let Ok(metadata) = fs::metadata(&candidate)
            && !metadata.is_dir()
        {
            path = Some(candidate);
            break;
        }
    }
    let Some(path) = path else {
        return Err(ExtensionError::ManifestNotFound(dir.display().to_string()));
    };
    let data = fs::read_to_string(&path)
        .map_err(|error| ExtensionError::message(format!("read {}: {error}", path.display())))?;
    toml::from_str(&data).map_err(|source| ExtensionError::ManifestParse {
        path: path.display().to_string(),
        source,
    })
}

/// Returns the public tool name for `tool_name` contributed by `extension`.
pub fn extension_tool_name(extension: &str, tool_name: &str) -> String {
    let mut name = sanitize_tool_identifier(tool_name.trim());
    let extension = sanitize_tool_identifier(extension.trim());
    if name.is_empty() {
        name = "tool".to_string();
    }
    if name.starts_with(EXTENSION_TOOL_PREFIX) {
        return name;
    }
    if extension.is_empty() {
        format!("{EXTENSION_TOOL_PREFIX}{name}")
    } else {
        format!("{EXTENSION_TOOL_PREFIX}{extension}_{name}")
    }
}

/// Replaces characters that are not valid in a namespaced tool name.
pub fn sanitize_tool_identifier(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

/// Resolves relative command paths (`./hook.sh`, `bin/server`, and existing
/// plain filenames) against `dir`. Bare command names that are not present in
/// the extension directory are left for `PATH` lookup.
pub fn resolve_extension_path(dir: &Path, command: &str) -> String {
    let command = command.trim();
    if command.is_empty() || Path::new(command).is_absolute() || dir.as_os_str().is_empty() {
        return command.to_string();
    }
    let looks_relative =
        command.starts_with('.') || command.contains('/') || command.contains('\\');
    if !looks_relative && !dir.join(command).exists() {
        return command.to_string();
    }
    clean_join(dir, command).to_string_lossy().into_owned()
}

/// Joins `command` onto `dir` and lexically removes `.`/`..` components, like
/// Go's `filepath.Join`.
fn clean_join(dir: &Path, command: &str) -> PathBuf {
    use std::path::Component;

    let joined = dir.join(command);
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Validates an extension/plugin name: a single directory name without path
/// separators.
pub fn validate_extension_name(name: &str) -> Result<(), ExtensionError> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(ExtensionError::InvalidName(name.to_string()));
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err(ExtensionError::InvalidName(name.to_string()));
    }
    if Path::new(name).file_name().and_then(|part| part.to_str()) != Some(name) {
        return Err(ExtensionError::InvalidName(name.to_string()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Installation
// ---------------------------------------------------------------------------

/// Installs a plugin from a local directory or git URL into
/// `<global_config_dir>/plugins/<name>/`.
///
/// A best-effort legacy symlink at `<global_config_dir>/extensions/<name>` is
/// created so tooling that still scans `extensions/` keeps working. The
/// `plugins/` location always takes precedence during discovery.
pub async fn install_extension(
    global_config_dir: &Path,
    source: &str,
) -> Result<Extension, ExtensionError> {
    if global_config_dir.as_os_str().is_empty() {
        return Err(ExtensionError::message(
            "global config directory is required",
        ));
    }
    let source = source.trim();
    if source.is_empty() {
        return Err(ExtensionError::message("extension source is required"));
    }

    let mut cleanup: Option<PathBuf> = None;
    let source_dir = match fs::metadata(source) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(ExtensionError::message(format!(
                    "extension source {source:?} is not a directory"
                )));
            }
            PathBuf::from(source)
        }
        Err(_) if is_git_source(source) => {
            let temp = unique_temp_dir("tern-extension-")?;
            let repo = temp.join("repo");
            if let Err(error) = clone_extension_source(source, &repo).await {
                let _ = fs::remove_dir_all(&temp);
                return Err(error);
            }
            cleanup = Some(temp);
            repo
        }
        Err(_) => {
            return Err(ExtensionError::message(format!(
                "extension source {source:?} is not a directory or git URL"
            )));
        }
    };

    let result = install_from_dir(global_config_dir, &source_dir);
    if let Some(temp) = cleanup {
        let _ = fs::remove_dir_all(temp);
    }
    result
}

fn install_from_dir(global_config_dir: &Path, source: &Path) -> Result<Extension, ExtensionError> {
    let mut manifest = read_extension_manifest(source)?;
    manifest.normalize(source)?;

    let dest = global_config_dir
        .join(PLUGINS_DIR_NAME)
        .join(&manifest.name);
    let legacy = global_config_dir
        .join(EXTENSIONS_DIR_NAME)
        .join(&manifest.name);
    for existing in [&dest, &legacy] {
        if existing.exists() {
            return Err(ExtensionError::message(format!(
                "plugin {:?} is already installed at {}",
                manifest.name,
                existing.display()
            )));
        }
    }

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Err(error) = copy_extension_tree(source, &dest) {
        let _ = fs::remove_dir_all(&dest);
        return Err(ExtensionError::message(format!(
            "install plugin {:?}: {error}",
            manifest.name
        )));
    }

    // Best-effort legacy compatibility shim. Failure here is not fatal: the
    // plugin is installed and discoverable from plugins/.
    let legacy_dir = match link_legacy_extension(&dest, &legacy) {
        Ok(()) => legacy,
        Err(_) => dest,
    };
    load_extension(&legacy_dir, ExtensionSource::Global)
}

fn link_legacy_extension(dest: &Path, legacy: &Path) -> Result<(), ExtensionError> {
    if let Some(parent) = legacy.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        if std::os::unix::fs::symlink(dest, legacy).is_ok() {
            return Ok(());
        }
    }
    copy_extension_tree(dest, legacy)
}

/// Removes `<global_config_dir>/plugins/<name>/` and, when present, the legacy
/// `<global_config_dir>/extensions/<name>/` install.
pub fn remove_extension(global_config_dir: &Path, name: &str) -> Result<(), ExtensionError> {
    if global_config_dir.as_os_str().is_empty() {
        return Err(ExtensionError::message(
            "global config directory is required",
        ));
    }
    let name = name.trim();
    validate_extension_name(name)?;
    let candidates = [
        global_config_dir.join(PLUGINS_DIR_NAME).join(name),
        global_config_dir.join(EXTENSIONS_DIR_NAME).join(name),
    ];
    let mut removed = false;
    for dir in candidates {
        let metadata = match fs::symlink_metadata(&dir) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(ExtensionError::message(format!(
                    "stat plugin {name:?}: {error}"
                )));
            }
        };
        let result = if metadata.file_type().is_symlink() || !metadata.is_dir() {
            // A legacy install shim may be a symlink rather than a directory.
            fs::remove_file(&dir)
        } else {
            fs::remove_dir_all(&dir)
        };
        if let Err(error) = result {
            return Err(ExtensionError::message(format!(
                "remove plugin {name:?}: {error}"
            )));
        }
        removed = true;
    }
    if !removed {
        return Err(ExtensionError::message(format!(
            "plugin {name:?} is not installed"
        )));
    }
    Ok(())
}

/// Reports whether `source` looks like a git URL rather than a local path.
pub fn is_git_source(source: &str) -> bool {
    let lower = source.to_ascii_lowercase();
    lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("ssh://")
        || lower.starts_with("git://")
        || lower.starts_with("git@")
        || lower.ends_with(".git")
}

/// Clones `source` into `dest` with a bounded timeout.
///
/// Sources starting with `-` are rejected so they can never be interpreted as
/// `git clone` options (option injection).
pub async fn clone_extension_source(source: &str, dest: &Path) -> Result<(), ExtensionError> {
    let source = source.trim();
    if source.is_empty() {
        return Err(ExtensionError::message("git clone source is required"));
    }
    if source.starts_with('-') {
        return Err(ExtensionError::message(format!(
            "refusing git clone source starting with '-': {source:?}"
        )));
    }
    // `--` terminates options so the source can never be parsed as a flag.
    let mut command = tokio::process::Command::new("git");
    command
        .arg("clone")
        .arg("--depth")
        .arg("1")
        .arg("--")
        .arg(source)
        .arg(dest);
    let captured = process::run_captured(command, b"", CLONE_TIMEOUT)
        .await
        .map_err(|error| ExtensionError::message(format!("git clone {source}: {error}")))?;
    if captured.timed_out {
        return Err(ExtensionError::message(format!(
            "git clone {source} timed out"
        )));
    }
    if !captured.success() {
        let detail = first_detail(&captured.stderr, &captured.stdout);
        return Err(ExtensionError::message(match detail {
            Some(detail) => format!("git clone {source}: {detail}"),
            None => format!(
                "git clone {source}: exited with code {}",
                captured.exit_code()
            ),
        }));
    }
    Ok(())
}

/// Copies a directory tree into `dst`, refusing symlinks and skipping `.git`.
pub fn copy_extension_tree(src: &Path, dst: &Path) -> Result<(), ExtensionError> {
    fs::create_dir_all(dst)?;
    copy_tree_recursive(src, dst, src)
}

fn copy_tree_recursive(root: &Path, dst: &Path, current: &Path) -> Result<(), ExtensionError> {
    let mut entries = fs::read_dir(current)?
        .filter_map(|entry| entry.ok())
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .map_err(|_| ExtensionError::message("path escaped the source tree"))?;
        let metadata = fs::symlink_metadata(&path)?;
        // Refuse symlinks entirely: a cloned repository must not be able to
        // smuggle links (e.g. to ~/.ssh or /etc) into the config directory.
        if metadata.file_type().is_symlink() {
            return Err(ExtensionError::message(format!(
                "refusing to copy symlink {:?} into extension directory",
                relative.display().to_string()
            )));
        }
        if metadata.is_dir() {
            // Never copy VCS metadata into the installed extension.
            if entry.file_name() == ".git" {
                continue;
            }
            let target = dst.join(relative);
            if !target.starts_with(dst) {
                return Err(ExtensionError::message(format!(
                    "refusing to copy outside destination: {}",
                    relative.display()
                )));
            }
            fs::create_dir_all(&target)?;
            copy_tree_recursive(root, dst, &path)?;
        } else if metadata.is_file() {
            let target = dst.join(relative);
            if !target.starts_with(dst) {
                return Err(ExtensionError::message(format!(
                    "refusing to copy outside destination: {}",
                    relative.display()
                )));
            }
            fs::copy(&path, &target)?;
            fs::set_permissions(&target, metadata.permissions())?;
        }
        // Sockets, devices, and other non-regular files are skipped.
    }
    Ok(())
}

fn first_detail(stderr: &str, stdout: &str) -> Option<String> {
    for value in [stderr, stdout] {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn unique_temp_dir(prefix: &str) -> Result<PathBuf, ExtensionError> {
    let base = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let pid = std::process::id();
    for attempt in 0..1_000 {
        let candidate = base.join(format!("{prefix}{pid}-{nanos}-{attempt}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(ExtensionError::message(
        "could not create a temporary directory",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{write_file, write_script};

    fn names(extensions: &[Extension]) -> Vec<&str> {
        extensions
            .iter()
            .map(|extension| extension.manifest.name.as_str())
            .collect()
    }

    fn write_manifest(dir: &Path, name: &str, contents: &str) {
        write_file(dir, name, contents);
    }

    #[test]
    fn discovery_sorts_and_applies_precedence() {
        let global = tempfile::tempdir().expect("global");
        let work = tempfile::tempdir().expect("work");
        let global = global.path();
        let work = work.path();

        write_manifest(
            &global.join("extensions/alpha"),
            "extension.toml",
            "name = \"alpha\"\ndescription = \"global alpha\"\n[[tools]]\nname = \"run\"\ncommand = \"echo\"\n",
        );
        write_manifest(
            &global.join("extensions/zeta"),
            "manifest.toml",
            "name = \"zeta\"\n",
        );
        write_manifest(
            &global.join("extensions/disabled"),
            "extension.toml",
            "name = \"disabled\"\nenabled = false\n",
        );
        // A directory without a manifest is ignored rather than reported.
        fs::create_dir_all(global.join("extensions/not-an-extension")).expect("mkdir");

        // Project alpha overrides global alpha by manifest name.
        write_manifest(
            &work.join(".tern/extensions/project-alpha"),
            "extension.toml",
            "name = \"alpha\"\ndescription = \"project alpha\"\n[[tools]]\nname = \"project_tool\"\ncommand = \"echo\"\n",
        );
        write_manifest(
            &work.join(".tern/extensions/beta"),
            "extension.toml",
            "name = \"beta\"\n",
        );

        let (extensions, warnings) = discover_extensions(Some(work), Some(global));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(names(&extensions), ["alpha", "beta", "zeta"]);
        assert_eq!(extensions[0].source, ExtensionSource::Project);
        assert_eq!(extensions[0].manifest.description, "project alpha");
        assert_eq!(
            extensions[0].dir,
            work.join(".tern/extensions/project-alpha")
        );
        assert_eq!(extensions[2].source, ExtensionSource::Global);

        for _ in 0..3 {
            let (again, warnings) = discover_extensions(Some(work), Some(global));
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(names(&again), ["alpha", "beta", "zeta"]);
        }

        let (all, warnings) = list_all_extensions(Some(work), Some(global));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(names(&all), ["alpha", "beta", "disabled", "zeta"]);
        let disabled = all
            .iter()
            .find(|extension| extension.manifest.name == "disabled")
            .expect("disabled extension");
        assert!(!disabled.manifest.is_enabled());

        let set = ExtensionSet::new(extensions);
        let tools = set.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "ext_alpha_project_tool");
        assert_eq!(
            tools[0].parameters,
            json!({"type":"object","properties":{},"additionalProperties":false})
        );
        assert_eq!(tools[0].timeout, DEFAULT_EXTENSION_TOOL_TIMEOUT);
        assert!(!tools[0].read_only);
    }

    #[test]
    fn tool_namespacing_and_conventional_dirs() {
        let global = tempfile::tempdir().expect("global");
        let extension_dir = global.path().join("extensions/demo");
        write_file(
            &extension_dir,
            "extension.toml",
            "name = \"demo\"\n[[tools]]\nname = \"search\"\ncommand = \"true\"\nread_only = true\ntimeout_seconds = 2\n[[tools]]\nname = \"ext_custom\"\ncommand = \"true\"\n",
        );
        for sub in ["commands", "skills", "agents"] {
            fs::create_dir_all(extension_dir.join(sub)).expect("mkdir");
        }

        let (extensions, warnings) = discover_extensions(None, Some(global.path()));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(extensions.len(), 1);
        let extension = &extensions[0];
        assert_eq!(extension.commands_dir, Some(extension_dir.join("commands")));
        assert_eq!(extension.skills_dir, Some(extension_dir.join("skills")));
        assert_eq!(extension.agents_dir, Some(extension_dir.join("agents")));

        let set = ExtensionSet::new(extensions);
        let tools = set.tools();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "ext_demo_search");
        assert!(tools[0].read_only);
        assert_eq!(tools[0].timeout, Duration::from_secs(2));
        assert_eq!(tools[1].name, "ext_custom");
        assert_eq!(set.command_dirs(), vec![extension_dir.join("commands")]);
        assert_eq!(set.skill_dirs(), vec![extension_dir.join("skills")]);
        assert_eq!(set.agent_dirs(), vec![extension_dir.join("agents")]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn executes_tool_with_env_and_stdin() {
        let dir = tempfile::tempdir().expect("dir");
        let ext_dir = tempfile::tempdir().expect("ext");
        let work_dir = tempfile::tempdir().expect("work");
        let script = write_script(
            dir.path(),
            "tool.sh",
            "#!/bin/sh\ninput=$(cat)\nprintf 'stdin=%s\\next_dir=%s\\nwork_dir=%s\\ncwd=%s\\n' \"$input\" \"$TERN_EXT_DIR\" \"$TERN_WORK_DIR\" \"$(pwd)\"\n",
        );
        let tool = ExtensionTool {
            name: "ext_demo_echo".to_string(),
            description: String::new(),
            parameters: json!({}),
            read_only: false,
            timeout: Duration::from_secs(5),
            command: script.to_string_lossy().into_owned(),
            args: Vec::new(),
            ext_dir: ext_dir.path().to_path_buf(),
        };

        let output = tool
            .execute(work_dir.path(), Some(json!({"path": "."})))
            .await
            .expect("execute");
        let fields: std::collections::HashMap<&str, &str> = output
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        assert_eq!(fields["stdin"], r#"{"path":"."}"#);
        assert_eq!(fields["ext_dir"], ext_dir.path().to_string_lossy());
        assert_eq!(fields["work_dir"], work_dir.path().to_string_lossy());
        let expected_cwd = work_dir.path().canonicalize().expect("canonicalize");
        assert_eq!(fields["cwd"], expected_cwd.to_string_lossy());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tool_defaults_stdin_and_reports_failures() {
        let ext_dir = tempfile::tempdir().expect("ext");
        let work_dir = tempfile::tempdir().expect("work");
        let scripts = tempfile::tempdir().expect("scripts");
        let echo = write_script(
            scripts.path(),
            "echo.sh",
            "#!/bin/sh\ninput=$(cat)\nprintf 'stdin=%s\\n' \"$input\"\n",
        );
        let ok = ExtensionTool {
            name: "ext_demo_echo".to_string(),
            description: String::new(),
            parameters: json!({}),
            read_only: false,
            timeout: Duration::from_secs(5),
            command: echo.to_string_lossy().into_owned(),
            args: Vec::new(),
            ext_dir: ext_dir.path().to_path_buf(),
        };
        let output = ok.execute(work_dir.path(), None).await.expect("execute");
        assert_eq!(output, "stdin={}");

        let fail = write_script(
            scripts.path(),
            "fail.sh",
            "#!/bin/sh\ncat >/dev/null\necho 'extension tool boom' >&2\nexit 7\n",
        );
        let failing = ExtensionTool {
            command: fail.to_string_lossy().into_owned(),
            ..ok
        };
        let error = failing
            .execute(work_dir.path(), Some(json!({})))
            .await
            .expect_err("non-zero exit");
        let message = error.to_string();
        assert!(message.contains("exited with code 7"), "{message}");
        assert!(message.contains("extension tool boom"), "{message}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tool_timeout_is_enforced() {
        let ext_dir = tempfile::tempdir().expect("ext");
        let work_dir = tempfile::tempdir().expect("work");
        let scripts = tempfile::tempdir().expect("scripts");
        let sleep = write_script(
            scripts.path(),
            "sleep-tool.sh",
            "#!/bin/sh\nexec sleep 30\n",
        );
        let tool = ExtensionTool {
            name: "ext_demo_sleep".to_string(),
            description: String::new(),
            parameters: json!({}),
            read_only: false,
            timeout: Duration::from_millis(100),
            command: sleep.to_string_lossy().into_owned(),
            args: Vec::new(),
            ext_dir: ext_dir.path().to_path_buf(),
        };
        let started = std::time::Instant::now();
        let error = tool
            .execute(work_dir.path(), Some(json!({})))
            .await
            .expect_err("timeout");
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn relative_hook_and_mcp_paths_resolve() {
        let global = tempfile::tempdir().expect("global");
        let extension_dir = global.path().join("extensions/relative");
        write_file(
            &extension_dir,
            "extension.toml",
            r#"name = "relative"
[[tools]]
name = "local"
command = "./bin/local-tool"
[[hooks]]
event = "before_tool"
command = "./hook.sh"
args = ["one", "two"]
matcher = "shell*"
timeout = "3s"
[[hooks]]
event = "session_start"
command = "bin/nested-hook"
[[mcp]]
name = "local-mcp"
transport = "stdio"
command = "./mcp-server"
args = ["--stdio"]
"#,
        );
        write_file(&extension_dir, "hook.sh", "#!/bin/sh\n");

        let (extensions, warnings) = discover_extensions(None, Some(global.path()));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(extensions.len(), 1);
        let set = ExtensionSet::new(extensions);

        let hooks = set.hooks();
        assert_eq!(hooks.len(), 2);
        assert_eq!(
            hooks[0].command,
            extension_dir.join("hook.sh").to_string_lossy().to_string()
        );
        assert_eq!(hooks[0].timeout, Some(Duration::from_secs(3)));
        assert_eq!(hooks[0].matcher, "shell*");
        assert_eq!(
            hooks[1].command,
            extension_dir
                .join("bin/nested-hook")
                .to_string_lossy()
                .to_string()
        );

        let servers = set.mcp_servers();
        assert_eq!(servers.len(), 1);
        assert_eq!(
            servers[0].command,
            extension_dir
                .join("mcp-server")
                .to_string_lossy()
                .to_string()
        );
        assert_eq!(
            servers[0].resolved_transport(),
            crate::mcp::Transport::Stdio
        );
        assert_eq!(servers[0].args, ["--stdio"]);

        let tools = set.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools[0].command,
            extension_dir
                .join("bin/local-tool")
                .to_string_lossy()
                .to_string()
        );
    }

    #[test]
    fn installs_and_removes_extensions() {
        let global = tempfile::tempdir().expect("global");
        let source = tempfile::tempdir().expect("source");
        write_file(
            source.path(),
            "extension.toml",
            "name = \"installed\"\nversion = \"1.2.3\"\ndescription = \"installed from dir\"\n[[tools]]\nname = \"hello\"\ncommand = \"./tool.sh\"\n",
        );
        write_file(source.path(), "tool.sh", "#!/bin/sh\necho hello\n");
        write_file(source.path(), "commands/greet.md", "# greet\n");
        write_file(source.path(), ".git/config", "[core]\n");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let extension = install_extension(global.path(), &source.path().to_string_lossy())
                .await
                .expect("install");
            assert_eq!(extension.manifest.name, "installed");
            assert_eq!(extension.source, ExtensionSource::Global);
            let dest = global.path().join("extensions/installed");
            assert_eq!(extension.dir, dest);
            assert!(dest.join("extension.toml").exists());
            assert!(dest.join("tool.sh").exists());
            assert!(dest.join("commands/greet.md").exists());
            assert!(!dest.join(".git").exists());
            assert_eq!(extension.commands_dir, Some(dest.join("commands")));

            let duplicate = install_extension(global.path(), &source.path().to_string_lossy())
                .await
                .expect_err("duplicate install");
            assert!(duplicate.to_string().contains("already installed"));

            let (extensions, warnings) = discover_extensions(None, Some(global.path()));
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(names(&extensions), ["installed"]);
        });

        remove_extension(global.path(), "installed").expect("remove");
        assert!(!global.path().join("plugins/installed").exists());
        assert!(!global.path().join("extensions/installed").exists());
        assert!(remove_extension(global.path(), "installed").is_err());
    }

    #[test]
    fn install_rejects_invalid_sources_and_names() {
        let global = tempfile::tempdir().expect("global");
        let source = tempfile::tempdir().expect("source");
        write_file(source.path(), "extension.toml", "name = \"../escape\"\n");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            assert!(
                install_extension(global.path(), &source.path().to_string_lossy())
                    .await
                    .is_err()
            );
            assert!(!global.path().join("escape").exists());

            let missing = tempfile::tempdir().expect("missing");
            assert!(
                install_extension(global.path(), &missing.path().to_string_lossy())
                    .await
                    .is_err()
            );

            let file = write_file(source.path(), "file.txt", "not a dir");
            assert!(
                install_extension(global.path(), &file.to_string_lossy())
                    .await
                    .is_err()
            );
            assert!(
                install_extension(global.path(), "not-a-directory-or-url")
                    .await
                    .is_err()
            );
        });
    }

    #[test]
    fn remove_rejects_path_traversal() {
        let global = tempfile::tempdir().expect("global");
        let outside = global.path().join("victim");
        fs::create_dir_all(&outside).expect("mkdir");

        for name in ["", ".", "..", "../victim", "a/b", "a\\b", "./x"] {
            assert!(
                remove_extension(global.path(), name).is_err(),
                "RemoveExtension({name:?}) succeeded"
            );
        }
        assert!(outside.exists(), "outside directory was removed");
    }

    #[test]
    fn malformed_manifests_produce_warnings() {
        let global = tempfile::tempdir().expect("global");
        write_file(
            &global.path().join("extensions/broken"),
            "extension.toml",
            "name = [\n",
        );
        write_file(
            &global.path().join("extensions/good"),
            "extension.toml",
            "name = \"good\"\n",
        );
        write_file(
            &global.path().join("extensions/bad-tool"),
            "extension.toml",
            "name = \"bad-tool\"\n[[tools]]\nname = \"x\"\ncommand = \"true\"\nparameters = \"not json\"\n",
        );

        let (extensions, warnings) = discover_extensions(None, Some(global.path()));
        assert_eq!(names(&extensions), ["good"]);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        for needle in ["broken", "bad-tool"] {
            assert!(
                warnings.iter().any(|warning| warning.contains(needle)),
                "no warning mentions {needle:?}: {warnings:?}"
            );
        }

        let (all, _) = list_all_extensions(None, Some(global.path()));
        assert_eq!(names(&all), ["good"]);
    }

    #[test]
    fn plugin_manifest_wins_over_legacy_manifest() {
        let global = tempfile::tempdir().expect("global");
        write_file(
            &global.path().join("plugins/dual"),
            "plugin.toml",
            "name = \"dual\"\ndescription = \"primary manifest\"\n",
        );
        write_file(
            &global.path().join("plugins/dual"),
            "extension.toml",
            "name = \"dual-legacy\"\ndescription = \"legacy manifest\"\n",
        );
        let (extensions, warnings) = discover_extensions(None, Some(global.path()));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(names(&extensions), ["dual"]);
        assert_eq!(extensions[0].manifest.description, "primary manifest");
    }

    #[test]
    fn clones_reject_option_injection() {
        let dir = tempfile::tempdir().expect("dir");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            for source in ["-uhttps://evil.example/repo", "--upload-pack=evil"] {
                let error = clone_extension_source(source, &dir.path().join("repo"))
                    .await
                    .expect_err("option injection");
                assert!(error.to_string().contains("starting with '-'"), "{error}");
            }
        });
    }

    #[test]
    fn copy_tree_rejects_symlinks() {
        let source = tempfile::tempdir().expect("source");
        let dest = tempfile::tempdir().expect("dest");
        write_file(source.path(), "plugin.toml", "name = \"x\"\n");

        #[cfg(unix)]
        {
            let secret_dir = tempfile::tempdir().expect("secret");
            let secret = write_file(secret_dir.path(), "secret", "secret");
            std::os::unix::fs::symlink(&secret, source.path().join("leak")).expect("symlink");
            let error = copy_extension_tree(source.path(), &dest.path().join("out"))
                .expect_err("symlink rejection");
            assert!(error.to_string().contains("symlink"), "{error}");
            assert!(!dest.path().join("out/leak").exists());
        }
    }

    #[test]
    fn validates_names_and_sanitizes_tool_ids() {
        assert!(validate_extension_name("demo").is_ok());
        for name in ["", ".", "..", "a/b", "a\\b", "./x"] {
            assert!(validate_extension_name(name).is_err(), "{name:?}");
        }
        assert_eq!(extension_tool_name("demo", "search"), "ext_demo_search");
        assert_eq!(extension_tool_name("demo", "ext_custom"), "ext_custom");
        assert_eq!(extension_tool_name("demo", " a b/c.d "), "ext_demo_a_b_c_d");
        assert_eq!(sanitize_tool_identifier("__a__"), "a");
        assert!(is_git_source("https://example.com/x.git"));
        assert!(is_git_source("git@github.com:x/y"));
        assert!(!is_git_source("/tmp/plugin"));
    }
}
