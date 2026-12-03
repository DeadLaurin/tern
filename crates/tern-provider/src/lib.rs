//! `tern-provider` — model-provider abstraction for tern.
//!
//! The crate ports Go's `internal/provider` package. Its core implementation
//! targets DeepSeek's OpenAI-compatible chat completions API, but the types are
//! deliberately provider agnostic so that additional backends (or the
//! deterministic [`MockProvider`]) can be plugged in.
//!
//! # Overview
//!
//! - [`Provider`] is the minimal backend interface: [`Provider::stream`] opens
//!   an event stream, [`Provider::model_info`] reports static capabilities.
//! - [`DeepSeekClient`] implements it against any OpenAI-compatible endpoint,
//!   with retries, `Retry-After` handling and [`tokio_util::sync::CancellationToken`]
//!   cancellation.
//! - [`marshal_canonical_request`] and [`prepare_messages_for_request`] keep
//!   request prefixes cache-stable and apply DeepSeek's `reasoning_content`
//!   rules.
//! - [`fetch_models`] and [`fetch_balance`] talk to the `/models` and
//!   `/user/balance` style endpoints.
//! - [`MockProvider`] replays deterministic scripts for downstream tests.
//!
//! ```no_run
//! # async fn run() -> Result<(), tern_provider::ProviderError> {
//! use tern_provider::{ChatRequest, DeepSeekClient, Message, Provider};
//! use tokio_util::sync::CancellationToken;
//!
//! let client = DeepSeekClient::new("sk-key");
//! let mut stream = client
//!     .stream(
//!         ChatRequest::new("deepseek-flash", vec![Message::user("hello")]),
//!         CancellationToken::new(),
//!     )
//!     .await?;
//! while let Some(event) = stream.recv().await {
//!     println!("{event:?}");
//! }
//! # Ok(())
//! # }
//! ```

pub mod balance;
pub mod deepseek;
pub mod mock;
pub mod models;
pub mod serialize;
pub mod types;

mod sha256;

#[cfg(test)]
mod test_support;

pub use balance::{
    BalanceChecker, BalanceInfo, CurrencyBalance, fetch_balance, format_currency_amount,
    is_loopback_url,
};
pub use deepseek::{
    AggregatedEvents, AggregatedToolCall, DEFAULT_BASE_BACKOFF, DEFAULT_DEEPSEEK_BASE_URL,
    DEFAULT_MAX_RETRIES, DebugLogger, DeepSeekClient, MAX_RETRY_AFTER, MAX_SSE_LINE_BYTES,
    MAX_TOOL_CALL_INDEX, SseOutcome, SseParser, aggregate_events, build_http_client,
    is_context_too_long, parse_retry_after, parse_sse,
};
pub use mock::MockProvider;
pub use models::{
    ModelLister, RemoteModel, fallback_models_for_provider, fetch_models, sanitize_header_token,
};
pub use serialize::{
    marshal_canonical_request, marshal_request_for_provider, prefix_hash,
    prepare_messages_for_request, system_tools_hash,
};
pub use types::{
    ApiError, ChatRequest, ContentPart, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_OUTPUT, EventStream,
    FunctionCall, ImageUrl, Message, ModelCapabilities, Provider, ProviderError, Role, StreamEvent,
    ToolCall, ToolDef, Usage, default_model_capabilities,
};
