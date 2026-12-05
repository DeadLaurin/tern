//! Core provider types shared by every backend.
//!
//! The types mirror DeepSeek's OpenAI-compatible chat completion API but are
//! deliberately provider agnostic so that additional backends (or the
//! deterministic [`crate::mock::MockProvider`]) can be plugged in.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use serde::de::{self, Deserializer};
use serde::ser::{SerializeStruct, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Default context window for DeepSeek models tern supports.
pub const DEFAULT_CONTEXT_WINDOW: usize = 1_000_000;
/// Default maximum output token budget.
pub const DEFAULT_MAX_OUTPUT: usize = 384 * 1024;

/// A stream of incremental [`StreamEvent`]s produced by [`Provider::stream`].
///
/// The stream ends once the response completes, fails, or is cancelled. It is
/// backed by a bounded channel, so a slow consumer applies backpressure to the
/// background HTTP reader instead of growing memory without bound.
pub struct EventStream {
    rx: mpsc::Receiver<StreamEvent>,
}

impl EventStream {
    /// Wraps a channel receiver.
    pub fn new(rx: mpsc::Receiver<StreamEvent>) -> Self {
        Self { rx }
    }

    /// Awaits the next event.
    pub async fn recv(&mut self) -> Option<StreamEvent> {
        self.rx.recv().await
    }

    /// Closes the receiving half, which stops the producer.
    pub fn close(&mut self) {
        self.rx.close();
    }
}

impl std::fmt::Debug for EventStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventStream").finish_non_exhaustive()
    }
}

impl futures::Stream for EventStream {
    type Item = StreamEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// The minimal interface a model backend must implement.
#[async_trait]
pub trait Provider: Send + Sync {
    /// A stable human-readable provider/backend name.
    fn name(&self) -> &str {
        "provider"
    }

    /// Sends a chat request and returns a stream of incremental events.
    ///
    /// An error is returned when the request could not be started at all
    /// (transport failure, non-retryable API error, invalid serialization).
    /// Cancelling `cancel` aborts an in-flight request and terminates the
    /// stream with [`StreamEvent::Error`].
    async fn stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, ProviderError>;

    /// Reports static capabilities for a model name.
    fn model_info(&self, model: &str) -> ModelCapabilities;
}

/// Static limits and features of a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub name: String,
    pub context_window: usize,
    pub max_output: usize,
    pub supports_vision: bool,
    pub supports_thinking: bool,
}

/// Returns the capability set for a known model, falling back to a
/// conservative DeepSeek-compatible description for unknown names.
pub fn default_model_capabilities(model: &str) -> ModelCapabilities {
    let mut caps = ModelCapabilities {
        name: model.to_string(),
        context_window: DEFAULT_CONTEXT_WINDOW,
        max_output: DEFAULT_MAX_OUTPUT,
        supports_vision: false,
        supports_thinking: true,
    };
    let lower = model.to_ascii_lowercase();
    if lower == "deepseek-v4-pro" {
        // Text-only DeepSeek model.
    } else if lower == "deepseek-flash" {
        caps.supports_vision = true;
    } else if lower.contains("claude-") {
        // Anthropic Claude models (also seen as openrouter/anthropic/claude-*).
        caps.context_window = 200_000;
        caps.supports_vision = true;
    } else if lower.contains("gemini-") {
        // Google Gemini models support a ~1M token context.
        caps.context_window = 1_000_000;
        caps.supports_vision = true;
    } else if lower.contains("gpt-4")
        || lower.contains("gpt-5")
        || lower.contains("o3")
        || lower.contains("o4")
    {
        // OpenAI multimodal model families.
        caps.supports_vision = true;
    }
    caps
}

/// A chat message role.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    #[default]
    User,
    Assistant,
    Tool,
}

impl Role {
    /// The wire representation of the role.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single chat message.
///
/// When [`Message::parts`] is non-empty (multimodal user messages) the
/// serialized `content` field is a JSON array of content parts. Otherwise
/// `content` is a plain JSON string taken from [`Message::content`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    /// Plain text content.
    pub content: String,
    /// Multimodal content (for example text plus an image). When non-empty it
    /// takes precedence over [`Message::content`].
    pub parts: Vec<ContentPart>,
    /// DeepSeek's thinking chain-of-thought. It must be echoed back only for
    /// tool-call sub-turns inside the current user turn.
    pub reasoning_content: String,
    /// Set on assistant messages that invoke tools.
    pub tool_calls: Vec<ToolCall>,
    /// Set on `role = tool` messages.
    pub tool_call_id: String,
    /// Optional participant name.
    pub name: String,
}

impl Message {
    /// Builds a text message with the given role.
    pub fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            ..Self::default()
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new(Role::Assistant, content)
    }

    /// Builds a `role = tool` message answering `tool_call_id`.
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_call_id: tool_call_id.into(),
            ..Self::default()
        }
    }

    pub fn with_parts(mut self, parts: Vec<ContentPart>) -> Self {
        self.parts = parts;
        self
    }

    pub fn with_reasoning(mut self, reasoning: impl Into<String>) -> Self {
        self.reasoning_content = reasoning.into();
        self
    }

    pub fn with_tool_calls(mut self, calls: Vec<ToolCall>) -> Self {
        self.tool_calls = calls;
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Whether the message carries at least one tool call.
    pub fn has_tool_calls(&self) -> bool {
        !self.tool_calls.is_empty()
    }
}

impl Serialize for Message {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("Message", 6)?;
        state.serialize_field("role", &self.role)?;
        if self.parts.is_empty() {
            state.serialize_field("content", &self.content)?;
        } else {
            state.serialize_field("content", &self.parts)?;
        }
        if !self.reasoning_content.is_empty() {
            state.serialize_field("reasoning_content", &self.reasoning_content)?;
        }
        if !self.tool_calls.is_empty() {
            state.serialize_field("tool_calls", &self.tool_calls)?;
        }
        if !self.tool_call_id.is_empty() {
            state.serialize_field("tool_call_id", &self.tool_call_id)?;
        }
        if !self.name.is_empty() {
            state.serialize_field("name", &self.name)?;
        }
        state.end()
    }
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct RawMessage {
            #[serde(default)]
            role: Role,
            #[serde(default)]
            content: Option<Value>,
            #[serde(default)]
            reasoning_content: Option<String>,
            #[serde(default)]
            tool_calls: Vec<ToolCall>,
            #[serde(default)]
            tool_call_id: Option<String>,
            #[serde(default)]
            name: Option<String>,
        }

        let raw = RawMessage::deserialize(deserializer)?;
        let mut message = Message {
            role: raw.role,
            reasoning_content: raw.reasoning_content.unwrap_or_default(),
            tool_calls: raw.tool_calls,
            tool_call_id: raw.tool_call_id.unwrap_or_default(),
            name: raw.name.unwrap_or_default(),
            ..Message::default()
        };

        match raw.content {
            // Missing or explicit null content.
            None | Some(Value::Null) => {}
            Some(Value::String(text)) => message.content = text,
            Some(Value::Array(parts)) => {
                message.parts = serde_json::from_value(Value::Array(parts))
                    .map_err(|e| de::Error::custom(e.to_string()))?;
            }
            // Unknown content shape; keep it as raw text rather than failing.
            Some(other) => message.content = other.to_string(),
        }
        Ok(message)
    }
}

/// One element of a multimodal content array.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentPart {
    #[serde(rename = "type")]
    pub part_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<ImageUrl>,
}

impl ContentPart {
    /// Builds a `text` content part.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            part_type: "text".to_string(),
            text: text.into(),
            image_url: None,
        }
    }

    /// Builds an `image_url` content part.
    pub fn image_url(url: impl Into<String>) -> Self {
        Self {
            part_type: "image_url".to_string(),
            text: String::new(),
            image_url: Some(ImageUrl::new(url)),
        }
    }

    /// Sets the image detail hint (`low`/`high`/`auto`).
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        if let Some(image) = self.image_url.as_mut() {
            image.detail = detail.into();
        }
        self
    }
}

/// Points at a remote image.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageUrl {
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

impl ImageUrl {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            detail: String::new(),
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }
}

/// A callable tool definition.
///
/// Serializes in OpenAI's `{"type":"function","function":{...}}` shape and
/// deserializes from the same shape.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool arguments. Defaults to `{}`.
    pub parameters: Value,
}

impl Default for ToolDef {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            parameters: serde_json::json!({}),
        }
    }
}

impl ToolDef {
    pub fn new(name: impl Into<String>, description: impl Into<String>, parameters: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }

    /// Builds a tool with an empty object schema.
    pub fn function(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters: serde_json::json!({}),
        }
    }
}

impl Serialize for ToolDef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let parameters = if self.parameters.is_null() {
            serde_json::json!({})
        } else {
            self.parameters.clone()
        };
        let mut state = serializer.serialize_struct("ToolDef", 2)?;
        state.serialize_field("type", "function")?;
        state.serialize_field(
            "function",
            &ToolFunctionRef {
                name: &self.name,
                description: &self.description,
                parameters: &parameters,
            },
        )?;
        state.end()
    }
}

#[derive(Serialize)]
struct ToolFunctionRef<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

impl<'de> Deserialize<'de> for ToolDef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct RawTool {
            #[serde(default)]
            function: RawFunction,
        }
        #[derive(Deserialize, Default)]
        struct RawFunction {
            #[serde(default)]
            name: String,
            #[serde(default)]
            description: String,
            #[serde(default)]
            parameters: Option<Value>,
        }

        let raw = RawTool::deserialize(deserializer)?;
        Ok(ToolDef {
            name: raw.function.name,
            description: raw.function.description,
            parameters: raw
                .function
                .parameters
                .unwrap_or_else(|| serde_json::json!({})),
        })
    }
}

/// A function call requested by the assistant.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default)]
    pub call_type: String,
    #[serde(default)]
    pub function: FunctionCall,
}

impl ToolCall {
    /// Builds a `type = function` tool call.
    pub fn function(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            call_type: "function".to_string(),
            function: FunctionCall {
                name: name.into(),
                arguments: arguments.into(),
            },
        }
    }
}

/// The tool name and its JSON-encoded arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionCall {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub arguments: String,
}

/// A single chat completion request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDef>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reasoning_effort: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub max_tokens: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub stream: bool,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl ChatRequest {
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self {
            model: model.into(),
            messages,
            ..Self::default()
        }
    }
}

/// Token accounting for a response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: usize,
    pub completion_tokens: usize,
    pub total_tokens: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub prompt_cache_hit_tokens: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub prompt_cache_miss_tokens: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reasoning_tokens: usize,
}

/// One incremental response event.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// A fragment of assistant visible text.
    TextDelta(String),
    /// A fragment of the model's thinking chain-of-thought.
    ReasoningDelta(String),
    /// The first fragment observed for a tool call.
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    /// A fragment of a tool call's JSON argument string.
    ToolCallDelta { index: usize, arguments: String },
    /// A completed tool call, with the fully assembled argument string.
    ToolCallDone {
        index: usize,
        id: String,
        name: String,
        arguments: String,
    },
    /// Final token accounting.
    Usage(Usage),
    /// The response completed. Exactly one done event is emitted unless the
    /// stream failed or was cancelled first.
    Done { finish_reason: Option<String> },
    /// The stream failed or was cancelled.
    Error(ProviderError),
}

impl StreamEvent {
    /// Whether this event terminates the stream.
    pub fn is_terminal(&self) -> bool {
        matches!(self, StreamEvent::Done { .. } | StreamEvent::Error(_))
    }

    /// Builds a terminal done event.
    pub fn done(finish_reason: Option<String>) -> Self {
        StreamEvent::Done { finish_reason }
    }
}

/// A typed error returned by an OpenAI-compatible chat API.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    pub status_code: u16,
    pub message: String,
    /// Error type reported by the API (for example `rate_limit`).
    pub error_type: String,
    /// Whether retrying the request may succeed.
    pub retryable: bool,
    /// Provider name used in error messages. Empty or `deepseek` renders as
    /// `deepseek`.
    pub provider: String,
    /// Marks requests rejected because the prompt exceeds the model's context
    /// window. Such requests must never be retried.
    pub context_too_long: bool,
    /// Server-requested delay before retrying, parsed from `Retry-After`.
    pub retry_after: Option<Duration>,
}

impl ApiError {
    /// The provider name as rendered in error messages.
    pub fn provider_display(&self) -> &str {
        if self.provider.is_empty() || self.provider.eq_ignore_ascii_case("deepseek") {
            "deepseek"
        } else {
            &self.provider
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        self.status_code == 401 || self.status_code == 403
    }

    pub fn is_rate_limited(&self) -> bool {
        self.status_code == 429
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = if self.message.is_empty() {
            status_reason(self.status_code)
        } else {
            &self.message
        };
        if self.error_type.is_empty() {
            write!(
                f,
                "provider: {} API error {}: {}",
                self.provider_display(),
                self.status_code,
                message
            )
        } else {
            write!(
                f,
                "provider: {} API error {} ({}): {}",
                self.provider_display(),
                self.status_code,
                self.error_type,
                message
            )
        }
    }
}

impl std::error::Error for ApiError {}

/// Returns the standard reason phrase for an HTTP status code.
pub(crate) fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// The error type produced by providers, serializers and the SSE parser.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ProviderError {
    /// A typed API error response.
    #[error(transparent)]
    Api(#[from] ApiError),

    /// The request could not be built, sent, or read.
    #[error("provider: {0}")]
    Request(String),

    /// A response body could not be decoded.
    #[error("provider: {0}")]
    Decode(String),

    /// An SSE frame reported an error from the upstream service.
    #[error("provider: stream error: {0}")]
    Stream(String),

    /// An SSE line exceeded [`crate::deepseek::MAX_SSE_LINE_BYTES`].
    #[error("provider: SSE line exceeds {0} bytes")]
    SseLineTooLong(usize),

    /// A tool-call fragment carried an impossible index.
    #[error("provider: invalid tool call index {index} in SSE stream (want 0..{max})")]
    InvalidToolCallIndex { index: i64, max: usize },

    /// A request failed after exhausting every retry.
    #[error("provider: request failed after {attempts} attempts: {last}")]
    RetriesExhausted {
        attempts: usize,
        last: Box<ProviderError>,
    },

    /// The upstream account or subscription hit a rate, usage or quota limit.
    ///
    /// `retry_after` is the server-advised delay before another attempt, when
    /// the provider reported one.
    #[error("provider: rate limited: {message}")]
    RateLimited {
        message: String,
        retry_after: Option<std::time::Duration>,
    },

    /// The request was cancelled.
    #[error("provider: cancelled")]
    Cancelled,

    /// A [`crate::mock::MockProvider`] had no script queued for this turn.
    #[error("provider: mock has no script queued for turn {turn}")]
    NoScript { turn: usize },

    /// The provider does not expose an account/credit balance endpoint.
    #[error("provider: balance check not supported for this provider")]
    BalanceUnsupported,

    /// A backend-specific failure that does not map onto any other variant
    /// (for example a missing local subscription CLI binary).
    #[error("provider: {0}")]
    Other(String),
}

impl ProviderError {
    /// Whether the error is an API rejection due to a bad or missing key.
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, ProviderError::Api(err) if err.is_unauthorized())
    }

    /// Whether the error is an API rate-limit rejection.
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, ProviderError::RateLimited { .. })
            || matches!(self, ProviderError::Api(err) if err.is_rate_limited())
    }

    /// Whether the prompt exceeded the model's context window.
    pub fn is_context_too_long(&self) -> bool {
        matches!(self, ProviderError::Api(err) if err.context_too_long)
    }

    /// The HTTP status code for API errors.
    pub fn status_code(&self) -> Option<u16> {
        match self {
            ProviderError::Api(err) => Some(err.status_code),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_capabilities_multi_provider() {
        let cases = [
            ("anthropic/claude-3.5-sonnet", 200_000, true),
            ("claude-opus-4", 200_000, true),
            ("google/gemini-2.5-pro", 1_000_000, true),
            ("gemini-2.0-flash", 1_000_000, true),
            ("openai/gpt-4o", DEFAULT_CONTEXT_WINDOW, true),
            ("gpt-5-mini", DEFAULT_CONTEXT_WINDOW, true),
            ("o3-mini", DEFAULT_CONTEXT_WINDOW, true),
            ("o4-mini", DEFAULT_CONTEXT_WINDOW, true),
            ("deepseek-flash", 1_000_000, true),
            ("deepseek-v4-pro", 1_000_000, false),
        ];
        for (model, context, vision) in cases {
            let caps = default_model_capabilities(model);
            assert_eq!(caps.name, model);
            assert_eq!(caps.context_window, context, "{model}");
            assert_eq!(caps.supports_vision, vision, "{model}");
            assert!(caps.supports_thinking, "{model}");
            assert_eq!(caps.max_output, DEFAULT_MAX_OUTPUT, "{model}");
        }
    }

    #[test]
    fn message_serializes_text_and_parts() {
        let text = Message::user("hello");
        let value = serde_json::to_value(&text).unwrap();
        assert_eq!(value["role"], "user");
        assert_eq!(value["content"], "hello");
        assert!(value.get("reasoning_content").is_none());
        assert!(value.get("tool_calls").is_none());

        let parts = Message::user("ignored").with_parts(vec![
            ContentPart::text("look"),
            ContentPart::image_url("https://example.com/a.png").with_detail("high"),
        ]);
        let value = serde_json::to_value(&parts).unwrap();
        assert!(value["content"].is_array());
        assert_eq!(value["content"][0]["type"], "text");
        assert_eq!(value["content"][0]["text"], "look");
        assert_eq!(value["content"][1]["type"], "image_url");
        assert_eq!(value["content"][1]["image_url"]["detail"], "high");
    }

    #[test]
    fn message_deserializes_both_content_shapes() {
        let text: Message = serde_json::from_str(r#"{"role":"user","content":"hi"}"#).unwrap();
        assert_eq!(text.role, Role::User);
        assert_eq!(text.content, "hi");
        assert!(text.parts.is_empty());

        let parts: Message = serde_json::from_str(
            r#"{"role":"user","content":[{"type":"text","text":"hi"},{"type":"image_url","image_url":{"url":"u"}}]}"#,
        )
        .unwrap();
        assert!(parts.content.is_empty());
        assert_eq!(parts.parts.len(), 2);
        assert_eq!(parts.parts[1].image_url.as_ref().unwrap().url, "u");

        let null: Message = serde_json::from_str(r#"{"role":"assistant","content":null}"#).unwrap();
        assert!(null.content.is_empty());

        let odd: Message = serde_json::from_str(r#"{"role":"tool","content":42}"#).unwrap();
        assert_eq!(odd.content, "42");
    }

    #[test]
    fn message_round_trip_preserves_extras() {
        let message = Message::assistant("calling")
            .with_reasoning("thought")
            .with_tool_calls(vec![ToolCall::function("call_1", "lookup", r#"{"q":1}"#)])
            .with_name("tern");
        let json = serde_json::to_string(&message).unwrap();
        let back: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(back, message);
        assert!(json.contains(r#""reasoning_content":"thought""#));
        assert!(!json.contains(r#""tool_call_id""#));
        assert!(json.contains(r#""name":"tern""#));
    }

    #[test]
    fn tool_def_uses_openai_function_shape() {
        let tool = ToolDef::new(
            "lookup",
            "look things up",
            serde_json::json!({"type": "object"}),
        );
        let value = serde_json::to_value(&tool).unwrap();
        assert_eq!(value["type"], "function");
        assert_eq!(value["function"]["name"], "lookup");
        assert_eq!(value["function"]["description"], "look things up");
        assert_eq!(value["function"]["parameters"]["type"], "object");

        let back: ToolDef = serde_json::from_value(value).unwrap();
        assert_eq!(back, tool);

        // Empty/default parameters serialize as an empty object.
        let empty = ToolDef {
            name: "noop".into(),
            description: String::new(),
            parameters: Value::Null,
        };
        let value = serde_json::to_value(&empty).unwrap();
        assert_eq!(value["function"]["parameters"], serde_json::json!({}));
    }

    #[test]
    fn api_error_display_and_classification() {
        let default_err = ApiError {
            status_code: 400,
            message: "bad".into(),
            error_type: String::new(),
            retryable: false,
            provider: String::new(),
            context_too_long: false,
            retry_after: None,
        };
        assert!(
            default_err
                .to_string()
                .contains("deepseek API error 400: bad")
        );

        let typed = ApiError {
            error_type: "rate_limit".into(),
            provider: "openrouter".into(),
            status_code: 429,
            ..default_err.clone()
        };
        assert_eq!(
            typed.to_string(),
            "provider: openrouter API error 429 (rate_limit): bad"
        );
        assert!(typed.is_rate_limited());

        assert!(
            ProviderError::Api(ApiError {
                status_code: 401,
                ..default_err.clone()
            })
            .is_unauthorized()
        );
        assert!(
            ProviderError::Api(ApiError {
                status_code: 429,
                ..default_err.clone()
            })
            .is_rate_limited()
        );
        assert!(
            ProviderError::Api(ApiError {
                status_code: 400,
                context_too_long: true,
                ..default_err.clone()
            })
            .is_context_too_long()
        );
        assert_eq!(ProviderError::Api(default_err).status_code(), Some(400));
    }

    #[test]
    fn event_stream_is_a_stream() {
        use futures::StreamExt;

        let (tx, rx) = mpsc::channel(4);
        tx.try_send(StreamEvent::TextDelta("a".into())).unwrap();
        tx.try_send(StreamEvent::Done {
            finish_reason: Some("stop".into()),
        })
        .unwrap();
        drop(tx);

        let collected = futures::executor::block_on(async move {
            let mut stream = EventStream::new(rx);
            let mut events = Vec::new();
            while let Some(event) = stream.next().await {
                events.push(event);
            }
            events
        });
        assert_eq!(collected.len(), 2);
        assert!(collected[1].is_terminal());
    }
}
