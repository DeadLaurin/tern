//! Deterministic request serialization and history normalization.
//!
//! Prefix caching on DeepSeek and other OpenAI-compatible providers depends on
//! byte-for-byte stable request bodies, so this module owns all canonical
//! serialization decisions: tool ordering, JSON Schema canonicalization, the
//! DeepSeek-only `thinking` field, and stripping stale reasoning content.

use serde::Serialize;
use serde_json::Value;

use crate::sha256;
use crate::types::{ChatRequest, Message, ProviderError, Role, ToolDef};

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct Thinking {
    #[serde(rename = "type")]
    thinking_type: &'static str,
}

#[derive(Serialize)]
struct CanonicalPayload<'a> {
    model: &'a str,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<ToolDef>>,
    #[serde(skip_serializing_if = "usize_is_zero")]
    max_tokens: usize,
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "str_is_empty")]
    reasoning_effort: &'a str,
    thinking: Thinking,
}

#[derive(Serialize)]
struct OpenAICompatPayload<'a> {
    model: &'a str,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<ToolDef>>,
    #[serde(skip_serializing_if = "usize_is_zero")]
    max_tokens: usize,
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "str_is_empty")]
    reasoning_effort: &'a str,
}

fn usize_is_zero(value: &usize) -> bool {
    *value == 0
}

fn str_is_empty(value: &&str) -> bool {
    value.is_empty()
}

/// Serializes a request into a byte-for-byte stable representation suitable
/// for prefix hashing and cache verification.
///
/// Guarantees:
/// - tools are sorted by name (then description, then parameters)
/// - tool parameter schemas are canonicalized: object keys sorted recursively
///   and insignificant whitespace removed
/// - `stream` is always `true` and `stream_options.include_usage` is set
/// - `thinking` is derived from `reasoning_effort` (`"none"` disables it, any
///   other value enables it)
pub fn marshal_canonical_request(req: &ChatRequest) -> Result<Vec<u8>, ProviderError> {
    let payload = CanonicalPayload {
        model: &req.model,
        messages: &req.messages,
        tools: canonical_tools(&req.tools),
        max_tokens: req.max_tokens,
        stream: true,
        stream_options: StreamOptions {
            include_usage: true,
        },
        reasoning_effort: &req.reasoning_effort,
        thinking: Thinking {
            thinking_type: thinking_type(&req.reasoning_effort),
        },
    };
    serde_json::to_vec(&payload)
        .map_err(|err| ProviderError::Decode(format!("serialize canonical request: {err}")))
}

/// Serializes a request for the named provider.
///
/// DeepSeek (and the empty provider name, which defaults to DeepSeek) uses the
/// canonical representation including DeepSeek's proprietary `thinking` field.
/// Every other provider is treated as a generic OpenAI-compatible endpoint:
/// tools are canonicalized and sorted exactly as in
/// [`marshal_canonical_request`] so prefix caching stays stable, but the
/// DeepSeek-only `thinking` field is omitted and `reasoning_effort` is dropped
/// when unset or `"none"` (many OpenAI-compatible providers reject `"none"`).
pub fn marshal_request_for_provider(
    req: &ChatRequest,
    provider_name: &str,
) -> Result<Vec<u8>, ProviderError> {
    if provider_name.is_empty() || provider_name.eq_ignore_ascii_case("deepseek") {
        return marshal_canonical_request(req);
    }

    let (reasoning_effort, _) =
        if req.reasoning_effort.is_empty() || req.reasoning_effort.eq_ignore_ascii_case("none") {
            ("", false)
        } else {
            (req.reasoning_effort.as_str(), true)
        };

    let payload = OpenAICompatPayload {
        model: &req.model,
        messages: &req.messages,
        tools: canonical_tools(&req.tools),
        max_tokens: req.max_tokens,
        stream: true,
        stream_options: StreamOptions {
            include_usage: true,
        },
        reasoning_effort,
    };
    serde_json::to_vec(&payload)
        .map_err(|err| ProviderError::Decode(format!("serialize provider request: {err}")))
}

fn thinking_type(reasoning_effort: &str) -> &'static str {
    if reasoning_effort == "none" {
        "disabled"
    } else {
        "enabled"
    }
}

/// Returns a sorted copy of tools with canonical parameters.
fn canonical_tools(tools: &[ToolDef]) -> Option<Vec<ToolDef>> {
    if tools.is_empty() {
        return None;
    }

    let mut keyed: Vec<(String, String, Vec<u8>, ToolDef)> = tools
        .iter()
        .map(|tool| {
            let parameters = canonicalize_json(&tool.parameters);
            let key = serde_json::to_vec(&parameters).unwrap_or_default();
            (
                tool.name.clone(),
                tool.description.clone(),
                key,
                ToolDef {
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    parameters,
                },
            )
        })
        .collect();
    keyed.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    Some(keyed.into_iter().map(|(_, _, _, tool)| tool).collect())
}

/// Re-emits a JSON value with recursively sorted object keys.
fn canonicalize_json(value: &Value) -> Value {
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

/// Applies DeepSeek's multi-turn `reasoning_content` rule.
///
/// Old chain-of-thought from completed turns must not be resent (it breaks
/// prefix caching and is unnecessary), but `reasoning_content` produced during
/// tool-call sub-turns inside the active user turn must be preserved verbatim,
/// otherwise DeepSeek rejects the request with HTTP 400.
///
/// The returned vector is a copy; the input is never mutated.
pub fn prepare_messages_for_request(history: &[Message]) -> Vec<Message> {
    let mut out = history.to_vec();
    let Some(last_user) = out.iter().rposition(|message| message.role == Role::User) else {
        // No active user turn: nothing is safe to strip based on the rule.
        return out;
    };
    for message in out.iter_mut().take(last_user) {
        if message.role == Role::Assistant {
            message.reasoning_content.clear();
        }
    }
    out
}

/// Returns the SHA-256 hex digest of the canonical request bytes.
pub const ANTHROPIC_PROMPT_CACHE_BETA: &str = "prompt-caching-2024-07-31";

/// Returns `true` when `provider_name` selects an Anthropic endpoint.
pub fn is_anthropic_provider(provider_name: &str) -> bool {
    let name = provider_name.trim();
    name.eq_ignore_ascii_case("anthropic") || name.to_ascii_lowercase().contains("anthropic")
}

/// Returns `true` when `base_url` points at an Anthropic host.
pub fn is_anthropic_endpoint(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "api.anthropic.com" || host.ends_with(".anthropic.com")
}

/// Adds Anthropic `cache_control` breakpoints to an already-serialized request
/// body.
///
/// Breakpoints are placed on the stable prompt prefix (last tool definition,
/// system message) and on the most recent message, so repeated turns hit the
/// cache instead of re-billing the whole conversation. The transformation is
/// idempotent: calling it on an already-marked body returns identical bytes.
///
/// Callers must only use this for Anthropic endpoints; OpenAI-compatible
/// requests keep their byte-identical wire format.
pub fn apply_anthropic_prompt_cache(body: &[u8]) -> Result<Vec<u8>, ProviderError> {
    let mut value: Value = serde_json::from_slice(body)
        .map_err(|err| ProviderError::Decode(format!("parse request for cache hints: {err}")))?;

    if let Some(tools) = value.get_mut("tools").and_then(Value::as_array_mut)
        && let Some(tool) = tools.last_mut()
    {
        mark_cache_control(tool);
    }

    if let Some(messages) = value.get_mut("messages").and_then(Value::as_array_mut) {
        let system_index = messages
            .iter()
            .rposition(|message| message.get("role").and_then(Value::as_str) == Some("system"));
        if let Some(index) = system_index {
            mark_message_cache_control(&mut messages[index]);
        }
        if let Some(index) = messages.len().checked_sub(1)
            && Some(index) != system_index
        {
            mark_message_cache_control(&mut messages[index]);
        }
    }

    serde_json::to_vec(&value)
        .map_err(|err| ProviderError::Decode(format!("serialize request with cache hints: {err}")))
}

fn mark_message_cache_control(message: &mut Value) {
    let Some(object) = message.as_object_mut() else {
        return;
    };
    match object.get_mut("content") {
        Some(Value::String(text)) => {
            let text = std::mem::take(text);
            let mut block = serde_json::Map::new();
            block.insert("type".into(), Value::String("text".into()));
            block.insert("text".into(), Value::String(text));
            block.insert("cache_control".into(), cache_control());
            object.insert("content".into(), Value::Array(vec![Value::Object(block)]));
        }
        Some(Value::Array(blocks)) => {
            if let Some(block) = blocks.last_mut() {
                mark_cache_control(block);
            }
        }
        _ => {}
    }
}

fn mark_cache_control(value: &mut Value) -> bool {
    let Some(object) = value.as_object_mut() else {
        return false;
    };
    if object.contains_key("cache_control") {
        return false;
    }
    object.insert("cache_control".into(), cache_control());
    true
}

fn cache_control() -> Value {
    let mut control = serde_json::Map::new();
    control.insert("type".into(), Value::String("ephemeral".into()));
    Value::Object(control)
}

/// Returns the SHA-256 hex digest of the canonical request bytes.
pub fn prefix_hash(req: &ChatRequest) -> Result<String, ProviderError> {
    let bytes = marshal_canonical_request(req)?;
    Ok(sha256::hex_digest(&bytes))
}

/// Returns a SHA-256 hex digest covering only the system prompt and tool
/// definitions, which form the stable prefix shared by every request in a
/// conversation.
pub fn system_tools_hash(req: &ChatRequest) -> Result<String, ProviderError> {
    #[derive(Serialize)]
    struct Payload<'a> {
        messages: Vec<&'a Message>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tools: Option<Vec<ToolDef>>,
    }

    let messages: Vec<&Message> = req
        .messages
        .iter()
        .filter(|message| message.role == Role::System)
        .collect();
    let payload = Payload {
        messages,
        tools: canonical_tools(&req.tools),
    };
    let bytes = serde_json::to_vec(&payload)
        .map_err(|err| ProviderError::Decode(format!("serialize system/tools hash: {err}")))?;
    Ok(sha256::hex_digest(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ContentPart, ToolCall};
    use serde_json::json;

    const SCHEMA_A: &str = r#"{"type":"object","properties":{"z":{"type":"object","properties":{"b":{"type":"string"},"a":{"type":"integer"}}},"a":{"type":"array","items":{"type":"string"}}},"required":["a","z"]}"#;
    const SCHEMA_B: &str = r#"{"required":["a","z"],"properties":{"a":{"items":{"type":"string"},"type":"array"},"z":{"properties":{"a":{"type":"integer"},"b":{"type":"string"}},"type":"object"}},"type":"object"}"#;

    fn sample_messages() -> Vec<Message> {
        vec![
            Message::system("be helpful"),
            Message::user("look").with_parts(vec![
                ContentPart::text("look"),
                ContentPart::image_url("https://example.com/a.png").with_detail("high"),
            ]),
            Message::assistant("sure").with_tool_calls(vec![ToolCall::function(
                "call_1",
                "alpha",
                r#"{"x":1}"#,
            )]),
            Message::tool("call_1", "result"),
        ]
    }

    #[test]
    fn canonical_request_is_deterministic() {
        let schemas = [SCHEMA_A, SCHEMA_B];
        let base_tools = [("zeta", "last"), ("alpha", "first"), ("middle", "middle")];

        let mut want_bytes = Vec::new();
        let mut want_hash = String::new();
        for run in 0..50usize {
            let mut tools: Vec<ToolDef> = base_tools
                .iter()
                .enumerate()
                .map(|(j, (name, description))| {
                    let schema = schemas[(run + j) % schemas.len()];
                    ToolDef::new(*name, *description, serde_json::from_str(schema).unwrap())
                })
                .collect();
            let shift = run % tools.len();
            tools.rotate_left(shift);
            if run % 2 == 1 {
                tools.reverse();
            }

            let req = ChatRequest {
                model: "deepseek-flash".into(),
                messages: sample_messages(),
                tools,
                reasoning_effort: "high".into(),
                max_tokens: 4096,
                stream: false,
            };
            let got = marshal_canonical_request(&req).unwrap();
            let hash = prefix_hash(&req).unwrap();
            if run == 0 {
                want_bytes = got.clone();
                want_hash = hash;
            } else {
                assert_eq!(got, want_bytes, "run {run}: canonical bytes differ");
                assert_eq!(hash, want_hash, "run {run}: prefix hash differs");
            }
        }

        let decoded: Value = serde_json::from_slice(&want_bytes).unwrap();
        assert_eq!(decoded["stream"], true);
        assert_eq!(decoded["stream_options"]["include_usage"], true);
        assert_eq!(decoded["thinking"]["type"], "enabled");
        assert_eq!(decoded["reasoning_effort"], "high");
        let tools = decoded["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);
        for (index, name) in ["alpha", "middle", "zeta"].iter().enumerate() {
            assert_eq!(tools[index]["function"]["name"], *name);
            assert_eq!(tools[index]["type"], "function");
        }
        // Semantically identical schemas canonicalize to identical bytes.
        assert_eq!(
            tools[1]["function"]["parameters"],
            tools[2]["function"]["parameters"]
        );
        assert_eq!(
            canonicalize_json(&serde_json::from_str(SCHEMA_A).unwrap()),
            canonicalize_json(&serde_json::from_str(SCHEMA_B).unwrap())
        );
        // Multimodal content serializes as an array; plain content as a string.
        assert!(decoded["messages"][1]["content"].is_array());
        assert!(decoded["messages"][0]["content"].is_string());
        assert_eq!(decoded["messages"][0]["content"], "be helpful");
    }

    #[test]
    fn thinking_disabled_for_none_effort() {
        let req = ChatRequest {
            model: "deepseek-v4-pro".into(),
            messages: vec![Message::user("hi")],
            reasoning_effort: "none".into(),
            ..ChatRequest::default()
        };
        let decoded: Value =
            serde_json::from_slice(&marshal_canonical_request(&req).unwrap()).unwrap();
        assert_eq!(decoded["reasoning_effort"], "none");
        assert_eq!(decoded["thinking"]["type"], "disabled");
    }

    #[test]
    fn provider_flavors_omit_deepseek_fields() {
        let req = ChatRequest {
            model: "some-model".into(),
            messages: vec![Message::user("hi")],
            reasoning_effort: "none".into(),
            ..ChatRequest::default()
        };

        let deepseek = marshal_request_for_provider(&req, "deepseek").unwrap();
        let text = String::from_utf8(deepseek.clone()).unwrap();
        assert!(text.contains(r#""thinking""#));
        assert!(text.contains(r#""reasoning_effort":"none""#));

        let empty = marshal_request_for_provider(&req, "").unwrap();
        assert_eq!(empty, marshal_canonical_request(&req).unwrap());

        for name in [
            "openrouter",
            "openai",
            "groq",
            "xai",
            "mistral",
            "together",
            "ollama",
            "lmstudio",
            "custom",
        ] {
            let got = marshal_request_for_provider(&req, name).unwrap();
            let text = String::from_utf8(got.clone()).unwrap();
            assert!(!text.contains(r#""thinking""#), "{name}: {text}");
            assert!(!text.contains(r#""reasoning_effort""#), "{name}: {text}");
            let decoded: Value = serde_json::from_slice(&got).unwrap();
            assert_eq!(decoded["stream"], true, "{name}");
            assert_eq!(decoded["stream_options"]["include_usage"], true, "{name}");
        }

        let mut high = req.clone();
        high.reasoning_effort = "high".into();
        let got = marshal_request_for_provider(&high, "openrouter").unwrap();
        assert!(
            String::from_utf8(got)
                .unwrap()
                .contains(r#""reasoning_effort":"high""#)
        );
    }

    #[test]
    fn tool_ordering_is_provider_independent() {
        let req = ChatRequest {
            model: "m".into(),
            messages: vec![Message::user("hi")],
            tools: vec![
                ToolDef::new("zeta", "", json!({"b": 1, "a": 2})),
                ToolDef::new("alpha", "", json!({"y": 1, "x": 2})),
            ],
            ..ChatRequest::default()
        };
        let a = marshal_request_for_provider(&req, "openrouter").unwrap();
        let b = marshal_request_for_provider(&req, "openai").unwrap();
        assert_eq!(a, b);
        let text = String::from_utf8(a).unwrap();
        assert!(text.find(r#""alpha""#) < text.find(r#""zeta""#));
    }

    #[test]
    fn prepare_messages_strips_only_stale_reasoning() {
        let history = vec![
            Message::system("system"),
            Message::user("old question"),
            Message::assistant("old answer").with_reasoning("old-cot"),
            Message::user("another stale question"),
            Message::assistant("calling tool")
                .with_reasoning("loop-cot")
                .with_tool_calls(vec![ToolCall::function("call_1", "lookup", "{}")]),
            Message::tool("call_1", "tool result"),
            Message::user("current question"),
            Message::assistant("tool followup")
                .with_reasoning("current-tool-cot")
                .with_tool_calls(vec![ToolCall::function("call_2", "lookup", r#"{"q":1}"#)]),
        ];
        let original = history.clone();

        let got = prepare_messages_for_request(&history);
        assert!(got[2].reasoning_content.is_empty());
        assert!(got[4].reasoning_content.is_empty());
        assert_eq!(got[7].reasoning_content, "current-tool-cot");
        assert_eq!(got[0].content, "system");
        assert_eq!(got[6].content, "current question");

        // The input must not be mutated, and the result must not alias it.
        assert_eq!(history, original);
        drop(got);

        let mut got = prepare_messages_for_request(&history);
        got[2].reasoning_content = "changed".into();
        assert_eq!(history[2].reasoning_content, "old-cot");
        assert_eq!(history[4].tool_calls.len(), 1);
    }

    #[test]
    fn prepare_messages_without_user_turn_is_unchanged() {
        let history = vec![
            Message::system("system"),
            Message::assistant("answer").with_reasoning("cot"),
        ];
        assert_eq!(prepare_messages_for_request(&history), history);
        assert!(prepare_messages_for_request(&[]).is_empty());
    }

    #[test]
    fn anthropic_detection() {
        assert!(is_anthropic_provider("anthropic"));
        assert!(is_anthropic_provider("Anthropic"));
        assert!(is_anthropic_provider("anthropic-messages"));
        assert!(!is_anthropic_provider("openrouter"));
        assert!(!is_anthropic_provider(""));
        assert!(is_anthropic_endpoint("https://api.anthropic.com/v1"));
        assert!(is_anthropic_endpoint("https://api.anthropic.com"));
        assert!(is_anthropic_endpoint("https://eu.anthropic.com/v1"));
        assert!(!is_anthropic_endpoint("https://api.deepseek.com"));
        assert!(!is_anthropic_endpoint(
            "https://anthropic.com.evil.example/v1"
        ));
        assert!(!is_anthropic_endpoint("https://notanthropic.com/v1"));
        assert!(!is_anthropic_endpoint("not a url"));
    }

    #[test]
    fn anthropic_cache_breakpoints_are_stable_and_idempotent() {
        let req = ChatRequest {
            model: "claude-3.5-sonnet".into(),
            messages: vec![
                Message::system("be terse"),
                Message::user("old"),
                Message::assistant("answer"),
                Message::user("current"),
            ],
            tools: vec![
                ToolDef::new("zeta", "", json!({"b": 1})),
                ToolDef::new("alpha", "", json!({"a": 1})),
            ],
            ..ChatRequest::default()
        };
        let plain = marshal_request_for_provider(&req, "anthropic").unwrap();
        let marked = apply_anthropic_prompt_cache(&plain).unwrap();
        let marked_again = apply_anthropic_prompt_cache(&marked).unwrap();
        assert_eq!(marked, marked_again, "helper must be idempotent");

        let value: Value = serde_json::from_slice(&marked).unwrap();
        let tools = value["tools"].as_array().unwrap();
        // Canonical ordering puts zeta last, so the final tool gets the mark.
        assert_eq!(tools[1]["function"]["name"], "zeta");
        assert_eq!(tools[1]["cache_control"]["type"], "ephemeral");
        assert!(tools[0].get("cache_control").is_none());
        assert_eq!(value["messages"][0]["content"][0]["text"], "be terse");
        assert_eq!(
            value["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(
            value["messages"][3]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );

        // The unmarked serialization keeps the OpenAI-compatible wire format.
        let plain_value: Value = serde_json::from_slice(&plain).unwrap();
        assert!(plain_value["tools"][1].get("cache_control").is_none());
        assert!(plain_value["messages"][0]["content"].is_string());
    }

    #[test]
    fn system_tools_hash_tracks_system_and_tools_only() {
        let base = ChatRequest {
            model: "m".into(),
            messages: vec![
                Message::system("system"),
                Message::user("hi"),
                Message::assistant("hello"),
            ],
            tools: vec![ToolDef::new("a", "", json!({"x": 1}))],
            ..ChatRequest::default()
        };
        let mut changed_messages = base.clone();
        changed_messages.messages.push(Message::user("another"));
        changed_messages.model = "other".into();
        assert_eq!(
            system_tools_hash(&base).unwrap(),
            system_tools_hash(&changed_messages).unwrap()
        );

        let mut changed_tools = base.clone();
        changed_tools.tools.push(ToolDef::new("b", "", json!({})));
        assert_ne!(
            system_tools_hash(&base).unwrap(),
            system_tools_hash(&changed_tools).unwrap()
        );

        // Tool input order must not affect the hash.
        let mut reordered = base.clone();
        reordered.tools = vec![
            ToolDef::new("b", "", json!({})),
            ToolDef::new("a", "", json!({"x": 1})),
        ];
        let ordered = ChatRequest {
            tools: vec![
                ToolDef::new("a", "", json!({"x": 1})),
                ToolDef::new("b", "", json!({})),
            ],
            ..base.clone()
        };
        assert_eq!(
            system_tools_hash(&reordered).unwrap(),
            system_tools_hash(&ordered).unwrap()
        );
    }
}
