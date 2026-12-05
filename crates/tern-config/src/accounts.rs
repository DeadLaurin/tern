//! Multi-account provider profiles: sticky active accounts, priority ordered
//! failover chains, cooldown state, and per-provider auto-failover switches.
//!
//! Accounts live in `<configDir>/accounts.toml`. The store, like the
//! credentials file, is written atomically with `0600` permissions inside a
//! `0700` directory.
//!
//! API keys inside accounts are optional. When present they are never printed
//! unredacted; use [`mask_api_key`] for display.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::credentials::sanitize_api_key;
use crate::fsutil::write_atomic;
use crate::{ConfigError, Result};

/// File name of the account store, relative to the config directory.
pub const ACCOUNTS_FILE: &str = "accounts.toml";

fn default_true() -> bool {
    true
}

/// One configured account for a provider.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAccount {
    /// Stable identifier, unique per provider.
    pub id: String,
    /// Provider name, normalized to lowercase.
    #[serde(default)]
    pub provider: String,
    /// Human-readable label.
    #[serde(default)]
    pub label: String,
    /// Optional API key stored with the account.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// Optional custom base URL override.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    /// Lower numbers are tried first.
    #[serde(default)]
    pub priority: u32,
    /// Whether the account may be used at all.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// RFC3339 UTC timestamp until which the account is cooling down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_until: Option<String>,
    /// Human-readable reason for the current cooldown.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cooldown_reason: String,
    /// RFC3339 UTC timestamp of the last successful use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
}

impl fmt::Debug for ProviderAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderAccount")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("label", &self.label)
            .field("api_key", &mask_api_key(&self.api_key))
            .field("base_url", &self.base_url)
            .field("priority", &self.priority)
            .field("enabled", &self.enabled)
            .field("cooldown_until", &self.cooldown_until)
            .field("cooldown_reason", &self.cooldown_reason)
            .field("last_used_at", &self.last_used_at)
            .finish()
    }
}

/// Persisted account state for every provider.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountStore {
    /// `provider -> active account id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub active: BTreeMap<String, String>,
    /// `provider -> auto failover enabled`. Missing entries default to `true`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub auto_failover: BTreeMap<String, bool>,
    /// All configured accounts, across providers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<ProviderAccount>,
}

impl fmt::Debug for AccountStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountStore")
            .field("active", &self.active)
            .field("auto_failover", &self.auto_failover)
            .field("accounts", &self.accounts)
            .finish()
    }
}

impl AccountStore {
    /// Whether auto failover is enabled for `provider` (defaults to `true`).
    #[must_use]
    pub fn is_auto_failover(&self, provider: &str) -> bool {
        self.auto_failover
            .get(&normalize_provider(provider))
            .copied()
            .unwrap_or(true)
    }

    /// The sticky active account id for `provider`, if any.
    #[must_use]
    pub fn active_account_id(&self, provider: &str) -> Option<&str> {
        self.active
            .get(&normalize_provider(provider))
            .map(String::as_str)
    }

    /// Accounts for `provider`: active first, then `priority` ascending, then
    /// `id` ascending.
    #[must_use]
    pub fn accounts_for(&self, provider: &str) -> Vec<&ProviderAccount> {
        let provider = normalize_provider(provider);
        let active = self.active.get(&provider).map(String::as_str);
        let mut accounts = accounts_for(&self.accounts, &provider);
        sort_with_active(&mut accounts, active);
        accounts
    }

    /// Enabled accounts for `provider`, ordered for failover: active first,
    /// then `priority` ascending, then `id` ascending.
    #[must_use]
    pub fn enabled_failover_chain(&self, provider: &str) -> Vec<ProviderAccount> {
        self.accounts_for(provider)
            .into_iter()
            .filter(|account| account.enabled)
            .cloned()
            .collect()
    }
}

/// Returns `<config_dir>/accounts.toml`.
#[must_use]
pub fn accounts_path(config_dir: &Path) -> PathBuf {
    config_dir.join(ACCOUNTS_FILE)
}

/// Normalizes `raw` into a filesystem- and URL-safe account id: lowercase
/// ASCII alphanumerics joined by single dashes, trimmed, falling back to
/// `"account"` when nothing usable remains.
#[must_use]
pub fn slugify_account_id(raw: &str) -> String {
    let mut slug = String::with_capacity(raw.len());
    let mut pending_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(ch.to_ascii_lowercase());
        } else {
            pending_dash = true;
        }
    }
    if slug.is_empty() {
        "account".to_string()
    } else {
        slug
    }
}

/// Loads the account store. A missing file yields [`AccountStore::default`].
pub fn load_account_store(config_dir: &Path) -> Result<AccountStore> {
    let path = accounts_path(config_dir);
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AccountStore::default());
        }
        Err(source) => return Err(ConfigError::Read { path, source }),
    };

    let text = std::str::from_utf8(&data).map_err(|err| {
        ConfigError::message(format!(
            "decode accounts {}: invalid UTF-8: {err}",
            path.display()
        ))
    })?;
    let mut store: AccountStore =
        toml::from_str(text).map_err(|source| ConfigError::DecodeToml { path, source })?;
    dedupe_accounts(&mut store.accounts);
    Ok(store)
}

/// Persists the account store atomically with `0600` permissions.
pub fn save_account_store(config_dir: &Path, store: &AccountStore) -> Result<()> {
    let path = accounts_path(config_dir);
    let data = toml::to_string(store).map_err(|source| ConfigError::EncodeToml { path, source })?;
    write_atomic(config_dir, ".accounts-", ACCOUNTS_FILE, data.as_bytes())
}

/// Inserts or updates `account`, then saves the store.
///
/// The provider and id are normalized (the id is derived from the label or
/// provider when empty), the API key is sanitized, and new accounts receive the
/// next free `priority` and become active when their provider has no active
/// account yet.
pub fn upsert_account(config_dir: &Path, account: ProviderAccount) -> Result<AccountStore> {
    let provider = normalize_provider(&account.provider);
    if provider.is_empty() {
        return Err(ConfigError::message("provider name must not be empty"));
    }

    let id_source = if account.id.trim().is_empty() {
        if account.label.trim().is_empty() {
            provider.as_str()
        } else {
            account.label.as_str()
        }
    } else {
        account.id.as_str()
    };
    let id = slugify_account_id(id_source);

    let mut account = account;
    account.provider = provider.clone();
    account.id = id.clone();
    account.label = account.label.trim().to_string();
    account.api_key = sanitize_api_key(&account.api_key);
    account.base_url = account.base_url.trim().to_string();
    account.cooldown_reason = account.cooldown_reason.trim().to_string();

    let mut store = load_account_store(config_dir)?;
    dedupe_accounts(&mut store.accounts);
    match store
        .accounts
        .iter_mut()
        .find(|existing| normalize_provider(&existing.provider) == provider && existing.id == id)
    {
        Some(existing) => {
            // A zero priority means "unspecified": keep the stored ordering.
            let stored_priority = existing.priority;
            if account.priority == 0 {
                account.priority = stored_priority;
            }
            // Preserve transient state the caller did not provide.
            if account.cooldown_until.is_none() {
                account.cooldown_until = existing.cooldown_until.take();
            }
            if account.cooldown_reason.is_empty() {
                account.cooldown_reason = std::mem::take(&mut existing.cooldown_reason);
            }
            if account.last_used_at.is_none() {
                account.last_used_at = existing.last_used_at.take();
            }
            *existing = account;
        }
        None => {
            if account.priority == 0 {
                account.priority = next_priority(&store.accounts, &provider);
            }
            store
                .active
                .entry(provider.clone())
                .or_insert_with(|| id.clone());
            store.accounts.push(account);
        }
    }

    // Keep the sticky pointer consistent even for pre-existing sparse states.
    store.active.entry(provider).or_insert(id);

    save_account_store(config_dir, &store)?;
    Ok(store)
}

/// Removes one account. Returns `Ok(false)` when it did not exist.
///
/// When the removed account was active, the next remaining enabled account (or
/// failing that, any remaining account) for the provider becomes active; when
/// none remain, the provider's active entry is removed.
pub fn remove_account(config_dir: &Path, provider: &str, account_id: &str) -> Result<bool> {
    let provider = normalize_provider(provider);
    let id = slugify_account_id(account_id);

    let mut store = load_account_store(config_dir)?;
    let before = store.accounts.len();
    store
        .accounts
        .retain(|account| !(normalize_provider(&account.provider) == provider && account.id == id));
    if store.accounts.len() == before {
        return Ok(false);
    }

    let active_id = store.active.get(&provider).map(String::as_str);
    if active_id == Some(id.as_str()) {
        let mut remaining = accounts_for(&store.accounts, &provider);
        sort_with_active(&mut remaining, None);
        let next = remaining
            .iter()
            .find(|account| account.enabled)
            .or_else(|| remaining.first())
            .map(|account| account.id.clone());
        match next {
            Some(next) => {
                store.active.insert(provider, next);
            }
            None => {
                store.active.remove(&provider);
            }
        }
    }

    save_account_store(config_dir, &store)?;
    Ok(true)
}

/// Marks `account_id` as the sticky active account for `provider`.
pub fn set_active_account(
    config_dir: &Path,
    provider: &str,
    account_id: &str,
) -> Result<AccountStore> {
    let provider = normalize_provider(provider);
    let id = slugify_account_id(account_id);

    let mut store = load_account_store(config_dir)?;
    if !store
        .accounts
        .iter()
        .any(|account| normalize_provider(&account.provider) == provider && account.id == id)
    {
        return Err(ConfigError::message(format!(
            "unknown account {id} for provider {provider}"
        )));
    }

    store.active.insert(provider, id);
    save_account_store(config_dir, &store)?;
    Ok(store)
}

/// Enables or disables automatic failover for `provider`.
pub fn set_auto_failover(config_dir: &Path, provider: &str, enabled: bool) -> Result<AccountStore> {
    let provider = normalize_provider(provider);
    if provider.is_empty() {
        return Err(ConfigError::message("provider name must not be empty"));
    }

    let mut store = load_account_store(config_dir)?;
    store.auto_failover.insert(provider, enabled);
    save_account_store(config_dir, &store)?;
    Ok(store)
}

/// Records a cooldown for `account_id` until `until_rfc3339`.
pub fn mark_account_cooldown(
    config_dir: &Path,
    provider: &str,
    account_id: &str,
    until_rfc3339: &str,
    reason: &str,
) -> Result<AccountStore> {
    update_account(config_dir, provider, account_id, |account| {
        let until = until_rfc3339.trim();
        if chrono::DateTime::parse_from_rfc3339(until).is_err() {
            return Err(ConfigError::message(format!(
                "invalid cooldown timestamp {until:?}"
            )));
        }
        account.cooldown_until = Some(until.to_string());
        account.cooldown_reason = reason.trim().to_string();
        Ok(())
    })
}

/// Clears any cooldown recorded for `account_id`.
pub fn clear_account_cooldown(
    config_dir: &Path,
    provider: &str,
    account_id: &str,
) -> Result<AccountStore> {
    update_account(config_dir, provider, account_id, |account| {
        account.cooldown_until = None;
        account.cooldown_reason.clear();
        Ok(())
    })
}

/// Redacts an API key for display. Short keys reveal only that a key exists;
/// longer keys expose at most their last four characters.
#[must_use]
pub fn mask_api_key(key: &str) -> String {
    if key.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() < 8 {
        return "••••".to_string();
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("••••{tail}")
}

fn normalize_provider(provider: &str) -> String {
    provider.trim().to_ascii_lowercase()
}

fn accounts_for<'a>(accounts: &'a [ProviderAccount], provider: &str) -> Vec<&'a ProviderAccount> {
    accounts
        .iter()
        .filter(|account| normalize_provider(&account.provider) == provider)
        .collect()
}

fn sort_with_active(accounts: &mut [&ProviderAccount], active: Option<&str>) {
    accounts.sort_by(|a, b| {
        let a_active = Some(a.id.as_str()) == active;
        let b_active = Some(b.id.as_str()) == active;
        b_active
            .cmp(&a_active)
            .then_with(|| a.priority.cmp(&b.priority))
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn next_priority(accounts: &[ProviderAccount], provider: &str) -> u32 {
    accounts
        .iter()
        .filter(|account| normalize_provider(&account.provider) == provider)
        .map(|account| account.priority)
        .max()
        .map_or(0, |priority| priority.saturating_add(1))
}

/// Collapses duplicate `(normalized_provider, id)` entries left by hand edits
/// so cooldown and failover state stay deterministic. The first entry wins;
/// later duplicates only fill fields the first one left empty.
fn dedupe_accounts(accounts: &mut Vec<ProviderAccount>) {
    let mut seen: HashSet<(String, String)> = HashSet::with_capacity(accounts.len());
    let mut deduped: Vec<ProviderAccount> = Vec::with_capacity(accounts.len());
    for account in accounts.drain(..) {
        let key = (normalize_provider(&account.provider), account.id.clone());
        if seen.insert(key.clone()) {
            deduped.push(account);
            continue;
        }
        if let Some(existing) = deduped
            .iter_mut()
            .find(|existing| (normalize_provider(&existing.provider), existing.id.clone()) == key)
        {
            merge_account(existing, account);
        }
    }
    *accounts = deduped;
}

fn merge_account(existing: &mut ProviderAccount, duplicate: ProviderAccount) {
    if existing.provider.is_empty() {
        existing.provider = duplicate.provider;
    }
    if existing.label.is_empty() {
        existing.label = duplicate.label;
    }
    if existing.api_key.is_empty() {
        existing.api_key = duplicate.api_key;
    }
    if existing.base_url.is_empty() {
        existing.base_url = duplicate.base_url;
    }
    if existing.priority == 0 {
        existing.priority = duplicate.priority;
    }
    if existing.cooldown_until.is_none() {
        existing.cooldown_until = duplicate.cooldown_until;
    }
    if existing.cooldown_reason.is_empty() {
        existing.cooldown_reason = duplicate.cooldown_reason;
    }
    if existing.last_used_at.is_none() {
        existing.last_used_at = duplicate.last_used_at;
    }
}

fn update_account<F>(
    config_dir: &Path,
    provider: &str,
    account_id: &str,
    update: F,
) -> Result<AccountStore>
where
    F: FnOnce(&mut ProviderAccount) -> Result<()>,
{
    let provider = normalize_provider(provider);
    let id = slugify_account_id(account_id);

    let mut store = load_account_store(config_dir)?;
    let account = store
        .accounts
        .iter_mut()
        .find(|account| normalize_provider(&account.provider) == provider && account.id == id)
        .ok_or_else(|| {
            ConfigError::message(format!("unknown account {id} for provider {provider}"))
        })?;
    update(account)?;

    save_account_store(config_dir, &store)?;
    Ok(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn account(provider: &str, id: &str, priority: u32) -> ProviderAccount {
        ProviderAccount {
            id: id.to_string(),
            provider: provider.to_string(),
            label: id.to_string(),
            priority,
            enabled: true,
            ..ProviderAccount::default()
        }
    }

    #[test]
    fn slugify_normalizes_ids() {
        assert_eq!(slugify_account_id("Work Account"), "work-account");
        assert_eq!(slugify_account_id("  --Work--Acct--  "), "work-acct");
        assert_eq!(slugify_account_id("a_b.c/d"), "a-b-c-d");
        assert_eq!(slugify_account_id("Ünïcode!!"), "n-code");
        assert_eq!(slugify_account_id(""), "account");
        assert_eq!(slugify_account_id("---"), "account");
        assert_eq!(slugify_account_id("ABC123"), "abc123");
    }

    #[test]
    fn paths_are_derived_from_config_dir() {
        let config_dir = Path::new("/tmp/conf");
        assert_eq!(
            accounts_path(config_dir),
            Path::new("/tmp/conf/accounts.toml")
        );
    }

    #[test]
    fn missing_store_is_empty_and_defaults() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing");
        let store = load_account_store(&missing).unwrap();
        assert_eq!(store, AccountStore::default());
        assert!(store.is_auto_failover("deepseek"));
        assert!(store.active_account_id("deepseek").is_none());
        assert!(store.accounts_for("deepseek").is_empty());
        assert!(store.enabled_failover_chain("deepseek").is_empty());
    }

    #[test]
    fn save_and_load_roundtrip_with_private_permissions() {
        let dir = TempDir::new().unwrap();
        let config_dir = dir.path().join("nested").join("config");

        let mut store = AccountStore {
            accounts: vec![ProviderAccount {
                id: "work".into(),
                provider: "openrouter".into(),
                label: "Work".into(),
                api_key: "sk-or-secret".into(),
                base_url: "https://example.test/v1".into(),
                priority: 3,
                enabled: true,
                ..ProviderAccount::default()
            }],
            ..AccountStore::default()
        };
        store.active.insert("openrouter".into(), "work".into());
        store.auto_failover.insert("openrouter".into(), false);
        save_account_store(&config_dir, &store).unwrap();

        let loaded = load_account_store(&config_dir).unwrap();
        assert_eq!(loaded, store);
        assert!(!loaded.is_auto_failover("OPENROUTER"));
        assert_eq!(loaded.active_account_id("OpenRouter"), Some("work"));

        #[cfg(unix)]
        {
            assert_eq!(
                crate::fsutil::permissions(&accounts_path(&config_dir)),
                Some(0o600)
            );
            assert_eq!(crate::fsutil::permissions(&config_dir), Some(0o700));
        }

        for entry in fs::read_dir(&config_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".accounts-"), "leftover {name}");
        }
    }

    #[test]
    fn legacy_profile_dir_field_is_ignored_on_load() {
        let dir = TempDir::new().unwrap();
        let config_dir = dir.path().join("config");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            accounts_path(&config_dir),
            "[active]\nclaude = \"work\"\n\n[[accounts]]\nid = \"work\"\nprovider = \"claude\"\nlabel = \"Work\"\napi_key = \"sk-ant-secret\"\nprofile_dir = \"/old/legacy/profile\"\npriority = 1\nenabled = true\n",
        )
        .unwrap();

        let store = load_account_store(&config_dir).unwrap();
        assert_eq!(store.accounts.len(), 1);
        assert_eq!(store.accounts[0].id, "work");
        assert_eq!(store.accounts[0].provider, "claude");
        assert_eq!(store.accounts[0].api_key, "sk-ant-secret");
        assert_eq!(store.accounts[0].priority, 1);
        assert_eq!(store.active_account_id("claude"), Some("work"));

        // Re-saving drops the unknown legacy field without error.
        save_account_store(&config_dir, &store).unwrap();
        let text = fs::read_to_string(accounts_path(&config_dir)).unwrap();
        assert!(!text.contains("profile_dir"), "{text}");
        assert_eq!(load_account_store(&config_dir).unwrap(), store);
    }

    #[test]
    fn deserialization_defaults_and_skips_empty_fields() {
        let store: AccountStore = toml::from_str(
            "[active]\ndeepseek = \"personal\"\n\n[[accounts]]\nid = \"personal\"\nprovider = \"deepseek\"\nlabel = \"Personal\"\n",
        )
        .unwrap();
        assert!(store.is_auto_failover("deepseek"));
        assert_eq!(store.accounts.len(), 1);
        assert!(store.accounts[0].enabled);
        assert_eq!(store.accounts[0].priority, 0);
        assert!(store.accounts[0].cooldown_until.is_none());

        let serialized = toml::to_string(&store).unwrap();
        assert!(!serialized.contains("api_key"), "{serialized}");
        assert!(!serialized.contains("cooldown_until"), "{serialized}");
        assert!(!serialized.contains("auto_failover"), "{serialized}");

        let empty = toml::to_string(&AccountStore::default()).unwrap();
        assert_eq!(empty.trim(), "");
    }

    #[test]
    fn malformed_store_is_reported() {
        let dir = TempDir::new().unwrap();
        fs::write(accounts_path(dir.path()), b"not = [valid").unwrap();
        let err = load_account_store(dir.path()).unwrap_err();
        assert!(err.to_string().starts_with("config: decode"), "{err}");
    }

    #[test]
    fn upsert_normalizes_and_assigns_priorities() {
        let dir = TempDir::new().unwrap();
        let config_dir = dir.path();

        let store = upsert_account(
            config_dir,
            ProviderAccount {
                provider: "  OpenRouter ".into(),
                label: "Work Account".into(),
                api_key: "  sk-or-secret\n".into(),
                ..ProviderAccount::default()
            },
        )
        .unwrap();

        assert_eq!(store.accounts.len(), 1);
        let created = &store.accounts[0];
        assert_eq!(created.provider, "openrouter");
        assert_eq!(created.id, "work-account");
        assert_eq!(created.label, "Work Account");
        assert_eq!(created.api_key, "sk-or-secret");
        assert_eq!(created.priority, 0);
        assert_eq!(store.active_account_id("openrouter"), Some("work-account"));

        let store = upsert_account(config_dir, account("openrouter", "Personal", 99)).unwrap();
        assert_eq!(store.accounts.len(), 2);
        // A caller-supplied priority is preserved.
        assert_eq!(store.accounts[1].priority, 99);
        // The first account stays active.
        assert_eq!(store.active_account_id("openrouter"), Some("work-account"));

        // Priorities are allocated per provider, not globally.
        let store = upsert_account(config_dir, account("groq", "main", 0)).unwrap();
        assert_eq!(store.active_account_id("groq"), Some("main"));
        assert_eq!(store.accounts.len(), 3);
        let groq = store
            .accounts
            .iter()
            .find(|account| account.provider == "groq")
            .unwrap();
        assert_eq!(groq.priority, 0);
    }

    #[test]
    fn load_dedupes_accounts_by_provider_and_id() {
        let dir = TempDir::new().unwrap();
        fs::write(
            accounts_path(dir.path()),
            "[[accounts]]\nid = \"work\"\nprovider = \"Claude\"\nlabel = \"First\"\npriority = 2\napi_key = \"sk-first\"\n\n[[accounts]]\nid = \"work\"\nprovider = \"claude\"\nlabel = \"Second\"\npriority = 5\napi_key = \"sk-second\"\ncooldown_until = \"2030-01-01T00:00:00Z\"\n\n[[accounts]]\nid = \"work\"\nprovider = \"openrouter\"\nlabel = \"Other provider\"\npriority = 1\n",
        )
        .unwrap();

        let store = load_account_store(dir.path()).unwrap();
        assert_eq!(store.accounts.len(), 2, "{:?}", store.accounts);
        let claude = store
            .accounts
            .iter()
            .find(|account| normalize_provider(&account.provider) == "claude")
            .unwrap();
        assert_eq!(claude.label, "First");
        assert_eq!(claude.api_key, "sk-first");
        assert_eq!(claude.priority, 2);
        // The duplicate only fills state the first entry lacked.
        assert_eq!(
            claude.cooldown_until.as_deref(),
            Some("2030-01-01T00:00:00Z")
        );
        assert_eq!(store.accounts_for("claude").len(), 1);
        assert_eq!(store.accounts_for("openrouter").len(), 1);

        // Upserting an existing duplicate keeps the store deduplicated.
        upsert_account(dir.path(), account("claude", "work", 0)).unwrap();
        let store = load_account_store(dir.path()).unwrap();
        assert_eq!(store.accounts_for("claude").len(), 1);
    }

    #[test]
    fn upsert_updates_in_place_and_preserves_transient_state() {
        let dir = TempDir::new().unwrap();
        let config_dir = dir.path();

        upsert_account(config_dir, account("openrouter", "work", 0)).unwrap();
        let store = mark_account_cooldown(
            config_dir,
            "openrouter",
            "work",
            "2030-01-01T00:00:00Z",
            "rate limited",
        )
        .unwrap();
        assert_eq!(
            store.accounts[0].cooldown_until.as_deref(),
            Some("2030-01-01T00:00:00Z")
        );

        let mut update = account("openrouter", "work", 0);
        update.label = "Renamed".into();
        let store = upsert_account(config_dir, update).unwrap();

        assert_eq!(store.accounts.len(), 1);
        let updated = &store.accounts[0];
        assert_eq!(updated.label, "Renamed");
        assert_eq!(updated.priority, 0);
        // Cooldown state survives an unrelated update.
        assert_eq!(
            updated.cooldown_until.as_deref(),
            Some("2030-01-01T00:00:00Z")
        );
        assert_eq!(updated.cooldown_reason, "rate limited");

        // A non-zero priority may be changed through upsert.
        let mut reprioritized = account("openrouter", "work", 7);
        reprioritized.label = "Renamed".into();
        let store = upsert_account(config_dir, reprioritized).unwrap();
        assert_eq!(store.accounts[0].priority, 7);
    }

    #[test]
    fn upsert_rejects_empty_provider() {
        let dir = TempDir::new().unwrap();
        let err = upsert_account(dir.path(), account("   ", "work", 0)).unwrap_err();
        assert!(err.to_string().contains("provider name"), "{err}");
    }

    #[test]
    fn ordering_prefers_active_then_priority_then_id() {
        let store = AccountStore {
            active: BTreeMap::from([("openrouter".to_string(), "third".to_string())]),
            accounts: vec![
                account("openrouter", "second", 1),
                account("openrouter", "first", 1),
                account("openrouter", "third", 9),
                account("groq", "other", 0),
            ],
            ..AccountStore::default()
        };

        let ids: Vec<&str> = store
            .accounts_for("openrouter")
            .into_iter()
            .map(|account| account.id.as_str())
            .collect();
        assert_eq!(ids, ["third", "first", "second"]);

        // Unknown providers and active pointers degrade gracefully.
        let ids: Vec<&str> = store
            .accounts_for("OpenRouter")
            .into_iter()
            .map(|account| account.id.as_str())
            .collect();
        assert_eq!(ids, ["third", "first", "second"]);

        let no_active = AccountStore {
            accounts: vec![account("groq", "b", 2), account("groq", "a", 2)],
            ..AccountStore::default()
        };
        let ids: Vec<&str> = no_active
            .accounts_for("groq")
            .into_iter()
            .map(|account| account.id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b"]);
    }

    #[test]
    fn failover_chain_skips_disabled_accounts() {
        let store = AccountStore {
            active: BTreeMap::from([("openrouter".to_string(), "disabled".to_string())]),
            accounts: vec![
                account("openrouter", "disabled", 0),
                account("openrouter", "backup", 5),
                account("openrouter", "primary", 2),
            ],
            ..AccountStore::default()
        };
        let mut store = store;
        store.accounts[0].enabled = false;

        let chain: Vec<String> = store
            .enabled_failover_chain("openrouter")
            .into_iter()
            .map(|account| account.id)
            .collect();
        assert_eq!(chain, ["primary", "backup"]);
        // The full listing still includes the disabled account, first.
        assert_eq!(store.accounts_for("openrouter").len(), 3);
    }

    #[test]
    fn remove_account_updates_active_and_reports_changes() {
        let dir = TempDir::new().unwrap();
        let config_dir = dir.path();

        upsert_account(config_dir, account("openrouter", "first", 0)).unwrap();
        upsert_account(config_dir, account("openrouter", "second", 0)).unwrap();
        let store = upsert_account(config_dir, account("openrouter", "third", 0)).unwrap();
        assert_eq!(store.active_account_id("openrouter"), Some("first"));

        assert!(remove_account(config_dir, "OpenRouter", "First").unwrap());
        let store = load_account_store(config_dir).unwrap();
        assert_eq!(store.accounts.len(), 2);
        assert_eq!(store.active_account_id("openrouter"), Some("second"));

        // Removing the non-active account leaves the pointer alone.
        assert!(remove_account(config_dir, "openrouter", "third").unwrap());
        let store = load_account_store(config_dir).unwrap();
        assert_eq!(store.active_account_id("openrouter"), Some("second"));

        // Removing the last account drops the active entry.
        assert!(remove_account(config_dir, "openrouter", "second").unwrap());
        let store = load_account_store(config_dir).unwrap();
        assert!(store.accounts.is_empty());
        assert!(store.active_account_id("openrouter").is_none());
        assert!(!store.active.contains_key("openrouter"));

        assert!(!remove_account(config_dir, "openrouter", "second").unwrap());
    }

    #[test]
    fn remove_account_prefers_enabled_replacement() {
        let dir = TempDir::new().unwrap();
        let config_dir = dir.path();

        upsert_account(config_dir, account("groq", "active", 0)).unwrap();
        let mut disabled = account("groq", "next", 0);
        disabled.enabled = false;
        upsert_account(config_dir, disabled).unwrap();
        upsert_account(config_dir, account("groq", "enabled", 0)).unwrap();

        assert!(remove_account(config_dir, "groq", "active").unwrap());
        let store = load_account_store(config_dir).unwrap();
        assert_eq!(
            store.active_account_id("groq"),
            Some("enabled"),
            "expected the enabled replacement"
        );
    }

    #[test]
    fn set_active_account_validates_membership() {
        let dir = TempDir::new().unwrap();
        let config_dir = dir.path();

        upsert_account(config_dir, account("openrouter", "first", 0)).unwrap();
        upsert_account(config_dir, account("openrouter", "second", 0)).unwrap();

        let store = set_active_account(config_dir, "OpenRouter", "Second").unwrap();
        assert_eq!(store.active_account_id("openrouter"), Some("second"));

        let err = set_active_account(config_dir, "openrouter", "missing").unwrap_err();
        assert!(err.to_string().contains("unknown account"), "{err}");

        // Accounts of another provider do not satisfy the lookup.
        let err = set_active_account(config_dir, "groq", "first").unwrap_err();
        assert!(err.to_string().contains("unknown account"), "{err}");
    }

    #[test]
    fn auto_failover_defaults_true_and_persists() {
        let dir = TempDir::new().unwrap();
        let config_dir = dir.path();

        assert!(
            load_account_store(config_dir)
                .unwrap()
                .is_auto_failover("groq")
        );

        let store = set_auto_failover(config_dir, "Groq", false).unwrap();
        assert!(!store.is_auto_failover("groq"));
        assert!(store.is_auto_failover("openrouter"));

        let reloaded = load_account_store(config_dir).unwrap();
        assert!(!reloaded.is_auto_failover("groq"));
        assert_eq!(reloaded.auto_failover.get("groq"), Some(&false));

        set_auto_failover(config_dir, "groq", true).unwrap();
        assert!(
            load_account_store(config_dir)
                .unwrap()
                .is_auto_failover("groq")
        );

        let err = set_auto_failover(config_dir, " ", true).unwrap_err();
        assert!(err.to_string().contains("provider name"), "{err}");
    }

    #[test]
    fn cooldown_mark_and_clear() {
        let dir = TempDir::new().unwrap();
        let config_dir = dir.path();

        upsert_account(config_dir, account("openrouter", "work", 0)).unwrap();

        let store = mark_account_cooldown(
            config_dir,
            "OpenRouter",
            "Work",
            " 2030-01-01T00:00:00Z ",
            " 429 ",
        )
        .unwrap();
        assert_eq!(
            store.accounts[0].cooldown_until.as_deref(),
            Some("2030-01-01T00:00:00Z")
        );
        assert_eq!(store.accounts[0].cooldown_reason, "429");

        let reloaded = load_account_store(config_dir).unwrap();
        assert_eq!(
            reloaded.accounts[0].cooldown_until.as_deref(),
            Some("2030-01-01T00:00:00Z")
        );

        let store = clear_account_cooldown(config_dir, "openrouter", "work").unwrap();
        assert!(store.accounts[0].cooldown_until.is_none());
        assert!(store.accounts[0].cooldown_reason.is_empty());

        let err =
            mark_account_cooldown(config_dir, "openrouter", "ghost", "2030", "x").unwrap_err();
        assert!(err.to_string().contains("unknown account"), "{err}");
        let err = clear_account_cooldown(config_dir, "groq", "work").unwrap_err();
        assert!(err.to_string().contains("unknown account"), "{err}");

        // A known account rejects an obviously invalid timestamp.
        let err = mark_account_cooldown(config_dir, "openrouter", "work", "2030", "x").unwrap_err();
        assert!(
            err.to_string().contains("invalid cooldown timestamp"),
            "{err}"
        );
    }

    #[test]
    fn account_debug_redacts_api_keys() {
        let account = ProviderAccount {
            id: "work".into(),
            provider: "claude".into(),
            label: "Work".into(),
            api_key: "sk-ant-supersecret".into(),
            ..ProviderAccount::default()
        };
        let debug = format!("{account:?}");
        assert!(!debug.contains("supersecret"), "{debug}");
        assert!(debug.contains("api_key"), "{debug}");

        let store = AccountStore {
            accounts: vec![account],
            ..AccountStore::default()
        };
        let debug = format!("{store:?}");
        assert!(!debug.contains("supersecret"), "{debug}");
        assert!(debug.contains("ProviderAccount"), "{debug}");
    }

    #[test]
    fn mask_api_key_never_exposes_secrets() {
        assert_eq!(mask_api_key(""), "");
        assert_eq!(mask_api_key("short"), "••••");
        assert_eq!(mask_api_key("1234567"), "••••");
        assert_eq!(mask_api_key("12345678"), "••••5678");
        assert_eq!(mask_api_key("sk-or-very-secret-value"), "••••alue");

        let masked = mask_api_key("sk-live-supersecret");
        assert!(!masked.contains("supersecret"), "{masked}");
        assert!(masked.ends_with("cret"), "{masked}");
    }
}
