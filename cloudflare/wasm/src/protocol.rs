//! Cloud provider catalog, canonical request builders, incremental SSE parsers,
//! and token cost estimation.
//!
//! Pure-Rust and strictly `wasm32-unknown-unknown` compatible — no HTTP client,
//! async runtime, or wall clock. The browser / Cloudflare Worker host sends the
//! built request JSON via `fetch` and feeds streaming SSE bytes back into the
//! incremental parsers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Maximum bytes accepted for a single SSE line (16 MiB).
pub const MAX_SSE_LINE_BYTES: usize = 16 << 20;
/// Exclusive upper bound on streamed tool-call indices.
pub const MAX_TOOL_CALL_INDEX: usize = 1024;
/// Anthropic API version header.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Anthropic prompt-caching beta header.
pub const ANTHROPIC_PROMPT_CACHE_BETA: &str = "prompt-caching-2024-07-31";
/// Default Anthropic `max_tokens` when unspecified.
pub const DEFAULT_ANTHROPIC_MAX_TOKENS: usize = 8192;
/// Default context window fallback.
pub const DEFAULT_CONTEXT_WINDOW: usize = 128_000;

/// Wire protocol dialect used by a provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    #[default]
    DeepSeek,
    OpenAi,
    Anthropic,
}

impl Dialect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeepSeek => "deepseek",
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
        }
    }

    pub fn endpoint_path(self) -> &'static str {
        match self {
            Self::DeepSeek | Self::OpenAi => "/chat/completions",
            Self::Anthropic => "/messages",
        }
    }
}

/// Curated model metadata exposed for provider dropdowns and pricing/context
/// calculations.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelSpec {
    pub id: String,
    pub name: String,
    pub context_window: usize,
    /// USD per 1M uncached prompt tokens.
    pub prompt_per_m: f64,
    /// USD per 1M cached prompt tokens.
    pub cache_hit_per_m: f64,
    /// USD per 1M completion tokens.
    pub output_per_m: f64,
    pub has_pricing: bool,
    pub is_free: bool,
    pub supports_vision: bool,
    pub supports_thinking: bool,
}

/// Built-in cloud provider descriptor matching `tern-config` + `tern-provider`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderSpec {
    pub name: String,
    pub display_name: String,
    pub base_url: String,
    pub env_var: String,
    pub default_model: String,
    pub dialect: Dialect,
    pub requires_key: bool,
    pub free_tier: bool,
    pub data_notice: String,
    pub docs_url: String,
    pub extra_headers: BTreeMap<String, String>,
    pub models: Vec<ModelSpec>,
}

/// Returns all 9 built-in cloud API providers plus `custom`.
pub fn builtin_providers() -> Vec<ProviderSpec> {
    vec![
        ProviderSpec {
            name: "deepseek".into(),
            display_name: "DeepSeek API".into(),
            base_url: "https://api.deepseek.com".into(),
            env_var: "DEEPSEEK_API_KEY".into(),
            default_model: "deepseek-flash".into(),
            dialect: Dialect::DeepSeek,
            requires_key: true,
            free_tier: false,
            data_notice: String::new(),
            docs_url: "https://platform.deepseek.com".into(),
            extra_headers: BTreeMap::new(),
            models: vec![
                priced_model("deepseek-flash", "DeepSeek V4.1 Flash", 1_000_000, 0.30, 0.03, 0.50, true, true),
                priced_model("deepseek-v4-pro", "DeepSeek V4 Pro", 1_000_000, 1.50, 0.15, 2.64, true, true),
                priced_model("deepseek-chat", "DeepSeek Chat", 128_000, 0.27, 0.07, 1.10, false, false),
                priced_model("deepseek-reasoner", "DeepSeek Reasoner", 128_000, 0.55, 0.14, 2.19, false, true),
            ],
        },
        ProviderSpec {
            name: "openrouter".into(),
            display_name: "OpenRouter".into(),
            base_url: "https://openrouter.ai/api/v1".into(),
            env_var: "OPENROUTER_API_KEY".into(),
            default_model: "anthropic/claude-sonnet-4".into(),
            dialect: Dialect::OpenAi,
            requires_key: true,
            free_tier: true,
            data_notice: "Note: OpenRouter :free models may log prompts/outputs for provider training unless disabled in OpenRouter privacy settings.".into(),
            docs_url: "https://openrouter.ai/docs".into(),
            extra_headers: BTreeMap::from([
                ("HTTP-Referer".into(), "https://tern.disgusting.work".into()),
                ("X-Title".into(), "tern".into()),
            ]),
            models: vec![
                free_model("deepseek/deepseek-r1:free", "DeepSeek R1 (free)", 163_840, false, true),
                free_model("deepseek/deepseek-chat-v3-0324:free", "DeepSeek V3 (free)", 163_840, false, false),
                free_model("qwen/qwen3-coder:free", "Qwen3 Coder (free)", 262_144, false, false),
                free_model("google/gemini-2.0-flash-exp:free", "Gemini 2.0 Flash (free)", 1_048_576, true, false),
                free_model("meta-llama/llama-3.3-70b-instruct:free", "Llama 3.3 70B (free)", 131_072, false, false),
                priced_model("anthropic/claude-sonnet-4", "Claude Sonnet 4", 200_000, 3.0, 0.30, 15.0, true, true),
                priced_model("openai/gpt-4.1", "GPT-4.1", 1_047_576, 2.0, 0.50, 8.0, true, false),
                priced_model("google/gemini-2.5-pro", "Gemini 2.5 Pro", 1_048_576, 1.25, 0.31, 10.0, true, true),
            ],
        },
        ProviderSpec {
            name: "openai".into(),
            display_name: "OpenAI".into(),
            base_url: "https://api.openai.com/v1".into(),
            env_var: "OPENAI_API_KEY".into(),
            default_model: "gpt-4.1".into(),
            dialect: Dialect::OpenAi,
            requires_key: true,
            free_tier: false,
            data_notice: String::new(),
            docs_url: "https://platform.openai.com".into(),
            extra_headers: BTreeMap::new(),
            models: vec![
                priced_model("gpt-4.1", "GPT-4.1", 1_047_576, 2.00, 0.50, 8.00, true, false),
                priced_model("gpt-4.1-mini", "GPT-4.1 Mini", 1_047_576, 0.40, 0.10, 1.60, true, false),
                priced_model("o3", "OpenAI o3", 200_000, 2.00, 0.50, 8.00, true, true),
                priced_model("o4-mini", "OpenAI o4-mini", 200_000, 1.10, 0.275, 4.40, true, true),
            ],
        },
        ProviderSpec {
            name: "claude".into(),
            display_name: "Anthropic Claude".into(),
            base_url: "https://api.anthropic.com/v1".into(),
            env_var: "ANTHROPIC_API_KEY".into(),
            default_model: "claude-sonnet-4-5".into(),
            dialect: Dialect::Anthropic,
            requires_key: true,
            free_tier: false,
            data_notice: String::new(),
            docs_url: "https://console.anthropic.com".into(),
            extra_headers: BTreeMap::from([
                ("anthropic-version".into(), ANTHROPIC_VERSION.into()),
                ("anthropic-beta".into(), ANTHROPIC_PROMPT_CACHE_BETA.into()),
            ]),
            models: vec![
                priced_model("claude-sonnet-4-5", "Claude Sonnet 4.5", 200_000, 3.00, 0.30, 15.00, true, true),
                priced_model("claude-opus-4-1", "Claude Opus 4.1", 200_000, 15.00, 1.50, 75.00, true, true),
                priced_model("claude-haiku-4-5", "Claude Haiku 4.5", 200_000, 0.80, 0.08, 4.00, true, false),
            ],
        },
        ProviderSpec {
            name: "gemini".into(),
            display_name: "Google Gemini".into(),
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            env_var: "GEMINI_API_KEY".into(),
            default_model: "gemini-2.5-flash".into(),
            dialect: Dialect::OpenAi,
            requires_key: true,
            free_tier: true,
            data_notice: "⚠ Free tier (no credit card, via aistudio.google.com): prompts may be used by Google to improve products — do not send secrets or proprietary code.".into(),
            docs_url: "https://aistudio.google.com".into(),
            extra_headers: BTreeMap::new(),
            models: vec![
                free_model("gemini-2.5-flash", "Gemini 2.5 Flash (free tier)", 1_048_576, true, true),
                free_model("gemini-2.5-pro", "Gemini 2.5 Pro (free tier)", 1_048_576, true, true),
                free_model("gemini-2.5-flash-lite", "Gemini 2.5 Flash-Lite (free tier)", 1_048_576, true, false),
            ],
        },
        ProviderSpec {
            name: "xai".into(),
            display_name: "xAI (Grok)".into(),
            base_url: "https://api.x.ai/v1".into(),
            env_var: "XAI_API_KEY".into(),
            default_model: "grok-3".into(),
            dialect: Dialect::OpenAi,
            requires_key: true,
            free_tier: false,
            data_notice: String::new(),
            docs_url: "https://console.x.ai".into(),
            extra_headers: BTreeMap::new(),
            models: vec![
                priced_model("grok-3", "Grok 3", 131_072, 3.00, 0.75, 15.00, false, false),
                priced_model("grok-3-mini", "Grok 3 Mini", 131_072, 0.30, 0.075, 0.50, false, true),
            ],
        },
        ProviderSpec {
            name: "groq".into(),
            display_name: "Groq (Free Tier)".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            env_var: "GROQ_API_KEY".into(),
            default_model: "llama-3.3-70b-versatile".into(),
            dialect: Dialect::OpenAi,
            requires_key: true,
            free_tier: true,
            data_notice: "Free tier available (no credit card, via console.groq.com) with ultra-fast inference and per-minute rate limits.".into(),
            docs_url: "https://console.groq.com".into(),
            extra_headers: BTreeMap::new(),
            models: vec![
                priced_model("llama-3.3-70b-versatile", "Llama 3.3 70B Versatile", 131_072, 0.59, 0.59, 0.79, false, false),
                priced_model("deepseek-r1-distill-llama-70b", "DeepSeek R1 Distill Llama 70B", 131_072, 0.75, 0.75, 0.99, false, true),
                priced_model("qwen-qwq-32b", "Qwen QwQ 32B", 131_072, 0.29, 0.29, 0.39, false, true),
            ],
        },
        ProviderSpec {
            name: "mistral".into(),
            display_name: "Mistral".into(),
            base_url: "https://api.mistral.ai/v1".into(),
            env_var: "MISTRAL_API_KEY".into(),
            default_model: "mistral-large-latest".into(),
            dialect: Dialect::OpenAi,
            requires_key: true,
            free_tier: false,
            data_notice: String::new(),
            docs_url: "https://console.mistral.ai".into(),
            extra_headers: BTreeMap::new(),
            models: vec![
                priced_model("mistral-large-latest", "Mistral Large", 131_072, 2.00, 2.00, 6.00, false, false),
                priced_model("codestral-latest", "Codestral", 262_144, 0.30, 0.30, 0.90, false, false),
            ],
        },
        ProviderSpec {
            name: "together".into(),
            display_name: "Together AI".into(),
            base_url: "https://api.together.xyz/v1".into(),
            env_var: "TOGETHER_API_KEY".into(),
            default_model: "meta-llama/Llama-3.3-70B-Instruct-Turbo".into(),
            dialect: Dialect::OpenAi,
            requires_key: true,
            free_tier: false,
            data_notice: String::new(),
            docs_url: "https://api.together.xyz".into(),
            extra_headers: BTreeMap::new(),
            models: vec![
                priced_model("meta-llama/Llama-3.3-70B-Instruct-Turbo", "Llama 3.3 70B Turbo", 131_072, 0.88, 0.88, 0.88, false, false),
                priced_model("deepseek-ai/DeepSeek-V3", "DeepSeek V3", 131_072, 1.25, 1.25, 1.25, false, false),
            ],
        },
        ProviderSpec {
            name: "custom".into(),
            display_name: "Custom OpenAI-Compatible".into(),
            base_url: String::new(),
            env_var: String::new(),
            default_model: String::new(),
            dialect: Dialect::OpenAi,
            requires_key: false,
            free_tier: false,
            data_notice: "Connect any OpenAI-compatible or Anthropic-compatible HTTPS endpoint.".into(),
            docs_url: String::new(),
            extra_headers: BTreeMap::new(),
            models: Vec::new(),
        },
    ]
}

#[allow(clippy::too_many_arguments)]
fn priced_model(
    id: &str,
    name: &str,
    context_window: usize,
    prompt_per_m: f64,
    cache_hit_per_m: f64,
    output_per_m: f64,
    supports_vision: bool,
    supports_thinking: bool,
) -> ModelSpec {
    ModelSpec {
        id: id.into(),
        name: name.into(),
        context_window,
        prompt_per_m,
        cache_hit_per_m,
        output_per_m,
        has_pricing: true,
        is_free: false,
        supports_vision,
        supports_thinking,
    }
}

fn free_model(
    id: &str,
    name: &str,
    context_window: usize,
    supports_vision: bool,
    supports_thinking: bool,
) -> ModelSpec {
    ModelSpec {
        id: id.into(),
        name: name.into(),
        context_window,
        prompt_per_m: 0.0,
        cache_hit_per_m: 0.0,
        output_per_m: 0.0,
        has_pricing: true,
        is_free: true,
        supports_vision,
        supports_thinking,
    }
}

/// Looks up a provider preset by name or alias (`anthropic` -> `claude`).
pub fn lookup_provider(name: &str) -> Option<ProviderSpec> {
    let trimmed = name.trim().to_ascii_lowercase();
    let canonical = match trimmed.as_str() {
        "anthropic" => "claude",
        other => other,
    };
    builtin_providers()
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(canonical))
}

/// Looks up a model's context window from the curated catalog or model family
/// heuristics.
pub fn model_context_window(model: &str) -> usize {
    let lower = model.trim().to_ascii_lowercase();
    for provider in builtin_providers() {
        if let Some(found) = provider
            .models
            .iter()
            .find(|m| m.id.to_ascii_lowercase() == lower)
        {
            return found.context_window;
        }
    }
    if lower.contains("deepseek-flash") || lower.contains("deepseek-v4") {
        1_000_000
    } else if lower.contains("claude-") {
        200_000
    } else if lower.contains("gemini-") {
        1_048_576
    } else if lower.contains("gpt-4.1") {
        1_047_576
    } else if lower.contains("o3") || lower.contains("o4") {
        200_000
    } else {
        DEFAULT_CONTEXT_WINDOW
    }
}

/// Estimates USD cost for one request given model name and token counts.
///
/// `prompt_tokens` is total prompt tokens (including `cached_tokens`).
/// Returns `0.0` for free-tier (`:free`) or unknown models.
pub fn estimate_cost(
    model: &str,
    prompt_tokens: usize,
    cached_tokens: usize,
    completion_tokens: usize,
) -> f64 {
    let lower = model.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.ends_with(":free") {
        return 0.0;
    }

    let rates = builtin_providers()
        .into_iter()
        .flat_map(|p| p.models)
        .find(|m| m.id.to_ascii_lowercase() == lower)
        .map(|m| (m.prompt_per_m, m.cache_hit_per_m, m.output_per_m))
        .or_else(|| {
            if lower.contains("claude-opus") {
                Some((15.0, 1.5, 75.0))
            } else if lower.contains("claude-sonnet") {
                Some((3.0, 0.3, 15.0))
            } else if lower.contains("claude-haiku") {
                Some((0.8, 0.08, 4.0))
            } else if lower.contains("gpt-4.1-mini") {
                Some((0.4, 0.1, 1.6))
            } else if lower.contains("gpt-4.1") {
                Some((2.0, 0.5, 8.0))
            } else if lower.contains("deepseek-reasoner") {
                Some((0.55, 0.14, 2.19))
            } else if lower.contains("deepseek-chat") {
                Some((0.27, 0.07, 1.10))
            } else if lower.contains("deepseek-flash") {
                Some((0.30, 0.03, 0.50))
            } else if lower.contains("deepseek-v4-pro") {
                Some((1.50, 0.15, 2.64))
            } else {
                None
            }
        });

    let Some((prompt_rate, cache_hit_rate, output_rate)) = rates else {
        return 0.0;
    };

    let hit = cached_tokens.min(prompt_tokens);
    let miss = prompt_tokens.saturating_sub(hit);
    (miss as f64 / 1_000_000.0) * prompt_rate
        + (hit as f64 / 1_000_000.0) * cache_hit_rate
        + (completion_tokens as f64 / 1_000_000.0) * output_rate
}

// ---------------------------------------------------------------------------
// Messages & canonical request builders
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    #[default]
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    /// `data:image/png;base64,...` or `https://...` URL.
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reasoning_content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool_call_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
            ..Self::default()
        }
    }

    pub fn user(content: impl Into<String>, images: Vec<ImageAttachment>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            images,
            ..Self::default()
        }
    }

    pub fn assistant(
        content: impl Into<String>,
        reasoning_content: impl Into<String>,
        tool_calls: Vec<ToolCall>,
    ) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            reasoning_content: reasoning_content.into(),
            tool_calls,
            ..Self::default()
        }
    }

    pub fn tool(
        tool_call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: Role::Tool,
            tool_call_id: tool_call_id.into(),
            name: name.into(),
            content: content.into(),
            ..Self::default()
        }
    }
}

/// Token usage counters normalized across OpenAI, DeepSeek, and Anthropic.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: usize,
    pub completion_tokens: usize,
    pub total_tokens: usize,
    pub prompt_cache_hit_tokens: usize,
    pub prompt_cache_miss_tokens: usize,
    pub reasoning_tokens: usize,
}

impl Usage {
    pub fn add_assign(&mut self, other: Usage) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.prompt_cache_hit_tokens = self
            .prompt_cache_hit_tokens
            .saturating_add(other.prompt_cache_hit_tokens);
        self.prompt_cache_miss_tokens = self
            .prompt_cache_miss_tokens
            .saturating_add(other.prompt_cache_miss_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
    }
}

/// Canonicalizes a JSON value with recursively sorted object keys so prefix
/// caching hashes stay byte-for-byte deterministic.
pub fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for key in keys {
                out.insert(key.clone(), canonicalize_json(&map[key]));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Computes the SHA-256 hex digest of a canonicalized JSON request body.
pub fn request_prefix_hash(body: &Value) -> String {
    let canonical = canonicalize_json(body);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    hex::encode(digest)
}

/// Applies DeepSeek's multi-turn `reasoning_content` rule: clears
/// `reasoning_content` from assistant turns prior to the last user message
/// while preserving it on tool-call sub-turns inside the active turn.
pub fn prepare_messages_for_openai(history: &[ChatMessage]) -> Vec<ChatMessage> {
    let mut out = history.to_vec();
    let Some(last_user) = out.iter().rposition(|m| m.role == Role::User) else {
        return out;
    };
    for msg in out.iter_mut().take(last_user) {
        if msg.role == Role::Assistant {
            msg.reasoning_content.clear();
        }
    }
    out
}

/// Builds a canonical OpenAI or DeepSeek `/chat/completions` request body.
pub fn build_openai_request(
    dialect: Dialect,
    model: &str,
    messages: &[ChatMessage],
    tools: &[crate::tools::ToolSchema],
    reasoning_effort: &str,
    max_tokens: usize,
) -> Value {
    let prepared = prepare_messages_for_openai(messages);
    let include_reasoning_field = dialect == Dialect::DeepSeek;

    let wire_messages: Vec<Value> = prepared
        .iter()
        .map(|msg| serialize_openai_message(msg, include_reasoning_field))
        .collect();

    let mut sorted_tools: Vec<&crate::tools::ToolSchema> = tools.iter().collect();
    sorted_tools.sort_by(|a, b| a.name.cmp(&b.name));
    let wire_tools: Vec<Value> = sorted_tools
        .into_iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": canonicalize_json(&tool.parameters),
                }
            })
        })
        .collect();

    let mut body = serde_json::Map::new();
    body.insert("model".into(), Value::String(model.to_string()));
    body.insert("messages".into(), Value::Array(wire_messages));
    if !wire_tools.is_empty() {
        body.insert("tools".into(), Value::Array(wire_tools));
    }
    if max_tokens > 0 {
        body.insert("max_tokens".into(), json!(max_tokens));
    }
    body.insert("stream".into(), Value::Bool(true));
    body.insert("stream_options".into(), json!({ "include_usage": true }));

    let effort = reasoning_effort.trim();
    if dialect == Dialect::DeepSeek {
        if !effort.is_empty() {
            body.insert("reasoning_effort".into(), Value::String(effort.to_string()));
        }
        let thinking_type = if effort.eq_ignore_ascii_case("none") {
            "disabled"
        } else {
            "enabled"
        };
        body.insert("thinking".into(), json!({ "type": thinking_type }));
    } else if !effort.is_empty() && !effort.eq_ignore_ascii_case("none") {
        body.insert("reasoning_effort".into(), Value::String(effort.to_string()));
    }

    Value::Object(body)
}

fn serialize_openai_message(msg: &ChatMessage, include_reasoning: bool) -> Value {
    let mut obj = serde_json::Map::new();
    let role_str = match msg.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    obj.insert("role".into(), Value::String(role_str.into()));

    if msg.role == Role::User && !msg.images.is_empty() {
        let mut parts = Vec::new();
        if !msg.content.is_empty() {
            parts.push(json!({ "type": "text", "text": msg.content }));
        }
        for img in &msg.images {
            if img.url.trim().is_empty() {
                continue;
            }
            let mut image_obj = serde_json::Map::new();
            image_obj.insert("url".into(), Value::String(img.url.clone()));
            if !img.detail.is_empty() {
                image_obj.insert("detail".into(), Value::String(img.detail.clone()));
            }
            parts.push(json!({
                "type": "image_url",
                "image_url": Value::Object(image_obj),
            }));
        }
        obj.insert("content".into(), Value::Array(parts));
    } else {
        obj.insert("content".into(), Value::String(msg.content.clone()));
    }

    if include_reasoning && msg.role == Role::Assistant && !msg.reasoning_content.is_empty() {
        obj.insert(
            "reasoning_content".into(),
            Value::String(msg.reasoning_content.clone()),
        );
    }

    if !msg.tool_calls.is_empty() {
        let calls: Vec<Value> = msg
            .tool_calls
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "type": "function",
                    "function": {
                        "name": c.name,
                        "arguments": c.arguments,
                    }
                })
            })
            .collect();
        obj.insert("tool_calls".into(), Value::Array(calls));
    }

    if msg.role == Role::Tool && !msg.tool_call_id.is_empty() {
        obj.insert(
            "tool_call_id".into(),
            Value::String(msg.tool_call_id.clone()),
        );
    }
    if !msg.name.is_empty() {
        obj.insert("name".into(), Value::String(msg.name.clone()));
    }

    Value::Object(obj)
}

/// Builds a native Anthropic `/v1/messages` request body with ephemeral prompt
/// caching on the system prompt and last tool definition, consecutive role
/// merging, `tool_use`/`tool_result` mapping, and base64/URL image support.
pub fn build_anthropic_request(
    model: &str,
    messages: &[ChatMessage],
    tools: &[crate::tools::ToolSchema],
    max_tokens: usize,
) -> Value {
    let mut body = serde_json::Map::new();
    body.insert("model".into(), Value::String(model.to_string()));
    let max_tokens = if max_tokens == 0 {
        DEFAULT_ANTHROPIC_MAX_TOKENS
    } else {
        max_tokens
    };
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("stream".into(), Value::Bool(true));

    // Combine system messages into Anthropic's top-level system array with cache_control.
    let system_parts: Vec<&str> = messages
        .iter()
        .filter(|m| m.role == Role::System && !m.content.trim().is_empty())
        .map(|m| m.content.trim())
        .collect();
    if !system_parts.is_empty() {
        body.insert(
            "system".into(),
            json!([{
                "type": "text",
                "text": system_parts.join("\n\n"),
                "cache_control": { "type": "ephemeral" }
            }]),
        );
    }

    // Convert conversation messages and merge consecutive same-role entries.
    let mut wire_messages: Vec<Value> = Vec::new();
    for msg in messages {
        let role = match msg.role {
            Role::System => continue,
            Role::Assistant => "assistant",
            Role::User | Role::Tool => "user",
        };
        let blocks = anthropic_message_blocks(msg);
        if blocks.is_empty() {
            continue;
        }
        if let Some(last) = wire_messages.last_mut()
            && last.get("role").and_then(Value::as_str) == Some(role)
            && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
        {
            content.extend(blocks);
            continue;
        }
        wire_messages.push(json!({ "role": role, "content": blocks }));
    }
    body.insert("messages".into(), Value::Array(wire_messages));

    // Sorted canonical tools with cache_control on the last tool.
    if !tools.is_empty() {
        let mut sorted: Vec<&crate::tools::ToolSchema> = tools.iter().collect();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        let mut wire_tools: Vec<Value> = sorted
            .into_iter()
            .map(|tool| {
                let schema = if tool.parameters.is_null() {
                    json!({})
                } else {
                    canonicalize_json(&tool.parameters)
                };
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": schema,
                })
            })
            .collect();
        if let Some(last) = wire_tools.last_mut()
            && let Some(obj) = last.as_object_mut()
        {
            obj.insert("cache_control".into(), json!({ "type": "ephemeral" }));
        }
        body.insert("tools".into(), Value::Array(wire_tools));
    }

    Value::Object(body)
}

fn anthropic_message_blocks(msg: &ChatMessage) -> Vec<Value> {
    let mut blocks = Vec::new();
    match msg.role {
        Role::System => {}
        Role::Tool => {
            blocks.push(json!({
                "type": "tool_result",
                "tool_use_id": msg.tool_call_id,
                "content": msg.content,
            }));
        }
        Role::User => {
            if !msg.content.is_empty() {
                blocks.push(json!({ "type": "text", "text": msg.content }));
            }
            for img in &msg.images {
                if !img.url.trim().is_empty() {
                    blocks.push(anthropic_image_block(&img.url));
                }
            }
        }
        Role::Assistant => {
            if !msg.content.is_empty() {
                blocks.push(json!({ "type": "text", "text": msg.content }));
            }
            for call in &msg.tool_calls {
                let input: Value = serde_json::from_str(&call.arguments)
                    .unwrap_or_else(|_| json!({ "arguments": call.arguments }));
                blocks.push(json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": input,
                }));
            }
        }
    }
    blocks
}

fn anthropic_image_block(url: &str) -> Value {
    if let Some(rest) = url.strip_prefix("data:")
        && let Some((meta, data)) = rest.split_once(',')
    {
        let media_type = meta.split(';').next().unwrap_or("image/png");
        if meta.contains("base64") {
            return json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": media_type,
                    "data": data,
                }
            });
        }
    }
    json!({
        "type": "image",
        "source": {
            "type": "url",
            "url": url,
        }
    })
}

// ---------------------------------------------------------------------------
// Incremental SSE Parsers
// ---------------------------------------------------------------------------

/// Incremental UI event emitted by [`OpenAiSseParser`] and
/// [`AnthropicSseParser`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamDelta {
    ReasoningDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    ToolCallDelta {
        index: usize,
        id: String,
        name: String,
        arguments_delta: String,
    },
    Usage {
        usage: Usage,
    },
    Error {
        message: String,
    },
}

/// Completed stream state collected when finishing a stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompletedStream {
    pub text: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<Usage>,
    pub finish_reason: Option<String>,
    pub error: Option<String>,
}

/// Unified incremental SSE parser covering both OpenAI/DeepSeek and Anthropic
/// dialects.
#[derive(Debug)]
pub enum SseStreamParser {
    OpenAi(OpenAiSseParser),
    Anthropic(AnthropicSseParser),
}

impl SseStreamParser {
    pub fn for_dialect(dialect: Dialect) -> Self {
        match dialect {
            Dialect::Anthropic => Self::Anthropic(AnthropicSseParser::new()),
            Dialect::DeepSeek | Dialect::OpenAi => Self::OpenAi(OpenAiSseParser::new()),
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<StreamDelta> {
        match self {
            Self::OpenAi(p) => p.feed(chunk),
            Self::Anthropic(p) => p.feed(chunk),
        }
    }

    pub fn finish(&mut self) -> CompletedStream {
        match self {
            Self::OpenAi(p) => p.finish(),
            Self::Anthropic(p) => p.finish(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// Incremental SSE parser for OpenAI and DeepSeek chat completion streams.
#[derive(Debug, Default)]
pub struct OpenAiSseParser {
    buffer: Vec<u8>,
    text: String,
    reasoning: String,
    pending_tools: BTreeMap<usize, PendingToolCall>,
    completed_tools: Vec<ToolCall>,
    usage: Option<Usage>,
    finish_reason: Option<String>,
    finished: bool,
    fatal: Option<String>,
}

impl OpenAiSseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<StreamDelta> {
        let mut events = Vec::new();
        if self.finished || self.fatal.is_some() {
            return events;
        }
        self.buffer.extend_from_slice(chunk);

        let mut consumed = 0;
        while let Some(offset) = self.buffer[consumed..].iter().position(|&b| b == b'\n') {
            let newline = consumed + offset;
            if newline - consumed + 1 > MAX_SSE_LINE_BYTES {
                self.fail("SSE line exceeded maximum length", &mut events);
                break;
            }
            let line = self.buffer[consumed..=newline].to_vec();
            consumed = newline + 1;
            if self.process_line(&line, &mut events) {
                break;
            }
        }
        if consumed > 0 {
            let end = consumed.min(self.buffer.len());
            self.buffer.drain(..end);
        }
        if !self.finished && self.fatal.is_none() && self.buffer.len() > MAX_SSE_LINE_BYTES {
            self.fail("SSE line exceeded maximum length", &mut events);
        }
        events
    }

    pub fn finish(&mut self) -> CompletedStream {
        let mut sink = Vec::new();
        if !self.finished && self.fatal.is_none() && !self.buffer.is_empty() {
            let tail = std::mem::take(&mut self.buffer);
            self.process_line(&tail, &mut sink);
        }
        self.flush_pending_tools();
        self.finished = true;
        CompletedStream {
            text: std::mem::take(&mut self.text),
            reasoning: std::mem::take(&mut self.reasoning),
            tool_calls: std::mem::take(&mut self.completed_tools),
            usage: self.usage,
            finish_reason: self.finish_reason.clone(),
            error: self.fatal.clone(),
        }
    }

    fn process_line(&mut self, mut line: &[u8], events: &mut Vec<StreamDelta>) -> bool {
        if line.last() == Some(&b'\n') {
            line = &line[..line.len() - 1];
        }
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() || line[0] == b':' {
            return false;
        }
        let Some(rest) = line.strip_prefix(b"data:") else {
            return false;
        };
        let data = String::from_utf8_lossy(rest).trim().to_string();
        if data.is_empty() {
            return false;
        }
        if data == "[DONE]" {
            self.flush_pending_tools();
            self.finished = true;
            return true;
        }
        let value: Value = match serde_json::from_str(&data) {
            Ok(v) => v,
            Err(err) => {
                self.fail(&format!("decode SSE JSON: {err}"), events);
                return true;
            }
        };
        self.handle_chunk(&value, events);
        self.fatal.is_some()
    }

    fn handle_chunk(&mut self, value: &Value, events: &mut Vec<StreamDelta>) {
        if let Some(err_val) = value.get("error")
            && !err_val.is_null()
        {
            let msg = extract_error_message(err_val);
            self.fail(&msg, events);
            return;
        }

        if let Some(choices) = value.get("choices").and_then(Value::as_array) {
            for choice in choices {
                if let Some(delta) = choice.get("delta") {
                    let reasoning = delta
                        .get("reasoning_content")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            delta
                                .get("reasoning")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                        });
                    if let Some(r) = reasoning {
                        self.reasoning.push_str(r);
                        events.push(StreamDelta::ReasoningDelta {
                            text: r.to_string(),
                        });
                    }

                    if let Some(content) = delta
                        .get("content")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        self.text.push_str(content);
                        events.push(StreamDelta::TextDelta {
                            text: content.to_string(),
                        });
                    }

                    if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                        for tc in tool_calls {
                            let idx = tc.get("index").and_then(Value::as_i64).unwrap_or(0);
                            if idx < 0 || idx as usize >= MAX_TOOL_CALL_INDEX {
                                self.fail(&format!("invalid tool_call index: {idx}"), events);
                                return;
                            }
                            let index = idx as usize;
                            let id = tc
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let func = tc.get("function");
                            let name = func
                                .and_then(|f| f.get("name"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let args_delta = func
                                .and_then(|f| f.get("arguments"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();

                            let entry = self.pending_tools.entry(index).or_default();
                            if entry.id.is_empty() && !id.is_empty() {
                                entry.id = id;
                            }
                            if entry.name.is_empty() && !name.is_empty() {
                                entry.name = name;
                            }
                            if !args_delta.is_empty() {
                                entry.arguments.push_str(&args_delta);
                            }

                            events.push(StreamDelta::ToolCallDelta {
                                index,
                                id: entry.id.clone(),
                                name: entry.name.clone(),
                                arguments_delta: args_delta,
                            });
                        }
                    }
                }

                if let Some(reason) = choice
                    .get("finish_reason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.finish_reason = Some(reason.to_string());
                    self.flush_pending_tools();
                }
            }
        }

        if let Some(usage_val) = value.get("usage")
            && usage_val.is_object()
        {
            let usage = parse_openai_usage(usage_val);
            self.usage = Some(usage);
            events.push(StreamDelta::Usage { usage });
        }
    }

    fn flush_pending_tools(&mut self) {
        if self.pending_tools.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_tools);
        for (idx, tc) in pending {
            let id = if tc.id.is_empty() {
                format!("call_{idx}")
            } else {
                tc.id
            };
            self.completed_tools.push(ToolCall {
                id,
                name: tc.name,
                arguments: tc.arguments,
            });
        }
    }

    fn fail(&mut self, msg: &str, events: &mut Vec<StreamDelta>) {
        self.fatal = Some(msg.to_string());
        events.push(StreamDelta::Error {
            message: msg.to_string(),
        });
    }
}

fn parse_openai_usage(val: &Value) -> Usage {
    let u = |k: &str| val.get(k).and_then(Value::as_u64).unwrap_or(0) as usize;
    let prompt_tokens = u("prompt_tokens");
    let completion_tokens = u("completion_tokens");
    let total_tokens = {
        let t = u("total_tokens");
        if t == 0 {
            prompt_tokens.saturating_add(completion_tokens)
        } else {
            t
        }
    };
    let mut hit = u("prompt_cache_hit_tokens");
    if hit == 0 {
        hit = val
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
    }
    let mut miss = u("prompt_cache_miss_tokens");
    if miss == 0 && prompt_tokens > 0 {
        miss = prompt_tokens.saturating_sub(hit);
    }
    let reasoning_tokens = val
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        prompt_cache_hit_tokens: hit,
        prompt_cache_miss_tokens: miss,
        reasoning_tokens,
    }
}

#[derive(Debug, Default)]
struct AnthropicUsageAccum {
    input_tokens: usize,
    cache_creation_input_tokens: usize,
    cache_read_input_tokens: usize,
    output_tokens: usize,
}

impl AnthropicUsageAccum {
    fn to_usage(&self) -> Option<Usage> {
        if self.input_tokens == 0
            && self.output_tokens == 0
            && self.cache_creation_input_tokens == 0
            && self.cache_read_input_tokens == 0
        {
            return None;
        }
        let prompt = self
            .input_tokens
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens);
        Some(Usage {
            prompt_tokens: prompt,
            completion_tokens: self.output_tokens,
            total_tokens: prompt.saturating_add(self.output_tokens),
            prompt_cache_hit_tokens: self.cache_read_input_tokens,
            prompt_cache_miss_tokens: self
                .input_tokens
                .saturating_add(self.cache_creation_input_tokens),
            reasoning_tokens: 0,
        })
    }
}

/// Incremental SSE parser for Anthropic's native `/v1/messages` stream.
#[derive(Debug, Default)]
pub struct AnthropicSseParser {
    buffer: Vec<u8>,
    text: String,
    reasoning: String,
    pending_tools: BTreeMap<usize, PendingToolCall>,
    completed_tools: Vec<ToolCall>,
    usage: AnthropicUsageAccum,
    stop_reason: Option<String>,
    finished: bool,
    fatal: Option<String>,
}

impl AnthropicSseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<StreamDelta> {
        let mut events = Vec::new();
        if self.finished || self.fatal.is_some() {
            return events;
        }
        self.buffer.extend_from_slice(chunk);

        let mut consumed = 0;
        while let Some(offset) = self.buffer[consumed..].iter().position(|&b| b == b'\n') {
            let newline = consumed + offset;
            if newline - consumed + 1 > MAX_SSE_LINE_BYTES {
                self.fail("SSE line exceeded maximum length", &mut events);
                break;
            }
            let line = self.buffer[consumed..newline].to_vec();
            consumed = newline + 1;
            if self.process_line(&line, &mut events) {
                break;
            }
        }
        if consumed > 0 {
            let end = consumed.min(self.buffer.len());
            self.buffer.drain(..end);
        }
        if !self.finished && self.fatal.is_none() && self.buffer.len() > MAX_SSE_LINE_BYTES {
            self.fail("SSE line exceeded maximum length", &mut events);
        }
        events
    }

    pub fn finish(&mut self) -> CompletedStream {
        let mut sink = Vec::new();
        if !self.finished && self.fatal.is_none() && !self.buffer.is_empty() {
            let tail = std::mem::take(&mut self.buffer);
            self.process_line(&tail, &mut sink);
        }
        self.flush_pending_tools();
        self.finished = true;
        CompletedStream {
            text: std::mem::take(&mut self.text),
            reasoning: std::mem::take(&mut self.reasoning),
            tool_calls: std::mem::take(&mut self.completed_tools),
            usage: self.usage.to_usage(),
            finish_reason: self.stop_reason.clone(),
            error: self.fatal.clone(),
        }
    }

    fn process_line(&mut self, mut line: &[u8], events: &mut Vec<StreamDelta>) -> bool {
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() || line[0] == b':' || line.starts_with(b"event:") {
            return false;
        }
        let Some(rest) = line.strip_prefix(b"data:") else {
            return false;
        };
        let data = String::from_utf8_lossy(rest).trim().to_string();
        if data.is_empty() {
            return false;
        }
        let value: Value = match serde_json::from_str(&data) {
            Ok(v) => v,
            Err(err) => {
                self.fail(&format!("decode anthropic SSE JSON: {err}"), events);
                return true;
            }
        };
        self.handle_event(&value, events);
        self.finished || self.fatal.is_some()
    }

    fn handle_event(&mut self, value: &Value, events: &mut Vec<StreamDelta>) {
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match kind {
            "message_start" => {
                if let Some(u) = value.get("message").and_then(|m| m.get("usage")) {
                    self.read_usage(u);
                }
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let Some(block) = value.get("content_block") else {
                    return;
                };
                match block
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                {
                    "tool_use" => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        self.pending_tools.insert(
                            index,
                            PendingToolCall {
                                id: id.clone(),
                                name: name.clone(),
                                arguments: String::new(),
                            },
                        );
                        events.push(StreamDelta::ToolCallDelta {
                            index,
                            id,
                            name,
                            arguments_delta: String::new(),
                        });
                    }
                    "text" => {
                        if let Some(text) = block
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.text.push_str(text);
                            events.push(StreamDelta::TextDelta {
                                text: text.to_string(),
                            });
                        }
                    }
                    "thinking" => {
                        if let Some(text) = block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.reasoning.push_str(text);
                            events.push(StreamDelta::ReasoningDelta {
                                text: text.to_string(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let Some(delta) = value.get("delta") else {
                    return;
                };
                match delta
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                {
                    "text_delta" => {
                        if let Some(text) = delta
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.text.push_str(text);
                            events.push(StreamDelta::TextDelta {
                                text: text.to_string(),
                            });
                        }
                    }
                    "thinking_delta" => {
                        if let Some(text) = delta
                            .get("thinking")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.reasoning.push_str(text);
                            events.push(StreamDelta::ReasoningDelta {
                                text: text.to_string(),
                            });
                        }
                    }
                    "input_json_delta" => {
                        if let Some(partial) = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            let entry = self.pending_tools.entry(index).or_default();
                            entry.arguments.push_str(partial);
                            events.push(StreamDelta::ToolCallDelta {
                                index,
                                id: entry.id.clone(),
                                name: entry.name.clone(),
                                arguments_delta: partial.to_string(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(tc) = self.pending_tools.remove(&index) {
                    let id = if tc.id.is_empty() {
                        format!("toolu_{index}")
                    } else {
                        tc.id
                    };
                    let arguments = if tc.arguments.trim().is_empty() {
                        "{}".to_string()
                    } else {
                        tc.arguments
                    };
                    self.completed_tools.push(ToolCall {
                        id,
                        name: tc.name,
                        arguments,
                    });
                }
            }
            "message_delta" => {
                if let Some(reason) = value
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.stop_reason = Some(reason.to_string());
                }
                if let Some(u) = value.get("usage") {
                    self.read_usage(u);
                }
                if let Some(usage) = self.usage.to_usage() {
                    events.push(StreamDelta::Usage { usage });
                }
            }
            "message_stop" => {
                self.flush_pending_tools();
                self.finished = true;
            }
            "error" => {
                let msg = value
                    .get("error")
                    .map(extract_error_message)
                    .unwrap_or_else(|| "Anthropic stream error".to_string());
                self.fail(&msg, events);
            }
            _ => {}
        }
    }

    fn read_usage(&mut self, val: &Value) {
        if let Some(n) = val.get("input_tokens").and_then(Value::as_u64) {
            self.usage.input_tokens = n as usize;
        }
        if let Some(n) = val
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
        {
            self.usage.cache_creation_input_tokens = n as usize;
        }
        if let Some(n) = val.get("cache_read_input_tokens").and_then(Value::as_u64) {
            self.usage.cache_read_input_tokens = n as usize;
        }
        if let Some(n) = val.get("output_tokens").and_then(Value::as_u64) {
            self.usage.output_tokens = n as usize;
        }
    }

    fn flush_pending_tools(&mut self) {
        let pending = std::mem::take(&mut self.pending_tools);
        for (idx, tc) in pending {
            let id = if tc.id.is_empty() {
                format!("toolu_{idx}")
            } else {
                tc.id
            };
            let arguments = if tc.arguments.trim().is_empty() {
                "{}".to_string()
            } else {
                tc.arguments
            };
            self.completed_tools.push(ToolCall {
                id,
                name: tc.name,
                arguments,
            });
        }
    }

    fn fail(&mut self, msg: &str, events: &mut Vec<StreamDelta>) {
        self.fatal = Some(msg.to_string());
        events.push(StreamDelta::Error {
            message: msg.to_string(),
        });
    }
}

fn extract_error_message(val: &Value) -> String {
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    if let Some(msg) = val.get("message").and_then(Value::as_str) {
        return msg.to_string();
    }
    val.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::tool_schemas;

    #[test]
    fn provider_catalog_covers_all_cloud_providers_plus_custom() {
        let providers = builtin_providers();
        let names: Vec<&str> = providers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "deepseek",
                "openrouter",
                "openai",
                "claude",
                "gemini",
                "xai",
                "groq",
                "mistral",
                "together",
                "custom"
            ]
        );
        assert_eq!(lookup_provider("anthropic").unwrap().name, "claude");
        assert_eq!(
            lookup_provider("claude").unwrap().dialect,
            Dialect::Anthropic
        );
        assert_eq!(
            lookup_provider("deepseek").unwrap().dialect,
            Dialect::DeepSeek
        );
    }

    #[test]
    fn openai_and_deepseek_request_builders_handle_reasoning_and_canonical_tools() {
        let history = vec![
            ChatMessage::system("system prompt"),
            ChatMessage::user("first question", vec![]),
            ChatMessage::assistant("first answer", "old reasoning must be stripped", vec![]),
            ChatMessage::user(
                "second question",
                vec![ImageAttachment {
                    url: "data:image/png;base64,AAAA".into(),
                    detail: "high".into(),
                }],
            ),
            ChatMessage::assistant(
                "",
                "active turn reasoning stays",
                vec![ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: r#"{"path":"README.md"}"#.into(),
                }],
            ),
            ChatMessage::tool("call_1", "read", "1 | hello"),
        ];

        let tools = tool_schemas();
        let ds = build_openai_request(
            Dialect::DeepSeek,
            "deepseek-flash",
            &history,
            &tools,
            "high",
            0,
        );
        assert_eq!(ds["thinking"]["type"], "enabled");
        assert_eq!(ds["stream"], true);
        assert_eq!(ds["stream_options"]["include_usage"], true);
        let msgs = ds["messages"].as_array().unwrap();
        assert!(msgs[2].get("reasoning_content").is_none());
        assert_eq!(msgs[4]["reasoning_content"], "active turn reasoning stays");
        assert_eq!(msgs[3]["content"][1]["type"], "image_url");

        // Generic OpenAI dialect drops DeepSeek-only `thinking` and `reasoning_effort: "none"`.
        let oa = build_openai_request(Dialect::OpenAi, "gpt-4.1", &history, &tools, "none", 4096);
        assert!(oa.get("thinking").is_none());
        assert!(oa.get("reasoning_effort").is_none());
        assert_eq!(oa["max_tokens"], 4096);

        // Prefix hash is deterministic.
        assert_eq!(request_prefix_hash(&ds), request_prefix_hash(&ds));
    }

    #[test]
    fn anthropic_request_builder_applies_cache_control_and_merges_roles() {
        let history = vec![
            ChatMessage::system("sys prompt"),
            ChatMessage::user(
                "inspect image",
                vec![ImageAttachment {
                    url: "data:image/jpeg;base64,Zm9v".into(),
                    detail: String::new(),
                }],
            ),
            ChatMessage::assistant(
                "reading",
                "",
                vec![
                    ToolCall {
                        id: "tu_1".into(),
                        name: "read".into(),
                        arguments: r#"{"path":"a.rs"}"#.into(),
                    },
                    ToolCall {
                        id: "tu_2".into(),
                        name: "read".into(),
                        arguments: r#"{"path":"b.rs"}"#.into(),
                    },
                ],
            ),
            ChatMessage::tool("tu_1", "read", "file a"),
            ChatMessage::tool("tu_2", "read", "file b"),
        ];

        let body = build_anthropic_request("claude-sonnet-4-5", &history, &tool_schemas(), 4096);
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.last().unwrap()["cache_control"]["type"], "ephemeral");
        let msgs = body["messages"].as_array().unwrap();
        // Two consecutive tool results must merge into a single user message.
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["content"][1]["source"]["type"], "base64");
        assert_eq!(msgs[0]["content"][1]["source"]["media_type"], "image/jpeg");
        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(msgs[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(msgs[2]["content"][1]["tool_use_id"], "tu_2");
    }

    #[test]
    fn openai_sse_parser_handles_chunked_reasoning_text_tools_and_usage() {
        let stream = concat!(
            ": keepalive\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning\":\"more\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hi \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":50,\"prompt_tokens_details\":{\"cached_tokens\":600}}}\n\n",
            "data: [DONE]\n\n",
        );

        let mut parser = OpenAiSseParser::new();
        let mut all_events = Vec::new();
        // Feed in small irregular byte chunks to stress line buffering.
        for chunk in stream.as_bytes().chunks(17) {
            all_events.extend(parser.feed(chunk));
        }
        let done = parser.finish();
        assert_eq!(done.reasoning, "think more");
        assert_eq!(done.text, "Hi ");
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].id, "call_a");
        assert_eq!(done.tool_calls[0].name, "read");
        assert_eq!(done.tool_calls[0].arguments, r#"{"path":"a.txt"}"#);
        let usage = done.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 1000);
        assert_eq!(usage.prompt_cache_hit_tokens, 600);
        assert_eq!(usage.prompt_cache_miss_tokens, 400);
        assert_eq!(usage.completion_tokens, 50);
        assert!(
            all_events
                .iter()
                .any(|e| matches!(e, StreamDelta::Usage { .. }))
        );
    }

    #[test]
    fn anthropic_sse_parser_handles_thinking_text_tool_use_and_cache_usage() {
        let stream = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":200,\"cache_creation_input_tokens\":100,\"cache_read_input_tokens\":700}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"checking\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Done.\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"ls\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"src\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":42}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );

        let mut parser = AnthropicSseParser::new();
        for chunk in stream.as_bytes().chunks(23) {
            parser.feed(chunk);
        }
        let done = parser.finish();
        assert_eq!(done.reasoning, "checking");
        assert_eq!(done.text, "Done.");
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].id, "toolu_1");
        assert_eq!(done.tool_calls[0].name, "ls");
        assert_eq!(done.tool_calls[0].arguments, r#"{"path":"src"}"#);
        let usage = done.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 1000);
        assert_eq!(usage.prompt_cache_hit_tokens, 700);
        assert_eq!(usage.completion_tokens, 42);
    }

    #[test]
    fn estimate_cost_computes_cached_and_uncached_rates() {
        let cost = estimate_cost("claude-sonnet-4-5", 1_000_000, 500_000, 100_000);
        // 0.5M * $3 + 0.5M * $0.30 + 0.1M * $15 = 1.5 + 0.15 + 1.5 = 3.15
        assert!((cost - 3.15).abs() < 1e-6, "cost={cost}");
        assert_eq!(
            estimate_cost("deepseek/deepseek-r1:free", 100_000, 0, 10_000),
            0.0
        );
        assert_eq!(
            estimate_cost("unknown-custom-model", 100_000, 0, 10_000),
            0.0
        );
    }

    #[test]
    fn sse_parsers_surface_inline_errors_and_reject_invalid_tool_indices() {
        let mut oa = OpenAiSseParser::new();
        let evs = oa.feed(b"data: {\"error\":{\"message\":\"rate limit exceeded\"}}\n\n");
        assert!(matches!(
            evs.as_slice(),
            [StreamDelta::Error { message }] if message == "rate limit exceeded"
        ));
        assert_eq!(oa.finish().error.as_deref(), Some("rate limit exceeded"));

        let mut oa_bad_idx = OpenAiSseParser::new();
        let evs = oa_bad_idx.feed(
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":99999,\"function\":{\"name\":\"read\"}}]}}]}\n\n",
        );
        assert!(matches!(evs.as_slice(), [StreamDelta::Error { .. }]));

        let mut anth = AnthropicSseParser::new();
        let evs = anth.feed(
            b"data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
        );
        assert!(matches!(
            evs.as_slice(),
            [StreamDelta::Error { message }] if message == "Overloaded"
        ));
        assert_eq!(anth.finish().error.as_deref(), Some("Overloaded"));
    }
}
