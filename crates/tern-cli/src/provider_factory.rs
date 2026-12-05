//! Construction of model-provider clients from an effective configuration.
//!
//! This mirrors Go's `newProviderClient`, `providerNeedsNoKey` and
//! `isLoopbackBaseURL` helpers. Two backend families are supported:
//!
//! * hosted/local OpenAI-compatible APIs ([`DeepSeekClient`]),
//! * the native Anthropic Messages API ([`tern_provider::AnthropicClient`]).
//!
//! Multi-account API providers are wrapped in a [`FailoverProvider`].

use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tern_config::{
    AccountStore, Config, ProviderAccount, is_loopback_host, load_account_store, lookup_provider,
    mark_account_cooldown, set_active_account,
};
use tern_provider::{
    AnthropicClient, DeepSeekClient, FailoverCandidate, FailoverProvider, Provider,
};

/// The backend family selected for a configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderBackend {
    /// Native Anthropic Messages API client.
    Anthropic,
    /// OpenAI-compatible HTTP client.
    OpenAiCompat,
}

/// Reports whether `raw_url` targets a loopback host.
///
/// Local OpenAI-compatible servers (Ollama, LM Studio, vLLM, llama.cpp) usually
/// run without authentication, so tern must not demand a hosted-provider API
/// key for them.
pub fn is_loopback_base_url(raw_url: &str) -> bool {
    let raw_url = raw_url.trim();
    if raw_url.is_empty() {
        return false;
    }
    let Ok(url) = url::Url::parse(raw_url) else {
        return false;
    };
    url.host_str().map(is_loopback_host).unwrap_or(false)
}

/// Reports whether `cfg` targets a provider that does not require a hosted API
/// key (loopback servers or keyless local presets).
pub fn provider_needs_no_key(cfg: &Config) -> bool {
    if is_loopback_base_url(&cfg.base_url) {
        return true;
    }
    lookup_provider(&cfg.provider)
        .map(|preset| !preset.requires_key)
        .unwrap_or(false)
}

/// Resolves which backend family [`build_provider`] will construct.
pub fn provider_backend(cfg: &Config) -> ProviderBackend {
    if cfg.provider.eq_ignore_ascii_case("claude") || cfg.provider.eq_ignore_ascii_case("anthropic")
    {
        return ProviderBackend::Anthropic;
    }
    ProviderBackend::OpenAiCompat
}

/// Builds the streaming client for `cfg` without a config directory.
///
/// Kept for callers that do not need per-account failover. Prefer
/// [`build_provider_with_config_dir`] when the tern config directory is known.
pub fn build_provider(cfg: &Config) -> Arc<dyn Provider> {
    build_provider_with_config_dir(cfg, None)
}

/// Builds the streaming client for `cfg`, resolving multi-account failover
/// chains from the account store under `config_dir` when provided.
pub fn build_provider_with_config_dir(
    cfg: &Config,
    config_dir: Option<&Path>,
) -> Arc<dyn Provider> {
    if let Some(dir) = config_dir
        && let Ok(store) = load_account_store(dir)
    {
        // Only accounts that can actually authenticate belong in the chain.
        // A logged-out account must never silently inherit the provider-wide
        // key, otherwise every candidate becomes a copy of the same account.
        let chain = usable_failover_chain(cfg, &store);
        if !chain.is_empty() {
            if chain.len() >= 2
                && store.is_auto_failover(&cfg.provider)
                && let Some(provider) = build_failover_provider(cfg, dir, &store)
            {
                return Arc::new(provider);
            }
            // With failover disabled, always use the sticky active account
            // (first in the chain) instead of falling back to the provider-wide
            // key and ignoring the selected account.
            return build_account_provider(cfg, &chain[0], None);
        }
    }

    match provider_backend(cfg) {
        ProviderBackend::Anthropic => Arc::new(AnthropicClient::new(
            cfg.api_key.clone(),
            cfg.base_url.clone(),
        )),
        ProviderBackend::OpenAiCompat => build_openai_compat(cfg),
    }
}

/// Returns the enabled accounts for `cfg.provider` that can authenticate.
///
/// Accounts without their own key are dropped for hosted API providers: their
/// [`account_api_key`] would otherwise fall back to `cfg.api_key`, producing a
/// failover chain that repeats the same provider-wide key. Keyless local
/// providers keep every account.
fn usable_failover_chain(cfg: &Config, store: &AccountStore) -> Vec<ProviderAccount> {
    store
        .enabled_failover_chain(&cfg.provider)
        .into_iter()
        .filter(|account| !account_is_keyless_for_hosted(cfg, account))
        .collect()
}

fn account_is_keyless_for_hosted(cfg: &Config, account: &ProviderAccount) -> bool {
    if !account.api_key.trim().is_empty() {
        return false;
    }
    if provider_needs_no_key(cfg) {
        return false;
    }
    // An account that points at its own loopback server needs no key either.
    !is_loopback_base_url(&account_base_url(cfg, account))
}

/// Builds a concrete [`FailoverProvider`] for the enabled accounts of
/// `cfg.provider`. Returns `None` when no accounts are configured.
///
/// The callback persists the failed account's cooldown and the newly selected
/// active account into `config_dir` so the next process resumes the same chain
/// position.
fn build_failover_provider(
    cfg: &Config,
    config_dir: &Path,
    store: &AccountStore,
) -> Option<FailoverProvider> {
    let chain = usable_failover_chain(cfg, store);
    if chain.is_empty() {
        return None;
    }

    let candidates = failover_candidates_for_chain(cfg, &chain);
    let dir = config_dir.to_path_buf();
    let callback = Arc::new(move |event: &tern_provider::FailoverEvent| {
        let _ = mark_account_cooldown(
            &dir,
            &event.provider_name,
            &event.from_account_id,
            &event.cooldown_until,
            &event.reason,
        );
        let _ = set_active_account(&dir, &event.provider_name, &event.to_account_id);
    });

    Some(
        FailoverProvider::new(cfg.provider.clone(), candidates)
            .with_auto_failover(store.is_auto_failover(&cfg.provider))
            .with_on_failover(callback),
    )
}

fn failover_candidates_for_chain(
    cfg: &Config,
    chain: &[ProviderAccount],
) -> Vec<FailoverCandidate> {
    let max_retries = (chain.len() >= 2).then_some(0);
    chain
        .iter()
        .map(|account| failover_candidate(cfg, account, max_retries))
        .collect()
}

fn failover_candidate(
    cfg: &Config,
    account: &ProviderAccount,
    max_retries: Option<usize>,
) -> FailoverCandidate {
    let cooldown_until = account
        .cooldown_until
        .as_deref()
        .and_then(|raw| DateTime::parse_from_rfc3339(raw.trim()).ok())
        .map(|time| time.with_timezone(&Utc));
    let mut candidate = FailoverCandidate::new(
        account.id.clone(),
        account_label(account),
        build_account_provider(cfg, account, max_retries),
    );
    candidate.cooldown_until = cooldown_until;
    candidate.cooldown_reason = account.cooldown_reason.clone();
    candidate
}

fn account_label(account: &ProviderAccount) -> String {
    if account.label.trim().is_empty() {
        account.id.clone()
    } else {
        account.label.clone()
    }
}

fn build_account_provider(
    cfg: &Config,
    account: &ProviderAccount,
    max_retries: Option<usize>,
) -> Arc<dyn Provider> {
    match provider_backend(cfg) {
        ProviderBackend::Anthropic => {
            let client = AnthropicClient::new(
                account_api_key(cfg, account),
                account_base_url(cfg, account),
            );
            let client = match max_retries {
                Some(retries) => client.with_max_retries(retries),
                None => client,
            };
            Arc::new(client)
        }
        ProviderBackend::OpenAiCompat => build_openai_compat_with(
            cfg,
            account_base_url(cfg, account),
            account_api_key(cfg, account),
            max_retries,
        ),
    }
}

fn account_api_key(cfg: &Config, account: &ProviderAccount) -> String {
    if account.api_key.trim().is_empty() {
        cfg.api_key.clone()
    } else {
        account.api_key.trim().to_string()
    }
}

fn account_base_url(cfg: &Config, account: &ProviderAccount) -> String {
    if account.base_url.trim().is_empty() {
        cfg.base_url.clone()
    } else {
        account.base_url.trim().to_string()
    }
}

fn build_openai_compat(cfg: &Config) -> Arc<dyn Provider> {
    build_openai_compat_with(cfg, cfg.base_url.clone(), cfg.api_key.clone(), None)
}

fn build_openai_compat_with(
    cfg: &Config,
    base_url: String,
    api_key: String,
    max_retries: Option<usize>,
) -> Arc<dyn Provider> {
    let extra_headers = lookup_provider(&cfg.provider)
        .map(|preset| {
            preset
                .extra_headers
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let mut client =
        DeepSeekClient::new_openai_compat(cfg.provider.clone(), base_url, api_key, extra_headers);
    if let Some(retries) = max_retries {
        client = client.with_max_retries(retries);
    }
    if cfg.debug_cache {
        client = client.with_debug_cache_logger(Arc::new(|message: &str| {
            eprintln!("[cache] {message}");
        }));
    }
    Arc::new(client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn loopback_detection_uses_the_parsed_host() {
        assert!(is_loopback_base_url("http://localhost:11434/v1"));
        assert!(is_loopback_base_url("http://127.0.0.1:8000/v1"));
        assert!(is_loopback_base_url("http://[::1]:8000/v1"));
        assert!(!is_loopback_base_url("https://api.deepseek.com"));
        assert!(!is_loopback_base_url(
            "https://api.deepseek.com.evil.example"
        ));
        assert!(!is_loopback_base_url(""));
        assert!(!is_loopback_base_url("not a url"));
    }

    #[test]
    fn local_presets_do_not_require_keys() {
        let local = Config {
            provider: "ollama".into(),
            base_url: "http://localhost:11434/v1".into(),
            ..Config::default()
        };
        assert!(provider_needs_no_key(&local));

        let lmstudio = Config {
            provider: "lmstudio".into(),
            base_url: "http://127.0.0.1:1234/v1".into(),
            ..Config::default()
        };
        assert!(provider_needs_no_key(&lmstudio));

        let hosted = Config::default();
        assert!(!provider_needs_no_key(&hosted));
    }

    #[test]
    fn claude_and_anthropic_select_the_anthropic_client() {
        for provider in ["claude", "Anthropic"] {
            let cfg = Config {
                provider: provider.into(),
                base_url: "https://api.anthropic.com".into(),
                api_key: "sk-ant-test".into(),
                model: "claude-sonnet-4-5".into(),
                ..Config::default()
            };
            assert_eq!(provider_backend(&cfg), ProviderBackend::Anthropic);
            let provider = build_provider(&cfg);
            assert_eq!(
                provider.model_info("claude-sonnet-4-5").name,
                "claude-sonnet-4-5"
            );
        }
    }

    #[test]
    fn api_presets_select_the_openai_compatible_client() {
        for provider in [
            "deepseek",
            "openrouter",
            "openai",
            "gemini",
            "groq",
            "ollama",
        ] {
            let cfg = Config {
                provider: provider.into(),
                ..Config::default()
            };
            assert_eq!(
                provider_backend(&cfg),
                ProviderBackend::OpenAiCompat,
                "{provider}"
            );
            let built = build_provider(&cfg);
            assert_eq!(built.model_info("m").name, "m");
        }
    }

    #[test]
    fn provider_client_gets_preset_headers() {
        let cfg = Config {
            provider: "openrouter".into(),
            base_url: "https://openrouter.ai/api/v1".into(),
            api_key: "sk-test".into(),
            ..Config::default()
        };
        assert_eq!(provider_backend(&cfg), ProviderBackend::OpenAiCompat);
        let provider = build_provider(&cfg);
        assert_eq!(provider.model_info("m").name, "m");
    }

    fn api_cfg(provider: &str) -> Config {
        Config {
            provider: provider.into(),
            api_key: "sk-provider-default".into(),
            model: "deepseek-flash".into(),
            ..Config::default()
        }
    }

    #[test]
    fn two_accounts_build_a_failover_provider_in_chain_order() {
        let root = TempDir::new().unwrap();
        let dir = root.path();
        let cfg = api_cfg("deepseek");

        tern_config::upsert_account(
            dir,
            ProviderAccount {
                provider: "deepseek".into(),
                label: "Primary".into(),
                api_key: "sk-primary".into(),
                enabled: true,
                ..ProviderAccount::default()
            },
        )
        .unwrap();
        tern_config::upsert_account(
            dir,
            ProviderAccount {
                provider: "deepseek".into(),
                label: "Backup".into(),
                api_key: "sk-backup".into(),
                enabled: true,
                ..ProviderAccount::default()
            },
        )
        .unwrap();
        tern_config::set_active_account(dir, "deepseek", "backup").unwrap();
        let store = tern_config::load_account_store(dir).unwrap();

        let chain = usable_failover_chain(&cfg, &store);
        let candidates = failover_candidates_for_chain(&cfg, &chain);
        assert_eq!(candidates.len(), 2);
        let ids: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate.account_id.as_str())
            .collect();
        assert_eq!(ids, ["backup", "primary"]);
        assert_eq!(candidates[0].label, "Backup");

        let built = build_failover_provider(&cfg, dir, &store).expect("failover provider");
        assert_eq!(built.name(), "deepseek");
        assert_eq!(built.active_account_id().as_deref(), Some("backup"));
        assert!(built.select_account("primary"));
        assert_eq!(built.active_account_id().as_deref(), Some("primary"));

        let provider = build_provider_with_config_dir(&cfg, Some(dir));
        assert_eq!(provider.name(), "deepseek");
        assert_eq!(provider.model_info("m").name, "m");
    }

    #[test]
    fn a_single_account_builds_a_plain_client() {
        let root = TempDir::new().unwrap();
        let dir = root.path();
        let cfg = api_cfg("deepseek");
        tern_config::upsert_account(
            dir,
            ProviderAccount {
                provider: "deepseek".into(),
                label: "Only".into(),
                api_key: "sk-only".into(),
                enabled: true,
                ..ProviderAccount::default()
            },
        )
        .unwrap();

        let provider = build_provider_with_config_dir(&cfg, Some(dir));
        assert_eq!(provider.name(), "provider");
        assert_eq!(provider.model_info("deepseek-flash").name, "deepseek-flash");
    }

    #[test]
    fn disabled_auto_failover_uses_the_active_account_key() {
        let root = TempDir::new().unwrap();
        let dir = root.path();
        let cfg = api_cfg("deepseek");
        for label in ["One", "Two"] {
            tern_config::upsert_account(
                dir,
                ProviderAccount {
                    provider: "deepseek".into(),
                    label: label.into(),
                    api_key: format!("sk-{label}"),
                    enabled: true,
                    ..ProviderAccount::default()
                },
            )
            .unwrap();
        }
        tern_config::set_active_account(dir, "deepseek", "two").unwrap();
        tern_config::set_auto_failover(dir, "deepseek", false).unwrap();
        let store = tern_config::load_account_store(dir).unwrap();

        // The active account is used directly, never the provider-wide key.
        let chain = usable_failover_chain(&cfg, &store);
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].id, "two");
        assert_eq!(account_api_key(&cfg, &chain[0]), "sk-Two");
        assert_ne!(account_api_key(&cfg, &chain[0]), cfg.api_key);

        let provider = build_provider_with_config_dir(&cfg, Some(dir));
        assert_eq!(provider.name(), "provider");
    }

    #[test]
    fn logged_out_accounts_are_skipped_in_the_failover_chain() {
        let root = TempDir::new().unwrap();
        let dir = root.path();
        let cfg = api_cfg("deepseek");
        tern_config::upsert_account(
            dir,
            ProviderAccount {
                provider: "deepseek".into(),
                label: "Logged out".into(),
                api_key: String::new(),
                enabled: true,
                ..ProviderAccount::default()
            },
        )
        .unwrap();
        tern_config::upsert_account(
            dir,
            ProviderAccount {
                provider: "deepseek".into(),
                label: "Backup".into(),
                api_key: "sk-backup".into(),
                enabled: true,
                ..ProviderAccount::default()
            },
        )
        .unwrap();
        tern_config::set_active_account(dir, "deepseek", "logged-out").unwrap();
        let store = tern_config::load_account_store(dir).unwrap();

        let chain = usable_failover_chain(&cfg, &store);
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].id, "backup");
        assert_eq!(account_api_key(&cfg, &chain[0]), "sk-backup");
        assert_ne!(account_api_key(&cfg, &chain[0]), cfg.api_key);

        // No duplicate provider-wide key candidates.
        let chain = usable_failover_chain(&cfg, &store);
        let candidates = failover_candidates_for_chain(&cfg, &chain);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].account_id, "backup");
    }

    #[test]
    fn keyless_local_accounts_stay_in_the_chain() {
        let root = TempDir::new().unwrap();
        let dir = root.path();
        let cfg = Config {
            provider: "ollama".into(),
            base_url: "http://localhost:11434/v1".into(),
            model: "qwen2.5-coder:14b".into(),
            ..Config::default()
        };
        tern_config::upsert_account(
            dir,
            ProviderAccount {
                provider: "ollama".into(),
                label: "Local".into(),
                enabled: true,
                ..ProviderAccount::default()
            },
        )
        .unwrap();
        let store = tern_config::load_account_store(dir).unwrap();

        let chain = usable_failover_chain(&cfg, &store);
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].label, "Local");
    }

    #[test]
    fn cooldown_timestamps_are_parsed_for_candidates() {
        let root = TempDir::new().unwrap();
        let dir = root.path();
        let cfg = api_cfg("deepseek");
        tern_config::upsert_account(
            dir,
            ProviderAccount {
                provider: "deepseek".into(),
                label: "One".into(),
                api_key: "sk-one".into(),
                cooldown_until: Some("2030-01-02T03:04:05Z".into()),
                cooldown_reason: "quota".into(),
                enabled: true,
                ..ProviderAccount::default()
            },
        )
        .unwrap();
        tern_config::upsert_account(
            dir,
            ProviderAccount {
                provider: "deepseek".into(),
                label: "Two".into(),
                api_key: "sk-two".into(),
                enabled: true,
                ..ProviderAccount::default()
            },
        )
        .unwrap();
        tern_config::set_active_account(dir, "deepseek", "one").unwrap();
        let store = tern_config::load_account_store(dir).unwrap();

        let chain = usable_failover_chain(&cfg, &store);
        let candidates = failover_candidates_for_chain(&cfg, &chain);
        assert_eq!(candidates[0].account_id, "one");
        assert!(candidates[0].cooldown_until.is_some());
        assert_eq!(candidates[0].cooldown_reason, "quota");
        assert!(candidates[1].cooldown_until.is_none());
    }
}
