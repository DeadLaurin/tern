//! Native Anthropic Messages API client.
//!
//! Unlike the OpenAI-compatible [`crate::DeepSeekClient`], Anthropic uses its
//! own wire format: a top-level `system` prompt, content blocks for messages
//! and tools, and a distinct family of SSE events. This module translates
//! tern's provider-agnostic [`ChatRequest`] into that format and converts the
//! Anthropic event stream back into [`StreamEvent`]s.
//!
//! Prompt caching is enabled unconditionally through the
//! `anthropic-beta: prompt-caching-2024-07-31` header and `cache_control`
//! breakpoints on the system prompt and the last tool definition.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, RETRY_AFTER};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::deepseek::{
    DEFAULT_BASE_BACKOFF, DEFAULT_MAX_RETRIES, MAX_BACKOFF, MAX_SSE_LINE_BYTES,
    is_retryable_status, is_retryable_transport_error, parse_retry_after,
};
use crate::models::sanitize_header_token;
use crate::serialize::ANTHROPIC_PROMPT_CACHE_BETA;
use crate::types::{
    ApiError, ChatRequest, EventStream, Message, ModelCapabilities, Provider, ProviderError, Role,
    StreamEvent, Usage, default_model_capabilities, status_reason,
};

/// Default Anthropic API base URL (including the `/v1` prefix).
pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com/v1";
/// Anthropic API version header value.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Default output token budget when the request does not specify one.
pub const DEFAULT_ANTHROPIC_MAX_TOKENS: usize = 4096;

/// A native client for Anthropic's Messages API.
#[derive(Clone, Default)]
pub struct AnthropicClient {
    pub api_key: String,
    pub base_url: String,
    pub http_client: Option<reqwest::Client>,
    pub max_retries: usize,
    pub base_backoff: Duration,
}

impl std::fmt::Debug for AnthropicClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicClient")
            .field("has_api_key", &!self.api_key.is_empty())
            .field("base_url", &self.base_url)
            .field("max_retries", &self.max_retries)
            .field("base_backoff", &self.base_backoff)
            .finish_non_exhaustive()
    }
}

impl AnthropicClient {
    /// Builds a client. An empty `base_url` selects the public Anthropic API.
    pub fn new(api_key: impl Into<String>, base_url: impl Into<String>) -> Self {
        let mut client = Self {
            api_key: api_key.into(),
            base_url: base_url.into(),
            max_retries: DEFAULT_MAX_RETRIES,
            base_backoff: DEFAULT_BASE_BACKOFF,
            ..Self::default()
        };
        if client.base_url.trim().is_empty() {
            client.base_url = DEFAULT_ANTHROPIC_BASE_URL.to_string();
        }
        client
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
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

    fn base_url(&self) -> &str {
        if self.base_url.trim().is_empty() {
            DEFAULT_ANTHROPIC_BASE_URL
        } else {
            self.base_url.trim_end_matches('/')
        }
    }

    /// The full Messages API endpoint.
    pub fn endpoint(&self) -> String {
        let base = self.base_url();
        if base == "https://api.anthropic.com" || base == "http://api.anthropic.com" {
            return format!("{base}/v1/messages");
        }
        format!("{base}/messages")
    }

    fn max_retries(&self) -> usize {
        if self.max_retries == 0 {
            DEFAULT_MAX_RETRIES
        } else {
            self.max_retries
        }
    }

    fn base_backoff(&self) -> Duration {
        if self.base_backoff.is_zero() {
            DEFAULT_BASE_BACKOFF
        } else {
            self.base_backoff
        }
    }

    fn http_client_for(&self, timeout: Option<Duration>) -> Result<reqwest::Client, ProviderError> {
        match &self.http_client {
            Some(client) => Ok(client.clone()),
            None => crate::deepseek::build_http_client(timeout),
        }
    }

    /// Serializes a [`ChatRequest`] into an Anthropic Messages API body.
    pub fn build_body(&self, req: &ChatRequest) -> Result<Vec<u8>, ProviderError> {
        let body = build_messages_body(req);
        serde_json::to_vec(&body)
            .map_err(|err| ProviderError::Decode(format!("serialize anthropic request: {err}")))
    }

    fn backoff(&self, attempt: usize) -> Duration {
        let mut delay = self.base_backoff();
        for _ in 0..attempt {
            if delay >= MAX_BACKOFF {
                break;
            }
            delay = delay.saturating_mul(2);
        }
        delay.min(MAX_BACKOFF)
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
                .header("anthropic-version", ANTHROPIC_VERSION)
                .header("anthropic-beta", ANTHROPIC_PROMPT_CACHE_BETA);
            let token = sanitize_header_token(&self.api_key);
            if !token.is_empty() {
                builder = builder.header("x-api-key", token);
            }
            let response = match tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                response = builder.body(body.to_vec()).send() => response,
            } {
                Ok(response) => response,
                Err(err) => {
                    if cancel.is_cancelled() {
                        return Err(ProviderError::Cancelled);
                    }
                    let error = ProviderError::Request(format!("send anthropic request: {err}"));
                    if !is_retryable_transport_error(&err) || attempt == attempts - 1 {
                        return Err(error);
                    }
                    last_error = Some(error);
                    if !sleep_or_cancel(cancel, self.backoff(attempt)).await {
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
                api_error = self.read_api_error(response, cancel) => api_error,
            };
            let retryable = api_error.retryable;
            let error = ProviderError::Api(api_error);
            if !retryable || attempt == attempts - 1 {
                return Err(error);
            }
            last_error = Some(error);
            if !sleep_or_cancel(cancel, self.backoff(attempt).max(retry_after)).await {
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

    async fn read_api_error(
        &self,
        mut response: reqwest::Response,
        cancel: &CancellationToken,
    ) -> ApiError {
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
        let body = read_body_limited(&mut response, 64 << 10, cancel)
            .await
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&body).trim().to_string();

        let mut message = String::new();
        let mut error_type = String::new();
        if let Ok(value) = serde_json::from_slice::<Value>(&body) {
            let error = value.get("error").unwrap_or(&value);
            if let Some(text) = error.get("message").and_then(Value::as_str) {
                message = text.trim().to_string();
            }
            if let Some(kind) = error.get("type").and_then(Value::as_str) {
                error_type = kind.to_string();
            }
        }
        if message.is_empty() {
            message = if text.is_empty() { status_text } else { text };
        }
        if error_type.is_empty() {
            error_type = match status {
                401 | 403 => "authentication_error".to_string(),
                429 => "rate_limit_error".to_string(),
                _ => String::new(),
            };
        }

        ApiError {
            status_code: status,
            message,
            error_type,
            retryable: is_retryable_status(status),
            provider: "anthropic".to_string(),
            context_too_long: false,
            retry_after,
        }
    }
}

#[async_trait]
impl Provider for AnthropicClient {
    async fn stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, ProviderError> {
        let body = self.build_body(&req)?;
        let response = self.do_with_retry(&body, &cancel).await?;
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(run_sse_stream(response, tx, cancel));
        Ok(EventStream::new(rx))
    }

    fn model_info(&self, model: &str) -> ModelCapabilities {
        default_model_capabilities(model)
    }
}

/// Builds the Anthropic Messages request body.
pub fn build_messages_body(req: &ChatRequest) -> Value {
    let mut body = serde_json::Map::new();
    body.insert("model".into(), Value::String(req.model.clone()));
    let max_tokens = if req.max_tokens == 0 {
        DEFAULT_ANTHROPIC_MAX_TOKENS
    } else {
        req.max_tokens
    };
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("stream".into(), Value::Bool(true));

    let system = system_prompt(&req.messages);
    if !system.is_empty() {
        body.insert(
            "system".into(),
            json!([{
                "type": "text",
                "text": system,
                "cache_control": {"type": "ephemeral"},
            }]),
        );
    }

    body.insert(
        "messages".into(),
        Value::Array(convert_messages(&req.messages)),
    );

    if !req.tools.is_empty() {
        let mut tools = Vec::with_capacity(req.tools.len());
        for tool in &req.tools {
            let schema = if tool.parameters.is_null() {
                json!({})
            } else {
                tool.parameters.clone()
            };
            tools.push(json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": schema,
            }));
        }
        if let Some(last) = tools.last_mut()
            && let Some(object) = last.as_object_mut()
        {
            object.insert("cache_control".into(), json!({"type": "ephemeral"}));
        }
        body.insert("tools".into(), Value::Array(tools));
    }

    Value::Object(body)
}

fn system_prompt(messages: &[Message]) -> String {
    let mut parts = Vec::new();
    for message in messages {
        if message.role != Role::System {
            continue;
        }
        if !message.content.trim().is_empty() {
            parts.push(message.content.trim().to_string());
        }
        for part in &message.parts {
            if part.part_type == "text" && !part.text.trim().is_empty() {
                parts.push(part.text.trim().to_string());
            }
        }
    }
    parts.join("\n\n")
}

fn convert_messages(messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for message in messages {
        let role = match message.role {
            Role::System => continue,
            Role::Assistant => "assistant",
            Role::User | Role::Tool => "user",
        };
        let blocks = message_blocks(message);
        if blocks.is_empty() {
            continue;
        }
        if let Some(last) = out.last_mut()
            && last.get("role").and_then(Value::as_str) == Some(role)
            && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
        {
            content.extend(blocks);
            continue;
        }
        out.push(json!({"role": role, "content": blocks}));
    }
    out
}

fn message_blocks(message: &Message) -> Vec<Value> {
    let mut blocks = Vec::new();
    match message.role {
        Role::System => {}
        Role::Tool => {
            // Anthropic requires exactly one `tool_result` per `tool_use`.
            // An empty string is valid content, so silent tools must still
            // emit a block or the next request is rejected with HTTP 400.
            blocks.push(json!({
                "type": "tool_result",
                "tool_use_id": message.tool_call_id,
                "content": message.content,
            }));
        }
        Role::User => {
            if message.parts.is_empty() {
                if !message.content.is_empty() {
                    blocks.push(json!({"type": "text", "text": message.content}));
                }
            } else {
                for part in &message.parts {
                    match part.part_type.as_str() {
                        "image_url" => {
                            if let Some(image) = &part.image_url
                                && !image.url.is_empty()
                            {
                                blocks.push(image_block(&image.url));
                            }
                        }
                        _ => {
                            if !part.text.is_empty() {
                                blocks.push(json!({"type": "text", "text": part.text}));
                            }
                        }
                    }
                }
                // Fall back to the plain content if the parts produced nothing
                // useful (for example an empty text part).
                if blocks.is_empty() && !message.content.is_empty() {
                    blocks.push(json!({"type": "text", "text": message.content}));
                }
            }
        }
        Role::Assistant => {
            if !message.content.is_empty() {
                blocks.push(json!({"type": "text", "text": message.content}));
            }
            for call in &message.tool_calls {
                let input: Value = serde_json::from_str(&call.function.arguments)
                    .unwrap_or_else(|_| json!({ "arguments": call.function.arguments }));
                blocks.push(json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.function.name,
                    "input": input,
                }));
            }
        }
    }
    blocks
}

fn image_block(url: &str) -> Value {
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
                },
            });
        }
    }
    json!({
        "type": "image",
        "source": {"type": "url", "url": url},
    })
}

async fn read_body_limited(
    response: &mut reqwest::Response,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ProviderError> {
    let mut out = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            chunk = response.chunk() => chunk,
        }
        .map_err(|err| ProviderError::Request(format!("read response body: {err}")))?;
        let Some(chunk) = chunk else {
            break;
        };
        let remaining = limit.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    Ok(out)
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

async fn run_sse_stream(
    response: reqwest::Response,
    tx: mpsc::Sender<StreamEvent>,
    cancel: CancellationToken,
) {
    let mut parser = AnthropicSseParser::new();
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
                        let error = ProviderError::Request(format!("read anthropic stream: {err}"));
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AnthropicUsage {
    input_tokens: usize,
    cache_creation_input_tokens: usize,
    cache_read_input_tokens: usize,
    output_tokens: usize,
}

impl AnthropicUsage {
    fn to_usage(&self) -> Option<Usage> {
        if self.input_tokens == 0
            && self.output_tokens == 0
            && self.cache_read_input_tokens == 0
            && self.cache_creation_input_tokens == 0
        {
            return None;
        }
        // Anthropic reports uncached input separately from cache creation and
        // cache reads; prompt usage is the sum of all three.
        let prompt = self
            .input_tokens
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens);
        Some(Usage {
            prompt_tokens: prompt,
            completion_tokens: self.output_tokens,
            total_tokens: prompt + self.output_tokens,
            prompt_cache_hit_tokens: self.cache_read_input_tokens,
            prompt_cache_miss_tokens: self
                .input_tokens
                .saturating_add(self.cache_creation_input_tokens),
            reasoning_tokens: 0,
        })
    }
}

#[derive(Debug, Clone, Default)]
struct PendingToolUse {
    id: String,
    name: String,
    arguments: String,
}

/// Incremental parser for Anthropic Messages SSE events.
///
/// Handles `message_start` (input/cache usage), `content_block_start`,
/// `content_block_delta` (text / thinking / tool JSON), `content_block_stop`,
/// `message_delta` (output usage and stop reason) and `message_stop`.
#[derive(Debug, Default)]
pub struct AnthropicSseParser {
    buffer: Vec<u8>,
    usage: AnthropicUsage,
    tools: BTreeMap<usize, PendingToolUse>,
    stop_reason: Option<String>,
    finished: bool,
    failed: bool,
    usage_emitted: bool,
}

impl AnthropicSseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// The terminal parse error, if any occurred.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn is_failed(&self) -> bool {
        self.failed
    }

    pub fn stop_reason(&self) -> Option<&str> {
        self.stop_reason.as_deref()
    }

    /// Feeds raw SSE bytes, returning every event completed by them.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        if self.finished || self.failed {
            return events;
        }
        self.buffer.extend_from_slice(chunk);

        let mut consumed = 0;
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
                return events;
            }
            let line = self.buffer[consumed..newline].to_vec();
            consumed = newline + 1;
            let stop = self.process_line(&line, &mut events);
            if stop {
                break;
            }
        }
        if consumed > 0 {
            let end = consumed.min(self.buffer.len());
            self.buffer.drain(..end);
        }
        if !self.finished && !self.failed && self.buffer.len() > MAX_SSE_LINE_BYTES {
            self.fail(
                ProviderError::SseLineTooLong(MAX_SSE_LINE_BYTES),
                &mut events,
            );
        }
        events
    }

    /// Flushes a trailing line and emits the terminal usage/done events.
    pub fn finish(&mut self) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        if self.finished || self.failed {
            self.buffer.clear();
            return events;
        }
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            self.process_line(&line, &mut events);
        }
        if self.finished || self.failed {
            return events;
        }
        self.flush_tools(&mut events);
        self.emit_usage(&mut events);
        events.push(StreamEvent::Done {
            finish_reason: self.stop_reason.clone(),
        });
        self.finished = true;
        events
    }

    fn process_line(&mut self, line: &[u8], events: &mut Vec<StreamEvent>) -> bool {
        let mut line = line;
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
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            self.fail(
                ProviderError::Decode(format!("decode anthropic SSE event: {data}")),
                events,
            );
            return true;
        };
        self.handle_event(&value, events);
        self.finished || self.failed
    }

    fn handle_event(&mut self, value: &Value, events: &mut Vec<StreamEvent>) {
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match kind {
            "message_start" => {
                if let Some(usage) = value
                    .get("message")
                    .and_then(|message| message.get("usage"))
                {
                    self.read_usage(usage);
                }
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let Some(block) = value.get("content_block") else {
                    return;
                };
                let block_type = block
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match block_type {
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
                        self.tools.insert(
                            index,
                            PendingToolUse {
                                id: id.clone(),
                                name: name.clone(),
                                arguments: String::new(),
                            },
                        );
                        events.push(StreamEvent::ToolCallStart { index, id, name });
                    }
                    "text" => {
                        if let Some(text) = block.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            events.push(StreamEvent::TextDelta(text.to_string()));
                        }
                    }
                    "thinking" => {
                        if let Some(text) = block.get("thinking").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            events.push(StreamEvent::ReasoningDelta(text.to_string()));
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
                let delta_type = delta
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match delta_type {
                    "text_delta" => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            events.push(StreamEvent::TextDelta(text.to_string()));
                        }
                    }
                    "thinking_delta" => {
                        if let Some(text) = delta.get("thinking").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            events.push(StreamEvent::ReasoningDelta(text.to_string()));
                        }
                    }
                    "input_json_delta" => {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                            && !partial.is_empty()
                        {
                            if let Some(tool) = self.tools.get_mut(&index) {
                                tool.arguments.push_str(partial);
                            }
                            events.push(StreamEvent::ToolCallDelta {
                                index,
                                arguments: partial.to_string(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(tool) = self.tools.remove(&index) {
                    events.push(StreamEvent::ToolCallDone {
                        index,
                        id: tool.id,
                        name: tool.name,
                        arguments: tool.arguments,
                    });
                }
            }
            "message_delta" => {
                if let Some(reason) = value
                    .get("delta")
                    .and_then(|delta| delta.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = Some(map_stop_reason(reason));
                }
                if let Some(usage) = value.get("usage") {
                    self.read_usage(usage);
                }
            }
            "message_stop" => {
                self.flush_tools(events);
                self.emit_usage(events);
                events.push(StreamEvent::Done {
                    finish_reason: self.stop_reason.clone(),
                });
                self.finished = true;
            }
            "error" => {
                let message = value
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("anthropic stream error")
                    .to_string();
                self.fail(ProviderError::Stream(message), events);
            }
            _ => {}
        }
    }

    fn read_usage(&mut self, usage: &Value) {
        let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0) as usize;
        let input = field("input_tokens");
        if input > 0 {
            self.usage.input_tokens = input;
        }
        let creation = field("cache_creation_input_tokens");
        if creation > 0 {
            self.usage.cache_creation_input_tokens = creation;
        }
        let read = field("cache_read_input_tokens");
        if read > 0 {
            self.usage.cache_read_input_tokens = read;
        }
        let output = field("output_tokens");
        if output > 0 {
            self.usage.output_tokens = output;
        }
    }

    fn emit_usage(&mut self, events: &mut Vec<StreamEvent>) {
        if self.usage_emitted {
            return;
        }
        if let Some(usage) = self.usage.to_usage() {
            self.usage_emitted = true;
            events.push(StreamEvent::Usage(usage));
        }
    }

    fn flush_tools(&mut self, events: &mut Vec<StreamEvent>) {
        let tools = std::mem::take(&mut self.tools);
        for (index, tool) in tools {
            events.push(StreamEvent::ToolCallDone {
                index,
                id: tool.id,
                name: tool.name,
                arguments: tool.arguments,
            });
        }
    }

    fn fail(&mut self, error: ProviderError, events: &mut Vec<StreamEvent>) {
        events.push(StreamEvent::Error(error));
        self.failed = true;
    }
}

fn map_stop_reason(reason: &str) -> String {
    match reason {
        "end_turn" | "stop_sequence" => "stop".to_string(),
        "max_tokens" => "length".to_string(),
        "tool_use" => "tool_calls".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deepseek::aggregate_events;
    use crate::test_support::{TestRequest, TestResponse, TestServer};
    use crate::types::{ContentPart, FunctionCall, ToolCall, ToolDef};
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SSE_FIXTURE: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":120,\"cache_creation_input_tokens\":20,\"cache_read_input_tokens\":100,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"weigh options\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"get_weather\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"city\\\":\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"Paris\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":42}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    async fn collect(stream: EventStream) -> Vec<StreamEvent> {
        let mut stream = stream;
        let mut events = Vec::new();
        while let Some(event) = stream.recv().await {
            events.push(event);
        }
        events
    }

    #[test]
    fn parses_text_thinking_tool_use_and_cache_usage() {
        let mut parser = AnthropicSseParser::new();
        let mut events = parser.feed(SSE_FIXTURE.as_bytes());
        events.extend(parser.finish());
        assert!(!parser.is_failed());

        let aggregate = aggregate_events(&events);
        assert_eq!(aggregate.reasoning, "weigh options");
        assert_eq!(aggregate.content, "Hello");
        let tool = aggregate.tool_calls.get(&2).expect("tool call");
        assert_eq!(tool.id, "toolu_1");
        assert_eq!(tool.name, "get_weather");
        assert_eq!(tool.arguments, r#"{"city":"Paris"}"#);
        assert_eq!(aggregate.done_count, 1);
        assert_eq!(aggregate.finish_reason.as_deref(), Some("tool_calls"));

        let usage = aggregate.usage.expect("usage");
        // Anthropic's input_tokens excludes cache creation and cache reads.
        assert_eq!(usage.prompt_tokens, 240);
        assert_eq!(usage.completion_tokens, 42);
        assert_eq!(usage.total_tokens, 282);
        assert_eq!(usage.prompt_cache_hit_tokens, 100);
        assert_eq!(usage.prompt_cache_miss_tokens, 140);
    }

    #[test]
    fn parser_handles_split_chunks_without_trailing_newline() {
        let mut parser = AnthropicSseParser::new();
        let mut events = Vec::new();
        for chunk in SSE_FIXTURE.as_bytes().chunks(17) {
            events.extend(parser.feed(chunk));
        }
        events.extend(parser.finish());
        let aggregate = aggregate_events(&events);
        assert_eq!(aggregate.content, "Hello");
        assert_eq!(aggregate.done_count, 1);
    }

    #[test]
    fn serializes_system_tools_and_multimodal_messages() {
        let client = AnthropicClient::new("key", "");
        assert_eq!(client.endpoint(), "https://api.anthropic.com/v1/messages");

        let req = ChatRequest {
            model: "claude-sonnet-4-5".into(),
            messages: vec![
                Message::system("be precise"),
                Message::user("describe").with_parts(vec![
                    ContentPart::text("describe"),
                    ContentPart::image_url("data:image/png;base64,AAAA"),
                    ContentPart::image_url("https://example.com/a.png"),
                ]),
                Message::assistant("calling").with_tool_calls(vec![ToolCall::function(
                    "toolu_9",
                    "lookup",
                    r#"{"q":1}"#,
                )]),
                Message::tool("toolu_9", "result text"),
            ],
            tools: vec![
                ToolDef::new("alpha", "first", json!({"type": "object"})),
                ToolDef::new("zeta", "last", json!({"type": "object"})),
            ],
            max_tokens: 2048,
            ..ChatRequest::default()
        };
        let body = client.build_body(&req).expect("body");
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["max_tokens"], 2048);
        assert_eq!(body["stream"], true);
        assert_eq!(body["system"][0]["text"], "be precise");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(body["tools"][1]["name"], "zeta");
        assert_eq!(body["tools"][1]["cache_control"]["type"], "ephemeral");
        assert!(body["tools"][0].get("cache_control").is_none());

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"][1]["source"]["type"], "base64");
        assert_eq!(
            messages[0]["content"][1]["source"]["media_type"],
            "image/png"
        );
        assert_eq!(messages[0]["content"][2]["source"]["type"], "url");
        assert_eq!(messages[1]["content"][1]["type"], "tool_use");
        assert_eq!(messages[1]["content"][1]["input"]["q"], 1);
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "toolu_9");
    }

    #[tokio::test]
    async fn streams_sse_from_mock_server_with_expected_headers() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let server = TestServer::spawn(move |request: TestRequest| {
            captured.lock().unwrap().push(request);
            TestResponse::sse(SSE_FIXTURE)
        })
        .await;

        let client = AnthropicClient::new("sk-ant-test", format!("{}/v1", server.base_url()));
        let stream = client
            .stream(
                ChatRequest::new("claude-sonnet-4-5", vec![Message::user("hi")]),
                CancellationToken::new(),
            )
            .await
            .expect("stream");
        let events = collect(stream).await;
        let aggregate = aggregate_events(&events);
        assert_eq!(aggregate.content, "Hello");
        assert_eq!(aggregate.reasoning, "weigh options");
        assert_eq!(aggregate.done_count, 1);

        let requests = requests.lock().unwrap();
        let request = requests.first().expect("request recorded");
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/messages");
        assert_eq!(request.header("x-api-key"), Some("sk-ant-test"));
        assert_eq!(request.header("anthropic-version"), Some(ANTHROPIC_VERSION));
        assert_eq!(
            request.header("anthropic-beta"),
            Some(ANTHROPIC_PROMPT_CACHE_BETA)
        );
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["content"][0]["text"], "hi");
    }

    #[tokio::test]
    async fn retries_transient_statuses() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let server = TestServer::spawn(move |_request: TestRequest| {
            let call = counter.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                TestResponse::new(529, "overloaded").header("Retry-After", "0")
            } else {
                TestResponse::sse(SSE_FIXTURE)
            }
        })
        .await;

        let client = AnthropicClient::new("key", server.base_url())
            .with_max_retries(2)
            .with_base_backoff(Duration::from_millis(1));
        let stream = client
            .stream(
                ChatRequest::new("claude-sonnet-4-5", vec![Message::user("hi")]),
                CancellationToken::new(),
            )
            .await
            .expect("stream");
        let events = collect(stream).await;
        assert_eq!(aggregate_events(&events).content, "Hello");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn reports_api_errors_without_retrying_client_errors() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let server = TestServer::spawn(move |_request: TestRequest| {
            counter.fetch_add(1, Ordering::SeqCst);
            TestResponse::new(
                401,
                r#"{"type":"error","error":{"type":"authentication_error","message":"bad key"}}"#,
            )
        })
        .await;

        let client = AnthropicClient::new("key", server.base_url())
            .with_max_retries(3)
            .with_base_backoff(Duration::from_millis(1));
        let error = client
            .stream(
                ChatRequest::new("claude-sonnet-4-5", vec![Message::user("hi")]),
                CancellationToken::new(),
            )
            .await
            .expect_err("must fail");
        match error {
            ProviderError::Api(api) => {
                assert_eq!(api.status_code, 401);
                assert_eq!(api.message, "bad key");
                assert_eq!(api.provider, "anthropic");
                assert!(!api.retryable);
            }
            other => panic!("expected API error, got {other:?}"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn tool_call_with_non_json_arguments_is_preserved() {
        let req = ChatRequest {
            model: "claude".into(),
            messages: vec![Message::assistant("x").with_tool_calls(vec![ToolCall {
                id: "t".into(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "f".into(),
                    arguments: "not json".into(),
                },
            }])],
            ..ChatRequest::default()
        };
        let body = build_messages_body(&req);
        assert_eq!(
            body["messages"][0]["content"][1]["input"]["arguments"],
            "not json"
        );
    }
    #[test]
    fn empty_tool_results_still_produce_a_block() {
        let req = ChatRequest {
            model: "claude".into(),
            messages: vec![
                Message::assistant("").with_tool_calls(vec![ToolCall::function(
                    "toolu_silent",
                    "mkdir",
                    r#"{"path":"/tmp/x"}"#,
                )]),
                Message::tool("toolu_silent", ""),
            ],
            ..ChatRequest::default()
        };
        let body = build_messages_body(&req);
        let messages = body["messages"].as_array().expect("messages");
        let result = &messages[1]["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["tool_use_id"], "toolu_silent");
        assert_eq!(result["content"], "");
    }

    #[test]
    fn bare_anthropic_base_url_normalizes_to_v1_messages() {
        let client = AnthropicClient::new("key", "https://api.anthropic.com");
        assert_eq!(client.endpoint(), "https://api.anthropic.com/v1/messages");
        let client = AnthropicClient::new("key", "https://api.anthropic.com/");
        assert_eq!(client.endpoint(), "https://api.anthropic.com/v1/messages");
        let client = AnthropicClient::new("key", "https://api.anthropic.com/v1/");
        assert_eq!(client.endpoint(), "https://api.anthropic.com/v1/messages");
    }

    #[tokio::test]
    async fn api_error_carries_retry_after_for_rate_limits() {
        let server = TestServer::spawn(|_request: TestRequest| {
            TestResponse::new(429, r#"{"error":{"type":"rate_limit_error"}}"#)
                .header("Retry-After", "30")
        })
        .await;
        let response = reqwest::get(server.base_url()).await.expect("response");
        let client = AnthropicClient::new("key", server.base_url());
        let error = client
            .read_api_error(response, &CancellationToken::new())
            .await;
        assert_eq!(error.status_code, 429);
        assert_eq!(error.retry_after, Some(Duration::from_secs(30)));

        let server = TestServer::spawn(|_request: TestRequest| {
            TestResponse::new(529, r#"{"error":{"type":"overloaded_error"}}"#)
                .header("Retry-After", "12")
        })
        .await;
        let response = reqwest::get(server.base_url()).await.expect("response");
        let client = AnthropicClient::new("key", server.base_url());
        let error = client
            .read_api_error(response, &CancellationToken::new())
            .await;
        assert_eq!(error.retry_after, Some(Duration::from_secs(12)));
    }

    #[tokio::test]
    async fn cancellation_aborts_while_waiting_for_headers() {
        let server = TestServer::spawn(|_request: TestRequest| {
            TestResponse::new(200, "").delay_before_headers(Duration::from_secs(5))
        })
        .await;
        let client = AnthropicClient::new("key", server.base_url());
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_task.cancel();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.stream(
                ChatRequest::new("claude", vec![Message::user("hi")]),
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
        let client = AnthropicClient::new("key", server.base_url());
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_task.cancel();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.stream(
                ChatRequest::new("claude", vec![Message::user("hi")]),
                cancel,
            ),
        )
        .await
        .expect("cancellation must abort the error body read");
        assert_eq!(result.expect_err("cancelled"), ProviderError::Cancelled);
    }

    #[test]
    fn sse_line_limit_is_relative_to_the_current_line() {
        let mut parser = AnthropicSseParser::new();
        let mut line = vec![b':'];
        line.extend(std::iter::repeat_n(b'x', MAX_SSE_LINE_BYTES / 2));
        line.push(b'\n');
        let mut input = Vec::new();
        input.extend_from_slice(&line);
        input.extend_from_slice(&line);
        parser.feed(&input);
        assert!(
            !parser.is_failed(),
            "a short line after a long consumed prefix must not fail"
        );
    }
}
