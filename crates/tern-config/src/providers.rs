//! Built-in provider presets and safe base URL → provider inference.
//!
//! Presets are grouped into two categories:
//!
//! * [`ProviderKind::Api`] — hosted OpenAI-compatible APIs that need a key.
//! * [`ProviderKind::Local`] — local inference servers that need no key.
//!
//! Matching is always performed on the parsed URL host (and port), never on a
//! substring, so hosts such as `https://evil.example/api.deepseek.com` cannot
//! spoof a preset.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use url::Url;

/// Category a built-in provider belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// Hosted API accessed with an API key.
    Api,
    /// Local inference server.
    Local,
}

impl ProviderKind {
    /// Stable identifier used in configuration files and JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Local => "local",
        }
    }

    /// Human-readable label shown in the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Api => "API Providers",
            Self::Local => "Local LLMs",
        }
    }
}

/// Describes a built-in model provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    /// Stable identifier used in configuration files (lowercase).
    pub name: &'static str,
    /// Human-readable name shown in the UI.
    pub display_name: &'static str,
    /// Canonical OpenAI-compatible base URL.
    pub base_url: &'static str,
    /// Environment variable holding the API key, empty when none is used.
    pub env_var: &'static str,
    /// Model used when the user did not select one.
    pub default_model: &'static str,
    /// Whether the provider requires an API key.
    pub requires_key: bool,
    /// Whether a no-cost tier exists.
    pub free_tier: bool,
    /// Privacy notice shown when the provider is selected.
    pub data_notice: &'static str,
    /// Extra HTTP headers required by the provider.
    pub extra_headers: &'static [(&'static str, &'static str)],
    /// Category the provider belongs to.
    pub kind: ProviderKind,
    /// Documentation URL for the provider.
    pub docs_url: &'static str,
}

impl ProviderPreset {
    /// Looks up an extra header by name.
    pub fn header(&self, name: &str) -> Option<&'static str> {
        self.extra_headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| *value)
    }

    /// Returns a fresh owned header map for request construction.
    pub fn extra_headers_map(&self) -> std::collections::BTreeMap<String, String> {
        self.extra_headers
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }
}

const NO_HEADERS: &[(&str, &str)] = &[];

static BUILTIN_PROVIDERS: [ProviderPreset; 11] = [
    // --- API Providers -----------------------------------------------------
    ProviderPreset {
        name: "deepseek",
        display_name: "DeepSeek API",
        base_url: "https://api.deepseek.com",
        env_var: "DEEPSEEK_API_KEY",
        default_model: "deepseek-flash",
        requires_key: true,
        free_tier: false,
        data_notice: "",
        extra_headers: NO_HEADERS,
        kind: ProviderKind::Api,
        docs_url: "https://platform.deepseek.com",
    },
    ProviderPreset {
        name: "openrouter",
        display_name: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        env_var: "OPENROUTER_API_KEY",
        default_model: "anthropic/claude-sonnet-4",
        requires_key: true,
        free_tier: true,
        data_notice: "Note: OpenRouter :free models may log prompts/outputs for provider training unless disabled in OpenRouter privacy settings.",
        extra_headers: &[
            ("HTTP-Referer", "https://tern.disgusting.work"),
            ("X-Title", "tern"),
        ],
        kind: ProviderKind::Api,
        docs_url: "https://openrouter.ai/docs",
    },
    ProviderPreset {
        name: "openai",
        display_name: "OpenAI",
        base_url: "https://api.openai.com/v1",
        env_var: "OPENAI_API_KEY",
        default_model: "gpt-4.1",
        requires_key: true,
        free_tier: false,
        data_notice: "",
        extra_headers: NO_HEADERS,
        kind: ProviderKind::Api,
        docs_url: "https://platform.openai.com",
    },
    ProviderPreset {
        name: "claude",
        display_name: "Anthropic Claude",
        base_url: "https://api.anthropic.com/v1",
        env_var: "ANTHROPIC_API_KEY",
        default_model: "claude-sonnet-4-5",
        requires_key: true,
        free_tier: false,
        data_notice: "",
        extra_headers: NO_HEADERS,
        kind: ProviderKind::Api,
        docs_url: "https://console.anthropic.com",
    },
    ProviderPreset {
        name: "gemini",
        display_name: "Google Gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        env_var: "GEMINI_API_KEY",
        default_model: "gemini-2.5-flash",
        requires_key: true,
        free_tier: true,
        data_notice: "⚠ Free tier (no credit card, via aistudio.google.com): prompts may be used by Google to improve products — do not send secrets or proprietary code.",
        extra_headers: NO_HEADERS,
        kind: ProviderKind::Api,
        docs_url: "https://aistudio.google.com",
    },
    ProviderPreset {
        name: "xai",
        display_name: "xAI (Grok)",
        base_url: "https://api.x.ai/v1",
        env_var: "XAI_API_KEY",
        default_model: "grok-3",
        requires_key: true,
        free_tier: false,
        data_notice: "",
        extra_headers: NO_HEADERS,
        kind: ProviderKind::Api,
        docs_url: "https://console.x.ai",
    },
    // Additional API providers kept for backwards compatibility.
    ProviderPreset {
        name: "groq",
        display_name: "Groq (Free Tier)",
        base_url: "https://api.groq.com/openai/v1",
        env_var: "GROQ_API_KEY",
        default_model: "llama-3.3-70b-versatile",
        requires_key: true,
        free_tier: true,
        data_notice: "Free tier available (no credit card, via console.groq.com) with ultra-fast inference and per-minute rate limits.",
        extra_headers: NO_HEADERS,
        kind: ProviderKind::Api,
        docs_url: "https://console.groq.com",
    },
    ProviderPreset {
        name: "mistral",
        display_name: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        env_var: "MISTRAL_API_KEY",
        default_model: "mistral-large-latest",
        requires_key: true,
        free_tier: false,
        data_notice: "",
        extra_headers: NO_HEADERS,
        kind: ProviderKind::Api,
        docs_url: "https://console.mistral.ai",
    },
    ProviderPreset {
        name: "together",
        display_name: "Together AI",
        base_url: "https://api.together.xyz/v1",
        env_var: "TOGETHER_API_KEY",
        default_model: "meta-llama/Llama-3.3-70B-Instruct-Turbo",
        requires_key: true,
        free_tier: false,
        data_notice: "",
        extra_headers: NO_HEADERS,
        kind: ProviderKind::Api,
        docs_url: "https://api.together.xyz",
    },
    // --- Local LLMs --------------------------------------------------------
    ProviderPreset {
        name: "ollama",
        display_name: "Ollama (Local)",
        base_url: "http://localhost:11434/v1",
        env_var: "",
        default_model: "qwen2.5-coder:14b",
        requires_key: false,
        free_tier: false,
        data_notice: "Local only — prompts stay on your machine.",
        extra_headers: NO_HEADERS,
        kind: ProviderKind::Local,
        docs_url: "https://ollama.com",
    },
    ProviderPreset {
        name: "lmstudio",
        display_name: "LM Studio (Local)",
        base_url: "http://localhost:1234/v1",
        env_var: "",
        default_model: "local-model",
        requires_key: false,
        free_tier: false,
        data_notice: "Local only — prompts stay on your machine.",
        extra_headers: NO_HEADERS,
        kind: ProviderKind::Local,
        docs_url: "https://lmstudio.ai",
    },
];

/// Returns the built-in provider presets.
///
/// The presets are immutable (`'static`), so callers cannot accidentally
/// corrupt the registry.
pub fn builtin_providers() -> &'static [ProviderPreset] {
    &BUILTIN_PROVIDERS
}

/// Resolves an alias to the canonical built-in provider name.
///
/// Returns `None` when `name` is not an alias; callers should then fall back to
/// a direct preset lookup.
fn canonical_alias(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "anthropic" => Some("claude"),
        _ => None,
    }
}

/// Finds a preset by name or alias, case-insensitively.
pub fn lookup_provider(name: &str) -> Option<&'static ProviderPreset> {
    let name = name.trim();
    let canonical = canonical_alias(name).unwrap_or(name);
    BUILTIN_PROVIDERS
        .iter()
        .find(|preset| preset.name.eq_ignore_ascii_case(canonical))
}

/// Returns every preset of the given category, in declaration order.
pub fn providers_by_kind(kind: ProviderKind) -> Vec<&'static ProviderPreset> {
    BUILTIN_PROVIDERS
        .iter()
        .filter(|preset| preset.kind == kind)
        .collect()
}

/// Order in which hosts are matched when inferring a provider from a base URL.
const PRESET_INFERENCE_ORDER: &[&str] = &[
    "gemini",
    "openrouter",
    "openai",
    "claude",
    "groq",
    "xai",
    "mistral",
    "together",
    "deepseek",
    "ollama",
    "lmstudio",
];

/// Name reported for base URLs that match no preset.
pub const CUSTOM_PROVIDER: &str = "custom";

/// Maps a provider base URL to a preset name.
///
/// An empty base URL maps to the default provider (`deepseek`); an unrecognised
/// non-empty base URL maps to `custom`. Matching uses the parsed URL host and
/// port only.
pub fn infer_provider_from_base_url(base_url: &str) -> &'static str {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return "deepseek";
    }
    let Ok(parsed) = Url::parse(trimmed) else {
        return CUSTOM_PROVIDER;
    };
    if parsed.host().is_none() {
        return CUSTOM_PROVIDER;
    }
    if !matches!(parsed.scheme(), "http" | "https") {
        return CUSTOM_PROVIDER;
    }
    for name in PRESET_INFERENCE_ORDER {
        if base_url_matches_preset(name, trimmed) {
            return name;
        }
    }
    CUSTOM_PROVIDER
}

/// Reports whether `host` (a URL hostname without a port) is the literal
/// `localhost` or a loopback IP address.
///
/// Never performs substring matching, so `localhost.evil.example` is not
/// considered loopback.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim();
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let unbracketed = host.trim_matches(|c| c == '[' || c == ']');
    match unbracketed.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

/// Reports whether `base_url` resolves to exactly the host and port of the
/// named provider preset. Unknown providers and unparseable URLs yield `false`.
pub fn base_url_matches_preset(provider_name: &str, base_url: &str) -> bool {
    let Some(preset) = lookup_provider(provider_name) else {
        return false;
    };
    if preset.base_url.trim().is_empty() {
        return false;
    }
    base_url_matches(base_url, preset.base_url)
}

/// Alias for [`base_url_matches_preset`], named explicitly for security
/// boundaries.
pub fn is_canonical_preset_base_url(provider_name: &str, base_url: &str) -> bool {
    base_url_matches_preset(provider_name, base_url)
}

fn base_url_matches(candidate: &str, canonical: &str) -> bool {
    let Ok(candidate) = Url::parse(candidate.trim()) else {
        return false;
    };
    let Ok(canonical) = Url::parse(canonical.trim()) else {
        return false;
    };
    if candidate.host().is_none() || canonical.host().is_none() {
        return false;
    }
    if !candidate.scheme().eq_ignore_ascii_case(canonical.scheme()) {
        return false;
    }

    let candidate_host = candidate.host_str().unwrap_or_default().to_lowercase();
    let canonical_host = canonical.host_str().unwrap_or_default().to_lowercase();
    if is_loopback_host(&canonical_host) {
        if !is_loopback_host(&candidate_host) {
            return false;
        }
    } else if candidate_host != canonical_host {
        return false;
    }

    normalized_port(&candidate) == normalized_port(&canonical)
}

fn normalized_port(url: &Url) -> Option<u16> {
    url.port_or_known_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_providers_match_specification() {
        let api = [
            (
                "deepseek",
                "https://api.deepseek.com",
                "DEEPSEEK_API_KEY",
                "deepseek-flash",
                true,
                false,
            ),
            (
                "openrouter",
                "https://openrouter.ai/api/v1",
                "OPENROUTER_API_KEY",
                "anthropic/claude-sonnet-4",
                true,
                true,
            ),
            (
                "openai",
                "https://api.openai.com/v1",
                "OPENAI_API_KEY",
                "gpt-4.1",
                true,
                false,
            ),
            (
                "claude",
                "https://api.anthropic.com/v1",
                "ANTHROPIC_API_KEY",
                "claude-sonnet-4-5",
                true,
                false,
            ),
            (
                "gemini",
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "GEMINI_API_KEY",
                "gemini-2.5-flash",
                true,
                true,
            ),
            (
                "xai",
                "https://api.x.ai/v1",
                "XAI_API_KEY",
                "grok-3",
                true,
                false,
            ),
            (
                "groq",
                "https://api.groq.com/openai/v1",
                "GROQ_API_KEY",
                "llama-3.3-70b-versatile",
                true,
                true,
            ),
            (
                "mistral",
                "https://api.mistral.ai/v1",
                "MISTRAL_API_KEY",
                "mistral-large-latest",
                true,
                false,
            ),
            (
                "together",
                "https://api.together.xyz/v1",
                "TOGETHER_API_KEY",
                "meta-llama/Llama-3.3-70B-Instruct-Turbo",
                true,
                false,
            ),
        ];
        let local = [
            ("ollama", "http://localhost:11434/v1", "qwen2.5-coder:14b"),
            ("lmstudio", "http://localhost:1234/v1", "local-model"),
        ];

        let api_presets = providers_by_kind(ProviderKind::Api);
        assert_eq!(api_presets.len(), api.len());
        for (preset, expected) in api_presets.iter().zip(api) {
            let (name, base_url, env_var, default_model, requires_key, free_tier) = expected;
            assert_eq!(preset.name, name);
            assert_eq!(preset.base_url, base_url);
            assert_eq!(preset.env_var, env_var);
            assert_eq!(preset.default_model, default_model);
            assert_eq!(preset.requires_key, requires_key);
            assert_eq!(preset.free_tier, free_tier);
            assert!(
                !preset.display_name.is_empty(),
                "{} has no display name",
                preset.name
            );
            assert!(!preset.docs_url.is_empty(), "{} has no docs", preset.name);
        }

        let local_presets = providers_by_kind(ProviderKind::Local);
        assert_eq!(local_presets.len(), local.len());
        for (preset, expected) in local_presets.iter().zip(local) {
            let (name, base_url, default_model) = expected;
            assert_eq!(preset.name, name);
            assert_eq!(preset.base_url, base_url);
            assert_eq!(preset.default_model, default_model);
            assert_eq!(preset.env_var, "");
            assert!(!preset.requires_key);
        }

        assert_eq!(builtin_providers().len(), api.len() + local.len());
    }

    #[test]
    fn provider_kind_helpers() {
        assert_eq!(ProviderKind::Api.as_str(), "api");
        assert_eq!(ProviderKind::Local.as_str(), "local");
        assert_eq!(ProviderKind::Api.label(), "API Providers");
        assert_eq!(ProviderKind::Local.label(), "Local LLMs");

        assert_eq!(
            serde_json::to_string(&ProviderKind::Api).unwrap(),
            "\"api\""
        );
        assert_eq!(
            serde_json::to_string(&ProviderKind::Local).unwrap(),
            "\"local\""
        );
        let parsed: ProviderKind = serde_json::from_str("\"local\"").unwrap();
        assert_eq!(parsed, ProviderKind::Local);
    }

    #[test]
    fn builtin_providers_are_immutable_and_fresh_maps() {
        let openrouter = lookup_provider("openrouter").expect("openrouter preset");
        assert_eq!(
            openrouter.header("HTTP-Referer"),
            Some("https://tern.disgusting.work")
        );
        assert_eq!(openrouter.header("x-title"), Some("tern"));

        let mut headers = openrouter.extra_headers_map();
        headers.insert("X-Title".to_string(), "mutated".to_string());
        let again = lookup_provider("openrouter").expect("openrouter preset");
        assert_eq!(again.header("X-Title"), Some("tern"));
        assert_eq!(builtin_providers().as_ptr(), builtin_providers().as_ptr());
    }

    #[test]
    fn lookup_provider_is_case_insensitive() {
        for name in ["openrouter", "OpenRouter", "OPENROUTER", " openrouter "] {
            let preset = lookup_provider(name).unwrap_or_else(|| panic!("missing {name}"));
            assert_eq!(preset.name, "openrouter");
        }
        assert!(lookup_provider("not-a-provider").is_none());
    }

    #[test]
    fn lookup_provider_resolves_aliases() {
        let cases = [
            ("anthropic", "claude"),
            ("Anthropic", "claude"),
            ("claude", "claude"),
        ];
        for (alias, want) in cases {
            let preset = lookup_provider(alias).unwrap_or_else(|| panic!("missing {alias}"));
            assert_eq!(preset.name, want, "{alias}");
        }
    }

    #[test]
    fn removed_cli_subscription_presets_are_gone() {
        for name in [
            "claude-code",
            "claude_code",
            "claudecode",
            "codex",
            "antigravity",
            "agy",
        ] {
            assert!(lookup_provider(name).is_none(), "{name}");
        }
        assert!(
            builtin_providers()
                .iter()
                .all(|p| p.kind == ProviderKind::Api || !p.requires_key)
        );
    }

    #[test]
    fn infer_provider_from_base_url_matches_hosts_only() {
        let cases = [
            ("", "deepseek"),
            ("   ", "deepseek"),
            ("https://api.deepseek.com", "deepseek"),
            ("https://openrouter.ai/api/v1", "openrouter"),
            ("https://api.openai.com/v1", "openai"),
            ("https://api.anthropic.com/v1", "claude"),
            ("https://api.anthropic.com", "claude"),
            ("https://api.groq.com/openai/v1", "groq"),
            ("https://api.x.ai/v1", "xai"),
            ("https://api.mistral.ai/v1", "mistral"),
            ("https://api.together.xyz/v1", "together"),
            ("cli://claude-code", "custom"),
            ("http://localhost:11434/v1", "ollama"),
            ("http://127.0.0.1:11434/v1", "ollama"),
            ("http://localhost:1234/v1", "lmstudio"),
            ("https://example.com/v1", "custom"),
        ];
        for (base_url, want) in cases {
            assert_eq!(infer_provider_from_base_url(base_url), want, "{base_url}");
        }
    }

    #[test]
    fn infer_provider_rejects_spoofed_hosts() {
        let cases = [
            ("https://evil.example/api.deepseek.com", "custom"),
            ("https://api.deepseek.com.evil.example", "custom"),
            ("https://evil.example/?next=api.deepseek.com", "custom"),
            ("https://evil.example/openrouter.ai/v1", "custom"),
            ("https://evil.example/api.openai.com", "custom"),
            ("https://evil.example/api.anthropic.com", "custom"),
            ("https://api.anthropic.com.evil.example", "custom"),
            ("http://localhost.evil.example:11434/v1", "custom"),
            ("https://evil.example/127.0.0.1:11434/v1", "custom"),
            ("https://evil.example#api.deepseek.com", "custom"),
            ("api.deepseek.com", "custom"),
            ("ftp://api.deepseek.com", "custom"),
            ("https://API.DEEPSEEK.COM/v1", "deepseek"),
            ("https://api.deepseek.com:443/v1", "deepseek"),
            ("http://localhost:11434/v1", "ollama"),
            ("http://[::1]:11434/v1", "ollama"),
            ("http://127.0.0.1:1234/v1", "lmstudio"),
        ];
        for (base_url, want) in cases {
            assert_eq!(infer_provider_from_base_url(base_url), want, "{base_url}");
        }
    }

    #[test]
    fn base_url_matches_preset_exactly() {
        let cases = [
            ("deepseek", "https://api.deepseek.com", true),
            ("deepseek", "https://api.deepseek.com:443/v1", true),
            ("deepseek", "https://api.deepseek.com:8443/v1", false),
            ("deepseek", "https://api.deepseek.com.evil.example", false),
            ("deepseek", "https://evil.example/api.deepseek.com", false),
            ("openrouter", "https://openrouter.ai/api/v1", true),
            (
                "openrouter",
                "https://openrouter.ai.evil.example/api/v1",
                false,
            ),
            ("claude", "https://api.anthropic.com/v1", true),
            ("anthropic", "https://api.anthropic.com/v1", true),
            ("claude", "https://api.anthropic.com.evil.example/v1", false),
            ("claude-code", "cli://claude-code", false),
            ("codex", "cli://codex", false),
            ("antigravity", "cli://antigravity", false),
            ("ollama", "http://127.0.0.1:11434/v1", true),
            ("ollama", "http://localhost:9999/v1", false),
            ("ollama", "https://localhost:11434/v1", false),
            ("unknown", "https://api.deepseek.com", false),
            ("deepseek", "not a url", false),
        ];
        for (provider, base_url, want) in cases {
            assert_eq!(
                base_url_matches_preset(provider, base_url),
                want,
                "{provider} {base_url}"
            );
            assert_eq!(
                is_canonical_preset_base_url(provider, base_url),
                want,
                "{provider} {base_url}"
            );
        }
    }

    #[test]
    fn loopback_detection_is_exact() {
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("[::1]"));
        assert!(is_loopback_host("::1"));
        assert!(!is_loopback_host("localhost.evil.example"));
        assert!(!is_loopback_host("10.0.0.1"));
        assert!(!is_loopback_host(""));
    }
}
