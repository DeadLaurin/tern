//! Agent Client Protocol (ACP) wire types.
//!
//! Ported from Go's `internal/acp/protocol.go`. ACP is JSON-RPC 2.0 carried as
//! newline-delimited JSON over stdio: an ACP host starts `tern acp`, performs an
//! [`InitializeResult`] handshake, creates or loads a session, and then drives
//! the agent with `session/prompt` requests while streaming
//! `session/update` notifications.
//!
//! Every payload type mirrors the Go struct field-for-field, including the
//! original `omitempty` behaviour, so the wire format stays byte-compatible.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tern_provider::Usage;

/// The only JSON-RPC version this crate emits.
pub const JSONRPC_VERSION: &str = "2.0";

/// The ACP protocol version advertised by `initialize`.
pub const PROTOCOL_VERSION: u32 = 1;

/// JSON-RPC parse error.
pub const CODE_PARSE_ERROR: i64 = -32700;
/// JSON-RPC invalid-request error.
pub const CODE_INVALID_REQUEST: i64 = -32600;
/// JSON-RPC method-not-found error.
pub const CODE_METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC invalid-params error.
pub const CODE_INVALID_PARAMS: i64 = -32602;
/// JSON-RPC internal error.
pub const CODE_INTERNAL_ERROR: i64 = -32603;
/// ACP request-cancelled error.
pub const CODE_REQUEST_CANCEL: i64 = -32800;

/// A JSON-RPC identifier.
///
/// Kept as an untyped [`Value`] so numeric, string and null identifiers all
/// round-trip without loss.
pub type RpcId = Value;

/// The union of an incoming JSON-RPC request, notification and response.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RpcIncoming {
    /// JSON-RPC version; tolerant on input.
    #[serde(default)]
    pub jsonrpc: String,
    /// Request identifier. Absent or `null` marks a notification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    /// Method name. Absent on responses to server-initiated requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Request or notification parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    /// Response result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Response error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcIncoming {
    /// Whether this message carries a method name (request or notification).
    pub fn is_call(&self) -> bool {
        self.method
            .as_deref()
            .is_some_and(|method| !method.trim().is_empty())
    }

    /// Whether this message is a response to a server-initiated request.
    pub fn is_response(&self) -> bool {
        !self.is_call()
    }

    /// Whether this message is a notification (a call without an identifier).
    pub fn is_notification(&self) -> bool {
        self.is_call() && matches!(self.id.as_ref(), None | Some(Value::Null))
    }

    /// Whether this message is a request (a call with an identifier).
    pub fn is_request(&self) -> bool {
        self.is_call() && !self.is_notification()
    }

    /// The method name, trimmed, when present.
    pub fn method_name(&self) -> Option<&str> {
        self.method
            .as_deref()
            .map(str::trim)
            .filter(|method| !method.is_empty())
    }
}

/// A JSON-RPC 2.0 request or notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcRequest {
    /// JSON-RPC version.
    pub jsonrpc: String,
    /// Request identifier; absent for notifications.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    /// Method name.
    pub method: String,
    /// Request parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl RpcRequest {
    /// Builds a request.
    pub fn new(id: Value, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: Some(id),
            method: method.into(),
            params: Some(params),
        }
    }
}

/// A JSON-RPC 2.0 response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcResponse {
    /// JSON-RPC version.
    pub jsonrpc: String,
    /// Identifier of the request being answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    /// Successful result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Error result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    /// Builds a successful response.
    pub fn result(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }

    /// Builds an error response.
    pub fn error(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: Some(id),
            result: None,
            error: Some(RpcError::new(code, message)),
        }
    }
}

/// A JSON-RPC 2.0 notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcNotification {
    /// JSON-RPC version.
    pub jsonrpc: String,
    /// Method name.
    pub method: String,
    /// Notification parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl RpcNotification {
    /// Builds a notification.
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            method: method.into(),
            params: Some(params),
        }
    }
}

/// A JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    /// Numeric error code.
    pub code: i64,
    /// Human-readable message.
    pub message: String,
    /// Optional structured detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    /// Builds an error without structured data.
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

// ---------------------------------------------------------------------------
// initialize
// ---------------------------------------------------------------------------

/// The `initialize` result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    /// Negotiated ACP protocol version.
    pub protocol_version: u32,
    /// Agent identity.
    pub agent_info: AgentInfo,
    /// Agent capabilities.
    pub agent_capabilities: AgentCapabilities,
}

/// The agent's name and version.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    /// Machine-readable agent name.
    pub name: String,
    /// Human-readable agent title.
    pub title: String,
    /// Agent version, when known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
}

/// What the agent can do.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    /// Whether `session/load` is supported.
    pub load_session: bool,
    /// Supported prompt content.
    pub prompt_capabilities: PromptCapabilities,
}

/// Prompt content the agent understands.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptCapabilities {
    /// Whether image blocks are accepted.
    pub image: bool,
    /// Whether embedded context blocks are accepted.
    pub embedded_context: bool,
}

// ---------------------------------------------------------------------------
// session state
// ---------------------------------------------------------------------------

/// The `session/new` parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSessionParams {
    /// Requested working directory.
    #[serde(default)]
    pub cwd: String,
    /// MCP servers requested by the host (unused by tern).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Value>,
}

/// The `session/load` parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadSessionParams {
    /// Identifier of the session to open.
    #[serde(default)]
    pub session_id: String,
    /// Optional working directory override.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cwd: String,
}

/// One selectable model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    /// Model identifier sent to the provider.
    pub model_id: String,
    /// Display name.
    pub name: String,
    /// Optional description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// The session's model selector state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsState {
    /// Currently selected model.
    pub current_model_id: String,
    /// Selectable models.
    pub available_models: Vec<ModelInfo>,
}

/// One selectable permission mode.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeInfo {
    /// Mode identifier.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Optional description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// The session's mode selector state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModesState {
    /// Currently selected mode.
    pub current_mode_id: String,
    /// Selectable modes.
    pub available_modes: Vec<ModeInfo>,
}

/// The state returned by `session/new`, `session/load`, `session/set_model`
/// and `session/set_mode`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionState {
    /// Active session identifier.
    pub session_id: String,
    /// Model selector state.
    pub models: ModelsState,
    /// Mode selector state.
    pub modes: ModesState,
}

/// The `session/set_model` parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetModelParams {
    /// Session being reconfigured.
    #[serde(default)]
    pub session_id: String,
    /// New model identifier.
    #[serde(default)]
    pub model_id: String,
    /// Host-specific configuration id, sometimes `model[effort]`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub config_id: String,
    /// Reasoning effort.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub effort: String,
    /// Alternative reasoning-effort spelling.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reasoning_effort: String,
}

/// The `session/set_mode` parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetModeParams {
    /// Session being reconfigured.
    #[serde(default)]
    pub session_id: String,
    /// New mode identifier.
    #[serde(default)]
    pub mode_id: String,
}

// ---------------------------------------------------------------------------
// session/prompt
// ---------------------------------------------------------------------------

/// The `session/prompt` parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptParams {
    /// Session that receives the prompt.
    #[serde(default)]
    pub session_id: String,
    /// Prompt content blocks.
    #[serde(default)]
    pub prompt: Vec<ContentBlock>,
}

/// One prompt content block.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentBlock {
    /// Block discriminator (`text`, `image`, `resource`).
    #[serde(rename = "type")]
    pub block_type: String,
    /// Text payload.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Base64 image payload.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data: String,
    /// Image MIME type.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mime_type: String,
    /// Resource URI.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uri: String,
    /// Embedded resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<ResourceBlock>,
}

impl ContentBlock {
    /// Builds a `text` content block.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            block_type: "text".to_string(),
            text: text.into(),
            ..Self::default()
        }
    }
}

/// An embedded resource block.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceBlock {
    /// Resource URI.
    pub uri: String,
    /// Resource text.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Resource MIME type.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mime_type: String,
}

/// The ACP usage block returned by `session/prompt`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptUsage {
    /// Prompt tokens billed for the turn.
    pub input_tokens: usize,
    /// Completion tokens billed for the turn.
    pub output_tokens: usize,
    /// Total tokens billed for the turn.
    pub total_tokens: usize,
    /// Tokens served from the provider cache.
    pub cached_read_tokens: usize,
    /// Reasoning tokens billed for the turn.
    pub thought_tokens: usize,
}

/// tern-specific accounting beyond the ACP usage block.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptMeta {
    /// Cost of this turn in USD.
    pub cost_usd: f64,
    /// Cumulative session cost in USD.
    pub total_cost_usd: f64,
    /// Current context size in tokens.
    pub context_tokens: usize,
    /// Model context window in tokens.
    pub context_window: usize,
    /// Prompt-cache hit rate.
    pub cache_hit_rate: f64,
    /// Answer generation speed.
    pub tokens_per_sec: f64,
    /// Model steps taken by the turn.
    pub steps: usize,
    /// Tool calls issued by the turn.
    pub tool_calls: usize,
    /// Provider stream duration in milliseconds.
    pub duration_ms: i64,
}

/// The `session/prompt` result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptResult {
    /// Why the turn ended (`end_turn`, `cancelled`, `max_turn_requests`, ...).
    pub stop_reason: String,
    /// ACP usage block.
    pub usage: PromptUsage,
    /// tern-specific accounting.
    #[serde(rename = "_meta")]
    pub meta: PromptMeta,
}

// ---------------------------------------------------------------------------
// session/update notifications
// ---------------------------------------------------------------------------

/// An `agent_message_chunk` or `agent_thought_chunk` update.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextChunkUpdate {
    /// Active session identifier.
    pub session_id: String,
    /// Update discriminator.
    pub session_update: String,
    /// Streamed text.
    pub content: ContentBlock,
}

/// Content attached to a tool-call update.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolCallContent {
    /// Content discriminator (always `content`).
    #[serde(rename = "type")]
    pub content_type: String,
    /// Wrapped content block.
    pub content: ContentBlock,
}

/// A `tool_call` or `tool_call_update` update.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallUpdate {
    /// Active session identifier.
    pub session_id: String,
    /// Update discriminator.
    pub session_update: String,
    /// Tool call identifier.
    pub tool_call_id: String,
    /// Human-readable title.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// Tool kind (`read`, `edit`, `execute`, ...).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    /// Call status (`pending`, `in_progress`, `completed`, `failed`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// Raw call arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<Value>,
    /// Raw call output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<Value>,
    /// Display content.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ToolCallContent>,
}

/// Turn cost attached to a usage update.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageCost {
    /// Cost amount.
    pub amount: f64,
    /// ISO-4217 currency code.
    pub currency: String,
}

/// Detailed usage accounting for a `usage_update`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageMeta {
    /// Prompt tokens.
    pub input_tokens: usize,
    /// Completion tokens.
    pub output_tokens: usize,
    /// Total tokens.
    pub total_tokens: usize,
    /// Tokens served from the provider cache.
    pub cached_read_tokens: usize,
    /// Tokens that missed the provider cache.
    pub cache_miss_tokens: usize,
    /// Reasoning tokens.
    pub reasoning_tokens: usize,
    /// Prompt-cache hit rate.
    pub cache_hit_rate: f64,
    /// Answer generation speed.
    pub tokens_per_sec: f64,
    /// Cost of the accounted request.
    pub turn_cost_usd: f64,
    /// Cumulative session cost.
    pub total_cost_usd: f64,
}

/// A `usage_update` notification.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageUpdate {
    /// Active session identifier.
    pub session_id: String,
    /// Update discriminator.
    pub session_update: String,
    /// Context tokens in use.
    pub used: usize,
    /// Model context window.
    pub size: usize,
    /// Turn cost.
    pub cost: UsageCost,
    /// Detailed accounting.
    #[serde(rename = "_meta")]
    pub meta: UsageMeta,
}

// ---------------------------------------------------------------------------
// session/request_permission
// ---------------------------------------------------------------------------

/// The tool call an approval prompt refers to.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionToolCall {
    /// Tool call identifier.
    pub tool_call_id: String,
    /// Human-readable title.
    pub title: String,
    /// Tool kind.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    /// Call status.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// Raw call arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<Value>,
}

/// One approvable option.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    /// Option identifier echoed back by the host.
    pub option_id: String,
    /// Display name.
    pub name: String,
    /// Option kind (`allow_once`, `reject_always`, ...).
    pub kind: String,
}

/// The `session/request_permission` parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRequestParams {
    /// Active session identifier.
    pub session_id: String,
    /// Tool call requiring approval.
    pub tool_call: PermissionToolCall,
    /// Selectable outcomes.
    pub options: Vec<PermissionOption>,
}

/// The host's approval outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOutcome {
    /// Outcome discriminator (`selected`, `cancelled`).
    pub outcome: String,
    /// Selected option identifier.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub option_id: String,
}

/// The `session/request_permission` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionResult {
    /// Host's outcome.
    pub outcome: PermissionOutcome,
}

// ---------------------------------------------------------------------------
// session/stats (tern extension)
// ---------------------------------------------------------------------------

/// The `session/stats` result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatsResult {
    /// Active session identifier.
    pub session_id: String,
    /// Cumulative session usage.
    pub usage: Usage,
    /// Cumulative session cost in USD.
    pub total_cost_usd: f64,
    /// Prompt-cache hit rate.
    pub cache_hit_rate: f64,
    /// Current context size in tokens.
    pub context_tokens: usize,
    /// Model context window in tokens.
    pub context_window: usize,
    /// Cross-session store rollup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<Value>,
    /// Provider powering the active session, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Model powering the active session, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Per-tool and per-sub-agent activity for the live session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_breakdown: Option<Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn constants_match_go() {
        assert_eq!(JSONRPC_VERSION, "2.0");
        assert_eq!(PROTOCOL_VERSION, 1);
        assert_eq!(CODE_PARSE_ERROR, -32700);
        assert_eq!(CODE_INVALID_REQUEST, -32600);
        assert_eq!(CODE_METHOD_NOT_FOUND, -32601);
        assert_eq!(CODE_INVALID_PARAMS, -32602);
        assert_eq!(CODE_INTERNAL_ERROR, -32603);
        assert_eq!(CODE_REQUEST_CANCEL, -32800);
    }

    #[test]
    fn incoming_classifies_requests_notifications_and_responses() {
        let request: RpcIncoming =
            serde_json::from_value(json!({"jsonrpc": "2.0", "id": 7, "method": "initialize"}))
                .unwrap();
        assert!(request.is_call());
        assert!(request.is_request());
        assert!(!request.is_notification());
        assert!(!request.is_response());

        let notification: RpcIncoming = serde_json::from_value(
            json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {}}),
        )
        .unwrap();
        assert!(notification.is_notification());
        assert!(!notification.is_request());

        let null_id: RpcIncoming = serde_json::from_value(
            json!({"jsonrpc": "2.0", "id": null, "method": "session/cancel"}),
        )
        .unwrap();
        assert!(null_id.is_notification());

        let response: RpcIncoming = serde_json::from_value(
            json!({"jsonrpc": "2.0", "id": "tern-permission-1", "result": {"outcome": {}}}),
        )
        .unwrap();
        assert!(response.is_response());
        assert!(!response.is_call());
        assert_eq!(response.id, Some(json!("tern-permission-1")));
    }

    #[test]
    fn response_and_notification_shapes() {
        let response = RpcResponse::result(json!(1), json!({"ok": true}));
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}})
        );

        let error = RpcResponse::error(json!(2), CODE_METHOD_NOT_FOUND, "unknown method \"x\"");
        let value = serde_json::to_value(&error).unwrap();
        assert_eq!(value["error"]["code"], CODE_METHOD_NOT_FOUND);
        assert_eq!(value["error"]["message"], "unknown method \"x\"");
        assert!(value.get("result").is_none());

        let notification = RpcNotification::new("session/update", json!({"sessionUpdate": "x"}));
        assert_eq!(
            serde_json::to_value(&notification).unwrap(),
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionUpdate": "x"}})
        );
    }

    #[test]
    fn initialize_result_uses_camel_case_and_omits_empty_version() {
        let result = InitializeResult {
            protocol_version: PROTOCOL_VERSION,
            agent_info: AgentInfo {
                name: "tern".into(),
                title: "tern".into(),
                version: String::new(),
            },
            agent_capabilities: AgentCapabilities {
                load_session: true,
                prompt_capabilities: PromptCapabilities {
                    image: true,
                    embedded_context: true,
                },
            },
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["protocolVersion"], 1);
        assert_eq!(value["agentInfo"]["name"], "tern");
        assert!(value["agentInfo"].get("version").is_none());
        assert_eq!(value["agentCapabilities"]["loadSession"], true);
        assert_eq!(
            value["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
            true
        );
    }

    #[test]
    fn prompt_result_round_trips_with_meta() {
        let result = PromptResult {
            stop_reason: "end_turn".into(),
            usage: PromptUsage {
                input_tokens: 250,
                output_tokens: 30,
                total_tokens: 280,
                cached_read_tokens: 140,
                thought_tokens: 5,
            },
            meta: PromptMeta {
                cost_usd: 0.01,
                total_cost_usd: 0.02,
                context_tokens: 900,
                context_window: 1_000_000,
                cache_hit_rate: 0.5,
                tokens_per_sec: 12.0,
                steps: 2,
                tool_calls: 1,
                duration_ms: 3,
            },
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["stopReason"], "end_turn");
        assert_eq!(value["usage"]["inputTokens"], 250);
        assert_eq!(value["usage"]["cachedReadTokens"], 140);
        assert_eq!(value["usage"]["thoughtTokens"], 5);
        assert_eq!(value["_meta"]["contextWindow"], 1_000_000);
        assert_eq!(value["_meta"]["toolCalls"], 1);
        assert_eq!(value["_meta"]["durationMs"], 3);
        assert_eq!(
            serde_json::from_value::<PromptResult>(value).unwrap(),
            result
        );
    }

    #[test]
    fn tool_call_update_omits_empty_fields() {
        let update = ToolCallUpdate {
            session_id: "s".into(),
            session_update: "tool_call".into(),
            tool_call_id: "c".into(),
            status: "in_progress".into(),
            raw_input: Some(json!({"path": "a.txt"})),
            ..ToolCallUpdate::default()
        };
        let value = serde_json::to_value(&update).unwrap();
        assert_eq!(value["sessionUpdate"], "tool_call");
        assert_eq!(value["toolCallId"], "c");
        assert_eq!(value["status"], "in_progress");
        assert_eq!(value["rawInput"]["path"], "a.txt");
        for absent in ["title", "kind", "rawOutput", "content"] {
            assert!(value.get(absent).is_none(), "unexpected {absent}: {value}");
        }
    }

    #[test]
    fn usage_update_always_emits_meta_and_cost() {
        let update = UsageUpdate {
            session_id: "s".into(),
            session_update: "usage_update".into(),
            used: 10,
            size: 1_000_000,
            cost: UsageCost {
                amount: 0.0,
                currency: "USD".into(),
            },
            meta: UsageMeta::default(),
        };
        let value = serde_json::to_value(&update).unwrap();
        assert_eq!(value["size"], 1_000_000);
        assert_eq!(value["cost"]["currency"], "USD");
        for key in [
            "inputTokens",
            "outputTokens",
            "totalTokens",
            "cachedReadTokens",
            "cacheMissTokens",
            "reasoningTokens",
            "cacheHitRate",
            "tokensPerSec",
            "turnCostUsd",
            "totalCostUsd",
        ] {
            assert!(value["_meta"].get(key).is_some(), "missing {key}");
        }
    }

    #[test]
    fn permission_payloads_use_camel_case() {
        let params = PermissionRequestParams {
            session_id: "s".into(),
            tool_call: PermissionToolCall {
                tool_call_id: "approval-1-2".into(),
                title: "write: a.txt".into(),
                kind: "edit".into(),
                status: "pending".into(),
                raw_input: Some(json!({"path": "a.txt"})),
            },
            options: vec![PermissionOption {
                option_id: "allow_once".into(),
                name: "Allow".into(),
                kind: "allow_once".into(),
            }],
        };
        let value = serde_json::to_value(&params).unwrap();
        assert_eq!(value["sessionId"], "s");
        assert_eq!(value["toolCall"]["toolCallId"], "approval-1-2");
        assert_eq!(value["toolCall"]["rawInput"]["path"], "a.txt");
        assert_eq!(value["options"][0]["optionId"], "allow_once");

        let result: PermissionResult = serde_json::from_value(json!({
            "outcome": {"outcome": "selected", "optionId": "allow_always"}
        }))
        .unwrap();
        assert_eq!(result.outcome.outcome, "selected");
        assert_eq!(result.outcome.option_id, "allow_always");

        let cancelled: PermissionResult =
            serde_json::from_value(json!({"outcome": {"outcome": "cancelled"}})).unwrap();
        assert!(cancelled.outcome.option_id.is_empty());
    }

    #[test]
    fn content_block_deserializes_resource_like_go() {
        let params: PromptParams = serde_json::from_value(json!({
            "sessionId": "s",
            "prompt": [
                {"type": "text", "text": "hi"},
                {"type": "image", "data": "AAAA", "mimeType": "image/png"},
                {"type": "resource", "resource": {"uri": "file:///n.md", "text": "ctx"}}
            ]
        }))
        .unwrap();
        assert_eq!(params.prompt.len(), 3);
        assert_eq!(params.prompt[0].text, "hi");
        assert_eq!(params.prompt[1].mime_type, "image/png");
        assert_eq!(
            params.prompt[2].resource.as_ref().unwrap().uri,
            "file:///n.md"
        );
    }

    #[test]
    fn set_model_and_mode_params_default_missing_fields() {
        let params: SetModelParams =
            serde_json::from_value(json!({"sessionId": "s", "modelId": "m"})).unwrap();
        assert_eq!(params.session_id, "s");
        assert_eq!(params.model_id, "m");
        assert!(params.config_id.is_empty());
        assert!(params.effort.is_empty());

        let mode: SetModeParams = serde_json::from_value(json!({"modeId": "plan"})).unwrap();
        assert_eq!(mode.mode_id, "plan");
        assert!(mode.session_id.is_empty());
    }
}
