//! Observable agent events.
//!
//! Ported from Go's `internal/agent/events.go`. A single [`Event`] envelope
//! with a `type` discriminator keeps the wire format stable for CLI `--json`
//! mode and for RPC integrations. Fields that do not apply to an event are
//! omitted from the JSON representation, mirroring Go's `omitempty` tags.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tern_provider::Usage;

/// Discriminator for every event emitted by the agent loop.
///
/// The canonical events match Go's wire names exactly. The remaining variants
/// cover the richer streaming protocol used by newer consumers; they are never
/// emitted by [`crate::Agent`] unless explicitly requested.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    /// A turn started.
    #[default]
    TurnStart,
    /// A turn finished (successfully or not).
    TurnEnd,
    /// A fragment of the model's visible answer text.
    TextDelta,
    /// A fragment of the model's reasoning/thinking text.
    ReasoningDelta,
    /// A queued steering message was injected into the transcript.
    Steer,
    /// Alias emitted by consumers that distinguish steer injection explicitly.
    SteerInjected,
    /// A tool call is about to run.
    ToolStart,
    /// A tool call finished.
    ToolEnd,
    /// A tool call started streaming (fine-grained alias of [`EventType::ToolStart`]).
    ToolCallStart,
    /// Incremental tool-call output (fine-grained alias of [`EventType::ToolEnd`]).
    ToolCallOutput,
    /// A tool call completed (fine-grained alias of [`EventType::ToolEnd`]).
    ToolCallEnd,
    /// A tool call needs explicit user approval.
    ApprovalRequest,
    /// Context compaction started.
    CompactStart,
    /// Context compaction finished.
    Compact,
    /// Context compaction finished (fine-grained alias of [`EventType::Compact`]).
    CompactEnd,
    /// Token and cost accounting for one request.
    Usage,
    /// A non-fatal warning.
    Warning,
    /// An error event. The turn still ends with a [`TurnEnd`](EventType::TurnEnd).
    Error,
    /// Cache prefix diagnostics (`config.debug_cache`).
    CacheDebug,
}

impl EventType {
    /// The wire representation of the event type.
    pub fn as_str(self) -> &'static str {
        match self {
            EventType::TurnStart => "turn_start",
            EventType::TurnEnd => "turn_end",
            EventType::TextDelta => "text_delta",
            EventType::ReasoningDelta => "reasoning_delta",
            EventType::Steer => "steer",
            EventType::SteerInjected => "steer_injected",
            EventType::ToolStart => "tool_start",
            EventType::ToolEnd => "tool_end",
            EventType::ToolCallStart => "tool_call_start",
            EventType::ToolCallOutput => "tool_call_output",
            EventType::ToolCallEnd => "tool_call_end",
            EventType::ApprovalRequest => "approval_request",
            EventType::CompactStart => "compact_start",
            EventType::Compact => "compact",
            EventType::CompactEnd => "compact_end",
            EventType::Usage => "usage",
            EventType::Warning => "warning",
            EventType::Error => "error",
            EventType::CacheDebug => "cache_debug",
        }
    }
}

impl std::fmt::Display for EventType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Details of a context compaction, carried by compact events.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactInfo {
    /// Why compaction ran.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// Number of characters in the generated summary.
    #[serde(default)]
    pub summary_chars: usize,
    /// Active history length before compaction.
    #[serde(default)]
    pub messages_before: usize,
    /// Active history length after compaction.
    #[serde(default)]
    pub messages_after: usize,
    /// Number of messages folded into the summary.
    #[serde(default)]
    pub messages_summarized: usize,
    /// Number of recent messages kept verbatim.
    #[serde(default)]
    pub kept_tail: usize,
    /// Whether the provider prefix cache was reset.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cache_prefix_reset: bool,
}

/// A single observable agent event.
///
/// One struct carries every event kind so JSON consumers get a stable envelope
/// with a `type` discriminator. Construct one with [`Event::new`] and set only
/// the fields that apply.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Event discriminator.
    #[serde(rename = "type")]
    pub event_type: EventType,

    /// Turn number (1-based) the event belongs to.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub turn: usize,
    /// Step number (1-based) inside the turn.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub step: usize,

    /// Streamed reasoning or assistant text.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,

    /// Tool call identifier.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool_call_id: String,
    /// Tool name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool_name: String,
    /// Decoded tool arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
    /// Tool output (already truncated and external-wrapped for display).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output: String,
    /// Whether the tool reported a failure.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_error: bool,
    /// Whether the output is untrusted external content.
    #[serde(default, skip_serializing_if = "is_false")]
    pub external: bool,
    /// Tool or request duration in milliseconds.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub duration_ms: i64,

    /// Token accounting for one request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Cost of the accounted request in USD.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub cost_usd: f64,
    /// Cumulative session cost in USD.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub total_cost_usd: f64,
    /// Fraction of the configured cost budget already spent (`0.0..`), set on
    /// `usage` events when a positive budget is configured.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub budget_ratio: f64,
    /// Configured session cost budget in USD, set on `usage` events when a
    /// positive budget is configured.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub budget_limit_usd: f64,
    /// Prompt-cache hit rate (`0.0..=1.0`).
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub cache_hit_rate: f64,
    /// Current single-request context size in tokens.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub context_tokens: usize,
    /// Answer-text generation speed in tokens per second.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub tokens_per_sec: f64,

    /// Prefix hash of the canonical request (`cache_debug`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prefix_hash: String,
    /// Hash of the system prompt and tool definitions (`cache_debug`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system_tools_hash: String,

    /// Compaction details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact: Option<CompactInfo>,

    /// Short machine-readable explanation (stop reason, denial, ...).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// Human-readable detail, also used for error events.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// Optional unified diff preview attached to approvals.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub diff: String,
}

impl Event {
    /// Builds an event of `event_type` with every optional field empty.
    pub fn new(event_type: EventType) -> Self {
        Self {
            event_type,
            ..Self::default()
        }
    }

    /// The event's discriminator.
    pub fn event_type(&self) -> EventType {
        self.event_type
    }

    /// Sets the turn and step locators.
    pub fn at(mut self, turn: usize, step: usize) -> Self {
        self.turn = turn;
        self.step = step;
        self
    }

    /// Sets the human-readable message.
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }

    /// Sets the machine-readable reason.
    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = reason.into();
        self
    }

    /// Sets the streamed text.
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = text.into();
        self
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn discriminator_matches_go_wire_names() {
        let cases = [
            (EventType::TurnStart, "turn_start"),
            (EventType::ReasoningDelta, "reasoning_delta"),
            (EventType::TextDelta, "text_delta"),
            (EventType::Steer, "steer"),
            (EventType::ToolStart, "tool_start"),
            (EventType::ToolEnd, "tool_end"),
            (EventType::Usage, "usage"),
            (EventType::Compact, "compact"),
            (EventType::TurnEnd, "turn_end"),
            (EventType::Error, "error"),
            (EventType::CacheDebug, "cache_debug"),
        ];
        for (kind, wire) in cases {
            assert_eq!(kind.as_str(), wire);
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(wire));
            let back: EventType = serde_json::from_value(json!(wire)).unwrap();
            assert_eq!(back, kind);
        }

        // Extended variants.
        assert_eq!(EventType::ToolCallStart.as_str(), "tool_call_start");
        assert_eq!(EventType::CompactStart.as_str(), "compact_start");
        assert_eq!(EventType::CompactEnd.as_str(), "compact_end");
        assert_eq!(EventType::SteerInjected.as_str(), "steer_injected");
        assert_eq!(EventType::ApprovalRequest.as_str(), "approval_request");
        assert_eq!(EventType::Warning.as_str(), "warning");
    }

    #[test]
    fn text_delta_omits_empty_fields() {
        let event = Event::new(EventType::TextDelta).at(2, 3).with_text("hello");
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "text_delta");
        assert_eq!(value["turn"], 2);
        assert_eq!(value["step"], 3);
        assert_eq!(value["text"], "hello");
        for absent in [
            "usage",
            "compact",
            "tool_name",
            "tool_call_id",
            "output",
            "args",
            "duration_ms",
            "cost_usd",
            "budget_ratio",
            "budget_limit_usd",
            "reason",
            "message",
            "diff",
            "is_error",
            "external",
        ] {
            assert!(value.get(absent).is_none(), "unexpected {absent}: {value}");
        }
    }

    #[test]
    fn tool_end_serializes_output_and_duration() {
        let event = Event {
            event_type: EventType::ToolEnd,
            turn: 1,
            step: 2,
            tool_call_id: "call_1".into(),
            tool_name: "read".into(),
            output: "contents".into(),
            is_error: true,
            external: true,
            duration_ms: 7,
            ..Event::default()
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "tool_end");
        assert_eq!(value["tool_call_id"], "call_1");
        assert_eq!(value["tool_name"], "read");
        assert_eq!(value["output"], "contents");
        assert_eq!(value["is_error"], true);
        assert_eq!(value["external"], true);
        assert_eq!(value["duration_ms"], 7);

        let back: Event = serde_json::from_value(value).unwrap();
        assert_eq!(back, event);
    }

    #[test]
    fn usage_events_carry_budget_metadata() {
        let event = Event {
            event_type: EventType::Usage,
            total_cost_usd: 1.5,
            budget_ratio: 0.3,
            budget_limit_usd: 5.0,
            ..Event::default()
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["budget_ratio"], 0.3);
        assert_eq!(value["budget_limit_usd"], 5.0);
        assert_eq!(serde_json::from_value::<Event>(value).unwrap(), event);

        let unbudgeted = Event {
            event_type: EventType::Usage,
            total_cost_usd: 1.5,
            ..Event::default()
        };
        let value = serde_json::to_value(&unbudgeted).unwrap();
        assert!(value.get("budget_ratio").is_none(), "{value}");
        assert!(value.get("budget_limit_usd").is_none(), "{value}");
        assert_eq!(serde_json::from_value::<Event>(value).unwrap(), unbudgeted);
    }

    #[test]
    fn usage_and_compact_events_round_trip() {
        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            prompt_cache_hit_tokens: 80,
            prompt_cache_miss_tokens: 20,
            reasoning_tokens: 5,
        };
        let event = Event {
            event_type: EventType::TurnEnd,
            turn: 3,
            reason: "complete".into(),
            usage: Some(usage.clone()),
            cost_usd: 0.25,
            total_cost_usd: 1.5,
            cache_hit_rate: 0.8,
            context_tokens: 1100,
            duration_ms: 42,
            tokens_per_sec: 12.5,
            message: "answer".into(),
            ..Event::default()
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["usage"]["prompt_tokens"], 100);
        assert_eq!(value["usage"]["prompt_cache_hit_tokens"], 80);
        assert_eq!(value["cache_hit_rate"], 0.8);
        assert_eq!(value["tokens_per_sec"], 12.5);
        assert_eq!(serde_json::from_value::<Event>(value).unwrap(), event);

        let compact = Event {
            event_type: EventType::Compact,
            turn: 1,
            reason: "manual".into(),
            context_tokens: 500,
            compact: Some(CompactInfo {
                reason: "manual".into(),
                summary_chars: 120,
                messages_before: 8,
                messages_after: 3,
                messages_summarized: 6,
                kept_tail: 2,
                cache_prefix_reset: true,
            }),
            message: "context compacted; model cache prefix was reset".into(),
            ..Event::default()
        };
        let value = serde_json::to_value(&compact).unwrap();
        assert_eq!(value["compact"]["messages_before"], 8);
        assert_eq!(value["compact"]["cache_prefix_reset"], true);
        assert_eq!(serde_json::from_value::<Event>(value).unwrap(), compact);

        // CompactInfo omits an empty reason and a false reset flag.
        let info = CompactInfo {
            messages_before: 1,
            ..CompactInfo::default()
        };
        let value = serde_json::to_value(&info).unwrap();
        assert!(value.get("reason").is_none());
        assert!(value.get("cache_prefix_reset").is_none());
    }
}
