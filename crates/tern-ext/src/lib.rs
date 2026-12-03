//! `tern-ext` — user-facing extension points for tern.
//!
//! Rust port of `internal/ext` (plus the `hooks.toml` / `mcp.toml` loaders from
//! `cmd/tern/runtime.go`). The crate provides:
//!
//! * [`hooks`] — lifecycle hooks executed as subprocesses with JSON on stdin.
//! * [`mcp`] — a JSON-RPC 2.0 MCP client, multi-server manager and config
//!   loading.
//! * [`extensions`] — plugin/extension discovery, manifests, tools, install and
//!   removal.
//! * [`plugins`] — plugin scaffolding and the plugin format guide.
//! * [`process`] — process-group spawning, capped output capture and timeouts.
//!
//! Nothing in this crate spawns a process at import time; hooks, extension
//! tools and stdio MCP servers only run when explicitly executed. Project-local
//! `.tern/` configuration is executable code and must only be loaded for a
//! workspace the user has explicitly trusted (see [`load_hook_configs`] and
//! [`load_mcp_configs`], which take a `trusted` flag).

mod duration;

pub mod extensions;
pub mod hooks;
pub mod mcp;
pub mod plugins;
pub mod process;

#[cfg(test)]
mod testutil;

pub use extensions::{
    ALT_MANIFEST_FILE, DEFAULT_EXTENSION_TOOL_TIMEOUT, DEFAULT_TOOL_PARAMETERS,
    EXTENSION_MANIFEST_FILE, EXTENSION_SOURCE_GLOBAL, EXTENSION_SOURCE_PROJECT,
    EXTENSION_TOOL_PREFIX, EXTENSIONS_DIR_NAME, Extension, ExtensionError, ExtensionManifest,
    ExtensionSet, ExtensionSource, ExtensionTool, ExtensionToolConfig, PLUGIN_MANIFEST_FILE,
    PLUGINS_DIR_NAME, PROJECT_EXTENSIONS_DIR, PROJECT_PLUGINS_DIR, clone_extension_source,
    copy_extension_tree, discover_extensions, extension_tool_name, install_extension,
    is_git_source, list_all_extensions, load_extension, read_extension_manifest, remove_extension,
    resolve_extension_path, sanitize_tool_identifier, validate_extension_name,
};
pub use hooks::{
    DEFAULT_HOOK_TIMEOUT, HookConfig, HookError, HookEvent, HookInput, HookResult, HookRun,
    KNOWN_HOOK_EVENTS, Runner, blocked, load_hook_configs, load_hook_file, match_hook,
};
pub use mcp::{
    DEFAULT_MCP_TIMEOUT, HttpClient, HttpRequest, HttpResponse, InitializeResult, JSONRPC_VERSION,
    MCP_CLIENT_NAME, MCP_CLIENT_VERSION, MCP_PROTOCOL, Manager, McpError, McpStatus, McpTool,
    RpcError, ServerConfig, ServerInfo, SharedHttpClient, TOOL_NAME_PREFIX, Transport,
    load_mcp_configs, load_mcp_file, namespaced_tool,
};
pub use plugins::{PluginError, plugin_guide, scaffold_plugin, validate_plugin_name};
pub use process::{
    CapturedOutput, MAX_CAPTURED_OUTPUT, command_timed_out, kill_process_group, run_captured,
    set_process_group, set_process_group_std,
};

use std::path::{Path, PathBuf};

/// Returns the global and project-local locations of an extension config file
/// (`hooks.toml`, `mcp.toml`, ...) in load order.
///
/// The project-local path (`<work_dir>/.tern/<name>`) is only included when the
/// workspace is trusted, because project configuration can execute code.
pub(crate) fn config_file_paths(
    config_dir: &Path,
    work_dir: Option<&Path>,
    trusted: bool,
    name: &str,
) -> Vec<PathBuf> {
    let mut paths = vec![config_dir.join(name)];
    if trusted && let Some(work_dir) = work_dir {
        let project = work_dir.join(".tern").join(name);
        if project != paths[0] {
            paths.push(project);
        }
    }
    paths
}
