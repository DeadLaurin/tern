//! Plugin scaffolding and the plugin format guide.
//!
//! Plugins are directories with a `plugin.toml` manifest; discovery, loading
//! and installation live in [`crate::extensions`]. This module creates
//! ready-to-run plugin directories and documents the format.

use std::fs;
use std::path::{Path, PathBuf};

use crate::extensions::{ExtensionError, PLUGIN_MANIFEST_FILE, validate_extension_name};

/// Errors returned by plugin scaffolding and name validation.
pub type PluginError = ExtensionError;

/// Creates a ready-to-run plugin directory at `<parent_dir>/<name>/` containing
/// `plugin.toml`, `tool.sh` and `README.md`.
///
/// The generated plugin declares a single enabled tool backed by `./tool.sh`,
/// which reads JSON arguments on stdin and writes a response to stdout. The
/// manifest also carries commented examples for `[[hooks]]` and `[[mcp]]`.
///
/// Refuses to overwrite an existing directory and returns the created plugin
/// directory.
pub fn scaffold_plugin(
    parent_dir: &Path,
    name: &str,
    description: &str,
) -> Result<PathBuf, PluginError> {
    if parent_dir.as_os_str().is_empty() {
        return Err(ExtensionError::Message(
            "plugin parent directory is required".to_string(),
        ));
    }
    let name = name.trim();
    validate_plugin_name(name)?;
    let description = description.trim();
    let description = if description.is_empty() {
        format!("A tern plugin named {name}.")
    } else {
        description.to_string()
    };

    let dir = parent_dir.join(name);
    match fs::symlink_metadata(&dir) {
        Ok(_) => {
            return Err(ExtensionError::Message(format!(
                "plugin directory {} already exists",
                dir.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ExtensionError::Message(format!(
                "stat plugin directory {}: {error}",
                dir.display()
            )));
        }
    }

    fs::create_dir_all(parent_dir)
        .map_err(|error| ExtensionError::Message(format!("create plugins directory: {error}")))?;
    fs::create_dir(&dir).map_err(|error| {
        ExtensionError::Message(format!(
            "create plugin directory {}: {error}",
            dir.display()
        ))
    })?;

    if let Err(error) = write_scaffold(&dir, name, &description) {
        let _ = fs::remove_dir_all(&dir);
        return Err(error);
    }
    Ok(dir)
}

fn write_scaffold(dir: &Path, name: &str, description: &str) -> Result<(), PluginError> {
    let manifest = scaffold_manifest(name, description);
    fs::write(dir.join(PLUGIN_MANIFEST_FILE), manifest).map_err(|error| {
        ExtensionError::Message(format!("write {PLUGIN_MANIFEST_FILE}: {error}"))
    })?;

    let tool_path = dir.join("tool.sh");
    fs::write(&tool_path, scaffold_tool_script(name))
        .map_err(|error| ExtensionError::Message(format!("write tool.sh: {error}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tool_path, fs::Permissions::from_mode(0o755))
            .map_err(|error| ExtensionError::Message(format!("chmod tool.sh: {error}")))?;
    }

    fs::write(dir.join("README.md"), scaffold_readme(name, description))
        .map_err(|error| ExtensionError::Message(format!("write README.md: {error}")))?;
    Ok(())
}

/// Validates a plugin name: a single directory name matching
/// `^[a-z0-9][a-z0-9_-]*$`.
pub fn validate_plugin_name(name: &str) -> Result<(), PluginError> {
    if name.is_empty() {
        return Err(ExtensionError::Message(
            "plugin name is required".to_string(),
        ));
    }
    validate_extension_name(name).map_err(|_| {
        ExtensionError::Message(format!(
            "invalid plugin name {name:?}: names must be a single directory name without path separators"
        ))
    })?;
    let mut chars = name.chars();
    let starts_ok = chars
        .next()
        .map(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        .unwrap_or(false);
    let rest_ok = name
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-');
    if !starts_ok || !rest_ok {
        return Err(ExtensionError::Message(format!(
            "invalid plugin name {name:?}: must match ^[a-z0-9][a-z0-9_-]*$"
        )));
    }
    Ok(())
}

fn scaffold_manifest(name: &str, description: &str) -> String {
    let quoted_name = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_string());
    let quoted_description =
        serde_json::to_string(description).unwrap_or_else(|_| "\"\"".to_string());
    MANIFEST_TEMPLATE
        .replace("@NAME_QUOTED@", &quoted_name)
        .replace("@DESC_QUOTED@", &quoted_description)
        .replace("@NAME@", name)
}

fn scaffold_tool_script(name: &str) -> String {
    TOOL_TEMPLATE.replace("@NAME@", name)
}

fn scaffold_readme(name: &str, description: &str) -> String {
    README_TEMPLATE
        .replace("@NAME@", name)
        .replace("@DESC@", description)
}

/// Returns a concise, complete specification of the plugin format intended for
/// humans and AI agents.
pub fn plugin_guide() -> &'static str {
    PLUGIN_GUIDE
}

const MANIFEST_TEMPLATE: &str = r#"name = @NAME_QUOTED@
version = "0.1.0"
description = @DESC_QUOTED@
enabled = true

[[tools]]
name = "hello"
description = "Say hello from the @NAME@ plugin."
command = "./tool.sh"
read_only = true
timeout_seconds = 30
parameters = '{"type":"object","properties":{"name":{"type":"string","description":"Who to greet"}},"additionalProperties":false}'

# --- Hooks (optional) ------------------------------------------------------
# Hooks run on agent events and can block or annotate a turn.
#
# [[hooks]]
# event = "user_prompt_submit"
# command = "./hook.sh"
# matcher = ".*"
# timeout = "5s"

# --- MCP servers (optional) ------------------------------------------------
# Plugins can contribute MCP servers over stdio or HTTP.
#
# [[mcp]]
# name = "example"
# transport = "stdio"
# command = "./mcp-server"
# args = []
#
# [[mcp]]
# name = "remote"
# transport = "http"
# url = "https://example.com/mcp"
"#;

const TOOL_TEMPLATE: &str = r#"#!/bin/sh
# @NAME@ - tern plugin tool.
#
# Contract:
#   stdin  - a single JSON object with the tool arguments
#   stdout - the tool result (plain text or JSON)
#   exit 0 - success; any non-zero exit is reported as a tool error
#
# Environment provided by tern:
#   TERN_EXT_DIR  - this plugin directory
#   TERN_WORK_DIR - the project working directory

set -eu

input=$(cat)

# Tiny, dependency-free extraction of an optional "name" argument.
name=$(printf '%s' "$input" | sed -n 's/.*"name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')

if [ -n "$name" ]; then
  printf 'Hello, %s! The @NAME@ plugin is working.\n' "$name"
else
  printf 'The @NAME@ plugin is working.\n'
fi

printf 'Plugin directory: %s\n' "${TERN_EXT_DIR:-unknown}"
"#;

const README_TEMPLATE: &str = r#"# @NAME@

@DESC@

This is a tern plugin: a directory with a `plugin.toml` manifest plus
whatever scripts and assets it needs.

## Layout

- `plugin.toml` - manifest (metadata, tools, hooks, MCP servers)
- `tool.sh` - the example tool, invoked as `./tool.sh` with JSON on stdin
- `README.md` - this file

## Try it

	tern plugin list
	tern plugin guide

The plugin exposes one tool, `ext_@NAME@_hello`. From a tern session ask the
agent to call it, or run the script directly:

	echo '{"name":"Ada"}' | ./tool.sh

## Customize

1. Edit `plugin.toml` to rename the tool or add more `[[tools]]` blocks.
2. Point `command` at any executable in this directory (paths are resolved
   relative to the plugin directory) or at a binary on `PATH`.
3. Uncomment the `[[hooks]]` or `[[mcp]]` examples to extend the agent
   with event hooks or MCP servers.
4. Bump `version` when you change behavior.

## Install elsewhere

	tern plugin install <path-or-git-url>

Installed plugins live in `~/.config/tern/plugins/<name>` (or
`./.tern/plugins/<name>` for project-local plugins).
"#;

const PLUGIN_GUIDE: &str = r#"# tern plugins

A plugin is a directory containing a plugin.toml manifest plus optional
scripts/assets. Plugins can contribute agent tools, event hooks and MCP
servers.

## Locations (searched in this order, later wins)

  ~/.config/tern/plugins/<name>       global plugins (primary)
  ./.tern/plugins/<name>              project plugins (primary)
  ~/.config/tern/extensions/<name>    legacy global extensions (fallback)
  ./.tern/extensions/<name>           legacy project extensions (fallback)

Legacy extension.toml manifests are still read when plugin.toml is absent.
Plugins override legacy extensions with the same manifest name; project
overrides global.

## plugin.toml

  name = "my-plugin"           # required, unique, no path separators
  version = "0.1.0"
  description = "What it does"
  author = "you"
  enabled = true               # defaults to true

  # Optional per-tool defaults: timeout_seconds, read_only.

## [[tools]]

  [[tools]]
  name = "hello"               # required; exposed as ext_<plugin>_hello
  description = "Say hello"
  command = "./tool.sh"        # required; relative paths resolve against the plugin dir
  args = []                    # optional argv, appended to command
  read_only = false            # optional; true means no side effects
  timeout_seconds = 30         # optional; default 30
  parameters = '{"type":"object","properties":{},"additionalProperties":false}'

Tool contract: tern runs command with args, writes the tool arguments as a
single JSON object to stdin, and reads the result from stdout (max 64 KiB).
A non-zero exit code, a timeout, or stderr output on failure is reported as a
tool error. The process runs in the project working directory with
TERN_EXT_DIR (plugin directory) and TERN_WORK_DIR (project directory) set.

## [[hooks]]

  [[hooks]]
  event = "user_prompt_submit" # event name (e.g. user_prompt_submit, pre_tool_use)
  command = "./hook.sh"        # relative paths resolve against the plugin dir
  args = []
  matcher = ".*"               # optional regex over the event payload
  timeout = "5s"               # duration ("5s") or seconds

Hooks receive the event as JSON on stdin. A non-zero exit blocks the action
and its stderr is surfaced to the agent.

## [[mcp]]

  [[mcp]]
  name = "local"
  transport = "stdio"          # "stdio" or "http"
  command = "./mcp-server"
  args = []
  env = { KEY = "value" }

  [[mcp]]
  name = "remote"
  transport = "http"
  url = "https://example.com/mcp"
  headers = { Authorization = "Bearer ..." }
  timeout = "30s"

MCP tools are namespaced under the server name.

## Commands

  tern plugin                    # alias for: tern plugin list
  tern plugin list [--json]
  tern plugin new <name> [--local] [--description "..."]
  tern plugin install <path-or-git-url>
  tern plugin remove <name>      # aliases: rm, uninstall
  tern plugin guide              # alias: schema (prints this guide)

`tern plugin new` scaffolds plugin.toml, tool.sh and README.md into
~/.config/tern/plugins/<name>, or ./.tern/plugins/<name> with --local.
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::{
        ExtensionSet, PLUGIN_MANIFEST_FILE, discover_extensions, list_all_extensions,
    };
    use crate::testutil::write_file;

    #[test]
    fn discovers_plugins_and_legacy_extensions() {
        let global = tempfile::tempdir().expect("global");
        let work = tempfile::tempdir().expect("work");
        let global = global.path();
        let work = work.path();

        // Primary plugin layouts.
        write_file(
            &global.join("plugins/alpha"),
            "plugin.toml",
            "name = \"alpha\"\ndescription = \"global plugin alpha\"\n[[tools]]\nname = \"ping\"\ncommand = \"./tool.sh\"\n",
        );
        write_file(
            &global.join("plugins/alpha"),
            "tool.sh",
            "#!/bin/sh\necho pong\n",
        );
        write_file(
            &work.join(".tern/plugins/beta"),
            "plugin.toml",
            "name = \"beta\"\ndescription = \"project plugin beta\"\n",
        );
        // Legacy layouts.
        write_file(
            &global.join("extensions/legacy"),
            "extension.toml",
            "name = \"legacy\"\ndescription = \"global legacy extension\"\n",
        );
        write_file(
            &work.join(".tern/extensions/legacy-project"),
            "extension.toml",
            "name = \"legacy-project\"\ndescription = \"project legacy extension\"\n",
        );
        // Same name in both layouts: plugins/ must win.
        write_file(
            &global.join("extensions/gamma"),
            "extension.toml",
            "name = \"gamma\"\ndescription = \"legacy gamma\"\n",
        );
        write_file(
            &global.join("plugins/gamma"),
            "plugin.toml",
            "name = \"gamma\"\ndescription = \"plugin gamma\"\n[[tools]]\nname = \"hi\"\ncommand = \"./tool.sh\"\n",
        );
        // plugin.toml wins over extension.toml inside the same directory.
        write_file(
            &global.join("plugins/dual"),
            "plugin.toml",
            "name = \"dual\"\ndescription = \"primary manifest\"\n",
        );
        write_file(
            &global.join("plugins/dual"),
            "extension.toml",
            "name = \"dual-legacy\"\ndescription = \"legacy manifest\"\n",
        );

        let (extensions, warnings) = discover_extensions(Some(work), Some(global));
        assert!(warnings.is_empty(), "{warnings:?}");
        let by_name = extensions
            .iter()
            .map(|extension| (extension.manifest.name.clone(), extension))
            .collect::<std::collections::HashMap<_, _>>();
        for name in ["alpha", "beta", "gamma", "dual", "legacy", "legacy-project"] {
            assert!(
                by_name.contains_key(name),
                "plugin {name:?} not discovered; got {:?}",
                extensions
                    .iter()
                    .map(|extension| extension.manifest.name.clone())
                    .collect::<Vec<_>>()
            );
        }
        assert!(!by_name.contains_key("dual-legacy"));
        assert_eq!(by_name["gamma"].manifest.description, "plugin gamma");
        assert!(
            by_name["alpha"]
                .dir
                .to_string_lossy()
                .contains("plugins/alpha")
        );
        assert!(
            by_name["legacy"]
                .dir
                .to_string_lossy()
                .contains("extensions/legacy")
        );

        // Disabled plugins are hidden from discovery but visible to ListAll.
        write_file(
            &global.join("plugins/off"),
            "plugin.toml",
            "name = \"off\"\nenabled = false\n",
        );
        let (visible, _) = discover_extensions(Some(work), Some(global));
        assert!(
            !visible
                .iter()
                .any(|extension| extension.manifest.name == "off")
        );
        let (all, _) = list_all_extensions(Some(work), Some(global));
        assert!(all.iter().any(|extension| extension.manifest.name == "off"));
    }

    #[cfg(unix)]
    #[test]
    fn scaffolds_a_working_plugin() {
        let root = tempfile::tempdir().expect("root");
        let parent = root.path().join("plugins");
        let dir = scaffold_plugin(&parent, "demo", "a demo plugin").expect("scaffold");
        assert_eq!(dir, parent.join("demo"));

        let tool_path = dir.join("tool.sh");
        let metadata = fs::metadata(&tool_path).expect("tool.sh");
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(
            metadata.permissions().mode() & 0o111,
            0,
            "tool.sh is not executable"
        );
        for name in [PLUGIN_MANIFEST_FILE, "README.md"] {
            assert!(dir.join(name).exists(), "{name} missing");
        }

        // `parent` is the plugins/ directory, so scan its parent.
        let global = root.path();
        let (extensions, warnings) = discover_extensions(None, Some(global));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(extensions.len(), 1);
        assert_eq!(extensions[0].manifest.name, "demo");
        assert!(extensions[0].manifest.is_enabled());

        let set = ExtensionSet::new(extensions);
        let tools = set.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "ext_demo_hello");
        assert_eq!(tools[0].command, tool_path.to_string_lossy().to_string());

        let (all, _) = list_all_extensions(None, Some(global));
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].manifest.tools.len(), 1);
        assert!(all[0].manifest.is_enabled());

        // Scaffolding twice must not overwrite.
        assert!(scaffold_plugin(&parent, "demo", "").is_err());
    }

    #[test]
    fn validates_plugin_names() {
        let parent = tempfile::tempdir().expect("parent");
        for name in ["", ".", "..", "../escape", "a/b", "a\\b", "./x"] {
            assert!(
                scaffold_plugin(parent.path(), name, "").is_err(),
                "ScaffoldPlugin({name:?}) succeeded"
            );
        }
        if let Ok(entries) = fs::read_dir(parent.path()) {
            assert_eq!(entries.count(), 0, "invalid names created entries");
        }

        for name in ["demo", "a1", "my-plugin", "under_score", "a-b_c9"] {
            let dir = scaffold_plugin(parent.path(), name, "").expect("valid name");
            assert_eq!(dir.file_name().and_then(|part| part.to_str()), Some(name));
        }
        for name in [
            "",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "-leading",
            "_leading",
            "Upper",
            "with space",
            "dot.name",
            "a;rm -rf /",
        ] {
            assert!(
                validate_plugin_name(name).is_err(),
                "validate_plugin_name({name:?}) succeeded"
            );
        }
    }

    #[test]
    fn quotes_manifest_strings() {
        let parent = tempfile::tempdir().expect("parent");
        let description = "a \"quoted\" description\nwith a newline";
        let dir = scaffold_plugin(parent.path(), "quoted", description).expect("scaffold");
        let manifest = fs::read_to_string(dir.join(PLUGIN_MANIFEST_FILE)).expect("read");
        assert!(
            manifest.contains(r#"description = "a \"quoted\" description\nwith a newline""#),
            "manifest description was not safely quoted:\n{manifest}"
        );
    }

    #[test]
    fn guide_covers_the_manifest_format() {
        let guide = plugin_guide();
        for wanted in [
            "plugin.toml",
            "[[tools]]",
            "[[hooks]]",
            "[[mcp]]",
            "tern plugin new",
            "tern plugin list",
            "~/.config/tern/plugins",
            "./.tern/plugins",
            "stdin",
            "stdout",
        ] {
            assert!(guide.contains(wanted), "plugin_guide() missing {wanted:?}");
        }
    }
}
