//! DeepSeek / OpenAI-compatible chat completions client.
//!
//! The client streams SSE responses, retries transient failures with bounded
//! exponential backoff, honors `Retry-After`, and can be cancelled at any
//! point through a [`CancellationToken`]. SSE parsing is hardened against
//! unbounded lines and impossible tool-call indices.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName, RETRY_AFTER};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::models::sanitize_header_token;
use crate::serialize::{
    ANTHROPIC_PROMPT_CACHE_BETA, apply_anthropic_prompt_cache, is_anthropic_endpoint,
    is_anthropic_provider, marshal_request_for_provider, prefix_hash, prepare_messages_for_request,
};
use crate::types::{
    ApiError, ChatRequest, EventStream, ModelCapabilities, Provider, ProviderError, StreamEvent,
    Usage, default_model_capabilities, status_reason,
};

/// Default DeepSeek API base URL.
pub const DEFAULT_DEEPSEEK_BASE_URL: &str = "https://api.deepseek.com";

/// Maximum bytes in a single SSE line.
pub const MAX_SSE_LINE_BYTES: usize = 16 << 20;
/// Exclusive upper bound for tool-call indices.
pub const MAX_TOOL_CALL_INDEX: usize = 1024;
/// Maximum number of transient retries after the initial attempt.
pub const MAX_TRANSIENT_RETRIES: usize = 3;
/// Default number of retries after the initial attempt.
pub const DEFAULT_MAX_RETRIES: usize = MAX_TRANSIENT_RETRIES;
/// Default first retry delay.
pub const DEFAULT_BASE_BACKOFF: Duration = Duration::from_millis(500);
/// Cap for locally computed exponential backoff.
pub const MAX_BACKOFF: Duration = Duration::from_secs(8);
/// Cap for server-requested retry waits (`Retry-After`).
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Returns `true` for HTTP statuses that may succeed on a retry.
///
/// Client errors (400/401/403/404/422, context-too-long) are deliberately
/// excluded: retrying them only wastes time and hides the real failure.
pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 529)
}
/// Bound for establishing a connection / receiving response headers.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(90);
/// Bound for a single read while consuming a response body.
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(90);

/// Optional diagnostic logger for prefix hashes and prompt-cache usage.
pub type DebugLogger = Arc<dyn Fn(&str) + Send + Sync>;

/// Builds the HTTP client used for provider requests.
pub fn build_http_client(timeout: Option<Duration>) -> Result<reqwest::Client, ProviderError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
        .read_timeout(DEFAULT_READ_TIMEOUT);
    if let Some(timeout) = timeout {
        builder = builder.timeout(timeout);
    }
    builder
        .build()
        .map_err(|err| ProviderError::Request(format!("build http client: {err}")))
}

/// A client for DeepSeek's OpenAI-compatible chat completions API.
///
/// The same client serves any OpenAI-compatible endpoint; [`provider_name`]
/// selects the request serialization flavor.
///
/// [`provider_name`]: DeepSeekClient::provider_name
#[derive(Clone, Default)]
pub struct DeepSeekClient {
    pub api_key: String,
    pub base_url: String,
    pub http_client: Option<reqwest::Client>,

    /// Selects the request serialization flavor. Empty means DeepSeek. Other
    /// values (openrouter, openai, groq, xai, mistral, together, ollama,
    /// lmstudio, custom, ...) are treated as generic OpenAI-compatible
    /// endpoints.
    pub provider_name: String,
    /// Extra headers added to every request (for example OpenRouter's
    /// HTTP-Referer and X-Title).
    pub extra_headers: BTreeMap<String, String>,

    /// Number of retries after the initial attempt. Zero means the default (4).
    pub max_retries: usize,
    /// First retry delay. Zero means the default (500ms).
    pub base_backoff: Duration,
    /// Receives diagnostics about prefix hashes and prompt-cache usage.
    pub debug_cache_logger: Option<DebugLogger>,
}

impl std::fmt::Debug for DeepSeekClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeepSeekClient")
            .field("has_api_key", &!self.api_key.is_empty())
            .field("base_url", &self.base_url)
            .field("provider_name", &self.provider_name)
            .field(
                "extra_headers",
                &self.extra_headers.keys().collect::<Vec<_>>(),
            )
            .field("max_retries", &self.max_retries)
            .field("base_backoff", &self.base_backoff)
            .finish_non_exhaustive()
    }
}

impl DeepSeekClient {
    /// Returns a client with tern's default settings.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: DEFAULT_DEEPSEEK_BASE_URL.to_string(),
            max_retries: DEFAULT_MAX_RETRIES,
            base_backoff: DEFAULT_BASE_BACKOFF,
            ..Self::default()
        }
    }

    /// Returns a client for any OpenAI-compatible chat completions endpoint
    /// (OpenRouter, OpenAI, Groq, xAI, Mistral, Together, Ollama, LM Studio,
    /// or a custom gateway).
    pub fn new_openai_compat(
        provider_name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        extra_headers: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: base_url.into(),
            provider_name: provider_name.into(),
            extra_headers: extra_headers.into_iter().collect(),
            max_retries: DEFAULT_MAX_RETRIES,
            base_backoff: DEFAULT_BASE_BACKOFF,
            ..Self::default()
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_provider_name(mut self, provider_name: impl Into<String>) -> Self {
        self.provider_name = provider_name.into();
        self
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = api_key.into();
        self
    }

    pub fn with_max_retries(mut self, max_retries: usize) -> Self {
        self.max_retries = max_retries;
        self
    }

    pub fn with_base_backoff(mut self, base_backoff: Duration) -> Self {
        self.base_backoff = base_backoff;
        self
    }

    pub fn with_http_client(mut self, http_client: reqwest::Client) -> Self {
        self.http_client = Some(http_client);
        self
    }

    pub fn with_extra_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.insert(name.into(), value.into());
        self
    }

    pub fn with_debug_cache_logger(mut self, logger: DebugLogger) -> Self {
        self.debug_cache_logger = Some(logger);
        self
    }

    /// The sanitized API token, or `None` when the key is empty.
    pub(crate) fn auth_token(&self) -> Option<String> {
        let token = sanitize_header_token(&self.api_key);
        if token.is_empty() { None } else { Some(token) }
    }

    pub(crate) fn http_client_for(
        &self,
        timeout: Option<Duration>,
    ) -> Result<reqwest::Client, ProviderError> {
        match &self.http_client {
            Some(client) => Ok(client.clone()),
            None => build_http_client(timeout),
        }
    }

    /// Returns `true` when this client talks to Anthropic (by provider name or
    /// by host), in which case prompt-cache headers and breakpoints apply.
    pub fn uses_anthropic_prompt_cache(&self) -> bool {
        is_anthropic_provider(&self.provider_name) || is_anthropic_endpoint(&self.base_url)
    }

    pub(crate) fn endpoint(&self) -> String {
        let base = if self.base_url.is_empty() {
            DEFAULT_DEEPSEEK_BASE_URL
        } else {
            &self.base_url
        };
        format!("{}/chat/completions", base.trim_end_matches('/'))
    }

    pub(crate) fn max_retries(&self) -> usize {
        if self.max_retries == 0 {
            DEFAULT_MAX_RETRIES
        } else {
            self.max_retries
        }
    }

    pub(crate) fn base_backoff(&self) -> Duration {
        if self.base_backoff.is_zero() {
            DEFAULT_BASE_BACKOFF
        } else {
            self.base_backoff
        }
    }

    /// Adds authorization and configured extra headers to a request builder.
    pub(crate) fn apply_headers(
        &self,
        mut builder: reqwest::RequestBuilder,
        skip_blank_extra: bool,
    ) -> reqwest::RequestBuilder {
        if let Some(token) = self.auth_token() {
            builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        for (name, value) in &self.extra_headers {
            if skip_blank_extra && (name.trim().is_empty() || value.trim().is_empty()) {
                continue;
            }
            if let Ok(header) = HeaderName::from_bytes(name.as_bytes()) {
                builder = builder.header(header, value);
            }
        }
        if self.uses_anthropic_prompt_cache()
            && !self
                .extra_headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("anthropic-beta"))
        {
            builder = builder.header("anthropic-beta", ANTHROPIC_PROMPT_CACHE_BETA);
        }
        builder
    }

    fn backoff(&self, attempt: usize, retry_after: Option<Duration>) -> Duration {
        if let Some(delay) = retry_after
            && !delay.is_zero()
        {
            return delay;
        }
        let mut exp = self.base_backoff();
        for _ in 0..attempt {
            if exp >= MAX_BACKOFF {
                break;
            }
            exp = exp.saturating_mul(2);
        }
        let exp = exp.min(MAX_BACKOFF);
        let half = exp / 2;
        if half.is_zero() {
            return exp;
        }
        let max_nanos = u64::try_from(half.as_nanos()).unwrap_or(u64::MAX).max(1);
        half + Duration::from_nanos(pseudo_random() % max_nanos)
    }

    async fn do_with_retry(
        &self,
        body: &[u8],
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response, ProviderError> {
        let http = self.http_client_for(None)?;
        let endpoint = self.endpoint();
        let attempts = self.max_retries() + 1;
        let mut last_error: Option<ProviderError> = None;

        for attempt in 0..attempts {
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }

            let mut builder = http
                .post(&endpoint)
                .header(CONTENT_TYPE, "application/json")
                .header(ACCEPT, "text/event-stream")
                .body(body.to_vec());
            builder = self.apply_headers(builder, false);

            let response = match tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                response = builder.send() => response,
            } {
                Ok(response) => response,
                Err(err) => {
                    if cancel.is_cancelled() {
                        return Err(ProviderError::Cancelled);
                    }
                    let error = ProviderError::Request(format!("send chat request: {err}"));
                    if !is_retryable_transport_error(&err) || attempt == attempts - 1 {
                        return Err(error);
                    }
                    last_error = Some(error);
                    if !sleep_or_cancel(cancel, self.backoff(attempt, None)).await {
                        return Err(ProviderError::Cancelled);
                    }
                    continue;
                }
            };

            let status = response.status().as_u16();
            if (200..300).contains(&status) {
                return Ok(response);
            }

            let retry_after = parse_retry_after(
                response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or(""),
                SystemTime::now(),
            );
            let api_error = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                api_error = self.read_api_error(response) => api_error,
            };
            let retryable = api_error.retryable;
            let error = ProviderError::Api(api_error);
            if !retryable || attempt == attempts - 1 {
                return Err(error);
            }
            last_error = Some(error);
            if !sleep_or_cancel(cancel, self.backoff(attempt, Some(retry_after))).await {
                return Err(ProviderError::Cancelled);
            }
        }

        Err(ProviderError::RetriesExhausted {
            attempts,
            last: Box::new(
                last_error.unwrap_or_else(|| ProviderError::Request("request failed".into())),
            ),
        })
    }

    /// Drains and closes an error response, returning a typed API error.
    pub(crate) async fn read_api_error(&self, mut response: reqwest::Response) -> ApiError {
        let status = response.status().as_u16();
        let retry_after = parse_retry_after(
            response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .unwrap_or(""),
            SystemTime::now(),
        );
        let retry_after = (status == 429 || status == 529)
            .then_some(retry_after)
            .filter(|delay| !delay.is_zero());
        let status_text = format!("{status} {}", status_reason(status))
            .trim()
            .to_string();
        let body = read_limited(&mut response, 64 << 10)
            .await
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&body).trim().to_string();

        #[derive(Deserialize)]
        struct Envelope {
            #[serde(default)]
            error: Option<Body>,
        }
        #[derive(Deserialize)]
        struct Body {
            #[serde(default)]
            message: String,
            #[serde(rename = "type", default)]
            error_type: String,
        }

        let (mut message, mut error_type) = (String::new(), String::new());
        if let Ok(envelope) = serde_json::from_slice::<Envelope>(&body)
            && let Some(body) = envelope.error
            && !body.message.is_empty()
        {
            message = body.message;
            error_type = body.error_type;
        }
        if message.is_empty() {
            message = if text.is_empty() { status_text } else { text };
        }
        if error_type.is_empty() {
            error_type = match status {
                401 | 403 => "unauthorized".to_string(),
                429 => "rate_limit".to_string(),
                _ => String::new(),
            };
        }

        let context_too_long = is_context_too_long(status, &message, &error_type);
        ApiError {
            status_code: status,
            message,
            error_type,
            retryable: is_retryable_status(status) && !context_too_long,
            provider: self.provider_name.clone(),
            context_too_long,
            retry_after,
        }
    }
}

#[async_trait]
impl Provider for DeepSeekClient {
    async fn stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, ProviderError> {
        let mut prepared = req;
        prepared.messages = prepare_messages_for_request(&prepared.messages);
        prepared.stream = true;

        let mut body = marshal_request_for_provider(&prepared, &self.provider_name)?;
        if self.uses_anthropic_prompt_cache() {
            body = apply_anthropic_prompt_cache(&body)?;
        }
        if let Some(logger) = &self.debug_cache_logger
            && let Ok(hash) = prefix_hash(&prepared)
        {
            logger(&format!(
                "request model={} prefix_hash={}",
                prepared.model, hash
            ));
        }

        let response = self.do_with_retry(&body, &cancel).await?;
        let (tx, rx) = mpsc::channel(64);
        let logger = self.debug_cache_logger.clone();
        tokio::spawn(run_sse_stream(response, tx, cancel, logger));
        Ok(EventStream::new(rx))
    }

    fn model_info(&self, model: &str) -> ModelCapabilities {
        default_model_capabilities(model)
    }
}

async fn run_sse_stream(
    response: reqwest::Response,
    tx: mpsc::Sender<StreamEvent>,
    cancel: CancellationToken,
    logger: Option<DebugLogger>,
) {
    let mut parser = SseParser::with_logger_opt(logger);
    let mut chunks = response.bytes_stream();

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = tx.send(StreamEvent::Error(ProviderError::Cancelled)).await;
                return;
            }
            item = chunks.next() => {
                match item {
                    Some(Ok(chunk)) => {
                        let events = parser.feed(&chunk);
                        if !send_events(&tx, events, &cancel).await {
                            return;
                        }
                        if parser.is_failed() || parser.is_finished() {
                            return;
                        }
                    }
                    Some(Err(err)) => {
                        let error = ProviderError::Request(format!("read SSE stream: {err}"));
                        let _ = tx.send(StreamEvent::Error(error)).await;
                        return;
                    }
                    None => {
                        let events = parser.finish();
                        let _ = send_events(&tx, events, &cancel).await;
                        return;
                    }
                }
            }
        }
    }
}

async fn send_events(
    tx: &mpsc::Sender<StreamEvent>,
    events: Vec<StreamEvent>,
    cancel: &CancellationToken,
) -> bool {
    for event in events {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = tx.try_send(StreamEvent::Error(ProviderError::Cancelled));
                return false;
            }
            result = tx.send(event) => {
                if result.is_err() {
                    return false;
                }
            }
        }
    }
    true
}

fn pseudo_random() -> u64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut value = STATE.load(Ordering::Relaxed);
    if value == 0 {
        value = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15)
            | 1;
    }
    value ^= value << 13;
    value ^= value >> 7;
    value ^= value << 17;
    STATE.store(value, Ordering::Relaxed);
    value
}

/// Returns `true` for transport failures worth retrying: timeouts, connection
/// resets/aborts, and other transient socket errors. Errors produced by a
/// cancelled request are filtered out by the caller before this check.
pub(crate) fn is_retryable_transport_error(err: &reqwest::Error) -> bool {
    if err.is_timeout() || err.is_connect() || err.is_request() {
        return true;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(inner) = source {
        if let Some(io) = inner.downcast_ref::<std::io::Error>() {
            return matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::WouldBlock
            );
        }
        source = inner.source();
    }
    false
}

async fn sleep_or_cancel(cancel: &CancellationToken, delay: Duration) -> bool {
    if delay.is_zero() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(delay) => true,
        _ = cancel.cancelled() => false,
    }
}

/// Parses a `Retry-After` value (delay-seconds or an HTTP date). The returned
/// delay is non-negative and capped at [`MAX_RETRY_AFTER`].
pub fn parse_retry_after(value: &str, now: SystemTime) -> Duration {
    let value = value.trim();
    if value.is_empty() {
        return Duration::ZERO;
    }
    if let Ok(seconds) = value.parse::<i64>() {
        if seconds <= 0 {
            return Duration::ZERO;
        }
        let max_seconds = MAX_RETRY_AFTER.as_secs() as i64;
        if seconds >= max_seconds {
            return MAX_RETRY_AFTER;
        }
        return Duration::from_secs(seconds as u64);
    }
    // Fractional delta-seconds (for example `0.5`) are legal in practice even
    // though RFC 9110 specifies an integer. Overflowing values cap instead of
    // wrapping.
    if let Ok(seconds) = value.parse::<f64>() {
        if !seconds.is_finite() {
            return MAX_RETRY_AFTER;
        }
        if seconds <= 0.0 {
            return Duration::ZERO;
        }
        return Duration::from_secs_f64(seconds.min(MAX_RETRY_AFTER.as_secs_f64()))
            .min(MAX_RETRY_AFTER);
    }
    if let Some(when) = parse_http_date(value) {
        let now = chrono::DateTime::<chrono::Utc>::from(now);
        let delay = when.signed_duration_since(now);
        if delay <= chrono::Duration::zero() {
            return Duration::ZERO;
        }
        let delay = delay.to_std().unwrap_or(MAX_RETRY_AFTER);
        return delay.min(MAX_RETRY_AFTER);
    }
    Duration::ZERO
}

fn parse_http_date(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc2822(value) {
        return Some(parsed.with_timezone(&chrono::Utc));
    }
    for format in [
        "%a, %d %b %Y %H:%M:%S GMT",
        "%A, %d-%b-%y %H:%M:%S GMT",
        "%a %b %e %H:%M:%S %Y",
    ] {
        if let Ok(parsed) = chrono::DateTime::parse_from_str(value, format) {
            return Some(parsed.with_timezone(&chrono::Utc));
        }
    }
    None
}

/// Whether a `400`/`413`/`422` rejection is caused by an over-long prompt.
pub fn is_context_too_long(status: u16, message: &str, error_type: &str) -> bool {
    if status != 400 && status != 413 && status != 422 {
        return false;
    }
    let haystack = format!("{message} {error_type}").to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "context length",
        "context_length",
        "context window",
        "context limit",
        "context too long",
        "maximum context",
        "max context",
        "input is too long",
        "prompt is too long",
        "too many tokens",
        "token limit",
        "exceeds the maximum",
    ];
    MARKERS.iter().any(|marker| haystack.contains(marker))
}

/// Reads at most `limit` bytes from a response body.
pub(crate) async fn read_limited(
    response: &mut reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, ProviderError> {
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| ProviderError::Request(format!("read response body: {err}")))?
    {
        let remaining = limit.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

/// Result of parsing a complete SSE byte buffer.
#[derive(Debug)]
pub struct SseOutcome {
    pub events: Vec<StreamEvent>,
    pub error: Option<ProviderError>,
}

/// Parses a complete SSE buffer, including a trailing line without a newline.
///
/// Parse failures are emitted as [`StreamEvent::Error`] and also returned in
/// [`SseOutcome::error`].
pub fn parse_sse(data: &[u8]) -> SseOutcome {
    let mut parser = SseParser::new();
    let mut events = parser.feed(data);
    if parser.error().is_none() {
        events.extend(parser.finish());
    }
    SseOutcome {
        events,
        error: parser.error(),
    }
}

#[derive(Debug, Clone, Default)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// Incremental OpenAI/DeepSeek SSE parser.
///
/// Emits [`StreamEvent::ReasoningDelta`], [`StreamEvent::TextDelta`], tool-call
/// start/delta events as fragments arrive, assembled
/// [`StreamEvent::ToolCallDone`] events when a finish reason is seen (or at end
/// of stream), a [`StreamEvent::Usage`] event for the final accounting chunk,
/// and exactly one [`StreamEvent::Done`] event unless the stream fails.
pub struct SseParser {
    buffer: Vec<u8>,
    finish_reason: Option<String>,
    tool_calls: BTreeMap<usize, PendingToolCall>,
    finished: bool,
    fatal: Option<ProviderError>,
    logger: Option<DebugLogger>,
}

impl std::fmt::Debug for SseParser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SseParser")
            .field("buffered_bytes", &self.buffer.len())
            .field("finish_reason", &self.finish_reason)
            .field("pending_tool_calls", &self.tool_calls.len())
            .field("finished", &self.finished)
            .field("fatal", &self.fatal)
            .finish_non_exhaustive()
    }
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    pub fn new() -> Self {
        Self {
            buffer: Vec::new(),
            finish_reason: None,
            tool_calls: BTreeMap::new(),
            finished: false,
            fatal: None,
            logger: None,
        }
    }

    pub fn with_logger(logger: DebugLogger) -> Self {
        Self {
            logger: Some(logger),
            ..Self::new()
        }
    }

    fn with_logger_opt(logger: Option<DebugLogger>) -> Self {
        Self {
            logger,
            ..Self::new()
        }
    }

    /// Installs a diagnostic logger (usage accounting and cache hints).
    pub fn set_logger(&mut self, logger: DebugLogger) {
        self.logger = Some(logger);
    }

    /// The terminal parse error, if any.
    pub fn error(&self) -> Option<ProviderError> {
        self.fatal.clone()
    }

    /// Whether the stream reached `[DONE]` or end of input.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Whether the stream failed terminally.
    pub fn is_failed(&self) -> bool {
        self.fatal.is_some()
    }

    /// The last observed finish reason.
    pub fn finish_reason(&self) -> Option<&str> {
        self.finish_reason.as_deref()
    }

    /// Feeds a chunk of bytes and returns every event completed by it.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        if self.fatal.is_some() || self.finished {
            return events;
        }
        self.buffer.extend_from_slice(chunk);

        let mut consumed = 0;
        let mut stop = false;
        while let Some(offset) = self.buffer[consumed..]
            .iter()
            .position(|&byte| byte == b'\n')
        {
            let newline = consumed + offset;
            if newline - consumed + 1 > MAX_SSE_LINE_BYTES {
                self.fail(
                    ProviderError::SseLineTooLong(MAX_SSE_LINE_BYTES),
                    &mut events,
                );
                stop = true;
                break;
            }
            let line = self.buffer[consumed..=newline].to_vec();
            consumed = newline + 1;
            if self.process_line(&line, &mut events) {
                stop = true;
                break;
            }
        }
        if consumed > 0 {
            let end = consumed.min(self.buffer.len());
            self.buffer.drain(..end);
        }
        if !stop && self.buffer.len() > MAX_SSE_LINE_BYTES {
            self.fail(
                ProviderError::SseLineTooLong(MAX_SSE_LINE_BYTES),
                &mut events,
            );
        }
        events
    }

    /// Signals end of input, flushing pending tool calls and the done event.
    pub fn finish(&mut self) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        if self.fatal.is_some() || self.finished {
            self.buffer.clear();
            return events;
        }
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            if line.len() > MAX_SSE_LINE_BYTES {
                self.fail(
                    ProviderError::SseLineTooLong(MAX_SSE_LINE_BYTES),
                    &mut events,
                );
                return events;
            }
            self.process_line(&line, &mut events);
        }
        if self.fatal.is_some() || self.finished {
            return events;
        }
        self.flush_tool_calls(&mut events);
        events.push(StreamEvent::Done {
            finish_reason: self.finish_reason.clone(),
        });
        self.finished = true;
        events
    }

    /// Processes one line (which may retain a trailing newline). Returns
    /// `true` when parsing must stop.
    fn process_line(&mut self, line: &[u8], events: &mut Vec<StreamEvent>) -> bool {
        let mut line = line;
        if line.last() == Some(&b'\n') {
            line = &line[..line.len() - 1];
        }
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() {
            return false;
        }
        if line[0] == b':' {
            // Comment / keep-alive.
            return false;
        }
        let Some(rest) = line.strip_prefix(b"data:") else {
            return false;
        };
        let data = String::from_utf8_lossy(rest).trim().to_string();
        if data == "[DONE]" {
            self.flush_tool_calls(events);
            events.push(StreamEvent::Done {
                finish_reason: self.finish_reason.clone(),
            });
            self.finished = true;
            return true;
        }
        if data.is_empty() {
            return false;
        }

        let chunk: SseChunk = match serde_json::from_str(&data) {
            Ok(chunk) => chunk,
            Err(err) => {
                self.fail(
                    ProviderError::Decode(format!("decode SSE chunk: {err}")),
                    events,
                );
                return true;
            }
        };
        self.handle_chunk(chunk, events);
        self.fatal.is_some()
    }

    fn handle_chunk(&mut self, chunk: SseChunk, events: &mut Vec<StreamEvent>) {
        if let Some(raw_error) = chunk.error.as_ref()
            && let Some(message) = sse_error_text(raw_error)
        {
            let error = ProviderError::Stream(message);
            events.push(StreamEvent::Error(error.clone()));
            self.fatal = Some(error);
            return;
        }

        for choice in chunk.choices {
            let delta = choice.delta;
            if let Some(reasoning) = delta.reasoning_content.filter(|text| !text.is_empty()) {
                events.push(StreamEvent::ReasoningDelta(reasoning));
            } else if let Some(reasoning) = delta.reasoning.filter(|text| !text.is_empty()) {
                // OpenRouter and OpenAI-compatible reasoning models use
                // "reasoning" instead of DeepSeek's "reasoning_content".
                events.push(StreamEvent::ReasoningDelta(reasoning));
            }
            if let Some(content) = delta.content.filter(|text| !text.is_empty()) {
                events.push(StreamEvent::TextDelta(content));
            }
            for tool_call in delta.tool_calls {
                if tool_call.index < 0 || tool_call.index as usize >= MAX_TOOL_CALL_INDEX {
                    let error = ProviderError::InvalidToolCallIndex {
                        index: tool_call.index,
                        max: MAX_TOOL_CALL_INDEX,
                    };
                    events.push(StreamEvent::Error(error.clone()));
                    self.fatal = Some(error);
                    return;
                }
                self.merge_tool_call(tool_call, events);
            }
            if let Some(reason) = choice.finish_reason.filter(|reason| !reason.is_empty()) {
                self.finish_reason = Some(reason);
                self.flush_tool_calls(events);
            }
        }

        if let Some(usage) = chunk.usage {
            let usage = normalize_usage(usage);
            if let Some(logger) = &self.logger {
                logger(&format!(
                    "usage prompt_tokens={} completion_tokens={} cache_hit={} cache_miss={} reasoning_tokens={}",
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.prompt_cache_hit_tokens,
                    usage.prompt_cache_miss_tokens,
                    usage.reasoning_tokens,
                ));
            }
            events.push(StreamEvent::Usage(usage));
        }
    }

    fn merge_tool_call(&mut self, tool_call: SseToolCall, events: &mut Vec<StreamEvent>) {
        let index = tool_call.index as usize;
        if let std::collections::btree_map::Entry::Vacant(e) = self.tool_calls.entry(index) {
            let pending = PendingToolCall {
                id: tool_call.id.clone(),
                name: tool_call.function.name.clone(),
                arguments: String::new(),
            };
            events.push(StreamEvent::ToolCallStart {
                index,
                id: pending.id.clone(),
                name: pending.name.clone(),
            });
            e.insert(pending);
        }

        let pending = self
            .tool_calls
            .get_mut(&index)
            .expect("tool call inserted above");
        if pending.id.is_empty() && !tool_call.id.is_empty() {
            pending.id = tool_call.id.clone();
        }
        if pending.name.is_empty() && !tool_call.function.name.is_empty() {
            pending.name = tool_call.function.name.clone();
        }
        if !tool_call.function.arguments.is_empty() {
            pending.arguments.push_str(&tool_call.function.arguments);
            events.push(StreamEvent::ToolCallDelta {
                index,
                arguments: tool_call.function.arguments,
            });
        }
    }

    fn flush_tool_calls(&mut self, events: &mut Vec<StreamEvent>) {
        if self.tool_calls.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.tool_calls);
        for (index, call) in pending {
            events.push(StreamEvent::ToolCallDone {
                index,
                id: call.id,
                name: call.name,
                arguments: call.arguments,
            });
        }
    }

    fn fail(&mut self, error: ProviderError, events: &mut Vec<StreamEvent>) {
        events.push(StreamEvent::Error(error.clone()));
        self.fatal = Some(error);
    }
}

fn normalize_usage(usage: SseUsage) -> Usage {
    let mut hit = usage.prompt_cache_hit_tokens;
    if hit == 0 && usage.prompt_tokens_details.cached_tokens > 0 {
        hit = usage.prompt_tokens_details.cached_tokens;
    }
    let mut miss = usage.prompt_cache_miss_tokens;
    if miss == 0 && usage.prompt_tokens > 0 {
        miss = usage.prompt_tokens.saturating_sub(hit);
    }
    let mut total = usage.total_tokens;
    if total == 0 && (usage.prompt_tokens > 0 || usage.completion_tokens > 0) {
        total = usage.prompt_tokens + usage.completion_tokens;
    }
    Usage {
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        total_tokens: total,
        prompt_cache_hit_tokens: hit,
        prompt_cache_miss_tokens: miss,
        reasoning_tokens: usage.completion_tokens_details.reasoning_tokens,
    }
}

/// Extracts a human-readable error from an SSE frame's top-level `error`
/// field, which may be a string or an API error object.
fn sse_error_text(raw: &Value) -> Option<String> {
    match raw {
        Value::Null => None,
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            }
        }
        Value::Object(map) => {
            let mut parts = Vec::new();
            let message = map
                .get("message")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .or_else(|| map.get("detail").and_then(Value::as_str))
                .unwrap_or("");
            if !message.is_empty() {
                parts.push(message.to_string());
            }
            if let Some(error_type) = map.get("type").and_then(Value::as_str)
                && !error_type.is_empty()
            {
                parts.push(format!("type={error_type}"));
            }
            if let Some(code) = map.get("code")
                && !code.is_null()
            {
                let rendered = match code {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                parts.push(format!("code={rendered}"));
            }
            if parts.is_empty() {
                let text = raw.to_string();
                let text = text.trim();
                if text.is_empty() {
                    None
                } else {
                    Some(text.to_string())
                }
            } else {
                Some(parts.join(" "))
            }
        }
        other => {
            let text = other.to_string();
            let text = text.trim();
            if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            }
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct SseChunk {
    #[serde(default)]
    choices: Vec<SseChoice>,
    #[serde(default)]
    usage: Option<SseUsage>,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
struct SseChoice {
    #[serde(default)]
    delta: SseDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SseDelta {
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<SseToolCall>,
}

#[derive(Debug, Default, Deserialize)]
struct SseToolCall {
    #[serde(default)]
    index: i64,
    #[serde(default)]
    id: String,
    #[serde(default)]
    function: SseFunction,
}

#[derive(Debug, Default, Deserialize)]
struct SseFunction {
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: String,
}

#[derive(Debug, Default, Deserialize)]
struct SseUsage {
    #[serde(default)]
    prompt_tokens: usize,
    #[serde(default)]
    completion_tokens: usize,
    #[serde(default)]
    total_tokens: usize,
    #[serde(default)]
    prompt_cache_hit_tokens: usize,
    #[serde(default)]
    prompt_cache_miss_tokens: usize,
    #[serde(default)]
    prompt_tokens_details: SsePromptTokensDetails,
    #[serde(default)]
    completion_tokens_details: SseCompletionTokensDetails,
}

#[derive(Debug, Default, Deserialize)]
struct SsePromptTokensDetails {
    #[serde(default)]
    cached_tokens: usize,
}

#[derive(Debug, Default, Deserialize)]
struct SseCompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: usize,
}

/// Aggregates stream events into their concatenated reasoning, text and tool
/// call arguments. Useful for tests and non-incremental consumers.
pub fn aggregate_events(events: &[StreamEvent]) -> AggregatedEvents {
    let mut aggregate = AggregatedEvents::default();
    for event in events {
        match event {
            StreamEvent::ReasoningDelta(text) => aggregate.reasoning.push_str(text),
            StreamEvent::TextDelta(text) => aggregate.content.push_str(text),
            StreamEvent::ToolCallStart { index, id, name } => {
                let call = aggregate.tool_calls.entry(*index).or_default();
                call.id.clone_from(id);
                call.name.clone_from(name);
            }
            StreamEvent::ToolCallDelta { index, arguments } => {
                aggregate
                    .tool_calls
                    .entry(*index)
                    .or_default()
                    .arguments
                    .push_str(arguments);
            }
            StreamEvent::ToolCallDone {
                index,
                id,
                name,
                arguments,
            } => {
                let call = aggregate.tool_calls.entry(*index).or_default();
                call.id.clone_from(id);
                call.name.clone_from(name);
                call.arguments.clone_from(arguments);
            }
            StreamEvent::Usage(usage) => aggregate.usage = Some(usage.clone()),
            StreamEvent::Done { finish_reason } => {
                aggregate.done_count += 1;
                aggregate.finish_reason.clone_from(finish_reason);
            }
            StreamEvent::Error(error) => aggregate.error = Some(error.clone()),
        }
    }
    aggregate
}

/// Result of [`aggregate_events`].
#[derive(Debug, Default, Clone, PartialEq)]
pub struct AggregatedEvents {
    pub reasoning: String,
    pub content: String,
    pub tool_calls: HashMap<usize, AggregatedToolCall>,
    pub usage: Option<Usage>,
    pub finish_reason: Option<String>,
    pub done_count: usize,
    pub error: Option<ProviderError>,
}

/// One assembled tool call from [`aggregate_events`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AggregatedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestRequest, TestResponse, TestServer};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use tokio::time::timeout;

    const SUCCESS_SSE: &str = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );

    fn test_client(server: &TestServer) -> DeepSeekClient {
        DeepSeekClient {
            api_key: "test-key".to_string(),
            base_url: server.base_url(),
            max_retries: 4,
            base_backoff: Duration::from_millis(1),
            ..DeepSeekClient::default()
        }
    }

    async fn collect(stream: EventStream) -> Vec<StreamEvent> {
        timeout(Duration::from_secs(5), async move {
            let mut stream = stream;
            let mut events = Vec::new();
            while let Some(event) = stream.recv().await {
                events.push(event);
            }
            events
        })
        .await
        .expect("stream did not close")
    }

    fn assert_content_and_done(events: &[StreamEvent], content: &str, finish: &str) {
        let aggregate = aggregate_events(events);
        assert_eq!(aggregate.content, content);
        assert_eq!(aggregate.finish_reason.as_deref(), Some(finish));
        assert_eq!(aggregate.done_count, 1);
        assert!(aggregate.error.is_none(), "{:?}", aggregate.error);
    }

    #[test]
    fn parse_sse_stream_full_fixture() {
        let fixture = [
            ": keep-alive",
            "event: message",
            "",
            r#"data: {"choices":[{"index":0,"delta":{"reasoning_content":"Let me "},"finish_reason":null}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"reasoning_content":"think."}}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"content":"Hello"}}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"content":" world"}}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_abc","type":"function","function":{"name":"get_weather","arguments":""}}]}}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"city\":"}}]}}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"Paris\"}"}}]}}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "",
            r#"data: {"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":40,"total_tokens":140,"prompt_cache_hit_tokens":90,"prompt_cache_miss_tokens":10,"completion_tokens_details":{"reasoning_tokens":12}}}"#,
            "",
            ": keep-alive",
            "data: [DONE]",
            "",
        ]
        .join("\n");

        let outcome = parse_sse(fixture.as_bytes());
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let events = outcome.events;

        let aggregate = aggregate_events(&events);
        assert_eq!(aggregate.reasoning, "Let me think.");
        assert_eq!(aggregate.content, "Hello world");
        let tool = aggregate.tool_calls.get(&0).expect("tool call assembled");
        assert_eq!(tool.id, "call_abc");
        assert_eq!(tool.name, "get_weather");
        assert_eq!(tool.arguments, r#"{"city":"Paris"}"#);

        let usage = aggregate.usage.expect("usage event");
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 40);
        assert_eq!(usage.total_tokens, 140);
        assert_eq!(usage.prompt_cache_hit_tokens, 90);
        assert_eq!(usage.prompt_cache_miss_tokens, 10);
        assert_eq!(usage.reasoning_tokens, 12);

        assert_eq!(aggregate.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(aggregate.done_count, 1);
        assert_eq!(
            events.last(),
            Some(&StreamEvent::Done {
                finish_reason: Some("tool_calls".into())
            })
        );

        // Start, two deltas and one assembled done event.
        let tool_events: Vec<&StreamEvent> = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    StreamEvent::ToolCallStart { .. }
                        | StreamEvent::ToolCallDelta { .. }
                        | StreamEvent::ToolCallDone { .. }
                )
            })
            .collect();
        assert_eq!(tool_events.len(), 4);
        assert!(matches!(
            tool_events[0],
            StreamEvent::ToolCallStart { index: 0, .. }
        ));
        assert!(matches!(
            tool_events[3],
            StreamEvent::ToolCallDone { index: 0, .. }
        ));
    }

    #[test]
    fn parse_sse_normalizes_usage_details() {
        let stream = [
            r#"data: {"choices":[{"index":0,"delta":{"content":"hi"}}]}"#,
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":250,"prompt_tokens_details":{"cached_tokens":700},"completion_tokens_details":{"reasoning_tokens":100}}}"#,
            "data: [DONE]",
            "",
        ]
        .join("\n");
        let outcome = parse_sse(stream.as_bytes());
        assert!(outcome.error.is_none());
        let usage = aggregate_events(&outcome.events).usage.expect("usage");
        assert_eq!(usage.prompt_cache_hit_tokens, 700);
        assert_eq!(usage.prompt_cache_miss_tokens, 300);
        assert_eq!(usage.total_tokens, 1250);
        assert_eq!(usage.reasoning_tokens, 100);
    }

    #[test]
    fn parse_sse_openrouter_reasoning_field() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"step one\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let outcome = parse_sse(stream.as_bytes());
        assert!(outcome.error.is_none());
        let aggregate = aggregate_events(&outcome.events);
        assert_eq!(aggregate.reasoning, "step one");
        assert_eq!(aggregate.content, "answer");
        assert_eq!(aggregate.finish_reason.as_deref(), Some("stop"));
        assert_eq!(outcome.events.len(), 3);
    }

    #[test]
    fn parse_sse_handles_split_chunks_and_missing_trailing_newline() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"he",
            "llo\"}}]}\n\ndata: [DONE]",
        );
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        for chunk in stream.as_bytes().chunks(7) {
            events.extend(parser.feed(chunk));
        }
        events.extend(parser.finish());
        assert!(parser.error().is_none());
        assert_eq!(aggregate_events(&events).content, "hello");
        assert!(matches!(events.last(), Some(StreamEvent::Done { .. })));
    }

    #[test]
    fn parse_sse_limits_line_length() {
        let mut stream = b"data: ".to_vec();
        stream.extend(std::iter::repeat_n(b'x', MAX_SSE_LINE_BYTES + 1));
        let outcome = parse_sse(&stream);
        let error = outcome.error.expect("overlong line error");
        let message = error.to_string();
        assert!(message.contains("exceeds"), "{message}");
        assert!(message.contains("bytes"), "{message}");
        assert_eq!(outcome.events.len(), 1);
        assert!(matches!(outcome.events[0], StreamEvent::Error(_)));
    }

    #[test]
    fn parse_sse_reports_mid_stream_errors() {
        let cases = [
            (
                r#"{"error":{"message":"upstream exploded","type":"server_error","code":500}}"#,
                vec!["upstream exploded", "server_error", "500"],
            ),
            (
                r#"{"error":"rate limited by upstream"}"#,
                vec!["rate limited by upstream"],
            ),
            (r#"{"error":{"detail":"bad gateway"}}"#, vec!["bad gateway"]),
        ];
        for (frame, wanted) in cases {
            let stream = format!(
                "{}{}data: {}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n",
                "",
                frame
            );
            let outcome = parse_sse(stream.as_bytes());
            let error = outcome.error.expect("mid-stream error");
            let message = error.to_string();
            for want in wanted {
                assert!(message.contains(want), "{message} missing {want}");
            }

            let aggregate = aggregate_events(&outcome.events);
            assert_eq!(aggregate.content, "partial");
            assert!(aggregate.error.is_some(), "missing error event");
            assert_eq!(aggregate.done_count, 0, "error must not report done");
            assert!(
                outcome
                    .events
                    .iter()
                    .any(|event| matches!(event, StreamEvent::Error(_)))
            );
        }
    }

    #[test]
    fn parse_sse_decode_error_after_valid_line_does_not_lose_events() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: {not json}\n\n",
        );
        let outcome = parse_sse(stream.as_bytes());
        assert!(outcome.error.is_some());
        let aggregate = aggregate_events(&outcome.events);
        assert_eq!(aggregate.content, "ok");
        assert!(aggregate.error.is_some());
        assert_eq!(aggregate.done_count, 0);
    }

    #[test]
    fn parse_sse_rejects_invalid_tool_call_indexes() {
        for index in [-1i64, MAX_TOOL_CALL_INDEX as i64, 1 << 30] {
            let stream = format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":{index},\"id\":\"call\",\"type\":\"function\",\"function\":{{\"name\":\"f\",\"arguments\":\"{{}}\"}}}}]}}}}]}}\n\n"
            );
            let outcome = parse_sse(stream.as_bytes());
            let error = outcome.error.expect("invalid tool call index error");
            assert!(
                error.to_string().contains("invalid tool call index"),
                "{error}"
            );
            assert!(
                !outcome
                    .events
                    .iter()
                    .any(|event| matches!(event, StreamEvent::ToolCallDelta { .. }))
            );
        }

        // The last valid index must still be accepted.
        let stream = format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":{},\"function\":{{\"arguments\":\"{{}}\"}}}}]}}}}]}}\n\ndata: [DONE]\n\n",
            MAX_TOOL_CALL_INDEX - 1
        );
        let outcome = parse_sse(stream.as_bytes());
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(outcome.events.iter().any(|event| matches!(
            event,
            StreamEvent::ToolCallDelta { index, .. } if *index == MAX_TOOL_CALL_INDEX - 1
        )));
        assert!(matches!(
            outcome.events.last(),
            Some(StreamEvent::Done { .. })
        ));
    }

    #[test]
    fn parse_retry_after_cases() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_735_732_800); // 2025-01-01T12:00:00Z
        let now_dt = chrono::DateTime::<chrono::Utc>::from(now);
        let http_date = |offset: chrono::Duration| {
            (now_dt + offset)
                .format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string()
        };

        let cases = vec![
            (String::new(), Duration::ZERO),
            ("5".to_string(), Duration::from_secs(5)),
            ("0".to_string(), Duration::ZERO),
            ("0.0".to_string(), Duration::ZERO),
            ("-5".to_string(), Duration::ZERO),
            ("-0.25".to_string(), Duration::ZERO),
            ("0.5".to_string(), Duration::from_millis(500)),
            ("1.75".to_string(), Duration::from_millis(1750)),
            ("soon".to_string(), Duration::ZERO),
            ((MAX_RETRY_AFTER.as_secs() + 1).to_string(), MAX_RETRY_AFTER),
            ("10000000000".to_string(), MAX_RETRY_AFTER),
            ("9".repeat(100), MAX_RETRY_AFTER),
            (http_date(chrono::Duration::days(365)), MAX_RETRY_AFTER),
            (http_date(chrono::Duration::hours(-24)), Duration::ZERO),
        ];
        for (value, want) in cases {
            let got = parse_retry_after(&value, now);
            assert_eq!(got, want, "parse_retry_after({value:?})");
            assert!(got <= MAX_RETRY_AFTER);
        }
    }

    #[test]
    fn backoff_is_bounded_and_jittered() {
        let client = DeepSeekClient {
            base_backoff: Duration::from_millis(10),
            ..DeepSeekClient::default()
        };
        for attempt in 0..10 {
            let delay = client.backoff(attempt, None);
            let exp = (Duration::from_millis(10) * (1 << attempt.min(12))).min(MAX_BACKOFF);
            let half = exp / 2;
            assert!(delay >= half, "attempt {attempt}: {delay:?} < {half:?}");
            assert!(delay < exp, "attempt {attempt}: {delay:?} >= {exp:?}");
        }
        assert_eq!(
            client.backoff(0, Some(Duration::from_secs(3))),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn context_too_long_detection() {
        assert!(is_context_too_long(
            400,
            "This model's maximum context length is 65536 tokens",
            "invalid_request_error"
        ));
        assert!(is_context_too_long(422, "prompt is too long", ""));
        assert!(!is_context_too_long(400, "bad key", "authentication_error"));
        assert!(!is_context_too_long(500, "context length", ""));
    }

    #[tokio::test]
    async fn retries_429_then_succeeds() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let server = TestServer::spawn(move |_request: TestRequest| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                TestResponse::new(
                    429,
                    r#"{"error":{"message":"slow down","type":"rate_limit"}}"#,
                )
                .header("Retry-After", "0")
            } else {
                TestResponse::sse(SUCCESS_SSE)
            }
        })
        .await;

        let client = test_client(&server);
        let stream = client
            .stream(
                ChatRequest::new("deepseek-flash", vec![crate::types::Message::user("hi")]),
                CancellationToken::new(),
            )
            .await
            .expect("stream starts");
        let events = collect(stream).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_content_and_done(&events, "ok", "stop");
    }

    #[tokio::test]
    async fn retries_500_then_succeeds() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let server = TestServer::spawn(move |_request: TestRequest| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                TestResponse::new(500, r#"{"error":{"message":"boom","type":"server_error"}}"#)
            } else {
                TestResponse::sse(SUCCESS_SSE)
            }
        })
        .await;

        let events = collect(
            test_client(&server)
                .stream(
                    ChatRequest::new("deepseek-v4-pro", vec![crate::types::Message::user("hi")]),
                    CancellationToken::new(),
                )
                .await
                .expect("stream starts"),
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_content_and_done(&events, "ok", "stop");
    }

    #[tokio::test]
    async fn retries_503_then_succeeds() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let server = TestServer::spawn(move |_request: TestRequest| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                TestResponse::new(
                    503,
                    r#"{"error":{"message":"overloaded","type":"server_error"}}"#,
                )
            } else {
                TestResponse::sse(SUCCESS_SSE)
            }
        })
        .await;

        let events = collect(
            test_client(&server)
                .stream(
                    ChatRequest::new("deepseek-flash", vec![crate::types::Message::user("hi")]),
                    CancellationToken::new(),
                )
                .await
                .expect("stream starts"),
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_content_and_done(&events, "ok", "stop");
    }

    #[tokio::test]
    async fn cancel_during_retry_backoff_aborts_promptly() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let server = TestServer::spawn(move |_request: TestRequest| {
            counter.fetch_add(1, Ordering::SeqCst);
            TestResponse::new(503, r#"{"error":{"message":"overloaded"}}"#)
        })
        .await;

        let client = DeepSeekClient {
            api_key: "test-key".into(),
            base_url: server.base_url(),
            max_retries: 3,
            base_backoff: Duration::from_secs(10),
            ..DeepSeekClient::default()
        };
        let cancel = CancellationToken::new();
        let canceller = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            canceller.cancel();
        });

        let started = std::time::Instant::now();
        let error = client
            .stream(
                ChatRequest::new("deepseek-flash", vec![crate::types::Message::user("hi")]),
                cancel,
            )
            .await
            .expect_err("cancellation must abort the backoff");
        assert!(matches!(error, ProviderError::Cancelled), "{error:?}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "backoff ignored cancellation: {:?}",
            started.elapsed()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn anthropic_requests_carry_cache_headers_and_breakpoints() {
        let requests = Arc::new(Mutex::new(Vec::<TestRequest>::new()));
        let captured = requests.clone();
        let server = TestServer::spawn(move |request: TestRequest| {
            captured.lock().unwrap().push(request);
            TestResponse::sse(SUCCESS_SSE)
        })
        .await;

        let client = DeepSeekClient {
            api_key: "test-key".into(),
            base_url: server.base_url(),
            provider_name: "anthropic".into(),
            max_retries: 1,
            base_backoff: Duration::from_millis(1),
            ..DeepSeekClient::default()
        };
        assert!(client.uses_anthropic_prompt_cache());
        let events = collect(
            client
                .stream(
                    ChatRequest::new(
                        "claude-3.5-sonnet",
                        vec![
                            crate::types::Message::system("be terse"),
                            crate::types::Message::user("hi"),
                        ],
                    ),
                    CancellationToken::new(),
                )
                .await
                .expect("stream starts"),
        )
        .await;
        assert_content_and_done(&events, "ok", "stop");

        let guard = requests.lock().unwrap();
        let request = guard.first().expect("server saw request");
        assert_eq!(
            request.header("anthropic-beta"),
            Some(ANTHROPIC_PROMPT_CACHE_BETA)
        );
        let body: Value = serde_json::from_slice(&request.body).expect("json body");
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
    }

    #[test]
    fn non_anthropic_clients_keep_openai_wire_format() {
        let client = DeepSeekClient::new("key");
        assert!(!client.uses_anthropic_prompt_cache());
        let openrouter = DeepSeekClient::new_openai_compat(
            "openrouter",
            "https://openrouter.ai/api/v1",
            "key",
            [],
        );
        assert!(!openrouter.uses_anthropic_prompt_cache());
        let custom = DeepSeekClient::new("key").with_base_url("https://api.anthropic.com/v1");
        assert!(custom.uses_anthropic_prompt_cache());
    }

    #[tokio::test]
    async fn honors_retry_after_http_date() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let server = TestServer::spawn(move |_request: TestRequest| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                let retry_at = chrono::Utc::now() + chrono::Duration::milliseconds(10);
                TestResponse::new(429, "").header(
                    "Retry-After",
                    retry_at.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
                )
            } else {
                TestResponse::sse(SUCCESS_SSE)
            }
        })
        .await;

        let events = collect(
            test_client(&server)
                .stream(
                    ChatRequest::new("deepseek-flash", vec![crate::types::Message::user("hi")]),
                    CancellationToken::new(),
                )
                .await
                .expect("stream starts"),
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_content_and_done(&events, "ok", "stop");
    }

    #[tokio::test]
    async fn does_not_retry_context_too_long() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let server = TestServer::spawn(move |_request: TestRequest| {
            counter.fetch_add(1, Ordering::SeqCst);
            TestResponse::new(
                400,
                r#"{"error":{"message":"This model's maximum context length is 65536 tokens","type":"invalid_request_error"}}"#,
            )
        })
        .await;

        let error = test_client(&server)
            .stream(
                ChatRequest::new("deepseek-flash", vec![crate::types::Message::user("hi")]),
                CancellationToken::new(),
            )
            .await
            .expect_err("context-too-long must fail");
        assert!(error.is_context_too_long(), "{error}");
        match &error {
            ProviderError::Api(api) => assert!(!api.retryable),
            other => panic!("expected API error, got {other:?}"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn does_not_retry_unauthorized() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let server = TestServer::spawn(move |_request: TestRequest| {
            counter.fetch_add(1, Ordering::SeqCst);
            TestResponse::new(
                401,
                r#"{"error":{"message":"bad key","type":"authentication_error"}}"#,
            )
        })
        .await;

        let error = test_client(&server)
            .stream(
                ChatRequest::new("deepseek-flash", vec![crate::types::Message::user("hi")]),
                CancellationToken::new(),
            )
            .await
            .expect_err("unauthorized must fail");
        assert!(error.is_unauthorized(), "{error}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancels_stream_mid_response() {
        let server = TestServer::spawn(move |_request: TestRequest| {
            TestResponse::sse(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"first\"}}]}\n\n",
            )
            .delay_after_body(Duration::from_secs(30))
        })
        .await;

        let cancel = CancellationToken::new();
        let mut stream = test_client(&server)
            .stream(
                ChatRequest::new("deepseek-flash", vec![crate::types::Message::user("hi")]),
                cancel.clone(),
            )
            .await
            .expect("stream starts");

        let first = timeout(Duration::from_secs(3), stream.recv())
            .await
            .expect("timed out waiting for first event")
            .expect("stream closed early");
        assert_eq!(first, StreamEvent::TextDelta("first".into()));

        cancel.cancel();

        let events = timeout(Duration::from_secs(3), async move {
            let mut events = Vec::new();
            while let Some(event) = stream.recv().await {
                events.push(event);
            }
            events
        })
        .await
        .expect("stream did not close after cancellation");
        assert_eq!(events, vec![StreamEvent::Error(ProviderError::Cancelled)]);
    }

    #[tokio::test]
    async fn openai_compat_headers_and_auth() {
        let requests = Arc::new(Mutex::new(Vec::<TestRequest>::new()));
        let captured = requests.clone();
        let server = TestServer::spawn(move |request: TestRequest| {
            captured.lock().unwrap().push(request);
            TestResponse::sse("data: [DONE]\n\n")
        })
        .await;

        let client = DeepSeekClient::new_openai_compat(
            "openrouter",
            server.base_url(),
            "",
            vec![
                (
                    "HTTP-Referer".to_string(),
                    "https://tern.example".to_string(),
                ),
                ("X-Title".to_string(), "tern".to_string()),
            ],
        );
        assert_eq!(client.provider_name, "openrouter");
        let events = collect(
            client
                .stream(
                    ChatRequest::new(
                        "anthropic/claude-3.5-sonnet",
                        vec![crate::types::Message::user("hi")],
                    ),
                    CancellationToken::new(),
                )
                .await
                .expect("stream starts"),
        )
        .await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Done { .. }))
        );

        {
            let guard = requests.lock().unwrap();
            let request = guard.first().expect("server saw request");
            assert_eq!(request.header("authorization"), None);
            assert_eq!(request.header("http-referer"), Some("https://tern.example"));
            assert_eq!(request.header("x-title"), Some("tern"));
            assert!(request.path.ends_with("/chat/completions"));
            assert_eq!(request.method, "POST");
        }

        // With an API key the bearer header is present again.
        let auth = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_auth = auth.clone();
        let server = TestServer::spawn(move |request: TestRequest| {
            captured_auth
                .lock()
                .unwrap()
                .push(request.header("authorization").unwrap_or("").to_string());
            TestResponse::sse("data: [DONE]\n\n")
        })
        .await;
        let client = DeepSeekClient::new_openai_compat("openai", server.base_url(), "sk-test", []);
        let _ = collect(
            client
                .stream(
                    ChatRequest::new("gpt-4o", vec![crate::types::Message::user("hi")]),
                    CancellationToken::new(),
                )
                .await
                .expect("stream starts"),
        )
        .await;
        assert_eq!(auth.lock().unwrap().as_slice(), ["Bearer sk-test"]);
    }

    #[tokio::test]
    async fn sends_sanitized_api_key_and_provider_serialization() {
        let requests = Arc::new(Mutex::new(Vec::<TestRequest>::new()));
        let captured = requests.clone();
        let server = TestServer::spawn(move |request: TestRequest| {
            captured.lock().unwrap().push(request);
            TestResponse::sse(SUCCESS_SSE)
        })
        .await;

        let client = DeepSeekClient::new_openai_compat(
            "openrouter",
            server.base_url(),
            " sk-or-v1-abc\r\n",
            [],
        );
        let events = collect(
            client
                .stream(
                    ChatRequest::new("m", vec![crate::types::Message::user("hi")]),
                    CancellationToken::new(),
                )
                .await
                .expect("stream starts"),
        )
        .await;
        assert_content_and_done(&events, "ok", "stop");

        let requests = requests.lock().unwrap();
        let request = requests.first().unwrap();
        assert_eq!(request.header("authorization"), Some("Bearer sk-or-v1-abc"));
        let body = String::from_utf8_lossy(&request.body);
        assert!(!body.contains("\"thinking\""), "{body}");
        assert!(body.contains("\"stream\":true"), "{body}");
        assert!(body.contains("\"include_usage\":true"), "{body}");
        // Stale reasoning is stripped before serialization.
        assert!(!body.contains("stale"));
    }

    #[tokio::test]
    async fn strips_stale_reasoning_before_sending() {
        let requests = Arc::new(Mutex::new(Vec::<TestRequest>::new()));
        let captured = requests.clone();
        let server = TestServer::spawn(move |request: TestRequest| {
            captured.lock().unwrap().push(request);
            TestResponse::sse("data: [DONE]\n\n")
        })
        .await;

        let messages = vec![
            crate::types::Message::assistant("old").with_reasoning("stale-reasoning"),
            crate::types::Message::user("current"),
            crate::types::Message::assistant("loop")
                .with_reasoning("current-reasoning")
                .with_tool_calls(vec![crate::types::ToolCall::function("c1", "f", "{}")]),
        ];
        let _ = collect(
            test_client(&server)
                .stream(
                    ChatRequest::new("deepseek-flash", messages),
                    CancellationToken::new(),
                )
                .await
                .expect("stream starts"),
        )
        .await;

        let requests = requests.lock().unwrap();
        let body = String::from_utf8_lossy(&requests[0].body).to_string();
        assert!(!body.contains("stale-reasoning"), "{body}");
        assert!(body.contains("current-reasoning"), "{body}");
    }

    #[tokio::test]
    async fn debug_cache_logger_reports_hash_and_usage() {
        let messages = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured = messages.clone();
        let server = TestServer::spawn(move |_request: TestRequest| {
            TestResponse::sse(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
                "data: [DONE]\n\n",
            ))
        })
        .await;

        let logger: DebugLogger = Arc::new(move |message: &str| {
            captured.lock().unwrap().push(message.to_string());
        });
        let events = collect(
            test_client(&server)
                .with_debug_cache_logger(logger)
                .stream(
                    ChatRequest::new("deepseek-flash", vec![crate::types::Message::user("hi")]),
                    CancellationToken::new(),
                )
                .await
                .expect("stream starts"),
        )
        .await;
        assert_content_and_done(&events, "ok", "stop");

        let messages = messages.lock().unwrap();
        assert!(
            messages
                .iter()
                .any(|message| message.contains("prefix_hash="))
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("usage prompt_tokens=3"))
        );
    }

    #[test]
    fn endpoints_and_defaults() {
        let client = DeepSeekClient::new("key");
        assert_eq!(
            client.endpoint(),
            "https://api.deepseek.com/chat/completions"
        );
        assert_eq!(client.max_retries(), 3);
        assert_eq!(client.base_backoff(), DEFAULT_BASE_BACKOFF);

        let client = DeepSeekClient::default().with_base_url("http://host/v1///");
        assert_eq!(client.endpoint(), "http://host/v1/chat/completions");
        assert_eq!(client.max_retries(), 3);
        assert_eq!(client.max_retries(), MAX_TRANSIENT_RETRIES);
        assert_eq!(client.base_backoff(), DEFAULT_BASE_BACKOFF);
        assert_eq!(client.auth_token(), None);
        assert!(client.backoff(64, None) <= MAX_BACKOFF);
    }

    #[test]
    fn retryable_status_set_is_explicit() {
        for status in [429, 500, 502, 503, 504, 529] {
            assert!(is_retryable_status(status), "{status} should retry");
        }
        for status in [400, 401, 403, 404, 409, 422, 501] {
            assert!(!is_retryable_status(status), "{status} must not retry");
        }
    }
    #[tokio::test]
    async fn api_error_carries_retry_after_for_rate_limits() {
        let server = TestServer::spawn(|_request: TestRequest| {
            TestResponse::new(429, r#"{"error":{"message":"slow down"}}"#)
                .header("Retry-After", "30")
        })
        .await;
        let response = reqwest::get(server.base_url()).await.expect("response");
        let client = test_client(&server);
        let error = client.read_api_error(response).await;
        assert_eq!(error.status_code, 429);
        assert_eq!(error.retry_after, Some(Duration::from_secs(30)));

        let server = TestServer::spawn(|_request: TestRequest| {
            TestResponse::new(529, r#"{"error":{"message":"overloaded"}}"#)
                .header("Retry-After", "7")
        })
        .await;
        let response = reqwest::get(server.base_url()).await.expect("response");
        let client = test_client(&server);
        let error = client.read_api_error(response).await;
        assert_eq!(error.retry_after, Some(Duration::from_secs(7)));
    }

    #[tokio::test]
    async fn cancellation_aborts_while_waiting_for_headers() {
        let server = TestServer::spawn(|_request: TestRequest| {
            TestResponse::new(200, "").delay_before_headers(Duration::from_secs(5))
        })
        .await;
        let client = test_client(&server);
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_task.cancel();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.stream(
                ChatRequest::new("deepseek-flash", vec![crate::types::Message::user("hi")]),
                cancel,
            ),
        )
        .await
        .expect("cancellation must abort the send promptly");
        assert_eq!(result.expect_err("cancelled"), ProviderError::Cancelled);
    }

    #[tokio::test]
    async fn cancellation_aborts_slow_error_bodies() {
        let server = TestServer::spawn(|_request: TestRequest| {
            TestResponse::new(400, r#"{"error":{"message":"bad"}}"#)
                .chunked()
                .delay_after_body(Duration::from_secs(5))
        })
        .await;
        let client = test_client(&server);
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_task.cancel();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.stream(
                ChatRequest::new("deepseek-flash", vec![crate::types::Message::user("hi")]),
                cancel,
            ),
        )
        .await
        .expect("cancellation must abort the error body read");
        assert_eq!(result.expect_err("cancelled"), ProviderError::Cancelled);
    }

    #[test]
    fn sse_line_limit_is_relative_to_the_current_line() {
        let mut parser = SseParser::new();
        let mut line = vec![b':'];
        line.extend(std::iter::repeat_n(b'x', MAX_SSE_LINE_BYTES / 2));
        line.push(b'\n');
        let mut input = Vec::new();
        input.extend_from_slice(&line);
        input.extend_from_slice(&line);
        let _ = parser.feed(&input);
        assert!(
            parser.error().is_none(),
            "a short line after a long consumed prefix must not fail"
        );
    }
}
