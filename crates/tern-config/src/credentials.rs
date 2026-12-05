//! API key resolution and the on-disk credentials store.
//!
//! Precedence for a provider's key:
//!
//! 1. the provider preset's environment variable (for example
//!    `OPENROUTER_API_KEY` or `DEEPSEEK_API_KEY`),
//! 2. `TERN_API_KEY`, as a fallback for non-DeepSeek providers and when
//!    `DEEPSEEK_API_KEY` is unset,
//! 3. `<configDir>/credentials.toml`.
//!
//! Credentials are written atomically with `0600` file permissions inside a
//! `0700` directory.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::accounts::{load_account_store, mask_api_key};
use crate::config::{ENV_API_KEY, ENV_GENERIC_API_KEY};
use crate::env::{Environment, ProcessEnvironment};
use crate::fsutil::write_atomic;
use crate::providers::lookup_provider;
use crate::{ConfigError, Result};

/// File name used for the stored API keys.
pub const CREDENTIALS_FILE: &str = "credentials.toml";

/// Provider name used by the legacy single-key functions.
const DEFAULT_PROVIDER: &str = "deepseek";

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Credentials {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    api_key: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    providers: BTreeMap<String, String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let providers: BTreeMap<&str, String> = self
            .providers
            .iter()
            .map(|(name, key)| (name.as_str(), mask_api_key(key)))
            .collect();
        f.debug_struct("Credentials")
            .field("api_key", &mask_api_key(&self.api_key))
            .field("providers", &providers)
            .finish()
    }
}

#[derive(Debug, Default, Deserialize)]
struct NestedCredentials {
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    providers: BTreeMap<String, NestedCredentialsEntry>,
}

#[derive(Debug, Default, Deserialize)]
struct NestedCredentialsEntry {
    #[serde(default)]
    api_key: String,
}

/// Returns `<config_dir>/credentials.toml`.
pub fn credentials_path(config_dir: &Path) -> PathBuf {
    config_dir.join(CREDENTIALS_FILE)
}

/// Returns the DeepSeek API key.
///
/// `DEEPSEEK_API_KEY` takes precedence over `<config_dir>/credentials.toml`.
/// A missing credentials file yields an empty key and no error.
pub fn load_api_key(config_dir: &Path) -> Result<String> {
    load_api_key_with(&ProcessEnvironment, config_dir)
}

/// [`load_api_key`] using an explicit environment.
pub fn load_api_key_with(env: &dyn Environment, config_dir: &Path) -> Result<String> {
    load_api_key_for_provider_with(env, config_dir, DEFAULT_PROVIDER)
}

/// Resolves the API key for `provider_name`.
pub fn load_api_key_for_provider(config_dir: &Path, provider_name: &str) -> Result<String> {
    load_api_key_for_provider_with(&ProcessEnvironment, config_dir, provider_name)
}

/// [`load_api_key_for_provider`] using an explicit environment.
pub fn load_api_key_for_provider_with(
    env: &dyn Environment,
    config_dir: &Path,
    provider_name: &str,
) -> Result<String> {
    let name = normalize_provider_name(provider_name);

    if let Some(preset) = lookup_provider(&name)
        && !preset.env_var.is_empty()
        && let Some(key) = sanitized_env(env, preset.env_var)
    {
        return Ok(key);
    }

    let deepseek_env_missing = sanitized_env(env, ENV_API_KEY).is_none_or(|key| key.is_empty());
    if (name != DEFAULT_PROVIDER || deepseek_env_missing)
        && let Some(key) = sanitized_env(env, ENV_GENERIC_API_KEY)
    {
        return Ok(key);
    }

    let credentials = load_credentials(config_dir)?;
    if let Some(key) = credentials
        .providers
        .get(&name)
        .map(|key| sanitize_api_key(key))
        .filter(|key| !key.is_empty())
    {
        return Ok(key);
    }
    if name == DEFAULT_PROVIDER {
        let legacy = sanitize_api_key(&credentials.api_key);
        if !legacy.is_empty() {
            return Ok(legacy);
        }
    }

    // Accounts added with `tern accounts add` store their key in
    // `accounts.toml`; use the active enabled account when the environment and
    // credentials file have no key for this canonical provider.
    let Ok(store) = load_account_store(config_dir) else {
        return Ok(String::new());
    };
    let Some(active_id) = store.active_account_id(&name) else {
        return Ok(String::new());
    };
    let key = store
        .accounts_for(&name)
        .into_iter()
        .find(|account| account.id == active_id && account.enabled)
        .map(|account| sanitize_api_key(&account.api_key))
        .filter(|key| !key.is_empty());
    Ok(key.unwrap_or_default())
}

/// Removes whitespace, CR/LF, ANSI escape sequences (such as Windows Terminal
/// bracketed paste markers), control characters, and non-ASCII characters (such
/// as UTF-8 BOMs or zero-width spaces) so the result is always a valid HTTP
/// `Authorization` header value.
pub fn sanitize_api_key(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut stripped = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        // Strip common CSI escape sequences like \x1b[200~ / \x1b[201~ that can
        // leak through a raw terminal paste.
        if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'[') {
            let mut end = index + 2;
            while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b';') {
                end += 1;
            }
            if end < bytes.len() {
                // Skip the whole sequence, including its terminating byte.
                index = end + 1;
                continue;
            }
        }
        stripped.push(bytes[index]);
        index += 1;
    }

    stripped
        .into_iter()
        .filter(|byte| (0x21..=0x7e).contains(byte))
        .map(char::from)
        .collect()
}

/// Writes the DeepSeek API key to `<config_dir>/credentials.toml`, preserving
/// keys of other providers.
pub fn save_api_key(config_dir: &Path, key: &str) -> Result<()> {
    let key = sanitize_api_key(key);
    // Preserve the historical behaviour of always overwriting the credentials
    // file with the supplied key, even if the previous file was malformed.
    let mut credentials = load_credentials(config_dir).unwrap_or_default();
    credentials.api_key = key.clone();
    credentials
        .providers
        .insert(DEFAULT_PROVIDER.to_string(), key);
    save_credentials(config_dir, &credentials)
}

/// Writes `key` for `provider_name`, preserving keys of other providers.
///
/// The DeepSeek key is also mirrored to the legacy top-level `api_key` field.
pub fn save_api_key_for_provider(config_dir: &Path, provider_name: &str, key: &str) -> Result<()> {
    let name = normalize_provider_name(provider_name);
    if name.is_empty() {
        return Err(ConfigError::message("provider name must not be empty"));
    }
    let key = sanitize_api_key(key);

    let mut credentials = load_credentials(config_dir)?;
    credentials.providers.insert(name.clone(), key.clone());
    if name == DEFAULT_PROVIDER {
        credentials.api_key = key;
    }
    save_credentials(config_dir, &credentials)
}

/// Removes the stored API key for `provider_name`.
///
/// Returns `Ok(false)` when no credentials file exists or the provider had no
/// stored key. For DeepSeek the legacy top-level `api_key` field is cleared as
/// well. The file is only rewritten when something actually changed.
pub fn delete_api_key_for_provider(config_dir: &Path, provider_name: &str) -> Result<bool> {
    let path = credentials_path(config_dir);
    if !path.exists() {
        return Ok(false);
    }

    let mut credentials = load_credentials(config_dir)?;
    let name = normalize_provider_name(provider_name);

    let mut changed = credentials.providers.remove(&name).is_some();
    if name == DEFAULT_PROVIDER && !credentials.api_key.is_empty() {
        credentials.api_key.clear();
        changed = true;
    }

    if !changed {
        return Ok(false);
    }
    save_credentials(config_dir, &credentials)?;
    Ok(true)
}

/// Persists the chosen provider, model, and optional custom base URL to
/// `<config_dir>/config.toml`, preserving all other settings in that file.
pub fn save_global_provider_selection(
    config_dir: &Path,
    provider_name: &str,
    base_url: &str,
    model: &str,
) -> Result<()> {
    if config_dir.as_os_str().is_empty() {
        return Err(ConfigError::message("config dir must not be empty"));
    }
    let path = config_dir.join("config.toml");
    let mut raw = match fs::read(&path) {
        Ok(data) => {
            let text = std::str::from_utf8(&data).map_err(|err| {
                ConfigError::message(format!("decode {}: invalid UTF-8: {err}", path.display()))
            })?;
            toml::from_str::<toml::Table>(text).map_err(|source| ConfigError::DecodeToml {
                path: path.clone(),
                source,
            })?
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(source) => return Err(ConfigError::Read { path, source }),
    };

    let name = normalize_provider_name(provider_name);
    if !name.is_empty() {
        raw.insert("provider".to_string(), toml::Value::String(name.clone()));
    }
    let model = model.trim();
    if !model.is_empty() {
        raw.insert("model".to_string(), toml::Value::String(model.to_string()));
    }

    let base_url = base_url.trim();
    let canonical = lookup_provider(&name).map(|preset| preset.base_url);
    if canonical == Some(base_url) {
        raw.remove("base_url");
    } else if !base_url.is_empty() {
        raw.insert(
            "base_url".to_string(),
            toml::Value::String(base_url.to_string()),
        );
    }

    let data = toml::to_string(&raw).map_err(|source| ConfigError::EncodeToml {
        path: path.clone(),
        source,
    })?;
    write_atomic(config_dir, ".config-", "config.toml", data.as_bytes())
}

fn normalize_provider_name(name: &str) -> String {
    let name = name.trim();
    lookup_provider(name)
        .map(|preset| preset.name.to_string())
        .unwrap_or_else(|| name.to_ascii_lowercase())
}

fn sanitized_env(env: &dyn Environment, key: &str) -> Option<String> {
    env.var(key)
        .map(|value| sanitize_api_key(&value))
        .filter(|value| !value.is_empty())
}

fn load_credentials(config_dir: &Path) -> Result<Credentials> {
    let path = credentials_path(config_dir);
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Credentials::default());
        }
        Err(source) => return Err(ConfigError::Read { path, source }),
    };

    parse_credentials(&data).map_err(|message| {
        ConfigError::message(format!("decode credentials {}: {message}", path.display()))
    })
}

/// Accepts both the flat providers layout:
///
/// ```toml
/// [providers]
/// openrouter = "sk-..."
/// ```
///
/// and the nested table layout:
///
/// ```toml
/// [providers.openrouter]
/// api_key = "sk-..."
/// ```
fn parse_credentials(data: &[u8]) -> std::result::Result<Credentials, String> {
    let text = std::str::from_utf8(data).map_err(|err| format!("invalid UTF-8: {err}"))?;

    match toml::from_str::<Credentials>(text) {
        Ok(credentials) => Ok(credentials),
        Err(flat_error) => match toml::from_str::<NestedCredentials>(text) {
            Ok(nested) => {
                let providers = nested
                    .providers
                    .into_iter()
                    .filter(|(_, entry)| !entry.api_key.is_empty())
                    .map(|(name, entry)| (name, entry.api_key))
                    .collect();
                Ok(Credentials {
                    api_key: nested.api_key,
                    providers,
                })
            }
            Err(_) => Err(flat_error.to_string()),
        },
    }
}

fn save_credentials(config_dir: &Path, credentials: &Credentials) -> Result<()> {
    let path = credentials_path(config_dir);
    let data =
        toml::to_string(credentials).map_err(|source| ConfigError::EncodeToml { path, source })?;
    write_atomic(
        config_dir,
        ".credentials-",
        CREDENTIALS_FILE,
        data.as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{env, write_file};
    use tempfile::TempDir;

    fn keys() -> Vec<&'static str> {
        let mut keys = vec![ENV_API_KEY, ENV_GENERIC_API_KEY];
        for preset in crate::providers::builtin_providers() {
            if !preset.env_var.is_empty() {
                keys.push(preset.env_var);
            }
        }
        keys
    }

    fn empty_env() -> crate::MapEnvironment {
        let mut environment = crate::MapEnvironment::new();
        for key in keys() {
            environment.insert(key, "");
        }
        environment
    }

    #[test]
    fn sanitize_api_key_strips_noise() {
        assert_eq!(sanitize_api_key("  sk-test-123\n"), "sk-test-123");
        assert_eq!(sanitize_api_key("\x1b[200~sk-test\x1b[201~"), "sk-test");
        assert_eq!(sanitize_api_key("\u{feff}sk-x\u{200b}"), "sk-x");
        assert_eq!(sanitize_api_key("sk\ttest"), "sktest");
        assert_eq!(sanitize_api_key("   "), "");
        assert_eq!(sanitize_api_key("sk-ä"), "sk-");
    }

    #[test]
    fn save_and_load_deepseek_key() {
        let base = TempDir::new().unwrap();
        let config_dir = base.path().join("nested").join("config");

        save_api_key(&config_dir, "sk-test-123").unwrap();
        assert_eq!(
            load_api_key_with(&empty_env(), &config_dir).unwrap(),
            "sk-test-123"
        );

        #[cfg(unix)]
        {
            assert_eq!(
                crate::fsutil::permissions(&credentials_path(&config_dir)),
                Some(0o600)
            );
            assert_eq!(crate::fsutil::permissions(&config_dir), Some(0o700));
        }

        // No temporary files may be left behind by the atomic write.
        for entry in fs::read_dir(&config_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".credentials-"), "leftover {name}");
        }

        save_api_key(&config_dir, "sk-test-456").unwrap();
        assert_eq!(
            load_api_key_with(&empty_env(), &config_dir).unwrap(),
            "sk-test-456"
        );
    }

    #[test]
    fn deepseek_env_precedence() {
        let config_dir = TempDir::new().unwrap();
        save_api_key(config_dir.path(), "sk-file").unwrap();

        assert_eq!(
            load_api_key_with(&empty_env(), config_dir.path()).unwrap(),
            "sk-file"
        );

        let with_env = empty_env().with(ENV_API_KEY, "sk-env");
        assert_eq!(
            load_api_key_with(&with_env, config_dir.path()).unwrap(),
            "sk-env"
        );

        // A blank env value falls through to the file.
        let blank_env = empty_env().with(ENV_API_KEY, "  ");
        assert_eq!(
            load_api_key_with(&blank_env, config_dir.path()).unwrap(),
            "sk-file"
        );
    }

    #[test]
    fn missing_and_malformed_credentials() {
        let dir = TempDir::new().unwrap();
        assert_eq!(
            load_api_key_with(&empty_env(), &dir.path().join("missing")).unwrap(),
            ""
        );

        write_file(&credentials_path(dir.path()), "api_key = [not toml");
        let err = load_api_key_with(&empty_env(), dir.path()).unwrap_err();
        assert!(
            err.to_string().starts_with("config: decode credentials"),
            "{err}"
        );
    }

    #[test]
    fn provider_credentials_are_isolated() {
        let config_dir = TempDir::new().unwrap();
        save_api_key_for_provider(config_dir.path(), "openrouter", "sk-or").unwrap();
        save_api_key_for_provider(config_dir.path(), "groq", "sk-groq").unwrap();
        save_api_key_for_provider(config_dir.path(), "deepseek", "sk-ds").unwrap();

        let environment = empty_env();
        for (provider, want) in [
            ("openrouter", "sk-or"),
            ("groq", "sk-groq"),
            ("deepseek", "sk-ds"),
            ("missing", ""),
        ] {
            assert_eq!(
                load_api_key_for_provider_with(&environment, config_dir.path(), provider).unwrap(),
                want,
                "{provider}"
            );
        }

        // Legacy functions still address the DeepSeek key.
        assert_eq!(
            load_api_key_with(&environment, config_dir.path()).unwrap(),
            "sk-ds"
        );
        save_api_key(config_dir.path(), "sk-ds-legacy").unwrap();
        assert_eq!(
            load_api_key_with(&environment, config_dir.path()).unwrap(),
            "sk-ds-legacy"
        );
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "openrouter").unwrap(),
            "sk-or"
        );

        #[cfg(unix)]
        assert_eq!(
            crate::fsutil::permissions(&credentials_path(config_dir.path())),
            Some(0o600)
        );
    }

    #[test]
    fn nested_provider_tables_are_supported_and_preserved() {
        let config_dir = TempDir::new().unwrap();
        write_file(
            &credentials_path(config_dir.path()),
            "[providers.openrouter]\napi_key = \"sk-nested\"\n",
        );
        let environment = empty_env();
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "openrouter").unwrap(),
            "sk-nested"
        );

        save_api_key_for_provider(config_dir.path(), "groq", "sk-groq").unwrap();
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "openrouter").unwrap(),
            "sk-nested"
        );
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "groq").unwrap(),
            "sk-groq"
        );
    }

    #[test]
    fn provider_env_precedence() {
        let config_dir = TempDir::new().unwrap();
        save_api_key_for_provider(config_dir.path(), "openrouter", "sk-or-file").unwrap();
        save_api_key(config_dir.path(), "sk-ds-file").unwrap();

        let preset_env = empty_env()
            .with("OPENROUTER_API_KEY", "sk-or-env")
            .with(ENV_GENERIC_API_KEY, "sk-generic");
        assert_eq!(
            load_api_key_for_provider_with(&preset_env, config_dir.path(), "openrouter").unwrap(),
            "sk-or-env"
        );

        let generic_env = empty_env().with(ENV_GENERIC_API_KEY, "sk-generic");
        assert_eq!(
            load_api_key_for_provider_with(&generic_env, config_dir.path(), "openrouter").unwrap(),
            "sk-generic"
        );

        let file_env = empty_env();
        assert_eq!(
            load_api_key_for_provider_with(&file_env, config_dir.path(), "openrouter").unwrap(),
            "sk-or-file"
        );

        // DeepSeek prefers its preset env var over TERN_API_KEY.
        let deepseek_env = empty_env()
            .with(ENV_API_KEY, "sk-ds-env")
            .with(ENV_GENERIC_API_KEY, "sk-generic");
        assert_eq!(
            load_api_key_for_provider_with(&deepseek_env, config_dir.path(), "deepseek").unwrap(),
            "sk-ds-env"
        );

        let deepseek_generic = empty_env().with(ENV_GENERIC_API_KEY, "sk-generic");
        assert_eq!(
            load_api_key_for_provider_with(&deepseek_generic, config_dir.path(), "deepseek")
                .unwrap(),
            "sk-generic"
        );

        assert_eq!(
            load_api_key_for_provider_with(&file_env, config_dir.path(), "deepseek").unwrap(),
            "sk-ds-file"
        );

        let custom = empty_env().with(ENV_GENERIC_API_KEY, "sk-custom");
        assert_eq!(
            load_api_key_for_provider_with(&custom, config_dir.path(), "custom").unwrap(),
            "sk-custom"
        );
    }

    #[test]
    fn save_for_provider_rejects_empty_name() {
        let config_dir = TempDir::new().unwrap();
        let err = save_api_key_for_provider(config_dir.path(), "  ", "sk").unwrap_err();
        assert!(err.to_string().contains("provider name"), "{err}");
    }

    #[test]
    fn save_global_provider_selection_preserves_other_settings() {
        let config_dir = TempDir::new().unwrap();
        write_file(
            &config_dir.path().join("config.toml"),
            "max_steps = 42\nbase_url = \"https://custom.example/v1\"\n",
        );

        // A canonical preset URL is not persisted, and clears an existing
        // custom URL.
        save_global_provider_selection(
            config_dir.path(),
            "openrouter",
            "https://openrouter.ai/api/v1",
            "my-model",
        )
        .unwrap();
        let text = fs::read_to_string(config_dir.path().join("config.toml")).unwrap();
        assert!(text.contains("provider = \"openrouter\""), "{text}");
        assert!(text.contains("model = \"my-model\""), "{text}");
        assert!(text.contains("max_steps = 42"), "{text}");
        assert!(!text.contains("base_url"), "{text}");

        // An empty base URL leaves a previously stored custom URL untouched,
        // matching the Go implementation.
        write_file(
            &config_dir.path().join("config.toml"),
            "base_url = \"https://keep.example/v1\"\n",
        );
        save_global_provider_selection(config_dir.path(), "openai", "", "").unwrap();
        let text = fs::read_to_string(config_dir.path().join("config.toml")).unwrap();
        assert!(
            text.contains("base_url = \"https://keep.example/v1\""),
            "{text}"
        );

        // A custom URL for a custom provider is stored.
        save_global_provider_selection(
            config_dir.path(),
            "custom",
            "https://proxy.example/v1",
            "m",
        )
        .unwrap();
        let text = fs::read_to_string(config_dir.path().join("config.toml")).unwrap();
        assert!(
            text.contains("base_url = \"https://proxy.example/v1\""),
            "{text}"
        );

        #[cfg(unix)]
        assert_eq!(
            crate::fsutil::permissions(&config_dir.path().join("config.toml")),
            Some(0o600)
        );
    }

    #[test]
    fn save_global_provider_selection_rejects_empty_dir() {
        let err = save_global_provider_selection(Path::new(""), "deepseek", "", "").unwrap_err();
        assert!(err.to_string().contains("config dir"), "{err}");
    }

    #[test]
    fn save_global_provider_selection_rejects_malformed_config() {
        let config_dir = TempDir::new().unwrap();
        write_file(&config_dir.path().join("config.toml"), "not = [valid");
        let err =
            save_global_provider_selection(config_dir.path(), "deepseek", "", "").unwrap_err();
        assert!(err.to_string().starts_with("config: decode"), "{err}");
    }

    #[test]
    fn delete_removes_provider_keys() {
        let config_dir = TempDir::new().unwrap();
        save_api_key_for_provider(config_dir.path(), "openrouter", "sk-or").unwrap();
        save_api_key_for_provider(config_dir.path(), "groq", "sk-groq").unwrap();
        save_api_key_for_provider(config_dir.path(), "deepseek", "sk-ds").unwrap();

        // Unknown providers and missing files leave the store untouched.
        assert!(!delete_api_key_for_provider(config_dir.path(), "missing").unwrap());
        assert!(
            !delete_api_key_for_provider(&config_dir.path().join("absent"), "openrouter").unwrap()
        );

        assert!(delete_api_key_for_provider(config_dir.path(), "  OpenRouter ").unwrap());
        let environment = empty_env();
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "openrouter").unwrap(),
            ""
        );
        // Other providers survive.
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "groq").unwrap(),
            "sk-groq"
        );
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "deepseek").unwrap(),
            "sk-ds"
        );

        // Deleting again reports no change.
        assert!(!delete_api_key_for_provider(config_dir.path(), "openrouter").unwrap());
    }

    #[test]
    fn delete_clears_legacy_deepseek_key() {
        let config_dir = TempDir::new().unwrap();
        write_file(
            &credentials_path(config_dir.path()),
            "api_key = \"sk-legacy\"\n[providers]\ndeepseek = \"sk-legacy\"\ngroq = \"sk-groq\"\n",
        );

        assert!(delete_api_key_for_provider(config_dir.path(), "deepseek").unwrap());
        let environment = empty_env();
        assert_eq!(
            load_api_key_with(&environment, config_dir.path()).unwrap(),
            ""
        );
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "groq").unwrap(),
            "sk-groq"
        );

        let text = fs::read_to_string(credentials_path(config_dir.path())).unwrap();
        assert!(!text.contains("sk-legacy"), "{text}");
        assert!(!text.contains("api_key"), "{text}");

        #[cfg(unix)]
        assert_eq!(
            crate::fsutil::permissions(&credentials_path(config_dir.path())),
            Some(0o600)
        );

        // A file with no DeepSeek key is left alone.
        assert!(!delete_api_key_for_provider(config_dir.path(), "deepseek").unwrap());
    }

    #[test]
    fn delete_supports_nested_provider_tables_and_malformed_files() {
        let config_dir = TempDir::new().unwrap();
        write_file(
            &credentials_path(config_dir.path()),
            "[providers.openrouter]\napi_key = \"sk-nested\"\n",
        );
        assert!(delete_api_key_for_provider(config_dir.path(), "openrouter").unwrap());
        let environment = empty_env();
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "openrouter").unwrap(),
            ""
        );

        write_file(&credentials_path(config_dir.path()), "api_key = [not toml");
        let err = delete_api_key_for_provider(config_dir.path(), "openrouter").unwrap_err();
        assert!(
            err.to_string().starts_with("config: decode credentials"),
            "{err}"
        );
    }

    #[test]
    fn provider_aliases_share_one_canonical_key() {
        let config_dir = TempDir::new().unwrap();
        save_api_key_for_provider(config_dir.path(), "anthropic", "sk-ant").unwrap();

        let environment = empty_env();
        for provider in ["anthropic", "claude", "Anthropic", "CLAUDE"] {
            assert_eq!(
                load_api_key_for_provider_with(&environment, config_dir.path(), provider).unwrap(),
                "sk-ant",
                "{provider}"
            );
        }

        let text = fs::read_to_string(credentials_path(config_dir.path())).unwrap();
        assert!(text.contains("claude = \"sk-ant\""), "{text}");
        assert!(!text.contains("anthropic ="), "{text}");

        // Saving through the alias overwrites the same canonical key.
        save_api_key_for_provider(config_dir.path(), "claude", "sk-ant-2").unwrap();
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "anthropic").unwrap(),
            "sk-ant-2"
        );
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "claude").unwrap(),
            "sk-ant-2"
        );
    }

    #[test]
    fn active_account_key_is_a_fallback() {
        let config_dir = TempDir::new().unwrap();
        let store = crate::accounts::upsert_account(
            config_dir.path(),
            crate::accounts::ProviderAccount {
                provider: "claude".into(),
                label: "Work".into(),
                api_key: " sk-ant-account ".into(),
                enabled: true,
                ..crate::accounts::ProviderAccount::default()
            },
        )
        .unwrap();
        assert_eq!(store.active_account_id("claude"), Some("work"));

        let environment = empty_env();
        for provider in ["claude", "anthropic"] {
            assert_eq!(
                load_api_key_for_provider_with(&environment, config_dir.path(), provider).unwrap(),
                "sk-ant-account",
                "{provider}"
            );
        }

        // An explicitly stored credentials key still wins.
        save_api_key_for_provider(config_dir.path(), "claude", "sk-ant-file").unwrap();
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "anthropic").unwrap(),
            "sk-ant-file"
        );

        // A disabled active account contributes no key.
        crate::accounts::upsert_account(
            config_dir.path(),
            crate::accounts::ProviderAccount {
                provider: "claude".into(),
                id: "work".into(),
                label: "Work".into(),
                api_key: "sk-ant-account".into(),
                enabled: false,
                ..crate::accounts::ProviderAccount::default()
            },
        )
        .unwrap();
        delete_api_key_for_provider(config_dir.path(), "claude").unwrap();
        assert_eq!(
            load_api_key_for_provider_with(&environment, config_dir.path(), "claude").unwrap(),
            ""
        );
    }

    #[test]
    fn credentials_debug_redacts_keys() {
        let credentials = Credentials {
            api_key: "sk-legacy-supersecret".into(),
            providers: BTreeMap::from([
                ("claude".into(), "sk-ant-supersecret".into()),
                ("short".into(), "abc".into()),
            ]),
        };
        let debug = format!("{credentials:?}");
        assert!(!debug.contains("supersecret"), "{debug}");
        assert!(!debug.contains("abc"), "{debug}");
        assert!(debug.contains("Credentials"), "{debug}");
    }

    #[test]
    fn env_helper_is_used_for_sanitized_values() {
        let environment = env(&[("OPENROUTER_API_KEY", " \x1b[200~sk-or\x1b[201~ ")]);
        assert_eq!(
            sanitized_env(&environment, "OPENROUTER_API_KEY").as_deref(),
            Some("sk-or")
        );
        assert_eq!(sanitized_env(&environment, "MISSING"), None);
    }
}
