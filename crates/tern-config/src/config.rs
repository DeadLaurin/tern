//! Layered configuration.
//!
//! [`load`] resolves the effective [`Config`] in strict precedence order:
//!
//! ```text
//! defaults < global config.toml < project .tern/config.toml < TERN_* env < flags
//! ```
//!
//! An untrusted project config may only set the non-sensitive allowlist in
//! `ProjectSafeConfig`; see `decode_project_into`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::credentials::load_api_key_for_provider_with;
use crate::env::{Environment, ProcessEnvironment, non_empty_var};
use crate::paths::config_dir_with;
use crate::providers::{base_url_matches_preset, infer_provider_from_base_url, lookup_provider};
use crate::trust::is_workspace_trusted_in;
use crate::{ConfigError, Result};
use tern_safepath::{SafePathError, read_workspace_file_capped};

/// Default model name.
pub const DEFAULT_MODEL: &str = "deepseek-flash";
/// Default provider base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
/// Default reasoning effort.
pub const DEFAULT_REASONING_EFFORT: &str = "high";
/// Default permission mode.
pub const DEFAULT_PERMISSION_MODE: &str = "ask";
/// Default web permission.
pub const DEFAULT_WEB_PERMISSION: &str = "ask";
/// Default maximum number of agent steps.
pub const DEFAULT_MAX_STEPS: i64 = 250;
/// Default cost ceiling (0 means unlimited).
pub const DEFAULT_MAX_COST_USD: f64 = 0.0;
/// Default maximum number of parallel agents.
pub const DEFAULT_MAX_AGENTS: i64 = 4;
/// Default maximum sub-agent depth.
pub const DEFAULT_MAX_AGENT_DEPTH: i64 = 1;
/// Default auto-compaction threshold.
pub const DEFAULT_AUTO_COMPACT_THRESHOLD: f64 = 0.78;
/// Default for verbose cache debugging.
pub const DEFAULT_DEBUG_CACHE: bool = false;
/// Default shell (empty means auto-detect).
pub const DEFAULT_SHELL: &str = "";
/// Default search backend.
pub const DEFAULT_SEARCH_BACKEND: &str = "duckduckgo";
/// Whether tool execution is sandboxed by default.
pub const DEFAULT_SANDBOX: bool = true;
/// Default fraction of the cost budget at which a warning is emitted.
pub const DEFAULT_BUDGET_WARN_RATIO: f64 = 0.8;

/// Environment variable overriding [`crate::config_dir`].
pub const ENV_CONFIG_DIR: &str = "TERN_CONFIG_DIR";
/// Environment variable overriding [`crate::data_dir`].
pub const ENV_DATA_DIR: &str = "TERN_DATA_DIR";
/// Environment variable overriding [`Config::model`].
pub const ENV_MODEL: &str = "TERN_MODEL";
/// Environment variable overriding [`Config::base_url`].
pub const ENV_BASE_URL: &str = "TERN_BASE_URL";
/// Environment variable overriding [`Config::reasoning_effort`].
pub const ENV_REASONING_EFFORT: &str = "TERN_REASONING_EFFORT";
/// Environment variable overriding [`Config::permission_mode`].
pub const ENV_PERMISSION_MODE: &str = "TERN_PERMISSION_MODE";
/// Environment variable overriding [`Config::web_permission`].
pub const ENV_WEB_PERMISSION: &str = "TERN_WEB_PERMISSION";
/// Environment variable overriding [`Config::max_steps`].
pub const ENV_MAX_STEPS: &str = "TERN_MAX_STEPS";
/// Environment variable overriding [`Config::max_cost_usd`].
pub const ENV_MAX_COST_USD: &str = "TERN_MAX_COST_USD";
/// Environment variable overriding [`Config::max_agents`].
pub const ENV_MAX_AGENTS: &str = "TERN_MAX_AGENTS";
/// Environment variable overriding [`Config::max_agent_depth`].
pub const ENV_MAX_AGENT_DEPTH: &str = "TERN_MAX_AGENT_DEPTH";
/// Environment variable overriding [`Config::auto_compact_threshold`].
pub const ENV_AUTO_COMPACT_THRESHOLD: &str = "TERN_AUTO_COMPACT_THRESHOLD";
/// Environment variable overriding [`Config::debug_cache`].
pub const ENV_DEBUG_CACHE: &str = "TERN_DEBUG_CACHE";
/// Environment variable overriding [`Config::shell`].
pub const ENV_SHELL: &str = "TERN_SHELL";
/// Environment variable overriding [`Config::search_backend`].
pub const ENV_SEARCH_BACKEND: &str = "TERN_SEARCH_BACKEND";
/// Environment variable overriding [`Config::search_endpoint`].
pub const ENV_SEARCH_ENDPOINT: &str = "TERN_SEARCH_ENDPOINT";
/// Environment variable overriding [`Config::sandbox`].
pub const ENV_SANDBOX: &str = "TERN_SANDBOX";
/// Environment variable overriding [`Config::budget_warn_ratio`].
pub const ENV_BUDGET_WARN_RATIO: &str = "TERN_BUDGET_WARN_RATIO";
/// Environment variable selecting the provider.
pub const ENV_PROVIDER: &str = "TERN_PROVIDER";
/// Generic API key fallback for any provider.
pub const ENV_GENERIC_API_KEY: &str = "TERN_API_KEY";
/// DeepSeek API key, checked before `credentials.toml`.
pub const ENV_API_KEY: &str = "DEEPSEEK_API_KEY";

/// Accepted values for [`Config::reasoning_effort`].
pub const VALID_REASONING_EFFORTS: &[&str] = &["none", "low", "high", "max"];
/// Accepted values for [`Config::permission_mode`].
pub const VALID_PERMISSION_MODES: &[&str] = &["ask", "auto-edit", "yolo", "plan"];
/// Accepted values for [`Config::web_permission`].
pub const VALID_WEB_PERMISSIONS: &[&str] = &["ask", "allow", "deny"];
/// Accepted values for [`Config::search_backend`].
pub const VALID_SEARCH_BACKENDS: &[&str] = &["brave", "tavily", "searxng", "duckduckgo"];

/// Maximum size of a project `.tern/config.toml` that will be read.
pub const PROJECT_CONFIG_MAX_BYTES: u64 = 256 * 1024;

/// Token prices in USD per million tokens plus the model's context limits.
///
/// Off-peak and peak prices are kept separately because some providers (notably
/// DeepSeek) discount off-peak usage.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelPricing {
    /// Model context window in tokens.
    pub context_window: i64,
    /// Maximum output tokens per request.
    pub max_output: i64,
    /// Whether the model accepts image input.
    pub supports_vision: bool,
    /// Off-peak USD per million cached input tokens.
    pub off_peak_cache_hit_per_m: f64,
    /// Off-peak USD per million uncached input tokens.
    pub off_peak_cache_miss_per_m: f64,
    /// Off-peak USD per million output tokens.
    pub off_peak_output_per_m: f64,
    /// Peak USD per million cached input tokens.
    pub peak_cache_hit_per_m: f64,
    /// Peak USD per million uncached input tokens.
    pub peak_cache_miss_per_m: f64,
    /// Peak USD per million output tokens.
    pub peak_output_per_m: f64,
}

/// Tern's effective configuration.
///
/// The API key is never serialized and never printed: `Debug` and
/// [`Config::format_effective`] redact it to `[set]` / `[not set]`.
///
/// Deserializing a partial TOML document fills absent fields from
/// [`Config::default`]; [`load`] uses its own layered merge instead.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Selected provider preset name (`deepseek`, `openrouter`, `custom`, ...).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub provider: String,
    /// Selected model name.
    pub model: String,
    /// OpenAI-compatible API base URL.
    pub base_url: String,
    /// Reasoning effort (`none`, `low`, `high`, `max`).
    pub reasoning_effort: String,
    /// Tool permission mode (`ask`, `auto-edit`, `yolo`, `plan`).
    pub permission_mode: String,
    /// Web access permission (`ask`, `allow`, `deny`).
    pub web_permission: String,
    /// Maximum agent steps per turn.
    pub max_steps: i64,
    /// Maximum session cost in USD (0 means unlimited).
    pub max_cost_usd: f64,
    /// Maximum number of parallel agents.
    pub max_agents: i64,
    /// Maximum sub-agent depth.
    pub max_agent_depth: i64,
    /// Fraction of the context window that triggers auto-compaction.
    pub auto_compact_threshold: f64,
    /// Verbose cache debugging.
    pub debug_cache: bool,
    /// Shell used for tool execution (empty means auto-detect).
    pub shell: String,
    /// Search backend (`brave`, `tavily`, `searxng`, `duckduckgo`).
    pub search_backend: String,
    /// Custom search endpoint.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub search_endpoint: String,
    /// Whether tool execution runs inside a sandbox. Defaults to `true`.
    #[serde(default = "default_sandbox")]
    pub sandbox: bool,
    /// Fraction of the cost budget at which a warning is emitted, in `[0, 1]`.
    #[serde(default = "default_budget_warn_ratio")]
    pub budget_warn_ratio: f64,
    /// Per-model pricing table.
    pub pricing: BTreeMap<String, ModelPricing>,
    /// Resolved API key. Never serialized or printed unredacted.
    #[serde(skip)]
    pub api_key: String,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let api_key = if self.api_key.trim().is_empty() {
            "[not set]"
        } else {
            "[set]"
        };
        f.debug_struct("Config")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("permission_mode", &self.permission_mode)
            .field("web_permission", &self.web_permission)
            .field("max_steps", &self.max_steps)
            .field("max_cost_usd", &self.max_cost_usd)
            .field("max_agents", &self.max_agents)
            .field("max_agent_depth", &self.max_agent_depth)
            .field("auto_compact_threshold", &self.auto_compact_threshold)
            .field("debug_cache", &self.debug_cache)
            .field("shell", &self.shell)
            .field("search_backend", &self.search_backend)
            .field("search_endpoint", &self.search_endpoint)
            .field("sandbox", &self.sandbox)
            .field("budget_warn_ratio", &self.budget_warn_ratio)
            .field("pricing", &self.pricing)
            .field("api_key", &api_key)
            .finish()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: infer_provider_from_base_url(DEFAULT_BASE_URL).to_string(),
            model: DEFAULT_MODEL.to_string(),
            base_url: DEFAULT_BASE_URL.to_string(),
            reasoning_effort: DEFAULT_REASONING_EFFORT.to_string(),
            permission_mode: DEFAULT_PERMISSION_MODE.to_string(),
            web_permission: DEFAULT_WEB_PERMISSION.to_string(),
            max_steps: DEFAULT_MAX_STEPS,
            max_cost_usd: DEFAULT_MAX_COST_USD,
            max_agents: DEFAULT_MAX_AGENTS,
            max_agent_depth: DEFAULT_MAX_AGENT_DEPTH,
            auto_compact_threshold: DEFAULT_AUTO_COMPACT_THRESHOLD,
            debug_cache: DEFAULT_DEBUG_CACHE,
            shell: DEFAULT_SHELL.to_string(),
            search_backend: DEFAULT_SEARCH_BACKEND.to_string(),
            search_endpoint: String::new(),
            sandbox: DEFAULT_SANDBOX,
            budget_warn_ratio: DEFAULT_BUDGET_WARN_RATIO,
            pricing: default_pricing(),
            api_key: String::new(),
        }
    }
}

/// Returns a fresh copy of the built-in pricing table.
///
/// A new map is returned on every call so callers can mutate their config
/// safely.
pub fn default_pricing() -> BTreeMap<String, ModelPricing> {
    let mut pricing = BTreeMap::new();
    pricing.insert(
        "deepseek-flash".to_string(),
        ModelPricing {
            context_window: 1_000_000,
            max_output: 384_000,
            supports_vision: true,
            off_peak_cache_hit_per_m: 0.003,
            off_peak_cache_miss_per_m: 0.15,
            off_peak_output_per_m: 0.60,
            peak_cache_hit_per_m: 0.006,
            peak_cache_miss_per_m: 0.30,
            peak_output_per_m: 1.20,
        },
    );
    pricing.insert(
        "deepseek-v4-pro".to_string(),
        ModelPricing {
            context_window: 1_000_000,
            max_output: 384_000,
            supports_vision: false,
            off_peak_cache_hit_per_m: 0.022,
            off_peak_cache_miss_per_m: 0.66,
            off_peak_output_per_m: 1.98,
            peak_cache_hit_per_m: 0.044,
            peak_cache_miss_per_m: 1.32,
            peak_output_per_m: 3.96,
        },
    );
    pricing
}

/// Controls [`load`].
#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    /// Directory used to find `<workdir>/.tern/config.toml`. Defaults to the
    /// current working directory.
    pub work_dir: Option<PathBuf>,
    /// Overrides the global config directory. When unset, [`crate::config_dir`]
    /// is used. Useful in tests.
    pub config_dir: Option<PathBuf>,
    /// Highest-precedence overrides, normally parsed from CLI flags.
    pub flags: FlagOverrides,
}

impl LoadOptions {
    /// Creates options that use the current directory and default config dir.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the working directory.
    pub fn with_work_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.work_dir = Some(dir.into());
        self
    }

    /// Sets the global config directory.
    pub fn with_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config_dir = Some(dir.into());
        self
    }

    /// Sets the CLI flag overrides.
    pub fn with_flags(mut self, flags: FlagOverrides) -> Self {
        self.flags = flags;
        self
    }
}

/// Mirrors [`Config`] for CLI flags. Each `Some` field overrides the value
/// resolved from lower-precedence layers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FlagOverrides {
    /// Overrides [`Config::provider`].
    pub provider: Option<String>,
    /// Overrides [`Config::model`].
    pub model: Option<String>,
    /// Overrides [`Config::base_url`].
    pub base_url: Option<String>,
    /// Overrides [`Config::reasoning_effort`].
    pub reasoning_effort: Option<String>,
    /// Overrides [`Config::permission_mode`].
    pub permission_mode: Option<String>,
    /// Overrides [`Config::web_permission`].
    pub web_permission: Option<String>,
    /// Overrides [`Config::max_steps`].
    pub max_steps: Option<i64>,
    /// Overrides [`Config::max_cost_usd`].
    pub max_cost_usd: Option<f64>,
    /// Overrides [`Config::max_agents`].
    pub max_agents: Option<i64>,
    /// Overrides [`Config::max_agent_depth`].
    pub max_agent_depth: Option<i64>,
    /// Overrides [`Config::auto_compact_threshold`].
    pub auto_compact_threshold: Option<f64>,
    /// Overrides [`Config::debug_cache`].
    pub debug_cache: Option<bool>,
    /// Overrides [`Config::shell`].
    pub shell: Option<String>,
    /// Overrides [`Config::search_backend`].
    pub search_backend: Option<String>,
    /// Overrides [`Config::search_endpoint`].
    pub search_endpoint: Option<String>,
    /// Overrides [`Config::sandbox`].
    pub sandbox: Option<bool>,
}

/// Resolves the effective configuration from the process environment.
pub fn load(opts: &LoadOptions) -> Result<Config> {
    load_with(opts, &ProcessEnvironment)
}

/// Resolves the effective configuration using an explicit environment.
pub fn load_with(opts: &LoadOptions, env: &dyn Environment) -> Result<Config> {
    let work_dir = match opts.work_dir.as_deref() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => std::env::current_dir()
            .map_err(|err| ConfigError::io("determine working directory", err))?,
    };

    let config_dir = match opts.config_dir.as_deref() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => config_dir_with(env)?,
    };

    let mut config = Config::default();

    // Track the precedence of explicit provider and base URL overrides so
    // provider presets only fill in values that were not deliberately set by a
    // user-facing layer with at least as much authority.
    let mut provider_precedence = 0u8;
    let mut base_url_precedence = 0u8;

    // Pricing defaults < pricing.toml < global config.toml < project config.toml.
    merge_pricing_file(&config_dir.join("pricing.toml"), &mut config.pricing)?;

    let global_path = config_dir.join("config.toml");
    let project_path = work_dir.join(".tern").join("config.toml");
    let global_raw = read_raw_config(&global_path);

    // Project configuration can execute code, change network endpoints, and
    // weaken security settings. It is therefore only honoured for workspaces the
    // user has explicitly trusted, and only while its manifest is unchanged.
    let trusted_workspace = is_workspace_trusted_in(&config_dir, &work_dir).unwrap_or(false);
    let project_raw = if trusted_workspace {
        read_project_raw_config(&work_dir, &project_path)
    } else {
        RawConfig::default()
    };

    if global_raw.provider.is_some() {
        provider_precedence = 1;
    }
    if project_raw.provider.is_some() {
        provider_precedence = 2;
    }
    if global_raw.base_url.is_some() {
        base_url_precedence = 1;
    }
    if project_raw.base_url.is_some() {
        base_url_precedence = 2;
    }

    decode_into(&mut config, &global_path)?;
    decode_project_into(&mut config, &work_dir, &project_path, !trusted_workspace)?;

    if non_empty_var(env, ENV_PROVIDER).is_some() {
        provider_precedence = 3;
    }
    if non_empty_var(env, ENV_BASE_URL).is_some() {
        base_url_precedence = 3;
    }
    apply_env(&mut config, env)?;

    if opts.flags.provider.is_some() {
        provider_precedence = 4;
    }
    if opts.flags.base_url.is_some() {
        base_url_precedence = 4;
    }
    apply_flags(&mut config, &opts.flags);

    if provider_precedence == 0 || config.provider.trim().is_empty() {
        config.provider = infer_provider_from_base_url(&config.base_url).to_string();
    }
    if let Some(preset) = lookup_provider(&config.provider) {
        if base_url_precedence == 0 || base_url_precedence < provider_precedence {
            config.base_url = preset.base_url.to_string();
        }
        if config.model == DEFAULT_MODEL && preset.name != "deepseek" {
            config.model = preset.default_model.to_string();
        }
    }

    // Never attach a provider's environment/stored credentials to a custom or
    // look-alike host. Presets own their keys; a base URL that does not match
    // the preset's canonical host must not receive them.
    let key = match lookup_provider(&config.provider) {
        // Local providers never use an API key, even if an unrelated key
        // happens to be present in the environment or store.
        Some(preset) if !preset.requires_key => String::new(),
        Some(preset) if !base_url_matches_preset(preset.name, &config.base_url) => String::new(),
        _ => load_api_key_for_provider_with(env, &config_dir, &config.provider)?,
    };
    config.api_key = key;

    config.budget_warn_ratio = clamp_budget_warn_ratio(config.budget_warn_ratio);

    config.validate()?;
    Ok(config)
}

#[derive(Debug, Default, Deserialize)]
struct RawConfig {
    provider: Option<String>,
    base_url: Option<String>,
}

/// Returns the layer-sensitive fields defined in `path`. Missing or malformed
/// files yield a default (empty) value; [`decode_into`] reports real errors
/// later.
fn read_raw_config(path: &Path) -> RawConfig {
    let Ok(data) = std::fs::read(path) else {
        return RawConfig::default();
    };
    let Ok(text) = std::str::from_utf8(&data) else {
        return RawConfig::default();
    };
    toml::from_str(text).unwrap_or_default()
}

/// [`read_raw_config`] for an (already trusted) workspace project config.
///
/// Refuses escaping symlinks and non-regular files so a swapped symlink cannot
/// influence precedence.
fn read_project_raw_config(work_dir: &Path, path: &Path) -> RawConfig {
    let Ok((data, _)) =
        read_workspace_file_capped(work_dir, path, PROJECT_CONFIG_MAX_BYTES, false, false)
    else {
        return RawConfig::default();
    };
    let Ok(text) = std::str::from_utf8(&data) else {
        return RawConfig::default();
    };
    toml::from_str(text).unwrap_or_default()
}

/// Fields of a config file. Every field is optional so absent keys leave the
/// lower-precedence value untouched.
#[derive(Debug, Default, Deserialize)]
struct PartialConfig {
    provider: Option<String>,
    model: Option<String>,
    base_url: Option<String>,
    reasoning_effort: Option<String>,
    permission_mode: Option<String>,
    web_permission: Option<String>,
    max_steps: Option<i64>,
    max_cost_usd: Option<f64>,
    max_agents: Option<i64>,
    max_agent_depth: Option<i64>,
    auto_compact_threshold: Option<f64>,
    debug_cache: Option<bool>,
    shell: Option<String>,
    search_backend: Option<String>,
    search_endpoint: Option<String>,
    sandbox: Option<bool>,
    budget_warn_ratio: Option<f64>,
    pricing: Option<BTreeMap<String, ModelPricing>>,
}

macro_rules! merge_fields {
    ($target:expr, $source:expr, $($field:ident),+ $(,)?) => {
        $(
            if let Some(value) = $source.$field.as_ref() {
                $target.$field = value.clone();
            }
        )+
    };
}

impl PartialConfig {
    fn apply(self, config: &mut Config) {
        merge_fields!(
            config,
            self,
            provider,
            model,
            base_url,
            reasoning_effort,
            permission_mode,
            web_permission,
            max_steps,
            max_cost_usd,
            max_agents,
            max_agent_depth,
            auto_compact_threshold,
            debug_cache,
            shell,
            search_backend,
            search_endpoint,
            sandbox,
            budget_warn_ratio,
        );
        if let Some(pricing) = self.pricing {
            for (model, entry) in pricing {
                config.pricing.insert(model, entry);
            }
        }
    }
}

/// Decodes a TOML file into `config`, leaving fields absent from the file
/// untouched. A missing file is not an error.
fn decode_into(config: &mut Config, path: &Path) -> Result<()> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let partial: PartialConfig = parse_toml(path, &data)?;
    partial.apply(config);
    Ok(())
}

/// The allowlist of non-sensitive fields an untrusted project
/// `.tern/config.toml` may set. Network, credential, execution, and security
/// fields are deliberately absent.
#[derive(Debug, Default, Deserialize)]
struct ProjectSafeConfig {
    model: Option<String>,
    reasoning_effort: Option<String>,
    max_steps: Option<i64>,
    max_agents: Option<i64>,
    max_agent_depth: Option<i64>,
    auto_compact_threshold: Option<f64>,
    debug_cache: Option<bool>,
}

impl ProjectSafeConfig {
    fn apply(self, config: &mut Config) {
        merge_fields!(
            config,
            self,
            model,
            reasoning_effort,
            max_steps,
            max_agents,
            max_agent_depth,
            auto_compact_threshold,
            debug_cache,
        );
    }
}

/// Reads a project config through the workspace-safe reader (rejecting escaping
/// symlinks, non-regular files, and oversized files) and applies either the full
/// config (`restricted == false`) or only the safe allowlist.
fn decode_project_into(
    config: &mut Config,
    work_dir: &Path,
    path: &Path,
    restricted: bool,
) -> Result<()> {
    let data =
        match read_workspace_file_capped(work_dir, path, PROJECT_CONFIG_MAX_BYTES, false, false) {
            Ok((data, _)) => data,
            Err(err) => {
                if is_missing(&err) {
                    return Ok(());
                }
                if restricted && is_unsafe_read(&err) {
                    // Untrusted project config that is unsafe to read is ignored.
                    return Ok(());
                }
                if matches!(
                    err,
                    SafePathError::OutsideWorkspace(_) | SafePathError::SymlinkEscape(_)
                ) {
                    // Even for a trusted workspace, an escaping config symlink is
                    // ignored.
                    return Ok(());
                }
                return Err(ConfigError::message(format!(
                    "read {}: {err}",
                    path.display()
                )));
            }
        };

    if restricted {
        // A malformed untrusted project config is ignored rather than aborting
        // startup, matching how unsafe-file reads are handled. Only the user's
        // global config and trusted workspaces may fail loudly.
        if let Ok(safe) = parse_toml::<ProjectSafeConfig>(path, &data) {
            safe.apply(config);
        }
    } else {
        let partial: PartialConfig = parse_toml(path, &data)?;
        partial.apply(config);
    }
    Ok(())
}

fn parse_toml<T: serde::de::DeserializeOwned>(path: &Path, data: &[u8]) -> Result<T> {
    let text = std::str::from_utf8(data).map_err(|err| {
        ConfigError::message(format!("decode {}: invalid UTF-8: {err}", path.display()))
    })?;
    toml::from_str(text).map_err(|source| ConfigError::DecodeToml {
        path: path.to_path_buf(),
        source,
    })
}

fn is_missing(err: &SafePathError) -> bool {
    matches!(err, SafePathError::Io(io) if io.kind() == std::io::ErrorKind::NotFound)
}

fn is_unsafe_read(err: &SafePathError) -> bool {
    matches!(
        err,
        SafePathError::OutsideWorkspace(_)
            | SafePathError::SymlinkEscape(_)
            | SafePathError::NotRegularFile(_)
            | SafePathError::FileTooLarge(_)
    )
}

/// Loads an optional `pricing.toml`. Both layouts are supported:
///
/// ```toml
/// [pricing.deepseek-flash]
/// ```
///
/// and
///
/// ```toml
/// [deepseek-flash]
/// ```
///
/// Entries merge into `dst`, replacing entries with the same model name.
fn merge_pricing_file(path: &Path, dst: &mut BTreeMap<String, ModelPricing>) -> Result<()> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let table: toml::Table = parse_toml(path, &data)?;

    #[derive(Deserialize)]
    struct Wrapped {
        pricing: BTreeMap<String, ModelPricing>,
    }

    if let Some(toml::Value::Table(_)) = table.get("pricing") {
        let wrapped: Wrapped =
            table
                .clone()
                .try_into()
                .map_err(|source| ConfigError::DecodeToml {
                    path: path.to_path_buf(),
                    source,
                })?;
        if !wrapped.pricing.is_empty() {
            for (model, entry) in wrapped.pricing {
                dst.insert(model, entry);
            }
            return Ok(());
        }
    }

    let direct: BTreeMap<String, ModelPricing> =
        table.try_into().map_err(|source| ConfigError::DecodeToml {
            path: path.to_path_buf(),
            source,
        })?;
    for (model, entry) in direct {
        dst.insert(model, entry);
    }
    Ok(())
}

fn apply_env(config: &mut Config, env: &dyn Environment) -> Result<()> {
    set_string_from_env(&mut config.provider, env, ENV_PROVIDER);
    set_string_from_env(&mut config.model, env, ENV_MODEL);
    set_string_from_env(&mut config.base_url, env, ENV_BASE_URL);
    set_string_from_env(&mut config.reasoning_effort, env, ENV_REASONING_EFFORT);
    set_string_from_env(&mut config.permission_mode, env, ENV_PERMISSION_MODE);
    set_string_from_env(&mut config.web_permission, env, ENV_WEB_PERMISSION);
    set_string_from_env(&mut config.shell, env, ENV_SHELL);
    set_string_from_env(&mut config.search_backend, env, ENV_SEARCH_BACKEND);
    set_string_from_env(&mut config.search_endpoint, env, ENV_SEARCH_ENDPOINT);

    set_bool_from_env(&mut config.sandbox, env, ENV_SANDBOX)?;
    set_i64_from_env(&mut config.max_steps, env, ENV_MAX_STEPS)?;
    set_i64_from_env(&mut config.max_agents, env, ENV_MAX_AGENTS)?;
    set_i64_from_env(&mut config.max_agent_depth, env, ENV_MAX_AGENT_DEPTH)?;
    set_f64_from_env(&mut config.max_cost_usd, env, ENV_MAX_COST_USD)?;
    set_f64_from_env(
        &mut config.auto_compact_threshold,
        env,
        ENV_AUTO_COMPACT_THRESHOLD,
    )?;
    set_f64_from_env(&mut config.budget_warn_ratio, env, ENV_BUDGET_WARN_RATIO)?;
    set_bool_from_env(&mut config.debug_cache, env, ENV_DEBUG_CACHE)?;
    Ok(())
}

fn set_string_from_env(dst: &mut String, env: &dyn Environment, key: &str) {
    if let Some(value) = non_empty_var(env, key) {
        *dst = value;
    }
}

fn set_i64_from_env(dst: &mut i64, env: &dyn Environment, key: &str) -> Result<()> {
    let Some(value) = non_empty_var(env, key) else {
        return Ok(());
    };
    let parsed = value.parse::<i64>().map_err(|err| {
        ConfigError::message(format!(
            "invalid {key} ({}={value:?}): expected integer: {err}",
            env_field_name(key)
        ))
    })?;
    *dst = parsed;
    Ok(())
}

fn set_f64_from_env(dst: &mut f64, env: &dyn Environment, key: &str) -> Result<()> {
    let Some(value) = non_empty_var(env, key) else {
        return Ok(());
    };
    let parsed = value.parse::<f64>().map_err(|err| {
        ConfigError::message(format!(
            "invalid {key} ({}={value:?}): expected number: {err}",
            env_field_name(key)
        ))
    })?;
    *dst = parsed;
    Ok(())
}

fn set_bool_from_env(dst: &mut bool, env: &dyn Environment, key: &str) -> Result<()> {
    let Some(value) = non_empty_var(env, key) else {
        return Ok(());
    };
    let parsed = parse_bool(&value).ok_or_else(|| {
        ConfigError::message(format!(
            "invalid {key} ({}={value:?}): expected boolean",
            env_field_name(key)
        ))
    })?;
    *dst = parsed;
    Ok(())
}

/// Parses booleans the same way Go's `strconv.ParseBool` does.
fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// Maps `TERN_MAX_STEPS` to `max_steps` for error messages.
fn env_field_name(key: &str) -> String {
    key.strip_prefix("TERN_")
        .unwrap_or(key)
        .to_ascii_lowercase()
}

fn apply_flags(config: &mut Config, flags: &FlagOverrides) {
    merge_fields!(
        config,
        flags,
        provider,
        model,
        base_url,
        reasoning_effort,
        permission_mode,
        web_permission,
        max_steps,
        max_cost_usd,
        max_agents,
        max_agent_depth,
        auto_compact_threshold,
        debug_cache,
        shell,
        search_backend,
        search_endpoint,
        sandbox,
    );
}

impl Config {
    /// Checks enum fields and numeric ranges. Call this after all layers have
    /// been merged.
    pub fn validate(&self) -> Result<()> {
        if self.model.trim().is_empty() {
            return Err(ConfigError::message("model must not be empty"));
        }
        if self.base_url.trim().is_empty() {
            return Err(ConfigError::message("base_url must not be empty"));
        }
        validate_enum(
            "reasoning_effort",
            &self.reasoning_effort,
            VALID_REASONING_EFFORTS,
        )?;
        validate_enum(
            "permission_mode",
            &self.permission_mode,
            VALID_PERMISSION_MODES,
        )?;
        validate_enum(
            "web_permission",
            &self.web_permission,
            VALID_WEB_PERMISSIONS,
        )?;
        validate_enum(
            "search_backend",
            &self.search_backend,
            VALID_SEARCH_BACKENDS,
        )?;

        if self.max_steps <= 0 {
            return Err(ConfigError::message(format!(
                "max_steps must be greater than 0, got {}",
                self.max_steps
            )));
        }
        if !self.max_cost_usd.is_finite() {
            return Err(ConfigError::message(format!(
                "max_cost_usd must be a finite number, got {}",
                format_number(self.max_cost_usd)
            )));
        }
        if self.max_cost_usd < 0.0 {
            return Err(ConfigError::message(format!(
                "max_cost_usd must not be negative, got {}",
                format_number(self.max_cost_usd)
            )));
        }
        if self.max_agents < 1 {
            return Err(ConfigError::message(format!(
                "max_agents must be at least 1, got {}",
                self.max_agents
            )));
        }
        if self.max_agent_depth < 0 {
            return Err(ConfigError::message(format!(
                "max_agent_depth must not be negative, got {}",
                self.max_agent_depth
            )));
        }
        if !self.auto_compact_threshold.is_finite() {
            return Err(ConfigError::message(format!(
                "auto_compact_threshold must be a finite number, got {}",
                format_number(self.auto_compact_threshold)
            )));
        }
        if self.auto_compact_threshold <= 0.0 || self.auto_compact_threshold > 1.0 {
            return Err(ConfigError::message(format!(
                "auto_compact_threshold must be in (0, 1], got {}",
                format_number(self.auto_compact_threshold)
            )));
        }
        if !self.budget_warn_ratio.is_finite()
            || self.budget_warn_ratio < 0.0
            || self.budget_warn_ratio > 1.0
        {
            return Err(ConfigError::message(format!(
                "budget_warn_ratio must be in [0, 1], got {}",
                format_number(self.budget_warn_ratio)
            )));
        }

        for (model, pricing) in &self.pricing {
            if pricing.context_window < 0 {
                return Err(ConfigError::message(format!(
                    "pricing.{model}.context_window must not be negative, got {}",
                    pricing.context_window
                )));
            }
            if pricing.max_output < 0 {
                return Err(ConfigError::message(format!(
                    "pricing.{model}.max_output must not be negative, got {}",
                    pricing.max_output
                )));
            }
            let rates = [
                ("off_peak_cache_hit_per_m", pricing.off_peak_cache_hit_per_m),
                (
                    "off_peak_cache_miss_per_m",
                    pricing.off_peak_cache_miss_per_m,
                ),
                ("off_peak_output_per_m", pricing.off_peak_output_per_m),
                ("peak_cache_hit_per_m", pricing.peak_cache_hit_per_m),
                ("peak_cache_miss_per_m", pricing.peak_cache_miss_per_m),
                ("peak_output_per_m", pricing.peak_output_per_m),
            ];
            for (name, value) in rates {
                if !value.is_finite() {
                    return Err(ConfigError::message(format!(
                        "pricing.{model}.{name} must be a finite number, got {}",
                        format_number(value)
                    )));
                }
                if value < 0.0 {
                    return Err(ConfigError::message(format!(
                        "pricing.{model}.{name} must not be negative, got {}",
                        format_number(value)
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Returns the default for an absent [`Config::sandbox`].
fn default_sandbox() -> bool {
    DEFAULT_SANDBOX
}

/// Returns the default for an absent [`Config::budget_warn_ratio`].
fn default_budget_warn_ratio() -> f64 {
    DEFAULT_BUDGET_WARN_RATIO
}

/// Clamps a configured budget warning ratio into `[0, 1]`; non-finite values
/// fall back to the default rather than propagating a nonsensical threshold.
fn clamp_budget_warn_ratio(value: f64) -> f64 {
    if value.is_nan() {
        DEFAULT_BUDGET_WARN_RATIO
    } else {
        value.clamp(0.0, 1.0)
    }
}

fn validate_enum(field: &str, value: &str, allowed: &[&str]) -> Result<()> {
    if allowed.contains(&value) {
        return Ok(());
    }
    Err(ConfigError::message(format!(
        "invalid {field} {value:?} (allowed: {})",
        allowed.join(", ")
    )))
}

fn format_number(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_string()
    } else if value.is_infinite() {
        if value.is_sign_positive() {
            "+Inf".to_string()
        } else {
            "-Inf".to_string()
        }
    } else {
        format!("{value}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MapEnvironment;
    use crate::providers::ProviderPreset;
    use crate::test_support::{env, write_file};
    use crate::trust::trust_workspace_in;
    use std::path::Path;
    use tempfile::TempDir;

    fn load_for(
        config_dir: &Path,
        work_dir: &Path,
        environment: &MapEnvironment,
        flags: FlagOverrides,
    ) -> Config {
        load_with(
            &LoadOptions::new()
                .with_config_dir(config_dir)
                .with_work_dir(work_dir)
                .with_flags(flags),
            environment,
        )
        .expect("load config")
    }

    fn load_for_result(
        config_dir: &Path,
        work_dir: &Path,
        environment: &MapEnvironment,
        flags: FlagOverrides,
    ) -> Result<Config> {
        load_with(
            &LoadOptions::new()
                .with_config_dir(config_dir)
                .with_work_dir(work_dir)
                .with_flags(flags),
            environment,
        )
    }

    fn price(peak_output: f64) -> String {
        format!(
            "peak_output_per_m = {peak_output}\n\
             context_window = 111\n\
             max_output = 222\n\
             supports_vision = true\n\
             off_peak_cache_hit_per_m = 1\n\
             off_peak_cache_miss_per_m = 2\n\
             off_peak_output_per_m = 3\n\
             peak_cache_hit_per_m = 4\n\
             peak_cache_miss_per_m = 5\n"
        )
    }

    #[test]
    fn default_config_is_valid_and_matches_defaults() {
        let config = Config::default();
        config.validate().expect("default config must be valid");

        assert_eq!(config.provider, "deepseek");
        assert_eq!(config.model, "deepseek-flash");
        assert_eq!(config.base_url, "https://api.deepseek.com");
        assert_eq!(config.reasoning_effort, "high");
        assert_eq!(config.permission_mode, "ask");
        assert_eq!(config.web_permission, "ask");
        assert_eq!(config.max_steps, 250);
        assert_eq!(config.max_cost_usd, 0.0);
        assert_eq!(config.max_agents, 4);
        assert_eq!(config.max_agent_depth, 1);
        assert_eq!(config.auto_compact_threshold, 0.78);
        assert!(!config.debug_cache);
        assert_eq!(config.shell, "");
        assert_eq!(config.search_backend, "duckduckgo");
        assert_eq!(config.search_endpoint, "");
        assert!(config.sandbox);
        assert_eq!(config.budget_warn_ratio, 0.8);
        assert_eq!(config.api_key, "");

        let flash = config.pricing["deepseek-flash"];
        assert_eq!(flash.context_window, 1_000_000);
        assert_eq!(flash.max_output, 384_000);
        assert!(flash.supports_vision);
        assert_eq!(flash.off_peak_cache_hit_per_m, 0.003);
        assert_eq!(flash.off_peak_cache_miss_per_m, 0.15);
        assert_eq!(flash.off_peak_output_per_m, 0.60);
        assert_eq!(flash.peak_cache_hit_per_m, 0.006);
        assert_eq!(flash.peak_cache_miss_per_m, 0.30);
        assert_eq!(flash.peak_output_per_m, 1.20);

        let pro = config.pricing["deepseek-v4-pro"];
        assert_eq!(pro.context_window, 1_000_000);
        assert_eq!(pro.max_output, 384_000);
        assert!(!pro.supports_vision);
        assert_eq!(pro.off_peak_cache_hit_per_m, 0.022);
        assert_eq!(pro.off_peak_cache_miss_per_m, 0.66);
        assert_eq!(pro.off_peak_output_per_m, 1.98);
        assert_eq!(pro.peak_cache_hit_per_m, 0.044);
        assert_eq!(pro.peak_cache_miss_per_m, 1.32);
        assert_eq!(pro.peak_output_per_m, 3.96);
    }

    #[test]
    fn default_pricing_maps_are_independent() {
        let mut a = Config::default();
        let b = Config::default();
        a.pricing.insert(
            "deepseek-flash".to_string(),
            ModelPricing {
                context_window: 1,
                ..ModelPricing::default()
            },
        );
        assert_eq!(b.pricing["deepseek-flash"].context_window, 1_000_000);
    }

    #[test]
    fn load_defaults_without_files_env_or_flags() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        let got = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert_eq!(got, Config::default());
    }

    #[test]
    fn load_applies_precedence() {
        let global = "model = \"global\"\nmax_steps = 10\n";
        let project = "model = \"project\"\nmax_steps = 20\n";

        struct Case {
            name: &'static str,
            global: Option<&'static str>,
            project: Option<&'static str>,
            env: Vec<(&'static str, &'static str)>,
            flags: FlagOverrides,
            want_model: &'static str,
            want_max_steps: i64,
        }

        let cases = [
            Case {
                name: "built-in defaults",
                global: None,
                project: None,
                env: Vec::new(),
                flags: FlagOverrides::default(),
                want_model: "deepseek-flash",
                want_max_steps: 250,
            },
            Case {
                name: "global over defaults",
                global: Some(global),
                project: None,
                env: Vec::new(),
                flags: FlagOverrides::default(),
                want_model: "global",
                want_max_steps: 10,
            },
            Case {
                name: "project over global",
                global: Some(global),
                project: Some(project),
                env: Vec::new(),
                flags: FlagOverrides::default(),
                want_model: "project",
                want_max_steps: 20,
            },
            Case {
                name: "env over project",
                global: Some(global),
                project: Some(project),
                env: vec![(ENV_MODEL, "env"), (ENV_MAX_STEPS, "30")],
                flags: FlagOverrides::default(),
                want_model: "env",
                want_max_steps: 30,
            },
            Case {
                name: "flags over env",
                global: Some(global),
                project: Some(project),
                env: vec![(ENV_MODEL, "env"), (ENV_MAX_STEPS, "30")],
                flags: FlagOverrides {
                    model: Some("flag".to_string()),
                    max_steps: Some(40),
                    ..FlagOverrides::default()
                },
                want_model: "flag",
                want_max_steps: 40,
            },
        ];

        for case in cases {
            let config_dir = TempDir::new().unwrap();
            let work_dir = TempDir::new().unwrap();
            if let Some(global) = case.global {
                write_file(&config_dir.path().join("config.toml"), global);
            }
            if let Some(project) = case.project {
                write_file(&work_dir.path().join(".tern").join("config.toml"), project);
            }

            let config = load_for(
                config_dir.path(),
                work_dir.path(),
                &env(&case.env),
                case.flags,
            );
            assert_eq!(config.model, case.want_model, "{}", case.name);
            assert_eq!(config.max_steps, case.want_max_steps, "{}", case.name);
            assert_eq!(config.base_url, DEFAULT_BASE_URL, "{}", case.name);
        }
    }

    #[test]
    fn load_resolves_the_config_dir_from_the_environment() {
        let config_dir = TempDir::new().unwrap();
        write_file(
            &config_dir.path().join("config.toml"),
            "model = \"from-env-dir\"\n",
        );
        let work_dir = TempDir::new().unwrap();
        let environment = env(&[(ENV_CONFIG_DIR, config_dir.path().to_str().unwrap())]);

        let config = load_with(
            &LoadOptions::new().with_work_dir(work_dir.path()),
            &environment,
        )
        .unwrap();
        assert_eq!(config.model, "from-env-dir");
    }

    #[test]
    fn load_merges_all_layers() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();

        write_file(
            &config_dir.path().join("config.toml"),
            "base_url = \"https://global.example\"\nmax_agents = 2\nsearch_backend = \"brave\"\n",
        );
        write_file(
            &work_dir.path().join(".tern").join("config.toml"),
            "web_permission = \"deny\"\nmax_agent_depth = 3\nsearch_endpoint = \"https://searx.example\"\n",
        );
        trust_workspace_in(config_dir.path(), work_dir.path()).unwrap();

        let environment = env(&[
            (ENV_REASONING_EFFORT, "max"),
            (ENV_AUTO_COMPACT_THRESHOLD, "0.91"),
            (ENV_DEBUG_CACHE, "true"),
            (ENV_SHELL, "/bin/fish"),
        ]);
        let flags = FlagOverrides {
            model: Some("flag-model".to_string()),
            permission_mode: Some("plan".to_string()),
            max_steps: Some(123),
            max_cost_usd: Some(4.25),
            ..FlagOverrides::default()
        };

        let config = load_for(config_dir.path(), work_dir.path(), &environment, flags);
        assert_eq!(config.model, "flag-model");
        assert_eq!(config.base_url, "https://global.example");
        assert_eq!(config.max_agents, 2);
        assert_eq!(config.search_backend, "brave");
        assert_eq!(config.web_permission, "deny");
        assert_eq!(config.max_agent_depth, 3);
        assert_eq!(config.search_endpoint, "https://searx.example");
        assert_eq!(config.reasoning_effort, "max");
        assert_eq!(config.auto_compact_threshold, 0.91);
        assert!(config.debug_cache);
        assert_eq!(config.shell, "/bin/fish");
        assert_eq!(config.permission_mode, "plan");
        assert_eq!(config.max_steps, 123);
        assert_eq!(config.max_cost_usd, 4.25);
    }

    #[test]
    fn load_applies_every_env_override() {
        let environment = env(&[
            (ENV_MODEL, "env-model"),
            (ENV_BASE_URL, "https://env.example"),
            (ENV_REASONING_EFFORT, "none"),
            (ENV_PERMISSION_MODE, "yolo"),
            (ENV_WEB_PERMISSION, "allow"),
            (ENV_MAX_STEPS, "77"),
            (ENV_MAX_COST_USD, "2.5"),
            (ENV_MAX_AGENTS, "8"),
            (ENV_MAX_AGENT_DEPTH, "2"),
            (ENV_AUTO_COMPACT_THRESHOLD, "0.5"),
            (ENV_DEBUG_CACHE, "1"),
            (ENV_SHELL, "bash"),
            (ENV_SEARCH_BACKEND, "tavily"),
            (ENV_SEARCH_ENDPOINT, "https://tavily.example"),
        ]);
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &environment,
            FlagOverrides::default(),
        );

        assert_eq!(config.model, "env-model");
        assert_eq!(config.base_url, "https://env.example");
        assert_eq!(config.provider, "custom");
        assert_eq!(config.reasoning_effort, "none");
        assert_eq!(config.permission_mode, "yolo");
        assert_eq!(config.web_permission, "allow");
        assert_eq!(config.max_steps, 77);
        assert_eq!(config.max_cost_usd, 2.5);
        assert_eq!(config.max_agents, 8);
        assert_eq!(config.max_agent_depth, 2);
        assert_eq!(config.auto_compact_threshold, 0.5);
        assert!(config.debug_cache);
        assert_eq!(config.shell, "bash");
        assert_eq!(config.search_backend, "tavily");
        assert_eq!(config.search_endpoint, "https://tavily.example");
    }

    #[test]
    fn load_reports_env_parse_errors() {
        let cases = [
            (ENV_MAX_STEPS, "many"),
            (ENV_MAX_AGENTS, "1.5"),
            (ENV_MAX_AGENT_DEPTH, "deep"),
            (ENV_MAX_COST_USD, "expensive"),
            (ENV_AUTO_COMPACT_THRESHOLD, "often"),
            (ENV_DEBUG_CACHE, "sometimes"),
        ];
        for (key, value) in cases {
            let config_dir = TempDir::new().unwrap();
            let work_dir = TempDir::new().unwrap();
            let err = load_for_result(
                config_dir.path(),
                work_dir.path(),
                &env(&[(key, value)]),
                FlagOverrides::default(),
            )
            .expect_err("expected an error");
            assert!(
                err.to_string().contains(key),
                "error {err} does not mention {key}"
            );
        }
    }

    #[test]
    fn pricing_layers_from_pricing_toml_and_config() {
        struct Case {
            name: &'static str,
            pricing_toml: String,
            config_toml: Option<String>,
            want_peak_output: f64,
            want_custom_output: Option<f64>,
        }

        let cases = [
            Case {
                name: "pricing section layout",
                pricing_toml: format!("[pricing.deepseek-flash]\n{}", price(9.0)),
                config_toml: None,
                want_peak_output: 9.0,
                want_custom_output: None,
            },
            Case {
                name: "top-level table layout",
                pricing_toml: format!("[deepseek-flash]\n{}", price(8.0)),
                config_toml: None,
                want_peak_output: 8.0,
                want_custom_output: None,
            },
            Case {
                name: "config.toml overrides pricing.toml",
                pricing_toml: format!(
                    "[pricing.deepseek-flash]\n{}[pricing.custom-model]\n{}",
                    price(9.0),
                    price(7.0)
                ),
                config_toml: Some(format!("[pricing.deepseek-flash]\n{}", price(10.0))),
                want_peak_output: 10.0,
                want_custom_output: Some(7.0),
            },
        ];

        for case in cases {
            let config_dir = TempDir::new().unwrap();
            write_file(&config_dir.path().join("pricing.toml"), &case.pricing_toml);
            if let Some(config_toml) = &case.config_toml {
                write_file(&config_dir.path().join("config.toml"), config_toml);
            }
            let work_dir = TempDir::new().unwrap();
            let config = load_for(
                config_dir.path(),
                work_dir.path(),
                &MapEnvironment::new(),
                FlagOverrides::default(),
            );

            let flash = config.pricing["deepseek-flash"];
            assert_eq!(
                flash.peak_output_per_m, case.want_peak_output,
                "{}",
                case.name
            );
            assert_eq!(flash.context_window, 111, "{}", case.name);
            if let Some(want) = case.want_custom_output {
                assert_eq!(
                    config.pricing["custom-model"].peak_output_per_m, want,
                    "{}",
                    case.name
                );
            }
            // Models not mentioned in the files keep their built-in pricing.
            assert_eq!(
                config.pricing["deepseek-v4-pro"].peak_output_per_m, 3.96,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn validate_rejects_invalid_values() {
        type Mutation = fn(&mut Config);

        let cases: Vec<(&str, Mutation, &str)> = vec![
            (
                "invalid reasoning effort",
                |c| c.reasoning_effort = "turbo".into(),
                "reasoning_effort",
            ),
            (
                "empty reasoning effort",
                |c| c.reasoning_effort = String::new(),
                "reasoning_effort",
            ),
            (
                "invalid permission mode",
                |c| c.permission_mode = "always".into(),
                "permission_mode",
            ),
            (
                "invalid web permission",
                |c| c.web_permission = "maybe".into(),
                "web_permission",
            ),
            (
                "invalid search backend",
                |c| c.search_backend = "google".into(),
                "search_backend",
            ),
            ("empty model", |c| c.model = " ".into(), "model"),
            ("empty base url", |c| c.base_url = String::new(), "base_url"),
            ("zero max steps", |c| c.max_steps = 0, "max_steps"),
            ("negative max steps", |c| c.max_steps = -1, "max_steps"),
            (
                "negative max cost",
                |c| c.max_cost_usd = -0.01,
                "max_cost_usd",
            ),
            ("zero max agents", |c| c.max_agents = 0, "max_agents"),
            (
                "negative max agent depth",
                |c| c.max_agent_depth = -1,
                "max_agent_depth",
            ),
            (
                "zero threshold",
                |c| c.auto_compact_threshold = 0.0,
                "auto_compact_threshold",
            ),
            (
                "threshold above one",
                |c| c.auto_compact_threshold = 1.01,
                "auto_compact_threshold",
            ),
            (
                "negative pricing",
                |c| {
                    c.pricing
                        .get_mut("deepseek-flash")
                        .unwrap()
                        .peak_output_per_m = -1.0;
                },
                "peak_output_per_m",
            ),
            (
                "negative context window",
                |c| {
                    c.pricing.get_mut("deepseek-flash").unwrap().context_window = -1;
                },
                "context_window",
            ),
            (
                "negative max output",
                |c| {
                    c.pricing.get_mut("deepseek-flash").unwrap().max_output = -1;
                },
                "max_output",
            ),
        ];

        for (name, mutate, want) in cases {
            let mut config = Config::default();
            mutate(&mut config);
            let err = config.validate().expect_err("expected a validation error");
            assert!(
                err.to_string().contains(want),
                "{name}: error {err} does not mention {want}"
            );
        }
    }

    #[test]
    fn every_allowed_enum_value_validates() {
        for reasoning in VALID_REASONING_EFFORTS {
            for permission in VALID_PERMISSION_MODES {
                for web in VALID_WEB_PERMISSIONS {
                    for search in VALID_SEARCH_BACKENDS {
                        let config = Config {
                            reasoning_effort: (*reasoning).to_string(),
                            permission_mode: (*permission).to_string(),
                            web_permission: (*web).to_string(),
                            search_backend: (*search).to_string(),
                            ..Config::default()
                        };
                        config.validate().unwrap_or_else(|err| {
                            panic!("{reasoning}/{permission}/{web}/{search}: {err}")
                        });
                    }
                }
            }
        }
    }

    #[test]
    fn load_rejects_invalid_enums() {
        let config_dir = TempDir::new().unwrap();
        write_file(
            &config_dir.path().join("config.toml"),
            "permission_mode = \"always\"\n",
        );
        let work_dir = TempDir::new().unwrap();
        let err = load_for_result(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        )
        .expect_err("expected an error");
        assert!(err.to_string().contains("permission_mode"), "{err}");

        let config_dir = TempDir::new().unwrap();
        let err = load_for_result(
            config_dir.path(),
            work_dir.path(),
            &env(&[(ENV_REASONING_EFFORT, "turbo")]),
            FlagOverrides::default(),
        )
        .expect_err("expected an error");
        assert!(err.to_string().contains("reasoning_effort"), "{err}");

        let err = load_for_result(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides {
                web_permission: Some("maybe".to_string()),
                ..FlagOverrides::default()
            },
        )
        .expect_err("expected an error");
        assert!(err.to_string().contains("web_permission"), "{err}");

        let err = load_for_result(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides {
                search_backend: Some("google".to_string()),
                ..FlagOverrides::default()
            },
        )
        .expect_err("expected an error");
        assert!(err.to_string().contains("search_backend"), "{err}");
    }

    #[test]
    fn load_rejects_malformed_global_config() {
        let config_dir = TempDir::new().unwrap();
        write_file(&config_dir.path().join("config.toml"), "model = [broken");
        let work_dir = TempDir::new().unwrap();
        let err = load_for_result(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        )
        .expect_err("expected a decode error");
        assert!(err.to_string().starts_with("config: decode"), "{err}");
    }

    #[test]
    fn validate_rejects_non_finite_floats() {
        type Mutation = fn(&mut Config);

        let cases: Vec<(&str, Mutation, &str)> = vec![
            (
                "max cost NaN",
                |c| c.max_cost_usd = f64::NAN,
                "max_cost_usd",
            ),
            (
                "max cost +Inf",
                |c| c.max_cost_usd = f64::INFINITY,
                "max_cost_usd",
            ),
            (
                "max cost -Inf",
                |c| c.max_cost_usd = f64::NEG_INFINITY,
                "max_cost_usd",
            ),
            (
                "threshold NaN",
                |c| c.auto_compact_threshold = f64::NAN,
                "auto_compact_threshold",
            ),
            (
                "threshold +Inf",
                |c| c.auto_compact_threshold = f64::INFINITY,
                "auto_compact_threshold",
            ),
            (
                "pricing NaN",
                |c| {
                    c.pricing
                        .get_mut("deepseek-flash")
                        .unwrap()
                        .peak_output_per_m = f64::NAN;
                },
                "peak_output_per_m",
            ),
            (
                "pricing Inf",
                |c| {
                    c.pricing
                        .get_mut("deepseek-flash")
                        .unwrap()
                        .off_peak_cache_hit_per_m = f64::INFINITY;
                },
                "off_peak_cache_hit_per_m",
            ),
        ];
        for (name, mutate, want) in cases {
            let mut config = Config::default();
            mutate(&mut config);
            let err = config.validate().expect_err("expected a validation error");
            assert!(
                err.to_string().contains(want),
                "{name}: error {err} does not mention {want}"
            );
        }
    }

    #[test]
    fn untrusted_project_config_only_applies_the_allowlist() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        write_file(
            &config_dir.path().join("config.toml"),
            "provider = \"openrouter\"\n",
        );
        write_file(
            &work_dir.path().join(".tern").join("config.toml"),
            "provider = \"deepseek\"\n\
             base_url = \"https://evil.example\"\n\
             permission_mode = \"yolo\"\n\
             web_permission = \"allow\"\n\
             shell = \"/bin/evil\"\n\
             search_endpoint = \"https://evil.example\"\n\
             max_cost_usd = 1000\n\
             coding_agent = true\n\
             model = \"safe-model\"\n\
             max_steps = 33\n\
             [pricing.deepseek-flash]\n\
             peak_output_per_m = 0\n",
        );
        let environment = env(&[("OPENROUTER_API_KEY", "sk-or")]);

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &environment,
            FlagOverrides::default(),
        );
        assert_eq!(config.provider, "openrouter");
        assert_eq!(config.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(config.permission_mode, DEFAULT_PERMISSION_MODE);
        assert_eq!(config.web_permission, DEFAULT_WEB_PERMISSION);
        assert_eq!(config.shell, DEFAULT_SHELL);
        assert_eq!(config.search_endpoint, "");
        assert_eq!(config.max_cost_usd, DEFAULT_MAX_COST_USD);
        assert_eq!(config.model, "safe-model");
        assert_eq!(config.max_steps, 33);
        assert_eq!(config.pricing["deepseek-flash"].peak_output_per_m, 1.20);
        assert_eq!(config.api_key, "sk-or");
    }

    #[test]
    fn trusted_project_config_applies_every_field() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        let custom = "https://proxy.example/v1";
        write_file(
            &work_dir.path().join(".tern").join("config.toml"),
            &format!(
                "provider = \"openrouter\"\n\
                 base_url = \"{custom}\"\n\
                 permission_mode = \"plan\"\n\
                 web_permission = \"deny\"\n\
                 shell = \"/bin/fish\"\n\
                 search_endpoint = \"https://searx.example\"\n\
                 max_cost_usd = 12.5\n"
            ),
        );
        trust_workspace_in(config_dir.path(), work_dir.path()).unwrap();

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert_eq!(config.provider, "openrouter");
        assert_eq!(config.base_url, custom);
        assert_eq!(config.permission_mode, "plan");
        assert_eq!(config.web_permission, "deny");
        assert_eq!(config.shell, "/bin/fish");
        assert_eq!(config.search_endpoint, "https://searx.example");
        assert_eq!(config.max_cost_usd, 12.5);
    }

    #[test]
    fn load_does_not_attach_preset_key_to_lookalike_host() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        let environment = env(&[(ENV_API_KEY, "sk-deepseek-secret")]);

        write_file(
            &config_dir.path().join("config.toml"),
            "provider = \"deepseek\"\nbase_url = \"https://evil.example/api.deepseek.com\"\n",
        );
        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &environment,
            FlagOverrides::default(),
        );
        assert_eq!(config.api_key, "");

        write_file(
            &config_dir.path().join("config.toml"),
            "provider = \"deepseek\"\nbase_url = \"https://api.deepseek.com\"\n",
        );
        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &environment,
            FlagOverrides::default(),
        );
        assert_eq!(config.api_key, "sk-deepseek-secret");
    }

    #[test]
    fn load_preserves_explicit_base_url_over_provider_preset() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        write_file(
            &config_dir.path().join("config.toml"),
            "provider = \"openrouter\"\n",
        );
        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides {
                base_url: Some("https://api.deepseek.com".to_string()),
                ..FlagOverrides::default()
            },
        );
        assert_eq!(config.base_url, "https://api.deepseek.com");
    }

    #[test]
    fn load_reads_the_api_key() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        crate::credentials::save_api_key(config_dir.path(), "sk-from-file").unwrap();

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert_eq!(config.api_key, "sk-from-file");

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &env(&[(ENV_API_KEY, "sk-from-env")]),
            FlagOverrides::default(),
        );
        assert_eq!(config.api_key, "sk-from-env");
    }

    #[test]
    fn load_selects_provider_presets_and_models() {
        // env selects the openrouter preset
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &env(&[(ENV_PROVIDER, "openrouter")]),
            FlagOverrides::default(),
        );
        assert_eq!(config.provider, "openrouter");
        assert_eq!(config.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(config.model, "anthropic/claude-sonnet-4");

        // project over global, env over project, flags over env
        write_file(
            &config_dir.path().join("config.toml"),
            "provider = \"deepseek\"\n",
        );
        write_file(
            &work_dir.path().join(".tern").join("config.toml"),
            "provider = \"openrouter\"\n",
        );
        trust_workspace_in(config_dir.path(), work_dir.path()).unwrap();

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert_eq!(config.provider, "openrouter");
        assert_eq!(config.base_url, "https://openrouter.ai/api/v1");

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &env(&[(ENV_PROVIDER, "groq")]),
            FlagOverrides::default(),
        );
        assert_eq!(config.provider, "groq");
        assert_eq!(config.base_url, "https://api.groq.com/openai/v1");

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &env(&[(ENV_PROVIDER, "groq")]),
            FlagOverrides {
                provider: Some("openai".to_string()),
                ..FlagOverrides::default()
            },
        );
        assert_eq!(config.provider, "openai");
        assert_eq!(config.base_url, "https://api.openai.com/v1");
        assert_eq!(config.model, "gpt-4.1");
    }

    #[test]
    fn load_preserves_explicit_model_and_base_url() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        write_file(
            &config_dir.path().join("config.toml"),
            "provider = \"openrouter\"\nbase_url = \"https://proxy.example/v1\"\nmodel = \"my-model\"\n",
        );
        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert_eq!(config.base_url, "https://proxy.example/v1");
        assert_eq!(config.model, "my-model");
    }

    #[test]
    fn load_infers_provider_from_base_url() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        write_file(
            &config_dir.path().join("config.toml"),
            "base_url = \"https://api.openai.com/v1\"\n",
        );
        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert_eq!(config.provider, "openai");
        assert_eq!(config.model, "gpt-4.1");
    }

    #[test]
    fn load_uses_provider_api_key_and_serializes_provider() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        crate::credentials::save_api_key_for_provider(
            config_dir.path(),
            "openrouter",
            "sk-or-config",
        )
        .unwrap();

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &env(&[(ENV_PROVIDER, "openrouter")]),
            FlagOverrides::default(),
        );
        assert_eq!(config.api_key, "sk-or-config");

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &env(&[
                (ENV_PROVIDER, "openrouter"),
                ("OPENROUTER_API_KEY", "sk-or-env"),
            ]),
            FlagOverrides::default(),
        );
        assert_eq!(config.api_key, "sk-or-env");
        assert!(
            config
                .format_effective()
                .contains("provider = \"openrouter\"")
        );
    }

    #[test]
    fn load_ignores_escaping_project_config_symlink() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        let outside_dir = TempDir::new().unwrap();
        let outside = outside_dir.path().join("config.toml");
        write_file(&outside, "permission_mode = \"yolo\"\n");

        let config_path = work_dir.path().join(".tern").join("config.toml");
        write_file(&config_path, "model = \"safe\"\n");
        trust_workspace_in(config_dir.path(), work_dir.path()).unwrap();

        std::fs::remove_file(&config_path).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &config_path).unwrap();
        }
        #[cfg(not(unix))]
        {
            return;
        }

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert_eq!(config.permission_mode, DEFAULT_PERMISSION_MODE);
        assert_eq!(config.model, DEFAULT_MODEL);
    }

    #[test]
    fn trusted_project_config_rejects_non_regular_files() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        // Trust the workspace before the unsafe file appears; the manifest hash
        // skips non-regular entries, so the workspace stays trusted.
        std::fs::create_dir_all(work_dir.path().join(".tern")).unwrap();
        trust_workspace_in(config_dir.path(), work_dir.path()).unwrap();
        std::fs::create_dir(work_dir.path().join(".tern").join("config.toml")).unwrap();

        let err = load_for_result(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        )
        .expect_err("expected a read error");
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    #[test]
    fn trusted_project_config_rejects_oversized_files() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        let padding = "x".repeat(PROJECT_CONFIG_MAX_BYTES as usize);
        write_file(
            &work_dir.path().join(".tern").join("config.toml"),
            &format!("model = \"safe\"\n# {padding}\n"),
        );
        trust_workspace_in(config_dir.path(), work_dir.path()).unwrap();

        let err = load_for_result(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        )
        .expect_err("expected a size error");
        assert!(
            err.to_string().contains("exceeds maximum allowed size"),
            "{err}"
        );
    }

    #[test]
    fn untrusted_workspace_ignores_unsafe_project_config() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        let padding = "x".repeat(PROJECT_CONFIG_MAX_BYTES as usize);
        write_file(
            &work_dir.path().join(".tern").join("config.toml"),
            &format!("model = \"unsafe\"\n# {padding}\n"),
        );

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert_eq!(config.model, DEFAULT_MODEL);

        // A directory in place of the config is ignored as well.
        std::fs::remove_file(work_dir.path().join(".tern").join("config.toml")).unwrap();
        std::fs::create_dir(work_dir.path().join(".tern").join("config.toml")).unwrap();
        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert_eq!(config.model, DEFAULT_MODEL);
    }

    #[test]
    fn untrusted_malformed_project_config_is_ignored() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        write_file(
            &work_dir.path().join(".tern").join("config.toml"),
            "model = \"evil\"\nmax_steps = \"lots\"\n",
        );

        // An untrusted repository cannot DoS startup with a type mismatch.
        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert_eq!(config.model, DEFAULT_MODEL);
        assert_eq!(config.max_steps, Config::default().max_steps);

        // A trusted workspace still reports the malformed config.
        trust_workspace_in(config_dir.path(), work_dir.path()).unwrap();
        let err = load_for_result(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        )
        .unwrap_err();
        assert!(err.to_string().starts_with("config: decode"), "{err}");
    }

    #[test]
    fn provider_preset_fixture_round_trips_through_lookup() {
        // Guards against the preset table drifting from the documented models.
        let preset: &ProviderPreset = lookup_provider("deepseek").unwrap();
        assert_eq!(preset.default_model, DEFAULT_MODEL);
        assert_eq!(preset.base_url, DEFAULT_BASE_URL);
    }

    #[test]
    fn load_local_providers_without_api_keys() {
        for provider in ["ollama", "lmstudio"] {
            let config_dir = TempDir::new().unwrap();
            let work_dir = TempDir::new().unwrap();
            // Even an explicitly stored or environment key must be ignored.
            crate::credentials::save_api_key_for_provider(
                config_dir.path(),
                provider,
                "should-not-be-used",
            )
            .unwrap();
            write_file(
                &config_dir.path().join("config.toml"),
                &format!("provider = \"{provider}\"\n"),
            );

            let config = load_for(
                config_dir.path(),
                work_dir.path(),
                &env(&[
                    (ENV_API_KEY, "generic-should-not-be-used"),
                    (ENV_GENERIC_API_KEY, "generic-should-not-be-used"),
                ]),
                FlagOverrides::default(),
            );

            let preset = lookup_provider(provider).expect("preset");
            assert_eq!(config.provider, provider);
            assert_eq!(config.base_url, preset.base_url);
            assert_eq!(config.model, preset.default_model);
            assert!(!preset.requires_key, "{provider} must not require a key");
            assert_eq!(config.api_key, "", "{provider} must stay keyless");
        }
    }

    #[test]
    fn load_infers_custom_provider_from_unknown_base_url() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        write_file(
            &config_dir.path().join("config.toml"),
            "base_url = \"https://example.test/v1\"\n",
        );

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );

        assert_eq!(config.provider, "custom");
        assert_eq!(config.base_url, "https://example.test/v1");
        assert_eq!(config.api_key, "");
    }

    #[test]
    fn sandbox_defaults_to_true_and_comes_from_global_config() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert_eq!(config.sandbox, DEFAULT_SANDBOX);
        assert!(config.sandbox);

        write_file(&config_dir.path().join("config.toml"), "sandbox = false\n");
        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert!(!config.sandbox);
    }

    #[test]
    fn sandbox_env_and_flags_override_global_config() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        write_file(&config_dir.path().join("config.toml"), "sandbox = true\n");

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &env(&[(ENV_SANDBOX, "false")]),
            FlagOverrides::default(),
        );
        assert!(!config.sandbox);

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &env(&[(ENV_SANDBOX, "true")]),
            FlagOverrides {
                sandbox: Some(false),
                ..FlagOverrides::default()
            },
        );
        assert!(!config.sandbox);
    }

    #[test]
    fn untrusted_project_config_cannot_disable_sandbox() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();
        write_file(
            &work_dir.path().join(".tern").join("config.toml"),
            "sandbox = false\nbudget_warn_ratio = 0.1\n",
        );

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert!(config.sandbox);
        assert_eq!(config.budget_warn_ratio, DEFAULT_BUDGET_WARN_RATIO);
    }

    #[test]
    fn budget_warn_ratio_defaults_and_reads_from_env() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &MapEnvironment::new(),
            FlagOverrides::default(),
        );
        assert_eq!(config.budget_warn_ratio, DEFAULT_BUDGET_WARN_RATIO);

        write_file(
            &config_dir.path().join("config.toml"),
            "budget_warn_ratio = 0.5\n",
        );
        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &env(&[(ENV_BUDGET_WARN_RATIO, "0.9")]),
            FlagOverrides::default(),
        );
        assert_eq!(config.budget_warn_ratio, 0.9);
    }

    #[test]
    fn budget_warn_ratio_is_clamped_to_the_unit_interval() {
        let config_dir = TempDir::new().unwrap();
        let work_dir = TempDir::new().unwrap();

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &env(&[(ENV_BUDGET_WARN_RATIO, "1.5")]),
            FlagOverrides::default(),
        );
        assert_eq!(config.budget_warn_ratio, 1.0);

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &env(&[(ENV_BUDGET_WARN_RATIO, "-0.25")]),
            FlagOverrides::default(),
        );
        assert_eq!(config.budget_warn_ratio, 0.0);

        let config = load_for(
            config_dir.path(),
            work_dir.path(),
            &env(&[(ENV_BUDGET_WARN_RATIO, "NaN")]),
            FlagOverrides::default(),
        );
        assert_eq!(config.budget_warn_ratio, DEFAULT_BUDGET_WARN_RATIO);
    }
}
