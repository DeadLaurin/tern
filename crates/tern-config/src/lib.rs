//! `tern-config` — layered configuration, provider presets, credentials,
//! workspace trust, and platform paths.
//!
//! Ported from Go's `internal/config`. Configuration is resolved in strict
//! precedence order:
//!
//! ```text
//! defaults < global config < project config < environment < CLI flags
//! ```
//!
//! The global configuration lives in [`config_dir`]`/config.toml`, the project
//! configuration in `<workdir>/.tern/config.toml`. Model pricing is loaded from
//! built-in defaults, then an optional `pricing.toml` next to the global config,
//! then any `[pricing.*]` tables in the layered `config.toml` files.
//!
//! Security properties:
//!
//! * The API key is never serialized, printed, or logged unredacted; see
//!   [`Config::format_effective`].
//! * An untrusted project `.tern/config.toml` may only set the non-sensitive
//!   allowlist (model, reasoning effort, limits); see [`Config`].
//! * Project config files are read through [`tern_safepath`], rejecting
//!   symlink escapes, non-regular files, and oversized files.
//! * Provider credentials are never attached to look-alike hosts; see
//!   [`base_url_matches_preset`].

use std::path::PathBuf;

use thiserror::Error;

pub mod accounts;
pub mod config;
pub mod cost;
pub mod credentials;
pub mod env;
pub mod format;
mod fsutil;
pub mod paths;
pub mod providers;
pub mod trust;

pub use accounts::{
    ACCOUNTS_FILE, AccountStore, ProviderAccount, accounts_path, clear_account_cooldown,
    load_account_store, mark_account_cooldown, mask_api_key, remove_account, save_account_store,
    set_active_account, set_auto_failover, slugify_account_id, upsert_account,
};
pub use config::{
    Config, DEFAULT_AUTO_COMPACT_THRESHOLD, DEFAULT_BASE_URL, DEFAULT_BUDGET_WARN_RATIO,
    DEFAULT_DEBUG_CACHE, DEFAULT_MAX_AGENT_DEPTH, DEFAULT_MAX_AGENTS, DEFAULT_MAX_COST_USD,
    DEFAULT_MAX_STEPS, DEFAULT_MODEL, DEFAULT_PERMISSION_MODE, DEFAULT_REASONING_EFFORT,
    DEFAULT_SANDBOX, DEFAULT_SEARCH_BACKEND, DEFAULT_SHELL, DEFAULT_WEB_PERMISSION, ENV_API_KEY,
    ENV_AUTO_COMPACT_THRESHOLD, ENV_BASE_URL, ENV_BUDGET_WARN_RATIO, ENV_CONFIG_DIR, ENV_DATA_DIR,
    ENV_DEBUG_CACHE, ENV_GENERIC_API_KEY, ENV_MAX_AGENT_DEPTH, ENV_MAX_AGENTS, ENV_MAX_COST_USD,
    ENV_MAX_STEPS, ENV_MODEL, ENV_PERMISSION_MODE, ENV_PROVIDER, ENV_REASONING_EFFORT, ENV_SANDBOX,
    ENV_SEARCH_BACKEND, ENV_SEARCH_ENDPOINT, ENV_SHELL, ENV_WEB_PERMISSION, FlagOverrides,
    LoadOptions, ModelPricing, PROJECT_CONFIG_MAX_BYTES, VALID_PERMISSION_MODES,
    VALID_REASONING_EFFORTS, VALID_SEARCH_BACKENDS, VALID_WEB_PERMISSIONS, default_pricing, load,
    load_with,
};
pub use cost::is_peak_utc;
pub use credentials::{
    CREDENTIALS_FILE, credentials_path, delete_api_key_for_provider, load_api_key,
    load_api_key_for_provider, load_api_key_for_provider_with, load_api_key_with, sanitize_api_key,
    save_api_key, save_api_key_for_provider, save_global_provider_selection,
};
pub use env::{Environment, MapEnvironment, ProcessEnvironment};
pub use format::format_effective;
pub use paths::{
    checkpoints_dir, checkpoints_dir_with, config_dir, config_dir_with, data_dir, data_dir_with,
    sessions_dir, sessions_dir_with,
};
pub use providers::{
    ProviderKind, ProviderPreset, base_url_matches_preset, builtin_providers,
    infer_provider_from_base_url, is_canonical_preset_base_url, is_loopback_host, lookup_provider,
    providers_by_kind,
};
pub use trust::{
    TRUSTED_WORKSPACES_FILE, TrustedWorkspace, has_project_extensions, is_workspace_trusted,
    is_workspace_trusted_in, list_trusted_workspaces, list_trusted_workspaces_in, trust_workspace,
    trust_workspace_in, trusted_workspaces_path, untrust_workspace, untrust_workspace_in,
    workspace_manifest_hash,
};

/// Convenience alias for fallible configuration operations.
pub type Result<T> = std::result::Result<T, ConfigError>;

/// Errors returned by configuration loading, persistence, and trust handling.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Generic configuration failure. The message never contains secrets.
    #[error("config: {0}")]
    Message(String),
    /// Filesystem failure with a human-readable context.
    #[error("config: {context}: {source}")]
    Io {
        /// What was being attempted.
        context: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Failure to read a configuration file.
    #[error("config: read {path}: {source}")]
    Read {
        /// Path that could not be read.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Failure to decode a TOML file.
    #[error("config: decode {path}: {source}")]
    DecodeToml {
        /// Path that could not be decoded.
        path: PathBuf,
        /// Underlying TOML error.
        #[source]
        source: toml::de::Error,
    },
    /// Failure to encode a TOML document.
    #[error("config: encode {path}: {source}")]
    EncodeToml {
        /// Path that could not be encoded.
        path: PathBuf,
        /// Underlying TOML error.
        #[source]
        source: toml::ser::Error,
    },
    /// Failure to decode a JSON file.
    #[error("config: decode {path}: {source}")]
    DecodeJson {
        /// Path that could not be decoded.
        path: PathBuf,
        /// Underlying JSON error.
        #[source]
        source: serde_json::Error,
    },
    /// Failure to encode a JSON document.
    #[error("config: encode {path}: {source}")]
    EncodeJson {
        /// Path that could not be encoded.
        path: PathBuf,
        /// Underlying JSON error.
        #[source]
        source: serde_json::Error,
    },
}

impl ConfigError {
    /// Builds a generic configuration error.
    pub fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    /// Builds a contextual I/O error.
    pub fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

impl From<tern_safepath::SafePathError> for ConfigError {
    fn from(err: tern_safepath::SafePathError) -> Self {
        Self::Message(err.to_string())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::fs;
    use std::path::Path;

    use crate::env::MapEnvironment;

    /// Writes `contents` to `path`, creating parent directories.
    pub fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    /// Builds a [`MapEnvironment`] from key/value pairs.
    pub fn env(pairs: &[(&str, &str)]) -> MapEnvironment {
        let mut environment = MapEnvironment::new();
        for (key, value) in pairs {
            environment.insert(*key, *value);
        }
        environment
    }
}
