//! Command-line surface for `tern`.
//!
//! The definitions mirror the flag set of Go's `cmd/tern` while using `clap`
//! for validation, help output and shell-friendly parsing. Every subcommand is
//! a thin argument container; the actual behaviour lives in the sibling
//! modules.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use tern_config::FlagOverrides;

/// How print mode renders the agent's answer.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub enum OutputFormat {
    /// Stream the assistant's visible text to stdout.
    #[default]
    Text,
    /// Buffer the turn and print one JSON result object.
    Json,
    /// Emit one JSON event per line as the turn runs.
    StreamJson,
}

/// Build version injected by release CI (`TERN_VERSION`) or Cargo package version.
pub const BUILD_VERSION: &str = match option_env!("TERN_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};

/// Top-level `tern` command line.
#[derive(Parser, Debug)]
#[command(
    name = "tern",
    version = BUILD_VERSION,
    about = "A careful coding agent for the terminal",
    long_about = None,
    disable_help_subcommand = true,
    infer_subcommands = true
)]
pub struct Cli {
    /// Configuration overrides accepted before or after a subcommand.
    #[command(flatten)]
    pub flags: GlobalFlags,

    /// Run one prompt non-interactively.
    #[arg(short = 'p', long = "prompt", value_name = "TEXT")]
    pub prompt: Option<String>,

    /// Run one prompt non-interactively (reads stdin when no prompt is given).
    #[arg(long = "print")]
    pub print: bool,

    /// Emit newline-delimited JSON events (alias for --output-format stream-json).
    #[arg(long = "json")]
    pub json: bool,

    /// Serve NDJSON JSON-RPC on stdin/stdout.
    #[arg(long = "rpc")]
    pub rpc: bool,

    /// How print mode renders the answer.
    #[arg(long = "output-format", value_enum, default_value_t = OutputFormat::Text)]
    pub output_format: OutputFormat,

    /// Optional direct subcommand. Without one, tern launches the TUI or print
    /// mode depending on the terminal and flags.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Flags shared by the interactive/print modes and every subcommand.
#[derive(Args, Debug, Clone, Default)]
pub struct GlobalFlags {
    /// Continue the most recent session for this workspace.
    #[arg(short = 'c', long = "continue", global = true)]
    pub continue_session: bool,

    /// Resume a specific session id.
    #[arg(long = "resume", global = true, value_name = "ID")]
    pub resume: Option<String>,

    /// Provider preset (deepseek, openrouter, openai, claude, gemini, xai,
    /// groq, mistral, together, ollama, lmstudio).
    #[arg(long = "provider", global = true, value_name = "NAME")]
    pub provider: Option<String>,

    /// Model name.
    #[arg(long = "model", global = true, value_name = "NAME")]
    pub model: Option<String>,

    /// OpenAI-compatible API base URL.
    #[arg(long = "base-url", global = true, value_name = "URL")]
    pub base_url: Option<String>,

    /// Reasoning effort: none, low, high or max.
    #[arg(long = "effort", global = true, value_name = "LEVEL")]
    pub effort: Option<String>,

    /// Use a local OpenAI-compatible server (Ollama at
    /// http://localhost:11434/v1).
    #[arg(long = "local", global = true)]
    pub local: bool,

    /// Start in read-only plan mode.
    #[arg(long = "plan", global = true)]
    pub plan: bool,

    /// Start in yolo mode (auto-approve everything not hard-denied).
    #[arg(long = "yolo", global = true)]
    pub yolo: bool,

    /// Hidden: enable yolo mode, bypass safety guards and the OS sandbox.
    #[arg(long = "super-yolo", global = true, hide = true)]
    pub super_yolo: bool,

    /// Hidden: disable the OS sandbox while keeping the current permission mode.
    #[arg(long = "no-sandbox", global = true, hide = true)]
    pub no_sandbox: bool,

    /// Permission mode: ask, auto-edit, yolo or plan.
    #[arg(long = "permission", global = true, value_name = "MODE")]
    pub permission: Option<String>,

    /// Alias for --permission.
    #[arg(long = "mode", global = true, value_name = "MODE")]
    pub mode: Option<String>,

    /// Stop after this many agent steps.
    #[arg(long = "max-steps", global = true, value_name = "N")]
    pub max_steps: Option<i64>,

    /// Stop after this spend in USD.
    #[arg(long = "max-cost", global = true, value_name = "USD")]
    pub max_cost: Option<f64>,

    /// Maximum concurrent sub-agents.
    #[arg(long = "max-agents", global = true, value_name = "N")]
    pub max_agents: Option<i64>,

    /// Log cache prefix hashes and divergence.
    #[arg(long = "debug-cache", global = true)]
    pub debug_cache: bool,

    /// Workspace directory (defaults to the current directory).
    #[arg(short = 'C', long = "work-dir", global = true, value_name = "DIR")]
    pub work_dir: Option<PathBuf>,
}

impl GlobalFlags {
    /// The workspace directory, defaulting to the process working directory.
    pub fn resolved_work_dir(&self) -> std::io::Result<PathBuf> {
        let dir = match &self.work_dir {
            Some(dir) => dir.clone(),
            None => std::env::current_dir()?,
        };
        let abs = if dir.is_absolute() {
            dir
        } else {
            std::env::current_dir()?.join(dir)
        };
        Ok(tern_safepath::clean_path(&abs))
    }

    /// Converts the flags into layered configuration overrides.
    pub fn flag_overrides(&self) -> FlagOverrides {
        let mut flags = FlagOverrides {
            provider: self.provider.clone(),
            model: self.model.clone(),
            base_url: self.base_url.clone(),
            reasoning_effort: self.effort.clone(),
            max_steps: self.max_steps,
            max_cost_usd: self.max_cost,
            max_agents: self.max_agents,
            ..FlagOverrides::default()
        };
        if self.base_url.is_none() && self.local {
            flags.base_url = Some(DEFAULT_LOCAL_BASE_URL.to_string());
        }
        flags.permission_mode = if self.plan {
            Some("plan".to_string())
        } else if self.yolo || self.super_yolo {
            Some("yolo".to_string())
        } else {
            self.mode.clone().or_else(|| self.permission.clone())
        };
        if self.debug_cache {
            flags.debug_cache = Some(true);
        }
        if self.super_yolo || self.no_sandbox {
            flags.sandbox = Some(false);
        }
        flags
    }

    /// Whether the flags restrict the effective mode to plan.
    pub fn requests_plan(&self) -> bool {
        self.plan
    }
}

/// Default OpenAI-compatible endpoint exposed by Ollama.
pub const DEFAULT_LOCAL_BASE_URL: &str = "http://localhost:11434/v1";

/// Every direct subcommand.
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Start the loopback/LAN web UI.
    Serve(ServeArgs),
    /// Serve the Agent Client Protocol over stdio.
    Acp,
    /// Inspect or update stored provider credentials.
    Auth(AuthArgs),
    /// Check the provider account balance.
    Balance(BalanceArgs),
    /// Diagnose the installation, toolchain and workspace.
    Doctor(DoctorArgs),
    /// List built-in model providers.
    #[command(visible_alias = "provider")]
    Providers(ProvidersArgs),
    /// Manage multiple accounts per provider (failover, isolation, cooldowns).
    #[command(visible_alias = "account")]
    Accounts(AccountsArgs),
    /// Manage the local CSS design system.
    Theme(ThemeArgs),
    /// Manage Claude/Agent skills.
    #[command(visible_alias = "skills")]
    Skill(SkillArgs),
    /// Manage plugins.
    #[command(visible_alias = "plugins")]
    Plugin(PluginArgs),
    /// Trust a workspace so its `.tern/` extensions may load.
    Trust(TrustArgs),
    /// Revoke workspace trust.
    Untrust(TrustArgs),
    /// List, inspect and manage saved sessions.
    Sessions(SessionsArgs),
    /// Show historical usage across all sessions.
    Stats(StatsArgs),
    /// Print the effective configuration.
    Config,
    /// List slash commands (built-in and custom).
    Commands(CommandsArgs),
    /// Roll back checkpointed turns.
    Undo(UndoArgs),
    /// List checkpoint turns for the latest session.
    Log,
    /// Show the effective permission policy.
    Policy,
    /// List, show, add or remove persistent memories.
    Memory(MemoryArgs),
    /// Print the version and check for updates.
    Version(VersionArgs),
    /// Update the tern binary (use `tern update experimental` for the Rust build).
    Update(UpdateArgs),
    /// Experimental Rust channel commands (e.g. `tern experimental update`).
    Experimental(ExperimentalArgs),
    /// Remove the tern binary and optionally its data.
    Uninstall(UninstallArgs),
    /// Print a shell completion script to stdout.
    #[command(visible_alias = "completion")]
    Completions(CompletionsArgs),
}

/// `tern serve` arguments.
#[derive(Args, Debug, Clone)]
pub struct ServeArgs {
    /// Bind address (default 127.0.0.1 — loopback only).
    #[arg(long = "host", value_name = "ADDR", default_value = "127.0.0.1")]
    pub host: String,
    /// HTTP port (0 picks a free port).
    #[arg(long = "port", value_name = "N", default_value_t = 7433)]
    pub port: u16,
    /// Bind to 0.0.0.0 and auto-enable password authentication.
    #[arg(long = "lan")]
    pub lan: bool,
    /// Shorthand for --host 127.0.0.1.
    #[arg(long = "local-only")]
    pub local_only: bool,
    /// Optional login password.
    #[arg(long = "password", value_name = "PW")]
    pub password: Option<String>,
    /// Generate a random login password automatically.
    #[arg(long = "auth")]
    pub auth: bool,
    /// Disable the login password, even on non-loopback binds.
    #[arg(long = "no-auth")]
    pub no_auth: bool,
}

impl ServeArgs {
    /// Applies `--lan` / `--local-only` precedence to the host.
    pub fn effective_host(&self) -> String {
        if self.local_only {
            "127.0.0.1".to_string()
        } else if self.lan {
            "0.0.0.0".to_string()
        } else {
            self.host.trim().to_string()
        }
    }
}

/// `tern auth` arguments.
#[derive(Args, Debug, Clone)]
pub struct AuthArgs {
    /// Action: status (default), login or logout.
    #[arg(value_name = "ACTION")]
    pub action: Option<String>,
    /// API key supplied non-interactively (prefer the prompt).
    #[arg(long = "key", value_name = "KEY", hide = true)]
    pub key: Option<String>,
}

/// `tern balance` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct BalanceArgs {
    /// Emit JSON.
    #[arg(long = "json")]
    pub json: bool,
}

/// `tern doctor` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct DoctorArgs {
    /// Emit the diagnostic report as JSON.
    #[arg(long = "json")]
    pub json: bool,
}

/// `tern providers` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct ProvidersArgs {
    /// Action: list (default) or logout.
    #[command(subcommand)]
    pub command: Option<ProvidersCommand>,
    /// Emit JSON.
    #[arg(long = "json", global = true)]
    pub json: bool,
}

/// `tern providers` subcommands.
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum ProvidersCommand {
    /// List API providers and local LLMs (default).
    List,
    /// Forget an API provider's stored key (or one account's key).
    Logout(ProvidersLogoutArgs),
}

/// `tern providers logout` arguments.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ProvidersLogoutArgs {
    /// Provider name (API preset or local server).
    #[arg(value_name = "PROVIDER")]
    pub provider: String,
    /// Isolated account to log out (defaults to the provider key).
    #[arg(long = "account", value_name = "ID")]
    pub account: Option<String>,
}

/// `tern accounts` arguments.
#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountsArgs {
    /// Action: list (default), add, logout, use, failover, reset-cooldown or
    /// remove.
    #[command(subcommand)]
    pub command: Option<AccountsCommand>,
}

/// `tern accounts` subcommands.
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum AccountsCommand {
    /// List configured accounts grouped by provider (default).
    List(AccountsListArgs),
    /// Add an API account.
    Add(AccountsAddArgs),
    /// Log out one account (or the provider's active account).
    Logout(AccountsLogoutArgs),
    /// Make an account the sticky active account for its provider.
    Use(AccountsUseArgs),
    /// Enable or disable automatic failover for a provider.
    Failover(AccountsFailoverArgs),
    /// Clear an account's cooldown.
    ResetCooldown(AccountsResetCooldownArgs),
    /// Remove a stored account.
    Remove(AccountsRemoveArgs),
}

/// `tern accounts list` arguments.
#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountsListArgs {
    /// Emit JSON.
    #[arg(long = "json")]
    pub json: bool,
}

/// `tern accounts add` arguments.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct AccountsAddArgs {
    /// Provider name (API preset or local server).
    pub provider: String,
    /// Human-readable account label.
    pub label: String,
    /// API key for hosted providers (read from stdin when piped).
    #[arg(long = "api-key", value_name = "KEY")]
    pub api_key: Option<String>,
    /// Optional base URL override for this account.
    #[arg(long = "base-url", value_name = "URL")]
    pub base_url: Option<String>,
}

/// `tern accounts logout` arguments.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct AccountsLogoutArgs {
    /// Provider name.
    pub provider: String,
    /// Account id or label (defaults to the active account).
    pub account: Option<String>,
    /// Emit JSON.
    #[arg(long = "json")]
    pub json: bool,
}

/// `tern accounts use` arguments.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct AccountsUseArgs {
    /// Provider name.
    pub provider: String,
    /// Account id or label.
    pub account: String,
}

/// `tern accounts failover` arguments.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct AccountsFailoverArgs {
    /// Provider name.
    pub provider: String,
    /// `on` or `off`.
    #[arg(value_name = "STATE", value_enum)]
    pub state: AccountsFailoverState,
}

/// Auto-failover toggle accepted by `tern accounts failover`.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
#[value(rename_all = "lower")]
pub enum AccountsFailoverState {
    /// Automatically switch to the next account.
    On,
    /// Keep using the active account even when it is rate limited.
    Off,
}

/// `tern accounts reset-cooldown` arguments.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct AccountsResetCooldownArgs {
    /// Provider name.
    pub provider: String,
    /// Account id or label.
    pub account: String,
}

/// `tern accounts remove` arguments.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct AccountsRemoveArgs {
    /// Provider name.
    pub provider: String,
    /// Account id or label.
    pub account: String,
}

/// `tern theme` arguments.
#[derive(Args, Debug, Clone)]
pub struct ThemeArgs {
    #[command(subcommand)]
    pub command: Option<ThemeCommand>,
}

/// Theme subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum ThemeCommand {
    /// Show theme files, schema and warnings (default).
    Status(ThemeStatusArgs),
    /// Alias for status.
    Check(ThemeStatusArgs),
    /// Create theme.css from the default template.
    Init(ThemeInitArgs),
    /// Print the global theme.css path.
    Path,
    /// Overwrite theme.css with a fresh template.
    Reset(ThemeResetArgs),
}

/// `tern theme status` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct ThemeStatusArgs {
    /// Emit status as JSON.
    #[arg(long = "json")]
    pub json: bool,
}

/// `tern theme init` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct ThemeInitArgs {
    /// Use the light default palette.
    #[arg(long = "light")]
    pub light: bool,
    /// Act on the project theme (`<workdir>/.tern/theme.css`).
    #[arg(long = "local")]
    pub local: bool,
    /// Overwrite an existing theme.css.
    #[arg(long = "force")]
    pub force: bool,
}

/// `tern theme reset` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct ThemeResetArgs {
    /// Use the light default palette.
    #[arg(long = "light")]
    pub light: bool,
    /// Reset the project theme.
    #[arg(long = "local")]
    pub local: bool,
}

/// `tern skill` arguments.
#[derive(Args, Debug, Clone)]
pub struct SkillArgs {
    #[command(subcommand)]
    pub command: Option<SkillCommand>,
}

/// Skill subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum SkillCommand {
    /// List discovered skills (default).
    List(SkillListArgs),
    /// Install a skill from GitHub, a URL or a local path.
    #[command(visible_aliases = ["add", "pull"])]
    Install(SkillInstallArgs),
    /// Remove an installed skill.
    #[command(visible_aliases = ["rm", "uninstall"])]
    Remove(SkillRemoveArgs),
}

/// `tern skill list` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct SkillListArgs {
    /// Emit JSON.
    #[arg(long = "json")]
    pub json: bool,
}

/// `tern skill install` arguments.
#[derive(Args, Debug, Clone)]
pub struct SkillInstallArgs {
    /// URL, GitHub `owner/repo`, or local path.
    pub source: String,
    /// Install into `./.tern/skills` instead of the global config directory.
    #[arg(long = "local")]
    pub local: bool,
    /// Override the installed skill name.
    #[arg(long = "name", value_name = "NAME")]
    pub name: Option<String>,
}

/// `tern skill remove` arguments.
#[derive(Args, Debug, Clone)]
pub struct SkillRemoveArgs {
    /// Skill name to remove.
    pub name: String,
    /// Remove from `./.tern/skills` instead of the global config directory.
    #[arg(long = "local")]
    pub local: bool,
}

/// `tern plugin` arguments.
#[derive(Args, Debug, Clone)]
pub struct PluginArgs {
    #[command(subcommand)]
    pub command: Option<PluginCommand>,
}

/// Plugin subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum PluginCommand {
    /// List discovered plugins (default).
    List(PluginListArgs),
    /// Scaffold a new plugin.
    #[command(visible_aliases = ["init", "create"])]
    New(PluginNewArgs),
    /// Install a plugin from a local directory or git URL.
    #[command(visible_alias = "add")]
    Install(PluginInstallArgs),
    /// Remove an installed plugin.
    #[command(visible_aliases = ["uninstall", "rm"])]
    Remove(PluginRemoveArgs),
    /// Print the plugin.toml specification.
    #[command(visible_alias = "schema")]
    Guide,
}

/// `tern plugin list` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct PluginListArgs {
    /// Emit JSON.
    #[arg(long = "json")]
    pub json: bool,
}

/// `tern plugin new` arguments.
#[derive(Args, Debug, Clone)]
pub struct PluginNewArgs {
    /// Plugin name.
    pub name: String,
    /// Scaffold into `./.tern/plugins`.
    #[arg(long = "local")]
    pub local: bool,
    /// Plugin description.
    #[arg(long = "description", value_name = "TEXT")]
    pub description: Option<String>,
}

/// `tern plugin install` arguments.
#[derive(Args, Debug, Clone)]
pub struct PluginInstallArgs {
    /// Local directory or git URL.
    pub source: String,
}

/// `tern plugin remove` arguments.
#[derive(Args, Debug, Clone)]
pub struct PluginRemoveArgs {
    /// Plugin name.
    pub name: String,
}

/// `tern trust` / `tern untrust` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct TrustArgs {
    /// `list`, or a workspace path (defaults to the current directory).
    #[arg(value_name = "PATH")]
    pub target: Vec<String>,
}

/// `tern sessions` arguments.
#[derive(Args, Debug, Clone)]
pub struct SessionsArgs {
    #[command(subcommand)]
    pub command: Option<SessionsCommand>,
    /// Emit JSON (list only).
    #[arg(long = "json")]
    pub json: bool,
    /// Include sessions from every workspace (list only).
    #[arg(long = "all")]
    pub all: bool,
}

/// Session management subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum SessionsCommand {
    /// List saved sessions (default).
    List(SessionsListArgs),
    /// Show one session's metadata and transcript summary.
    Show(SessionsShowArgs),
    /// Delete a saved session.
    Delete(SessionsDeleteArgs),
    /// Rename a session.
    Rename(SessionsRenameArgs),
    /// Fork a session into a new transcript.
    Fork(SessionsForkArgs),
    /// Full-text search across saved session transcripts.
    Search(SessionsSearchArgs),
}

/// `tern sessions list` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct SessionsListArgs {
    /// Emit JSON.
    #[arg(long = "json")]
    pub json: bool,
    /// Include sessions from every workspace.
    #[arg(long = "all")]
    pub all: bool,
    /// Case-insensitive substring filter.
    #[arg(long = "query", value_name = "TEXT")]
    pub query: Option<String>,
}

/// `tern sessions show` arguments.
#[derive(Args, Debug, Clone)]
pub struct SessionsShowArgs {
    /// Session id.
    pub id: String,
    /// Emit JSON.
    #[arg(long = "json")]
    pub json: bool,
}

/// `tern sessions delete` arguments.
#[derive(Args, Debug, Clone)]
pub struct SessionsDeleteArgs {
    /// Session id.
    pub id: String,
    /// Skip the confirmation prompt.
    #[arg(short = 'y', long = "yes")]
    pub yes: bool,
}

/// `tern sessions rename` arguments.
#[derive(Args, Debug, Clone)]
pub struct SessionsRenameArgs {
    /// Session id.
    pub id: String,
    /// New display name.
    pub name: String,
}

/// `tern sessions fork` arguments.
#[derive(Args, Debug, Clone)]
pub struct SessionsForkArgs {
    /// Session id.
    pub id: String,
    /// Name for the forked session.
    #[arg(long = "name", value_name = "NAME", default_value = "")]
    pub name: String,
}

/// `tern sessions search` arguments.
#[derive(Args, Debug, Clone)]
pub struct SessionsSearchArgs {
    /// Search terms (all must match).
    pub query: String,
    /// Emit JSON.
    #[arg(long = "json")]
    pub json: bool,
    /// Search sessions from every workspace.
    #[arg(long = "all")]
    pub all: bool,
}

/// `tern memory` arguments.
#[derive(Args, Debug, Clone)]
pub struct MemoryArgs {
    #[command(subcommand)]
    pub command: Option<MemoryCommand>,
    /// Act on the global memory directory instead of the project one.
    #[arg(long = "global", global = true)]
    pub global: bool,
    /// Emit JSON for list/show.
    #[arg(long = "json", global = true)]
    pub json: bool,
}

/// Memory subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum MemoryCommand {
    /// List memories (default).
    List,
    /// Print one memory's contents.
    Show(MemoryShowArgs),
    /// Create or overwrite a memory.
    Add(MemoryAddArgs),
    /// Delete a memory.
    #[command(visible_aliases = ["remove", "delete"])]
    Rm(MemoryRemoveArgs),
}

/// `tern memory show` arguments.
#[derive(Args, Debug, Clone)]
pub struct MemoryShowArgs {
    /// Memory name.
    pub name: String,
}

/// `tern memory add` arguments.
#[derive(Args, Debug, Clone)]
pub struct MemoryAddArgs {
    /// Memory name (`[A-Za-z0-9_-]`).
    pub name: String,
    /// Memory contents.
    pub content: String,
}

/// `tern memory rm` arguments.
#[derive(Args, Debug, Clone)]
pub struct MemoryRemoveArgs {
    /// Memory name.
    pub name: String,
}

/// `tern stats` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct StatsArgs {
    /// Emit the raw AggregateStats JSON.
    #[arg(long = "json")]
    pub json: bool,
}

/// `tern commands` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct CommandsArgs {
    /// Emit JSON.
    #[arg(long = "json")]
    pub json: bool,
}

/// `tern undo` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct UndoArgs {
    /// Number of turns to roll back (default 1).
    #[arg(value_name = "N")]
    pub count: Option<u64>,
}

/// `tern version` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct VersionArgs {
    /// Skip the network update check.
    #[arg(long = "no-check")]
    pub no_check: bool,
}

/// `tern update` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct UpdateArgs {
    /// Optional release channel: `experimental` (pure-Rust preview) or `stable`.
    #[arg(value_name = "CHANNEL")]
    pub channel: Option<String>,
    /// Update to the latest experimental Rust pre-release build.
    #[arg(long = "experimental")]
    pub experimental: bool,
    /// Report whether an update is available without installing it.
    #[arg(long = "check")]
    pub check: bool,
    /// Reinstall the latest release even if already up to date.
    #[arg(long = "force")]
    pub force: bool,
}

/// `tern experimental` arguments.
#[derive(Args, Debug, Clone)]
pub struct ExperimentalArgs {
    /// Experimental subcommand.
    #[command(subcommand)]
    pub action: ExperimentalCommand,
}

/// Subcommands under `tern experimental`.
#[derive(Subcommand, Debug, Clone)]
pub enum ExperimentalCommand {
    /// Install or update to the latest experimental Rust pre-release binary.
    Update(ExperimentalUpdateArgs),
}

/// `tern experimental update` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct ExperimentalUpdateArgs {
    /// Report whether an experimental update is available without installing it.
    #[arg(long = "check")]
    pub check: bool,
    /// Reinstall the latest experimental build even if already up to date.
    #[arg(long = "force")]
    pub force: bool,
}

/// `tern uninstall` arguments.
#[derive(Args, Debug, Clone, Default)]
pub struct UninstallArgs {
    /// Skip the confirmation prompt.
    #[arg(short = 'y', long = "yes")]
    pub yes: bool,
    /// Also remove config and session data.
    #[arg(long = "purge")]
    pub purge: bool,
    /// Alias for --purge.
    #[arg(long = "all")]
    pub all: bool,
    /// Show what would be removed without deleting anything.
    #[arg(long = "dry-run")]
    pub dry_run: bool,
}

impl UninstallArgs {
    /// Whether config and data directories should be removed.
    pub fn purges(&self) -> bool {
        self.purge || self.all
    }
}

/// `tern completions` arguments.
#[derive(Args, Debug, Clone)]
pub struct CompletionsArgs {
    /// Shell to generate a completion script for.
    #[arg(value_name = "SHELL")]
    pub shell: clap_complete::Shell,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("tern").chain(args.iter().copied()))
            .unwrap_or_else(|err| panic!("parse {args:?}: {err}"))
    }

    #[test]
    fn parses_the_full_print_flag_set() {
        let cli = parse(&[
            "-p",
            "hello",
            "--json",
            "-c",
            "--model",
            "deepseek-v4-pro",
            "--provider",
            "deepseek",
            "--base-url",
            "http://localhost:1234/v1",
            "--effort",
            "low",
            "--plan",
            "--max-cost",
            "1.5",
            "--max-agents",
            "2",
            "--max-steps",
            "7",
            "--debug-cache",
        ]);
        assert_eq!(cli.prompt.as_deref(), Some("hello"));
        assert!(cli.json);
        assert!(cli.flags.continue_session);
        assert!(cli.flags.plan);
        assert_eq!(cli.flags.model.as_deref(), Some("deepseek-v4-pro"));
        assert_eq!(cli.flags.provider.as_deref(), Some("deepseek"));
        assert_eq!(
            cli.flags.base_url.as_deref(),
            Some("http://localhost:1234/v1")
        );
        assert_eq!(cli.flags.effort.as_deref(), Some("low"));
        assert_eq!(cli.flags.max_cost, Some(1.5));
        assert_eq!(cli.flags.max_agents, Some(2));
        assert_eq!(cli.flags.max_steps, Some(7));
        assert!(cli.flags.debug_cache);
        assert_eq!(cli.output_format, OutputFormat::Text);
    }

    #[test]
    fn plan_yolo_and_mode_precedence() {
        assert_eq!(
            parse(&["--plan", "--yolo"])
                .flags
                .flag_overrides()
                .permission_mode,
            Some("plan".to_string())
        );
        assert_eq!(
            parse(&["--yolo", "--permission", "ask"])
                .flags
                .flag_overrides()
                .permission_mode,
            Some("yolo".to_string())
        );
        assert_eq!(
            parse(&["--mode", "auto-edit"])
                .flags
                .flag_overrides()
                .permission_mode,
            Some("auto-edit".to_string())
        );
        assert_eq!(
            parse(&["--permission", "ask"])
                .flags
                .flag_overrides()
                .permission_mode,
            Some("ask".to_string())
        );
    }

    #[test]
    fn local_base_url_only_applies_without_explicit_base_url() {
        assert_eq!(
            parse(&["--local"])
                .flags
                .flag_overrides()
                .base_url
                .as_deref(),
            Some(DEFAULT_LOCAL_BASE_URL)
        );
        assert_eq!(
            parse(&["--local", "--base-url", "http://127.0.0.1:9/v1"])
                .flags
                .flag_overrides()
                .base_url
                .as_deref(),
            Some("http://127.0.0.1:9/v1")
        );
    }

    #[test]
    fn parses_subcommands_and_their_flags() {
        assert!(matches!(
            parse(&["serve", "--lan", "--port", "0"]).command,
            Some(Command::Serve(ServeArgs {
                lan: true,
                port: 0,
                ..
            }))
        ));
        assert!(matches!(
            parse(&["doctor", "--json"]).command,
            Some(Command::Doctor(DoctorArgs { json: true }))
        ));
        assert!(matches!(
            parse(&["stats", "--json"]).command,
            Some(Command::Stats(StatsArgs { json: true }))
        ));
        assert!(matches!(
            parse(&["providers"]).command,
            Some(Command::Providers(ProvidersArgs {
                command: None,
                json: false
            }))
        ));
        assert!(matches!(
            parse(&["providers", "list", "--json"]).command,
            Some(Command::Providers(ProvidersArgs {
                command: Some(ProvidersCommand::List),
                json: true
            }))
        ));
        assert!(matches!(
            parse(&[
                "providers",
                "logout",
                "deepseek",
                "--account",
                "work"
            ])
            .command,
            Some(Command::Providers(ProvidersArgs {
                command: Some(ProvidersCommand::Logout(ProvidersLogoutArgs {
                    provider,
                    account: Some(account)
                })),
                ..
            })) if provider == "deepseek" && account == "work"
        ));
        assert!(matches!(
            parse(&["accounts"]).command,
            Some(Command::Accounts(AccountsArgs { command: None }))
        ));
        assert!(matches!(
            parse(&["account", "list", "--json"]).command,
            Some(Command::Accounts(AccountsArgs {
                command: Some(AccountsCommand::List(AccountsListArgs { json: true }))
            }))
        ));
        assert!(matches!(
            parse(&[
                "accounts",
                "add",
                "deepseek",
                "Work",
                "--api-key",
                "sk-test"
            ])
            .command,
            Some(Command::Accounts(AccountsArgs {
                command: Some(AccountsCommand::Add(AccountsAddArgs { .. }))
            }))
        ));
        assert!(matches!(
            parse(&["accounts", "logout", "deepseek", "--json"]).command,
            Some(Command::Accounts(AccountsArgs {
                command: Some(AccountsCommand::Logout(AccountsLogoutArgs {
                    json: true,
                    ..
                }))
            }))
        ));
        assert!(matches!(
            parse(&["accounts", "use", "deepseek", "work"]).command,
            Some(Command::Accounts(AccountsArgs {
                command: Some(AccountsCommand::Use(AccountsUseArgs { .. }))
            }))
        ));
        assert!(matches!(
            parse(&["accounts", "failover", "deepseek", "off"]).command,
            Some(Command::Accounts(AccountsArgs {
                command: Some(AccountsCommand::Failover(AccountsFailoverArgs {
                    state: AccountsFailoverState::Off,
                    ..
                }))
            }))
        ));
        assert!(matches!(
            parse(&["accounts", "reset-cooldown", "deepseek", "personal"]).command,
            Some(Command::Accounts(AccountsArgs {
                command: Some(AccountsCommand::ResetCooldown(
                    AccountsResetCooldownArgs { .. }
                ))
            }))
        ));
        assert!(matches!(
            parse(&["accounts", "remove", "deepseek", "personal"]).command,
            Some(Command::Accounts(AccountsArgs {
                command: Some(AccountsCommand::Remove(AccountsRemoveArgs { .. }))
            }))
        ));
        assert!(matches!(
            parse(&["plugins", "list", "--json"]).command,
            Some(Command::Plugin(PluginArgs {
                command: Some(PluginCommand::List(PluginListArgs { json: true }))
            }))
        ));
        assert!(matches!(
            parse(&["skills", "install", "owner/repo", "--local"]).command,
            Some(Command::Skill(SkillArgs {
                command: Some(SkillCommand::Install(SkillInstallArgs { local: true, .. }))
            }))
        ));
        assert!(matches!(
            parse(&["theme", "init", "--light", "--force"]).command,
            Some(Command::Theme(ThemeArgs {
                command: Some(ThemeCommand::Init(ThemeInitArgs {
                    light: true,
                    force: true,
                    ..
                }))
            }))
        ));
    }

    #[test]
    fn serve_host_precedence() {
        assert_eq!(
            ServeArgs {
                host: "10.0.0.1".into(),
                local_only: true,
                lan: true,
                ..parse_serve(&[])
            }
            .effective_host(),
            "127.0.0.1"
        );
        assert_eq!(
            ServeArgs {
                host: "127.0.0.1".into(),
                local_only: false,
                lan: true,
                ..parse_serve(&[])
            }
            .effective_host(),
            "0.0.0.0"
        );
    }

    fn parse_serve(extra: &[&str]) -> ServeArgs {
        let mut args = vec!["serve"];
        args.extend_from_slice(extra);
        match parse(&args).command {
            Some(Command::Serve(args)) => args,
            other => panic!("expected serve, got {other:?}"),
        }
    }

    #[test]
    fn global_flags_are_accepted_after_subcommands() {
        let cli = parse(&["doctor", "--model", "m", "--work-dir", "/tmp/x"]);
        assert_eq!(cli.flags.model.as_deref(), Some("m"));
        assert_eq!(
            cli.flags.work_dir.as_deref(),
            Some(std::path::Path::new("/tmp/x"))
        );
    }

    #[test]
    fn hidden_super_yolo_parses_without_appearing_in_help() {
        let cli = parse(&["--super-yolo"]);
        assert!(cli.flags.super_yolo);
        assert_eq!(
            cli.flags.flag_overrides().permission_mode,
            Some("yolo".to_string())
        );
        assert_eq!(cli.flags.flag_overrides().sandbox, Some(false));

        let cli = parse(&["--no-sandbox", "--permission", "ask"]);
        assert!(cli.flags.no_sandbox);
        assert_eq!(
            cli.flags.flag_overrides().permission_mode,
            Some("ask".to_string())
        );
        assert_eq!(cli.flags.flag_overrides().sandbox, Some(false));

        let help = Cli::try_parse_from(["tern", "--help"])
            .unwrap_err()
            .to_string();
        assert!(!help.contains("--super-yolo"), "{help}");
        assert!(!help.contains("--no-sandbox"), "{help}");
    }

    #[test]
    fn parses_sessions_search_and_memory_subcommands() {
        assert!(matches!(
            parse(&["sessions", "search", "needle", "--json"]).command,
            Some(Command::Sessions(SessionsArgs {
                command: Some(SessionsCommand::Search(SessionsSearchArgs {
                    json: true,
                    ..
                })),
                ..
            }))
        ));
        assert!(matches!(
            parse(&["memory"]).command,
            Some(Command::Memory(MemoryArgs { command: None, .. }))
        ));
        assert!(matches!(
            parse(&["memory", "add", "note", "hello", "--global"]).command,
            Some(Command::Memory(MemoryArgs {
                command: Some(MemoryCommand::Add(MemoryAddArgs { .. })),
                global: true,
                ..
            }))
        ));
        assert!(matches!(
            parse(&["memory", "rm", "note"]).command,
            Some(Command::Memory(MemoryArgs {
                command: Some(MemoryCommand::Rm(MemoryRemoveArgs { .. })),
                ..
            }))
        ));
    }

    #[test]
    fn parses_completions_for_every_supported_shell() {
        for shell in [
            clap_complete::Shell::Bash,
            clap_complete::Shell::Zsh,
            clap_complete::Shell::Fish,
            clap_complete::Shell::PowerShell,
        ] {
            let cli = parse(&["completions", &shell.to_string()]);
            match cli.command {
                Some(Command::Completions(args)) => assert_eq!(args.shell, shell),
                other => panic!("expected completions, got {other:?}"),
            }
        }
    }

    #[test]
    fn completions_accepts_the_completion_alias() {
        assert!(matches!(
            parse(&["completion", "bash"]).command,
            Some(Command::Completions(CompletionsArgs {
                shell: clap_complete::Shell::Bash
            }))
        ));
    }

    #[test]
    fn completions_requires_a_shell() {
        assert!(Cli::try_parse_from(["tern", "completions"]).is_err());
    }
}
