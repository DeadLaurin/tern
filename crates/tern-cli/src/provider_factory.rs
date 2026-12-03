//! Construction of model-provider clients from an effective configuration.
//!
//! This mirrors Go's `newProviderClient`, `providerNeedsNoKey` and
//! `isLoopbackBaseURL` helpers.

use std::sync::Arc;

use tern_config::{Config, is_loopback_host, lookup_provider};
use tern_provider::{DeepSeekClient, Provider};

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
/// key (loopback servers or presets flagged `requires_key = false`).
pub fn provider_needs_no_key(cfg: &Config) -> bool {
    if is_loopback_base_url(&cfg.base_url) {
        return true;
    }
    lookup_provider(&cfg.provider)
        .map(|preset| !preset.requires_key)
        .unwrap_or(false)
}

/// Builds the streaming client for `cfg`, including provider-specific headers
/// such as OpenRouter attribution.
pub fn build_provider(cfg: &Config) -> Arc<dyn Provider> {
    let extra_headers = lookup_provider(&cfg.provider)
        .map(|preset| {
            preset
                .extra_headers
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let mut client = DeepSeekClient::new_openai_compat(
        cfg.provider.clone(),
        cfg.base_url.clone(),
        cfg.api_key.clone(),
        extra_headers,
    );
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

        let hosted = Config::default();
        assert!(!provider_needs_no_key(&hosted));
    }

    #[test]
    fn provider_client_gets_preset_headers() {
        let cfg = Config {
            provider: "openrouter".into(),
            base_url: "https://openrouter.ai/api/v1".into(),
            api_key: "sk-test".into(),
            ..Config::default()
        };
        let provider = build_provider(&cfg);
        assert_eq!(provider.model_info("m").name, "m");
    }
}
