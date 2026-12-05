//! `tern doctor` — non-destructive installation diagnostics.
//!
//! The report never includes the API key itself; only a `[set]`/`[not set]`/
//! `[local]` marker.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::Env;
use crate::cli::DoctorArgs;
use crate::provider_factory::is_loopback_base_url;
use crate::util::format_count;

/// Machine-readable diagnostic report.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    /// Build version.
    pub version: String,
    /// Operating system.
    pub os: String,
    /// CPU architecture.
    pub arch: String,
    /// Path of the running binary.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub executable: String,
    /// Global config directory.
    pub config_dir: String,
    /// Data directory.
    pub data_dir: String,
    /// Workspace root.
    pub work_dir: String,
    /// Effective model.
    pub model: String,
    /// Reasoning effort.
    pub reasoning_effort: String,
    /// Base URL.
    pub base_url: String,
    /// Redacted API-key marker.
    pub api_key: String,
    /// External tool availability.
    pub toolchain: ToolchainReport,
    /// OS sandbox status.
    pub sandbox: SandboxReport,
    /// Detected language servers for the workspace.
    pub lsp_servers: Vec<LspServerReport>,
    /// Workspace and extension diagnostics.
    pub workspace: WorkspaceReport,
    /// Non-fatal problems found while collecting the report.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Toolchain section of the report.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ToolchainReport {
    /// Whether ripgrep is on `PATH`.
    pub ripgrep_found: bool,
    /// Resolved ripgrep path.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ripgrep_path: String,
    /// Whether git is on `PATH`.
    pub git_found: bool,
    /// Resolved git path.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub git_path: String,
    /// Current branch, when inside a git repository.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub git_branch: String,
    /// Shell used by the bash tool.
    pub shell: String,
    /// Where the shell value came from.
    pub shell_source: String,
}

/// OS sandbox section of the report.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SandboxReport {
    /// Active backend name (`sandbox-exec`, `bwrap` or `none`).
    pub backend: String,
    /// Whether sandboxing is enabled in the effective configuration.
    pub enabled: bool,
    /// Whether a supported backend is available on this platform.
    pub available: bool,
}

/// One detected language server.
#[derive(Debug, Clone, Default, Serialize)]
pub struct LspServerReport {
    /// Language identifier.
    pub language: String,
    /// Server executable.
    pub command: String,
    /// Whether the server binary is installed.
    pub installed: bool,
    /// Whether the server is running.
    pub running: bool,
}

/// Workspace section of the report.
#[derive(Debug, Clone, Default, Serialize)]
pub struct WorkspaceReport {
    /// Files seen by the repository index.
    pub repo_files: usize,
    /// Directories traversed by the repository index.
    pub repo_dirs: usize,
    /// Ignored files and directories.
    pub repo_ignored: usize,
    /// Human-readable index summary.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub repo_summary: String,
    /// Index error, if any.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub repo_error: String,
    /// Discovered skills.
    pub skills: usize,
    /// Discovered extensions.
    pub extensions: usize,
    /// Configured MCP servers.
    pub mcp_servers: usize,
    /// Configured hooks.
    pub hooks: usize,
    /// Saved sessions.
    pub saved_sessions: usize,
}

/// Runs `tern doctor`.
pub fn run(args: DoctorArgs, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let config = match env.load_config(Default::default()) {
        Ok(config) => config,
        Err(error) => {
            let _ = writeln!(err, "tern doctor: {error}");
            return 1;
        }
    };
    let report = collect(env, &config);

    if args.json {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => {
                if let Err(error) = writeln!(out, "{text}") {
                    let _ = writeln!(err, "tern doctor: write output: {error}");
                    return 1;
                }
                0
            }
            Err(error) => {
                let _ = writeln!(err, "tern doctor: encode JSON: {error}");
                1
            }
        }
    } else {
        let text = render(&report);
        if let Err(error) = out.write_all(text.as_bytes()) {
            let _ = writeln!(err, "tern doctor: write output: {error}");
            return 1;
        }
        0
    }
}

/// Collects the diagnostic report without failing on optional checks.
pub fn collect(env: &Env, config: &tern_config::Config) -> DoctorReport {
    let mut warnings = Vec::new();
    let mut toolchain = ToolchainReport::default();
    if let Some(path) = find_on_path("rg") {
        toolchain.ripgrep_found = true;
        toolchain.ripgrep_path = path.display().to_string();
    }
    if let Some(path) = find_on_path("git") {
        toolchain.git_found = true;
        toolchain.git_path = path.display().to_string();
        toolchain.git_branch = git_branch(&env.work_dir).unwrap_or_default();
    }
    let (shell, shell_source) = detect_shell(&config.shell);
    toolchain.shell = shell;
    toolchain.shell_source = shell_source;

    let backend = tern_tools::sandbox_backend().to_string();
    let sandbox = SandboxReport {
        available: backend != "none",
        enabled: config.sandbox && backend != "none",
        backend,
    };
    let lsp_servers = tern_tools::LspManager::new(&env.work_dir)
        .status()
        .into_iter()
        .map(|server| LspServerReport {
            language: server.language,
            command: server.command,
            installed: server.installed,
            running: server.running,
        })
        .collect();

    let mut workspace = WorkspaceReport::default();
    match tern_context::index_repo(&env.work_dir, 0) {
        Ok(index) => {
            workspace.repo_files = index.file_count;
            workspace.repo_dirs = index.dir_count;
            workspace.repo_ignored = index.ignored_count;
            workspace.repo_summary = index.summary();
        }
        Err(error) => {
            workspace.repo_error = error.to_string();
            warnings.push(format!("repo index: {error}"));
        }
    }

    match tern_context::list_skills(&env.work_dir, Some(&env.config_dir)) {
        Ok(skills) => workspace.skills = skills.len(),
        Err(error) => warnings.push(format!("skills: {error}")),
    }

    let trusted =
        tern_config::is_workspace_trusted_in(&env.config_dir, &env.work_dir).unwrap_or(false);
    let (extensions, mut ext_warnings) = tern_ext::discover_extensions(
        trusted.then_some(env.work_dir.as_path()),
        Some(&env.config_dir),
    );
    workspace.extensions = extensions.len();
    warnings.append(&mut ext_warnings);
    let set = tern_ext::ExtensionSet::new(extensions);

    let (hooks, mut hook_warnings) =
        tern_ext::load_hook_configs(&env.config_dir, Some(&env.work_dir), trusted);
    warnings.append(&mut hook_warnings);
    workspace.hooks = hooks.len() + set.hooks().len();

    let (servers, mut mcp_warnings) =
        tern_ext::load_mcp_configs(&env.config_dir, Some(&env.work_dir), trusted);
    warnings.append(&mut mcp_warnings);
    workspace.mcp_servers = servers.len() + set.mcp_servers().len();

    match tern_session::Store::new(&env.data_dir) {
        Ok(store) => match store.list("") {
            Ok(sessions) => workspace.saved_sessions = sessions.len(),
            Err(error) => warnings.push(format!("sessions: {error}")),
        },
        Err(error) => warnings.push(format!("sessions: {error}")),
    }

    DoctorReport {
        version: if env.version.trim().is_empty() {
            "dev".to_string()
        } else {
            env.version.clone()
        },
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        executable: std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        config_dir: env.config_dir.display().to_string(),
        data_dir: env.data_dir.display().to_string(),
        work_dir: env.work_dir.display().to_string(),
        model: config.model.clone(),
        reasoning_effort: config.reasoning_effort.clone(),
        base_url: config.base_url.clone(),
        api_key: api_key_status(config),
        toolchain,
        sandbox,
        lsp_servers,
        workspace,
        warnings,
    }
}

/// Renders the human-readable report.
pub fn render(report: &DoctorReport) -> String {
    let mut out = String::new();
    out.push_str("tern doctor\n\n");
    out.push_str("System\n");
    out.push_str(&format!("  {:<18} {}\n", "Version", report.version));
    out.push_str(&format!(
        "  {:<18} {}/{}\n",
        "OS/arch", report.os, report.arch
    ));
    out.push_str(&format!(
        "  {:<18} {}\n",
        "Executable",
        dash(&report.executable)
    ));
    out.push_str("\nPaths\n");
    out.push_str(&format!("  {:<18} {}\n", "Config dir", report.config_dir));
    out.push_str(&format!("  {:<18} {}\n", "Data dir", report.data_dir));
    out.push_str(&format!("  {:<18} {}\n", "Work dir", report.work_dir));
    out.push_str("\nModel\n");
    out.push_str(&format!("  {:<18} {}\n", "Model", dash(&report.model)));
    out.push_str(&format!(
        "  {:<18} {}\n",
        "Reasoning effort",
        dash(&report.reasoning_effort)
    ));
    out.push_str(&format!(
        "  {:<18} {}\n",
        "Base URL",
        dash(&report.base_url)
    ));
    out.push_str(&format!("  {:<18} {}\n", "API key", report.api_key));

    out.push_str("\nToolchain\n");
    if report.toolchain.ripgrep_found {
        out.push_str(&format!(
            "  {:<18} found ({})\n",
            "ripgrep", report.toolchain.ripgrep_path
        ));
    } else {
        out.push_str(&format!(
            "  {:<18} not found (using the built-in Rust grep fallback)\n",
            "ripgrep"
        ));
    }
    if report.toolchain.git_found {
        let branch = if report.toolchain.git_branch.is_empty() {
            "not a git repository".to_string()
        } else {
            format!("branch {}", report.toolchain.git_branch)
        };
        out.push_str(&format!(
            "  {:<18} found ({}), {}\n",
            "git", report.toolchain.git_path, branch
        ));
    } else {
        out.push_str(&format!("  {:<18} not found\n", "git"));
    }
    out.push_str(&format!(
        "  {:<18} {} ({})\n",
        "shell", report.toolchain.shell, report.toolchain.shell_source
    ));

    out.push_str("\nSecurity\n");
    let sandbox = if report.sandbox.available {
        if report.sandbox.enabled {
            format!("enabled ({})", report.sandbox.backend)
        } else {
            format!("disabled ({} available)", report.sandbox.backend)
        }
    } else {
        "disabled (no OS backend installed)".to_string()
    };
    out.push_str(&format!("  {:<18} {}\n", "Sandbox", sandbox));
    if report.lsp_servers.is_empty() {
        out.push_str(&format!("  {:<18} none detected\n", "LSP servers"));
    } else {
        for (index, server) in report.lsp_servers.iter().enumerate() {
            let label = if index == 0 { "LSP servers" } else { "" };
            let state = if server.running {
                "running"
            } else if server.installed {
                "installed"
            } else {
                "not installed"
            };
            out.push_str(&format!(
                "  {:<18} {} ({}, {})\n",
                label, server.language, server.command, state
            ));
        }
    }

    out.push_str("\nWorkspace & plugins\n");
    if report.workspace.repo_error.is_empty() {
        let summary = if report.workspace.repo_summary.is_empty() {
            format!(
                "{} files · {} dirs · {} ignored",
                report.workspace.repo_files,
                report.workspace.repo_dirs,
                report.workspace.repo_ignored
            )
        } else {
            report.workspace.repo_summary.clone()
        };
        out.push_str(&format!("  {:<18} {}\n", "Repo index", summary));
    } else {
        out.push_str(&format!(
            "  {:<18} error: {}\n",
            "Repo index", report.workspace.repo_error
        ));
    }
    out.push_str(&format!(
        "  {:<18} {}\n",
        "Skills",
        format_count(report.workspace.skills)
    ));
    out.push_str(&format!(
        "  {:<18} {}\n",
        "Plugins",
        format_count(report.workspace.extensions)
    ));
    out.push_str(&format!(
        "  {:<18} {}\n",
        "MCP servers",
        format_count(report.workspace.mcp_servers)
    ));
    out.push_str(&format!(
        "  {:<18} {}\n",
        "Hooks",
        format_count(report.workspace.hooks)
    ));
    out.push_str(&format!(
        "  {:<18} {}\n",
        "Saved sessions",
        format_count(report.workspace.saved_sessions)
    ));

    if !report.warnings.is_empty() {
        out.push_str("\nWarnings\n");
        for warning in &report.warnings {
            out.push_str(&format!("  - {warning}\n"));
        }
    }
    out
}

fn api_key_status(config: &tern_config::Config) -> String {
    if is_loopback_base_url(&config.base_url) {
        "[local]".to_string()
    } else if config.api_key.trim().is_empty() {
        "[not set]".to_string()
    } else {
        "[set]".to_string()
    }
}

fn dash(value: &str) -> &str {
    if value.trim().is_empty() { "-" } else { value }
}

/// Resolves an executable on `PATH`.
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Resolves the shell used by the bash tool and where the value came from.
pub fn detect_shell(configured: &str) -> (String, String) {
    if !configured.trim().is_empty() {
        return (configured.trim().to_string(), "configured".to_string());
    }
    if let Ok(shell) = std::env::var("SHELL")
        && !shell.trim().is_empty()
    {
        return (shell.trim().to_string(), "detected".to_string());
    }
    if cfg!(windows) {
        if let Some(path) = find_on_path("powershell") {
            return (path.display().to_string(), "detected".to_string());
        }
        return ("powershell".to_string(), "default".to_string());
    }
    if let Some(path) = find_on_path("sh") {
        return (path.display().to_string(), "detected".to_string());
    }
    ("sh".to_string(), "default".to_string())
}

/// Reads `.git/HEAD` upward from `work_dir` without spawning git.
pub fn git_branch(work_dir: &Path) -> Option<String> {
    let mut dir = work_dir;
    loop {
        let dot_git = dir.join(".git");
        match std::fs::metadata(&dot_git) {
            Ok(metadata) => {
                let git_dir = if metadata.is_dir() {
                    dot_git
                } else {
                    let raw = std::fs::read_to_string(&dot_git).ok()?;
                    let target = raw.trim().strip_prefix("gitdir:")?.trim();
                    let target = PathBuf::from(target);
                    if target.is_absolute() {
                        target
                    } else {
                        dir.join(target)
                    }
                };
                let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
                let head = head.trim();
                if let Some(branch) = head.strip_prefix("ref: refs/heads/") {
                    return Some(branch.to_string());
                }
                if head.chars().count() >= 7 {
                    return Some(head.chars().take(7).collect());
                }
                return Some(head.to_string());
            }
            Err(_) => {
                let parent = dir.parent()?;
                dir = parent;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn report_redacts_the_key_and_counts_workspace_files() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(root.path().join("config")).unwrap();
        std::fs::write(work.join("main.rs"), "fn main() {}\n").unwrap();
        let env = Env::for_test(&work, root.path());
        let config = tern_config::Config {
            api_key: "sk-super-secret".into(),
            ..tern_config::Config::default()
        };
        let report = collect(&env, &config);
        assert_eq!(report.api_key, "[set]");
        assert!(report.workspace.repo_files >= 1);
        let text = render(&report);
        assert!(!text.contains("sk-super-secret"), "{text}");
        assert!(text.contains("tern doctor"), "{text}");
        assert!(text.contains("Saved sessions"), "{text}");
        assert!(text.contains("Sandbox"), "{text}");
        assert!(text.contains("LSP servers"), "{text}");
        assert_eq!(report.sandbox.backend, tern_tools::sandbox_backend());
    }

    #[test]
    fn loopback_configs_report_local() {
        let config = tern_config::Config {
            base_url: "http://localhost:11434/v1".into(),
            ..tern_config::Config::default()
        };
        assert_eq!(api_key_status(&config), "[local]");
    }

    #[test]
    fn shell_detection_prefers_configuration() {
        let (shell, source) = detect_shell("/bin/zsh");
        assert_eq!(shell, "/bin/zsh");
        assert_eq!(source, "configured");
    }

    #[test]
    fn git_branch_never_panics_on_multibyte_head_content() {
        let root = TempDir::new().unwrap();
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join(".git").join("HEAD"), "ééééé\n").unwrap();
        assert_eq!(git_branch(root.path()).as_deref(), Some("ééééé"));
    }

    #[test]
    fn git_branch_reads_branch_refs() {
        let root = TempDir::new().unwrap();
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::write(
            root.path().join(".git").join("HEAD"),
            "ref: refs/heads/feature/test\n",
        )
        .unwrap();
        assert_eq!(git_branch(root.path()).as_deref(), Some("feature/test"));
    }

    #[test]
    fn json_report_serializes_without_secrets() {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let env = Env::for_test(&work, root.path());
        let config = tern_config::Config::default();
        let report = collect(&env, &config);
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"api_key\":\"[not set]\""));
        assert!(!json.contains("sk-"));
    }
}
