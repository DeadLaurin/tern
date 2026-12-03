//! MCP (Model Context Protocol) client, manager and configuration loading.
//!
//! The client speaks JSON-RPC 2.0 over a newline-delimited stdio transport or
//! an injected HTTP transport. [`Manager`] owns multiple servers and exposes
//! their tools under stable, deterministic `mcp_<server>_<tool>` names.
//!
//! HTTP transports deliberately require an [`HttpClient`] implementation to be
//! injected (via [`ServerConfig::http_client`] or
//! [`Manager::set_http_client`]). tern injects its SSRF-safe client so an MCP
//! HTTP server can never reach loopback, private or metadata addresses; this
//! crate stays free of an HTTP stack of its own.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::Path;
use std::process::Stdio;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{Mutex, watch};

use crate::duration::{de_opt_duration, format_duration, ser_opt_duration};
use crate::process;

/// JSON-RPC protocol version used on the wire.
pub const JSONRPC_VERSION: &str = "2.0";
/// MCP protocol version requested during `initialize`.
pub const MCP_PROTOCOL: &str = "2024-11-05";
/// Client name reported during `initialize`.
pub const MCP_CLIENT_NAME: &str = "tern";
/// Client version reported during `initialize`.
pub const MCP_CLIENT_VERSION: &str = "1.0.0";
/// Default per-request timeout.
pub const DEFAULT_MCP_TIMEOUT: Duration = Duration::from_secs(30);
/// Namespace prefix used by [`Manager`] for MCP tools.
pub const TOOL_NAME_PREFIX: &str = "mcp_";

/// Transport used to talk to an MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    /// Newline-delimited JSON-RPC over a subprocess's stdio.
    Stdio,
    /// JSON-RPC over HTTP(S) using an injected [`HttpClient`].
    Http,
}

impl Transport {
    /// Returns the configuration name of the transport.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Transport {
    type Err = McpError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "stdio" => Ok(Self::Stdio),
            "http" => Ok(Self::Http),
            other => Err(McpError::Transport(format!(
                "unsupported transport {other:?}"
            ))),
        }
    }
}

/// A JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Error)]
#[error("mcp: rpc error {code}: {message}")]
pub struct RpcError {
    /// Numeric error code.
    pub code: i64,
    /// Human-readable error message.
    pub message: String,
    /// Optional structured error data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Errors returned by the MCP client and manager.
#[derive(Debug, Error)]
pub enum McpError {
    /// A namespaced tool could not be resolved.
    #[error("ext: unknown mcp tool: {0}")]
    UnknownTool(String),
    /// The client was used after [`Client::close`].
    #[error("ext: mcp client closed")]
    ClientClosed,
    /// The transport is unsupported or misconfigured.
    #[error("ext: mcp transport: {0}")]
    Transport(String),
    /// The server returned a JSON-RPC error.
    #[error(transparent)]
    Rpc(#[from] RpcError),
    /// An error attributed to a specific server and method.
    #[error("ext: mcp {server:?} {method}: {source}")]
    Server {
        /// Server name.
        server: String,
        /// JSON-RPC method.
        method: String,
        /// Underlying error.
        #[source]
        source: Box<McpError>,
    },
    /// A server-specific failure.
    #[error("ext: mcp {server:?}: {message}")]
    Message {
        /// Server name.
        server: String,
        /// Failure description.
        message: String,
    },
    /// A request exceeded its timeout.
    #[error("ext: mcp {server:?} {method} timed out after {timeout}")]
    Timeout {
        /// Server name.
        server: String,
        /// JSON-RPC method.
        method: String,
        /// Effective timeout, formatted.
        timeout: String,
    },
    /// Underlying I/O failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// JSON encoding or decoding failure.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl McpError {
    /// Adds server/method context without hiding "closed" or "unknown tool",
    /// which callers match on directly.
    fn context(self, server: &str, method: &str) -> Self {
        match self {
            error @ (Self::ClientClosed | Self::UnknownTool(_)) => error,
            other => Self::Server {
                server: server.to_string(),
                method: method.to_string(),
                source: Box::new(other),
            },
        }
    }

    fn message(server: &str, message: impl Into<String>) -> Self {
        Self::Message {
            server: server.to_string(),
            message: message.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP transport abstraction
// ---------------------------------------------------------------------------

/// An HTTP POST request issued by the MCP HTTP transport.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    /// Absolute request URL.
    pub url: String,
    /// Request headers, including `Content-Type` and `Accept`.
    pub headers: BTreeMap<String, String>,
    /// JSON-RPC request body.
    pub body: Vec<u8>,
}

/// An HTTP response returned by an [`HttpClient`].
#[derive(Debug, Clone)]
pub struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Value of the `Content-Type` header.
    pub content_type: String,
    /// Response body.
    pub body: Vec<u8>,
}

/// Pluggable HTTP client used by the MCP HTTP transport.
///
/// tern injects an SSRF-safe implementation; tests can inject a fake. The
/// client must enforce its own connection/request timeouts.
#[async_trait]
pub trait HttpClient: Send + Sync {
    /// Performs one JSON-RPC POST request.
    async fn post(&self, request: HttpRequest) -> Result<HttpResponse, McpError>;
}

/// Shared handle to an [`HttpClient`].
pub type SharedHttpClient = Arc<dyn HttpClient>;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Describes one MCP server.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Identifies the server; used for tool namespacing.
    pub name: String,
    /// Transport. `None` is inferred from `url`/`command`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<Transport>,
    /// Executable for a stdio server.
    pub command: String,
    /// Arguments for a stdio server.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Additional `KEY=VALUE` environment entries for a stdio server.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// URL for an HTTP server.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// Extra HTTP headers for an HTTP server.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Optional HTTP client for an HTTP server (e.g. an SSRF-safe client).
    #[serde(skip)]
    pub http_client: Option<SharedHttpClient>,
    /// Bounds each request. `None` means [`DEFAULT_MCP_TIMEOUT`].
    #[serde(
        default,
        alias = "timeout_seconds",
        deserialize_with = "de_opt_duration",
        serialize_with = "ser_opt_duration",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout: Option<Duration>,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("name", &self.name)
            .field("transport", &self.transport)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &self.env)
            .field("url", &self.url)
            .field("headers", &self.headers)
            .field("http_client", &self.http_client.is_some())
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl ServerConfig {
    /// Creates a stdio server config.
    pub fn stdio(name: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            transport: Some(Transport::Stdio),
            command: command.into(),
            ..Self::default()
        }
    }

    /// Creates an HTTP server config.
    pub fn http(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            transport: Some(Transport::Http),
            url: url.into(),
            ..Self::default()
        }
    }

    /// Resolves the transport, inferring it from the configured fields.
    pub fn resolved_transport(&self) -> Transport {
        self.transport.unwrap_or(if self.url.is_empty() {
            Transport::Stdio
        } else {
            Transport::Http
        })
    }

    /// Returns the effective per-request timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
            .filter(|timeout| !timeout.is_zero())
            .unwrap_or(DEFAULT_MCP_TIMEOUT)
    }

    /// Returns a copy with defaults applied and the transport resolved.
    pub fn normalized(mut self) -> Self {
        self.transport = Some(self.resolved_transport());
        self.timeout = Some(self.timeout());
        self
    }

    /// Validates the config.
    pub fn validate(&self) -> Result<(), McpError> {
        if self.name.trim().is_empty() {
            return Err(McpError::Transport("server name is required".to_string()));
        }
        match self.resolved_transport() {
            Transport::Stdio => {
                if self.command.trim().is_empty() {
                    return Err(McpError::Transport(format!(
                        "stdio server {:?} requires a command",
                        self.name
                    )));
                }
            }
            Transport::Http => {
                if self.url.trim().is_empty() {
                    return Err(McpError::Transport(format!(
                        "http server {:?} requires a URL",
                        self.name
                    )));
                }
            }
        }
        Ok(())
    }
}

/// A tool advertised by an MCP server.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpTool {
    /// Tool name as reported by the server.
    pub name: String,
    /// Optional description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// JSON schema describing the tool's arguments.
    #[serde(
        rename = "inputSchema",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub input_schema: Option<Value>,
    /// Owning server. [`Manager`] fills this in; direct client calls leave it
    /// empty.
    #[serde(skip)]
    pub server: Option<String>,
}

/// Identifies an MCP server implementation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerInfo {
    /// Implementation name.
    #[serde(default)]
    pub name: String,
    /// Implementation version.
    #[serde(default)]
    pub version: String,
}

/// The MCP `initialize` handshake result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InitializeResult {
    /// Negotiated protocol version.
    #[serde(rename = "protocolVersion", default)]
    pub protocol_version: String,
    /// Server capabilities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Value>,
    /// Server identity.
    #[serde(rename = "serverInfo", default)]
    pub server_info: ServerInfo,
}

/// Returns the stable public name for a tool on a server.
pub fn namespaced_tool(server: &str, tool: &str) -> String {
    format!("{TOOL_NAME_PREFIX}{server}_{tool}")
}

// ---------------------------------------------------------------------------
// JSON-RPC message helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
struct RpcRequest {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

impl RpcRequest {
    fn call(id: u64, method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION,
            id: Some(id),
            method: method.into(),
            params,
        }
    }

    fn notification(method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION,
            id: None,
            method: method.into(),
            params,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct RpcResponse {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<RpcError>,
}

/// Converts a JSON-RPC id to the string form used for matching.
fn response_id_string(id: Option<&Value>) -> String {
    match id {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Decodes a JSON-RPC response body (single object or batch) and returns the
/// response matching `want_id`. Notifications and other ids are skipped.
fn parse_rpc_response(body: &[u8], want_id: &str) -> Result<Option<RpcResponse>, McpError> {
    let trimmed = trim_ascii(body);
    if trimmed.is_empty() {
        return Ok(None);
    }

    let candidates: Vec<RpcResponse> = if trimmed[0] == b'[' {
        let values: Vec<Value> = serde_json::from_slice(trimmed)?;
        values
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<_, _>>()?
    } else {
        vec![serde_json::from_slice(trimmed)?]
    };

    for response in candidates {
        if response.method.is_some() && response.id.is_none() {
            continue; // server notification
        }
        let got = response_id_string(response.id.as_ref());
        if want_id.is_empty() && got.is_empty() {
            continue;
        }
        if !want_id.is_empty() && got != want_id {
            continue;
        }
        return Ok(Some(response));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Transports
// ---------------------------------------------------------------------------

#[async_trait]
trait RpcTransport: Send + Sync {
    async fn call(&self, request: &RpcRequest) -> Result<RpcResponse, McpError>;
    async fn notify(&self, request: &RpcRequest) -> Result<(), McpError>;
    /// Kills the underlying connection/process so a blocked call unblocks.
    fn abort(&self);
    async fn close(&self) -> Result<(), McpError>;
}

const MAX_STDERR_BUFFER: usize = 64 * 1024;
const CLOSE_GRACE: Duration = Duration::from_secs(2);

struct StdioTransport {
    name: String,
    stdin: Mutex<Option<ChildStdin>>,
    stdout: Mutex<BufReader<ChildStdout>>,
    stderr: Arc<Mutex<String>>,
    pid: u32,
    call_lock: Mutex<()>,
    close_lock: Mutex<()>,
    closed: AtomicBool,
    exited: watch::Receiver<bool>,
}

impl StdioTransport {
    async fn spawn(config: &ServerConfig) -> Result<Self, McpError> {
        let mut command = tokio::process::Command::new(&config.command);
        command
            .args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for entry in &config.env {
            if let Some((key, value)) = entry.split_once('=') {
                command.env(key, value);
            }
        }
        // Run the server in its own process group so grandchildren that
        // inherit stdout can be killed alongside it.
        process::set_process_group(&mut command);

        let mut child = command.spawn().map_err(|error| {
            McpError::message(&config.name, format!("start {:?}: {error}", config.command))
        })?;
        let pid = child.id().unwrap_or(0);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::message(&config.name, "stdin pipe unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::message(&config.name, "stdout pipe unavailable"))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| McpError::message(&config.name, "stderr pipe unavailable"))?;

        let stderr = Arc::new(Mutex::new(String::new()));
        let stderr_sink = Arc::clone(&stderr);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr_pipe);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let mut buffer = stderr_sink.lock().await;
                        buffer.push_str(&String::from_utf8_lossy(&line));
                        if buffer.len() > MAX_STDERR_BUFFER {
                            let mut excess = buffer.len() - MAX_STDERR_BUFFER;
                            while excess < buffer.len() && !buffer.is_char_boundary(excess) {
                                excess += 1;
                            }
                            buffer.drain(..excess);
                        }
                    }
                }
            }
        });

        // Reap the child exactly once, in the background, so close and
        // timeouts never race to wait and killed processes are not zombies.
        let (exit_tx, exited) = watch::channel(false);
        tokio::spawn(async move {
            let _ = child.wait().await;
            let _ = exit_tx.send(true);
        });

        Ok(Self {
            name: config.name.clone(),
            stdin: Mutex::new(Some(stdin)),
            stdout: Mutex::new(BufReader::with_capacity(256 * 1024, stdout)),
            stderr,
            pid,
            call_lock: Mutex::new(()),
            close_lock: Mutex::new(()),
            closed: AtomicBool::new(false),
            exited,
        })
    }

    async fn write_request(&self, request: &RpcRequest) -> Result<(), McpError> {
        let mut line = serde_json::to_vec(request)
            .map_err(|error| McpError::message(&self.name, format!("encode request: {error}")))?;
        line.push(b'\n');
        self.write_line(line).await
    }

    async fn write_value(&self, value: &Value) -> Result<(), McpError> {
        let mut line = serde_json::to_vec(value)
            .map_err(|error| McpError::message(&self.name, format!("encode reply: {error}")))?;
        line.push(b'\n');
        self.write_line(line).await
    }

    async fn write_line(&self, line: Vec<u8>) -> Result<(), McpError> {
        let mut guard = self.stdin.lock().await;
        let stdin = guard.as_mut().ok_or(McpError::ClientClosed)?;
        stdin.write_all(&line).await.map_err(|error| {
            McpError::message(
                &self.name,
                format!("write request: {error}{}", self.stderr_suffix_blocking()),
            )
        })?;
        stdin
            .flush()
            .await
            .map_err(|error| McpError::message(&self.name, format!("flush request: {error}")))
    }

    fn stderr_suffix_blocking(&self) -> String {
        // The stderr buffer is only ever appended to in bounded chunks, so a
        // best-effort try-lock is enough for error messages.
        match self.stderr.try_lock() {
            Ok(buffer) => suffix_for(&buffer),
            Err(_) => String::new(),
        }
    }

    async fn stderr_suffix(&self) -> String {
        suffix_for(&self.stderr.lock().await)
    }

    async fn read_line(&self) -> Result<Option<Vec<u8>>, McpError> {
        let mut guard = self.stdout.lock().await;
        let mut line = Vec::new();
        match guard.read_until(b'\n', &mut line).await {
            Ok(0) => Ok(None),
            Ok(_) => Ok(Some(line)),
            Err(error) => Err(McpError::message(
                &self.name,
                format!("read response: {error}{}", self.stderr_suffix().await),
            )),
        }
    }

    /// Parses one line of output. Server-initiated requests get a
    /// method-not-found reply and are skipped; responses to other ids and
    /// notifications are skipped.
    async fn parse_and_handle(
        &self,
        line: &[u8],
        want_id: &str,
    ) -> Result<Option<RpcResponse>, McpError> {
        let Ok(response) = serde_json::from_slice::<RpcResponse>(line) else {
            // Ignore unparsable log lines some servers emit on stdout.
            return Ok(None);
        };
        if response.method.is_some() && response.id.is_some() {
            let reply = json!({
                "jsonrpc": JSONRPC_VERSION,
                "id": response.id,
                "error": { "code": -32601, "message": "method not found" },
            });
            let _ = self.write_value(&reply).await;
            return Ok(None);
        }
        if response_id_string(response.id.as_ref()) != want_id {
            return Ok(None);
        }
        Ok(Some(response))
    }

    async fn wait_exit(&self, timeout: Duration) -> bool {
        let mut receiver = self.exited.clone();
        if *receiver.borrow() {
            return true;
        }
        let wait = async {
            loop {
                if *receiver.borrow() {
                    return;
                }
                if receiver.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::time::timeout(timeout, wait).await.is_ok()
    }
}

fn suffix_for(buffer: &str) -> String {
    let trimmed = buffer.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!(": {trimmed}")
    }
}

#[async_trait]
impl RpcTransport for StdioTransport {
    async fn call(&self, request: &RpcRequest) -> Result<RpcResponse, McpError> {
        let _guard = self.call_lock.lock().await;
        let want_id = request.id.map(|id| id.to_string()).unwrap_or_default();
        self.write_request(request).await?;
        loop {
            let Some(line) = self.read_line().await? else {
                return Err(McpError::message(
                    &self.name,
                    format!("server closed the connection{}", self.stderr_suffix().await),
                ));
            };
            let trimmed: &[u8] = trim_ascii(&line);
            if trimmed.is_empty() {
                continue;
            }
            if let Some(response) = self.parse_and_handle(trimmed, &want_id).await? {
                return Ok(response);
            }
        }
    }

    async fn notify(&self, request: &RpcRequest) -> Result<(), McpError> {
        self.write_request(request).await
    }

    fn abort(&self) {
        process::kill_process_group(self.pid);
    }

    async fn close(&self) -> Result<(), McpError> {
        let _guard = self.close_lock.lock().await;
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        // Closing stdin lets a well-behaved server exit on its own.
        self.stdin.lock().await.take();
        if !self.wait_exit(CLOSE_GRACE).await {
            // Kill the whole process group so descendants holding stdout are
            // terminated too; the reaper then unblocks and reaps the child.
            self.abort();
            let _ = self.wait_exit(CLOSE_GRACE).await;
        }
        Ok(())
    }
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map(|index| index + 1)
        .unwrap_or(start);
    &bytes[start..end]
}

struct HttpTransport {
    config: ServerConfig,
    client: SharedHttpClient,
}

impl HttpTransport {
    fn new(config: &ServerConfig) -> Result<Self, McpError> {
        let client = config.http_client.clone().ok_or_else(|| {
            McpError::Transport(format!(
                "http server {:?} requires an injected HttpClient",
                config.name
            ))
        })?;
        Ok(Self {
            config: config.clone(),
            client,
        })
    }

    async fn post(&self, request: &RpcRequest) -> Result<Vec<u8>, McpError> {
        let body = serde_json::to_vec(request).map_err(|error| {
            McpError::message(&self.config.name, format!("encode request: {error}"))
        })?;
        let mut headers = BTreeMap::new();
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        headers.insert(
            "Accept".to_string(),
            "application/json, text/event-stream".to_string(),
        );
        for (key, value) in &self.config.headers {
            headers.insert(key.clone(), value.clone());
        }
        let response = self
            .client
            .post(HttpRequest {
                url: self.config.url.clone(),
                headers,
                body,
            })
            .await?;
        if !(200..=299).contains(&response.status) {
            let snippet = String::from_utf8_lossy(&response.body);
            let snippet = snippet.trim();
            return Err(McpError::message(
                &self.config.name,
                format!(
                    "HTTP {} from {}: {snippet}",
                    response.status, self.config.url
                ),
            ));
        }
        if response
            .content_type
            .to_ascii_lowercase()
            .contains("text/event-stream")
        {
            return parse_sse(&response.body)
                .map_err(|error| error.context(&self.config.name, "sse"));
        }
        Ok(response.body)
    }
}

/// Returns the data payload of the first `message` event that contains a
/// JSON-RPC response. Notifications are skipped.
fn parse_sse(body: &[u8]) -> Result<Vec<u8>, McpError> {
    let text = String::from_utf8_lossy(body);
    let mut data: Vec<&str> = Vec::new();
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.is_empty() {
            if let Some(payload) = flush_sse_event(&mut data) {
                return Ok(payload);
            }
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    if let Some(payload) = flush_sse_event(&mut data) {
        return Ok(payload);
    }
    Err(McpError::Transport(
        "SSE stream ended without a JSON-RPC response".to_string(),
    ))
}

fn flush_sse_event(data: &mut Vec<&str>) -> Option<Vec<u8>> {
    if data.is_empty() {
        return None;
    }
    let payload = data.join("\n");
    data.clear();
    if payload.is_empty() || payload == "[DONE]" {
        return None;
    }
    let value: Value = serde_json::from_str(&payload).ok()?;
    match value.get("id") {
        Some(id) if !id.is_null() => Some(payload.into_bytes()),
        _ => None,
    }
}

#[async_trait]
impl RpcTransport for HttpTransport {
    async fn call(&self, request: &RpcRequest) -> Result<RpcResponse, McpError> {
        let want_id = request.id.map(|id| id.to_string()).unwrap_or_default();
        let body = self.post(request).await?;
        let response = parse_rpc_response(&body, &want_id)?;
        response.ok_or_else(|| {
            McpError::message(
                &self.config.name,
                format!("no JSON-RPC response for id {want_id}"),
            )
        })
    }

    async fn notify(&self, request: &RpcRequest) -> Result<(), McpError> {
        self.post(request).await?;
        Ok(())
    }

    fn abort(&self) {}

    async fn close(&self) -> Result<(), McpError> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

struct ClientState {
    transport: Option<Arc<dyn RpcTransport>>,
    next_id: u64,
    closed: bool,
    info: Option<InitializeResult>,
    init_done: bool,
}

/// A JSON-RPC 2.0 MCP client bound to one server.
///
/// The transport is created lazily on first use, so constructing a client never
/// spawns a subprocess.
pub struct Client {
    config: ServerConfig,
    state: Mutex<ClientState>,
    init_lock: Mutex<()>,
}

impl Client {
    /// Validates `config` and returns a client.
    pub fn new(config: ServerConfig) -> Result<Self, McpError> {
        let config = config.normalized();
        config.validate()?;
        Ok(Self {
            config,
            state: Mutex::new(ClientState {
                transport: None,
                next_id: 0,
                closed: false,
                info: None,
                init_done: false,
            }),
            init_lock: Mutex::new(()),
        })
    }

    /// Returns the client's normalized server configuration.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// Returns the configured server name.
    pub fn name(&self) -> &str {
        &self.config.name
    }

    /// Returns the server identity learned during [`initialize`](Self::initialize).
    pub async fn server_info(&self) -> Option<ServerInfo> {
        self.state
            .lock()
            .await
            .info
            .as_ref()
            .map(|info| info.server_info.clone())
    }

    /// Reports whether the handshake has completed.
    pub async fn initialized(&self) -> bool {
        self.state.lock().await.init_done
    }

    /// Performs the MCP handshake: the `initialize` request followed by the
    /// `notifications/initialized` notification. Safe to call repeatedly.
    pub async fn initialize(&self) -> Result<(), McpError> {
        let _guard = self.init_lock.lock().await;
        if self.initialized().await {
            return Ok(());
        }
        let params = json!({
            "protocolVersion": MCP_PROTOCOL,
            "capabilities": {},
            "clientInfo": { "name": MCP_CLIENT_NAME, "version": MCP_CLIENT_VERSION },
        });
        let result = self
            .call_impl("initialize", Some(params))
            .await
            .map_err(|error| error.context(&self.config.name, "initialize"))?;
        let info = match result {
            Some(value) => serde_json::from_value(value).map_err(|error| {
                McpError::message(
                    &self.config.name,
                    format!("decode initialize result: {error}"),
                )
            })?,
            None => InitializeResult::default(),
        };
        self.notify_impl("notifications/initialized", None)
            .await
            .map_err(|error| error.context(&self.config.name, "initialized notification"))?;
        let mut state = self.state.lock().await;
        state.info = Some(info);
        state.init_done = true;
        Ok(())
    }

    /// Fetches the server's tools, sorted deterministically by name.
    pub async fn list_tools(&self) -> Result<Vec<McpTool>, McpError> {
        self.initialize().await?;
        let result = self
            .call_impl("tools/list", Some(json!({})))
            .await
            .map_err(|error| error.context(&self.config.name, "tools/list"))?;
        let mut tools = match result {
            Some(value) => {
                #[derive(Deserialize)]
                struct ToolsList {
                    #[serde(default)]
                    tools: Vec<McpTool>,
                }
                serde_json::from_value::<ToolsList>(value)
                    .map_err(|error| {
                        McpError::message(
                            &self.config.name,
                            format!("decode tools/list result: {error}"),
                        )
                    })?
                    .tools
            }
            None => Vec::new(),
        };
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(tools)
    }

    /// Invokes a tool and returns its textual output.
    pub async fn call_tool(&self, name: &str, args: Option<Value>) -> Result<String, McpError> {
        if name.trim().is_empty() {
            return Err(McpError::UnknownTool("empty tool name".to_string()));
        }
        self.initialize().await?;
        #[derive(Serialize)]
        struct CallToolParams<'a> {
            name: &'a str,
            arguments: Value,
        }
        let params = CallToolParams {
            name,
            arguments: args.unwrap_or_else(|| json!({})),
        };
        let params = serde_json::to_value(params).map_err(|error| {
            McpError::message(
                &self.config.name,
                format!("encode tools/call params: {error}"),
            )
        })?;
        let result = self
            .call_impl("tools/call", Some(params))
            .await
            .map_err(|error| error.context(&self.config.name, &format!("tools/call {name:?}")))?;

        #[derive(Deserialize, Default)]
        struct ToolContent {
            #[serde(rename = "type", default)]
            kind: String,
            #[serde(default)]
            text: String,
        }
        #[derive(Deserialize, Default)]
        struct ToolResult {
            #[serde(default)]
            content: Vec<ToolContent>,
            #[serde(rename = "structuredContent", default)]
            structured_content: Option<Value>,
            #[serde(rename = "isError", default)]
            is_error: bool,
        }

        let result = match result {
            Some(value) => serde_json::from_value::<ToolResult>(value).map_err(|error| {
                McpError::message(
                    &self.config.name,
                    format!("decode tools/call result: {error}"),
                )
            })?,
            None => ToolResult::default(),
        };
        let mut output = result
            .content
            .iter()
            .filter(|part| part.kind == "text" || !part.text.is_empty())
            .map(|part| part.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        if output.is_empty()
            && let Some(structured) = result.structured_content
        {
            output = structured.to_string();
        }
        if result.is_error {
            if output.is_empty() {
                output = "tool reported an error".to_string();
            }
            return Err(McpError::message(
                &self.config.name,
                format!("tool {name:?} failed: {output}"),
            ));
        }
        Ok(output)
    }

    /// Sends one JSON-RPC request and returns its raw result.
    pub async fn call(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Option<Value>, McpError> {
        self.call_impl(method, params).await
    }

    /// Releases the transport (and terminates a stdio subprocess). Idempotent.
    pub async fn close(&self) -> Result<(), McpError> {
        let transport = {
            let mut state = self.state.lock().await;
            if state.closed {
                return Ok(());
            }
            state.closed = true;
            state.transport.take()
        };
        match transport {
            Some(transport) => transport.close().await,
            None => Ok(()),
        }
    }

    async fn ensure_transport(&self) -> Result<Arc<dyn RpcTransport>, McpError> {
        let mut state = self.state.lock().await;
        if state.closed {
            return Err(McpError::ClientClosed);
        }
        if let Some(transport) = &state.transport {
            return Ok(Arc::clone(transport));
        }
        let transport: Arc<dyn RpcTransport> = match self.config.resolved_transport() {
            Transport::Stdio => Arc::new(StdioTransport::spawn(&self.config).await?),
            Transport::Http => Arc::new(HttpTransport::new(&self.config)?),
        };
        state.transport = Some(Arc::clone(&transport));
        Ok(transport)
    }

    async fn notify_impl(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        let transport = self.ensure_transport().await?;
        let request = RpcRequest::notification(method, params);
        let timeout = self.config.timeout();
        match tokio::time::timeout(timeout, transport.notify(&request)).await {
            Ok(result) => result,
            Err(_) => {
                transport.abort();
                Err(McpError::Timeout {
                    server: self.config.name.clone(),
                    method: method.to_string(),
                    timeout: format_duration(timeout),
                })
            }
        }
    }

    async fn call_impl(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Option<Value>, McpError> {
        let transport = self.ensure_transport().await?;
        let id = {
            let mut state = self.state.lock().await;
            state.next_id += 1;
            state.next_id
        };
        let request = RpcRequest::call(id, method, params);
        let timeout = self.config.timeout();
        let response = match tokio::time::timeout(timeout, transport.call(&request)).await {
            Ok(result) => result?,
            Err(_) => {
                // Unblock the reader by terminating the connection/process.
                transport.abort();
                return Err(McpError::Timeout {
                    server: self.config.name.clone(),
                    method: method.to_string(),
                    timeout: format_duration(timeout),
                });
            }
        };
        if let Some(error) = response.error {
            return Err(McpError::Rpc(error));
        }
        Ok(response.result)
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

/// State of one configured MCP server, for `/mcp` style inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpStatus {
    /// Server name.
    pub name: String,
    /// Configured transport.
    pub transport: Transport,
    /// Whether the handshake and tool listing succeeded.
    pub connected: bool,
    /// Number of advertised tools.
    pub tool_count: usize,
    /// Advertised tool names, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    /// Last error, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Default)]
struct ManagerState {
    order: Vec<String>,
    configs: HashMap<String, ServerConfig>,
    clients: HashMap<String, Arc<Client>>,
    status: HashMap<String, McpStatus>,
    http_client: Option<SharedHttpClient>,
}

/// Owns multiple MCP servers and exposes their tools under stable,
/// deterministic names.
#[derive(Default)]
pub struct Manager {
    state: RwLock<ManagerState>,
}

impl Manager {
    /// Creates a manager for the given server configs, retaining their order.
    pub fn new(configs: impl IntoIterator<Item = ServerConfig>) -> Self {
        let manager = Self::default();
        for config in configs {
            manager.add_sync(config);
        }
        manager
    }

    fn read_state(&self) -> std::sync::RwLockReadGuard<'_, ManagerState> {
        self.state.read().unwrap_or_else(|error| error.into_inner())
    }

    fn write_state(&self) -> std::sync::RwLockWriteGuard<'_, ManagerState> {
        self.state
            .write()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn add_sync(&self, config: ServerConfig) -> Option<Arc<Client>> {
        let config = config.normalized();
        let name = config.name.clone();
        {
            let mut state = self.write_state();
            let old = state.clients.remove(&name);
            if !state.configs.contains_key(&name) {
                state.order.push(name.clone());
            }
            state.configs.insert(name.clone(), config.clone());
            state.status.insert(
                name.clone(),
                McpStatus {
                    name,
                    transport: config.resolved_transport(),
                    connected: false,
                    tool_count: 0,
                    tools: Vec::new(),
                    error: None,
                },
            );
            old
        }
    }

    /// Registers (or replaces) a server config. Replacing a connected server
    /// closes the previous client.
    pub async fn add(&self, config: ServerConfig) {
        if let Some(old) = self.add_sync(config) {
            let _ = old.close().await;
        }
    }

    /// Sets the HTTP client used for HTTP servers that do not carry their own.
    /// Applies to servers connected after this call.
    pub fn set_http_client(&self, client: Option<SharedHttpClient>) {
        self.write_state().http_client = client;
    }

    /// Returns the client for a connected server.
    pub fn client(&self, server: &str) -> Option<Arc<Client>> {
        self.read_state().clients.get(server).cloned()
    }

    /// Returns the configured server names in registration order.
    pub fn servers(&self) -> Vec<String> {
        self.read_state().order.clone()
    }

    /// Initializes every configured server and caches its tool list. Failures
    /// are recorded in [`status`](Self::status) and returned so one broken
    /// server does not prevent the others from working.
    pub async fn connect(&self) -> Vec<McpError> {
        let (configs, http_client) = {
            let state = self.read_state();
            let configs = state
                .order
                .iter()
                .filter_map(|name| state.configs.get(name).cloned())
                .collect::<Vec<_>>();
            (configs, state.http_client.clone())
        };

        let mut errors = Vec::new();
        for mut config in configs {
            let name = config.name.clone();
            if config.resolved_transport() == Transport::Http && config.http_client.is_none() {
                config.http_client = http_client.clone();
            }

            let existing = self.read_state().clients.get(&name).cloned();
            let client = match existing {
                Some(client) => client,
                None => match Client::new(config.clone()) {
                    Ok(client) => {
                        let client = Arc::new(client);
                        self.write_state()
                            .clients
                            .insert(name.clone(), Arc::clone(&client));
                        client
                    }
                    Err(error) => {
                        self.set_status_error(&name, &error);
                        errors.push(error);
                        continue;
                    }
                },
            };

            if let Err(error) = client.initialize().await {
                self.set_status_error(&name, &error);
                errors.push(error);
                continue;
            }
            let tools = match client.list_tools().await {
                Ok(tools) => tools,
                Err(error) => {
                    let mut status = McpStatus {
                        name: name.clone(),
                        transport: config.resolved_transport(),
                        connected: true,
                        tool_count: 0,
                        tools: Vec::new(),
                        error: None,
                    };
                    status.error = Some(error.to_string());
                    self.set_status(status);
                    errors.push(error);
                    continue;
                }
            };
            self.set_status(McpStatus {
                name,
                transport: config.resolved_transport(),
                connected: true,
                tool_count: tools.len(),
                tools: tool_names(&tools),
                error: None,
            });
        }
        errors
    }

    /// Returns all tools from all servers, namespaced as
    /// `mcp_<server>_<tool>` and sorted by name.
    pub async fn tools(&self) -> (Vec<McpTool>, Vec<McpError>) {
        let (names, clients, skip) = {
            let state = self.read_state();
            let mut names = state.order.clone();
            names.sort();
            let clients = names
                .iter()
                .filter_map(|name| {
                    state
                        .clients
                        .get(name)
                        .map(|client| (name.clone(), Arc::clone(client)))
                })
                .collect::<HashMap<_, _>>();
            // Servers that failed to connect are reported via status; do not
            // retry them (and re-spawn subprocesses) on every call.
            let skip = names
                .iter()
                .filter(|name| {
                    state
                        .status
                        .get(*name)
                        .map(|status| !status.connected && status.error.is_some())
                        .unwrap_or(false)
                })
                .cloned()
                .collect::<Vec<_>>();
            (names, clients, skip)
        };

        let mut output = Vec::new();
        let mut errors = Vec::new();
        for name in names {
            if skip.contains(&name) {
                continue;
            }
            let Some(client) = clients.get(&name) else {
                continue;
            };
            match client.list_tools().await {
                Ok(tools) => {
                    self.set_status_tools(&name, &tools);
                    for mut tool in tools {
                        tool.server = Some(name.clone());
                        tool.name = namespaced_tool(&name, &tool.name);
                        output.push(tool);
                    }
                }
                Err(error) => {
                    self.set_status_error(&name, &error);
                    errors.push(error);
                }
            }
        }
        output.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.server.as_deref().cmp(&b.server.as_deref()))
        });
        (output, errors)
    }

    /// Invokes a namespaced tool. The longest matching server name wins, so
    /// server names may contain underscores.
    pub async fn call_tool(&self, name: &str, args: Option<Value>) -> Result<String, McpError> {
        if !name.starts_with(TOOL_NAME_PREFIX) {
            return Err(McpError::UnknownTool(name.to_string()));
        }
        let (order, clients) = {
            let state = self.read_state();
            (state.order.clone(), state.clients.clone())
        };
        let best = order
            .iter()
            .filter(|server| name.starts_with(&format!("{TOOL_NAME_PREFIX}{server}_")))
            .max_by_key(|server| server.len());
        let Some(server) = best else {
            return Err(McpError::UnknownTool(name.to_string()));
        };
        let Some(client) = clients.get(server) else {
            return Err(McpError::UnknownTool(name.to_string()));
        };
        let prefix = format!("{TOOL_NAME_PREFIX}{server}_");
        let tool = name.strip_prefix(&prefix).unwrap_or_default();
        if tool.is_empty() {
            return Err(McpError::UnknownTool(name.to_string()));
        }
        client.call_tool(tool, args).await
    }

    /// Returns a snapshot of every configured server, sorted by name.
    pub fn status(&self) -> Vec<McpStatus> {
        let state = self.read_state();
        let mut statuses: Vec<McpStatus> = state.status.values().cloned().collect();
        statuses.sort_by(|a, b| a.name.cmp(&b.name));
        statuses
    }

    /// Shuts down all clients, collecting teardown errors.
    pub async fn close(&self) -> Vec<McpError> {
        let clients = {
            let mut state = self.write_state();
            state
                .clients
                .drain()
                .map(|(_, client)| client)
                .collect::<Vec<_>>()
        };
        let mut errors = Vec::new();
        for client in clients {
            if let Err(error) = client.close().await {
                errors.push(error);
            }
        }
        errors
    }

    fn set_status(&self, status: McpStatus) {
        self.write_state()
            .status
            .insert(status.name.clone(), status);
    }

    fn set_status_error(&self, name: &str, error: &McpError) {
        let mut state = self.write_state();
        let transport = state
            .configs
            .get(name)
            .map(ServerConfig::resolved_transport)
            .unwrap_or(Transport::Stdio);
        let status = state
            .status
            .entry(name.to_string())
            .or_insert_with(|| McpStatus {
                name: name.to_string(),
                transport,
                connected: false,
                tool_count: 0,
                tools: Vec::new(),
                error: None,
            });
        status.error = Some(error.to_string());
    }

    fn set_status_tools(&self, name: &str, tools: &[McpTool]) {
        let mut state = self.write_state();
        let status = state
            .status
            .entry(name.to_string())
            .or_insert_with(|| McpStatus {
                name: name.to_string(),
                transport: Transport::Stdio,
                connected: false,
                tool_count: 0,
                tools: Vec::new(),
                error: None,
            });
        status.connected = true;
        status.error = None;
        status.tool_count = tools.len();
        status.tools = tool_names(tools);
    }
}

fn tool_names(tools: &[McpTool]) -> Vec<String> {
    let mut names = tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect::<Vec<_>>();
    names.sort();
    names
}

// ---------------------------------------------------------------------------
// Configuration loading
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct McpFile {
    servers: Vec<ServerConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum McpDocument {
    Wrapped(McpFile),
    List(Vec<ServerConfig>),
}

impl McpDocument {
    fn into_servers(self) -> Vec<ServerConfig> {
        match self {
            Self::Wrapped(file) => file.servers,
            Self::List(servers) => servers,
        }
    }
}

/// Loads MCP servers from the global `mcp.toml` (or `mcp.json`) followed by the
/// project-local `.tern/mcp.toml`. Project-local servers override global ones
/// with the same name while keeping the global ordering stable.
///
/// Project-local configuration can execute code, so it is only read when
/// `trusted` is true.
pub fn load_mcp_configs(
    config_dir: &Path,
    work_dir: Option<&Path>,
    trusted: bool,
) -> (Vec<ServerConfig>, Vec<String>) {
    let mut servers = Vec::new();
    let mut warnings = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for path in crate::config_file_paths(config_dir, work_dir, trusted, "mcp.toml") {
        // Support JSON configuration as `mcp.json` next to `mcp.toml`; the
        // TOML file wins when both exist.
        let path = if path.exists() {
            path
        } else {
            let json = path.with_extension("json");
            if json.exists() { json } else { path }
        };
        let (loaded, warns) = load_mcp_file(&path);
        warnings.extend(warns);
        for config in loaded {
            if let Some(existing) = index.get(&config.name).copied() {
                servers[existing] = config;
            } else {
                index.insert(config.name.clone(), servers.len());
                servers.push(config);
            }
        }
    }
    (servers, warnings)
}

/// Loads MCP servers from one TOML or JSON file. A missing file yields no
/// servers and no warnings.
pub fn load_mcp_file(path: &Path) -> (Vec<ServerConfig>, Vec<String>) {
    let data = match std::fs::read_to_string(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (Vec::new(), Vec::new());
        }
        Err(error) => return (Vec::new(), vec![format!("mcp: {error}")]),
    };
    let is_json = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.eq_ignore_ascii_case("json"))
        .unwrap_or(false);
    let document: McpDocument = if is_json {
        match serde_json::from_str(&data) {
            Ok(document) => document,
            Err(error) => {
                return (
                    Vec::new(),
                    vec![format!("mcp: decode {}: {error}", path.display())],
                );
            }
        }
    } else {
        match toml::from_str(&data) {
            Ok(document) => document,
            Err(error) => {
                return (
                    Vec::new(),
                    vec![format!("mcp: decode {}: {error}", path.display())],
                );
            }
        }
    };

    let mut servers = Vec::new();
    let mut warnings = Vec::new();
    for (index, mut config) in document.into_servers().into_iter().enumerate() {
        config.name = config.name.trim().to_string();
        if config.name.is_empty() {
            warnings.push(format!(
                "mcp: {}: entry {}: server name is required",
                path.display(),
                index + 1
            ));
            continue;
        }
        servers.push(config);
    }
    (servers, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::AtomicUsize;

    use crate::testutil::write_script;

    // -----------------------------------------------------------------------
    // HTTP fakes
    // -----------------------------------------------------------------------

    fn json_response(value: Value) -> HttpResponse {
        HttpResponse {
            status: 200,
            content_type: "application/json".to_string(),
            body: serde_json::to_vec(&value).expect("encode"),
        }
    }

    struct MockServer {
        tools: Vec<String>,
        sse_tool_calls: bool,
        notified: AtomicUsize,
        calls: AtomicUsize,
        last_auth: StdMutex<Option<String>>,
    }

    impl MockServer {
        fn new(tools: &[&str], sse_tool_calls: bool) -> Arc<Self> {
            Arc::new(Self {
                tools: tools.iter().map(|tool| tool.to_string()).collect(),
                sse_tool_calls,
                notified: AtomicUsize::new(0),
                calls: AtomicUsize::new(0),
                last_auth: StdMutex::new(None),
            })
        }
    }

    fn shared(server: &Arc<MockServer>) -> SharedHttpClient {
        let concrete: Arc<MockServer> = Arc::clone(server);
        let client: Arc<dyn HttpClient> = concrete;
        client
    }

    // Implement the trait for the concrete type; callers coerce
    // `Arc<MockServer>` into `Arc<dyn HttpClient>`.
    #[async_trait]
    impl HttpClient for MockServer {
        async fn post(&self, request: HttpRequest) -> Result<HttpResponse, McpError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(auth) = request.headers.get("X-Api-Key") {
                *self.last_auth.lock().expect("auth lock") = Some(auth.clone());
            }
            let request: Value = serde_json::from_slice(&request.body).expect("request is JSON");
            let method = request["method"].as_str().unwrap_or_default();
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            let response = |result: Value| {
                Ok(json_response(json!({
                    "jsonrpc": JSONRPC_VERSION,
                    "id": id.clone(),
                    "result": result,
                })))
            };
            match method {
                "initialize" => response(json!({
                    "protocolVersion": MCP_PROTOCOL,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "httptest-mcp", "version": "9.9.9" },
                })),
                "notifications/initialized" => {
                    self.notified.fetch_add(1, Ordering::SeqCst);
                    Ok(HttpResponse {
                        status: 202,
                        content_type: "application/json".to_string(),
                        body: Vec::new(),
                    })
                }
                "tools/list" => {
                    let tools = self
                        .tools
                        .iter()
                        .map(|name| {
                            json!({
                                "name": name,
                                "description": format!("tool {name}"),
                                "inputSchema": { "type": "object" },
                            })
                        })
                        .collect::<Vec<_>>();
                    response(json!({ "tools": tools }))
                }
                "tools/call" => {
                    let name = request["params"]["name"].as_str().unwrap_or_default();
                    let args = request["params"]["arguments"].clone();
                    let mut result = json!({
                        "content": [{ "type": "text", "text": format!("http:{name}:{args}") }],
                    });
                    if name == "fail" {
                        result["isError"] = json!(true);
                    }
                    if !self.sse_tool_calls {
                        return response(result);
                    }
                    let body = format!(
                        "event: message\ndata: {}\n\nevent: message\ndata: {}\n\n",
                        json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {}}),
                        json!({"jsonrpc": JSONRPC_VERSION, "id": id.clone(), "result": result}),
                    );
                    Ok(HttpResponse {
                        status: 200,
                        content_type: "text/event-stream".to_string(),
                        body: body.into_bytes(),
                    })
                }
                _ => Ok(json_response(json!({
                    "jsonrpc": JSONRPC_VERSION,
                    "id": id.clone(),
                    "error": { "code": -32601, "message": "method not found" },
                }))),
            }
        }
    }

    fn mock_config(name: &str, server: &Arc<MockServer>) -> ServerConfig {
        ServerConfig {
            name: name.to_string(),
            transport: Some(Transport::Http),
            url: format!("http://{name}.test/mcp"),
            http_client: Some(shared(server)),
            timeout: Some(Duration::from_secs(5)),
            ..ServerConfig::default()
        }
    }

    struct StaticClient(HttpResponse);

    #[async_trait]
    impl HttpClient for StaticClient {
        async fn post(&self, _request: HttpRequest) -> Result<HttpResponse, McpError> {
            Ok(self.0.clone())
        }
    }

    // -----------------------------------------------------------------------
    // HTTP client tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn http_client_initializes_lists_and_calls_tools() {
        let server = MockServer::new(&["gamma", "alpha", "beta"], true);
        let config = ServerConfig {
            name: "remote".to_string(),
            transport: Some(Transport::Http),
            url: "http://remote.test/mcp".to_string(),
            headers: BTreeMap::from([("X-Api-Key".to_string(), "secret".to_string())]),
            http_client: Some(shared(&server)),
            timeout: Some(Duration::from_secs(5)),
            ..ServerConfig::default()
        };
        let client = Client::new(config).expect("client");

        client.initialize().await.expect("initialize");
        assert!(client.initialized().await);
        let info = client.server_info().await.expect("server info");
        assert_eq!(info.name, "httptest-mcp");
        assert_eq!(info.version, "9.9.9");
        assert_eq!(server.notified.load(Ordering::SeqCst), 1);
        assert_eq!(
            server.last_auth.lock().expect("auth").as_deref(),
            Some("secret")
        );

        // Initialize is idempotent.
        client.initialize().await.expect("second initialize");
        assert_eq!(server.notified.load(Ordering::SeqCst), 1);

        let tools = client.list_tools().await.expect("tools");
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "beta", "gamma"]
        );
        assert_eq!(tools[0].description, "tool alpha");

        let output = client
            .call_tool("alpha", Some(json!({"n": 1})))
            .await
            .expect("call tool");
        assert_eq!(output, "http:alpha:{\"n\":1}");

        assert!(client.call_tool("fail", None).await.is_err());
        assert!(matches!(
            client.call_tool(" ", None).await,
            Err(McpError::UnknownTool(_))
        ));

        client.close().await.expect("close");
        client.close().await.expect("second close");
        assert!(matches!(
            client.list_tools().await,
            Err(McpError::ClientClosed)
        ));
    }

    #[tokio::test]
    async fn http_client_surfaces_rpc_errors() {
        let server = MockServer::new(&[], false);
        let client = Client::new(mock_config("remote", &server)).expect("client");
        let error = client
            .call("no/such/method", Some(json!({})))
            .await
            .expect_err("rpc error");
        match error {
            McpError::Rpc(rpc) => assert_eq!(rpc.code, -32601),
            other => panic!("expected RPC error, got {other:?}"),
        }
        client.close().await.expect("close");
    }

    #[tokio::test]
    async fn http_status_errors_are_reported() {
        let client = Client::new(ServerConfig {
            name: "remote".to_string(),
            transport: Some(Transport::Http),
            url: "http://remote.test/mcp".to_string(),
            http_client: Some(Arc::new(StaticClient(HttpResponse {
                status: 401,
                content_type: "text/plain".to_string(),
                body: b"nope\n".to_vec(),
            }))),
            timeout: Some(Duration::from_secs(2)),
            ..ServerConfig::default()
        })
        .expect("client");
        let error = client.list_tools().await.expect_err("status error");
        assert!(error.to_string().contains("401"), "{error}");
    }

    #[tokio::test]
    async fn http_transport_requires_a_client() {
        let client = Client::new(ServerConfig {
            name: "remote".to_string(),
            transport: Some(Transport::Http),
            url: "http://remote.test/mcp".to_string(),
            ..ServerConfig::default()
        })
        .expect("client");
        let error = client.initialize().await.expect_err("missing client");
        assert!(error.to_string().contains("HttpClient"), "{error}");
    }

    #[test]
    fn parses_sse_preferring_responses() {
        let body = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";
        let payload = parse_sse(body).expect("payload");
        let value: Value = serde_json::from_slice(&payload).expect("json");
        assert_eq!(value["id"], json!(7));
        assert!(parse_sse(b"data: [DONE]\n\n").is_err());
    }

    // -----------------------------------------------------------------------
    // stdio client tests
    // -----------------------------------------------------------------------

    #[cfg(unix)]
    const STDIO_SERVER: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"helper","version":"1.0.0"}}}\n' "$id"
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"zeta","description":"last"},{"name":"alpha","description":"first"},{"name":"middle","description":"in between"}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      name=$(printf '%s' "$line" | sed -n 's/.*"name":"\([^"]*\)".*/\1/p')
      args=$(printf '%s' "$line" | sed -n 's/.*"arguments":\(.*\),"name":"[^"]*"}}$/\1/p' | sed 's/"/\\"/g')
      if [ "$name" = "fail" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"boom"}],"isError":true}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"stdio:%s:%s"}]}}\n' "$id" "$name" "$args"
      fi
      ;;
    *)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"method not found"}}\n' "$id"
      ;;
  esac
done
"#;

    #[cfg(unix)]
    fn stdio_client(dir: &Path, name: &str) -> Client {
        let script = write_script(dir, "mcp-server.sh", STDIO_SERVER);
        Client::new(ServerConfig {
            name: name.to_string(),
            command: script.to_string_lossy().into_owned(),
            timeout: Some(Duration::from_secs(10)),
            ..ServerConfig::default()
        })
        .expect("client")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_client_lists_and_calls_tools() {
        let dir = tempfile::tempdir().expect("dir");
        let client = stdio_client(dir.path(), "local");

        client.initialize().await.expect("initialize");
        let info = client.server_info().await.expect("info");
        assert_eq!(info.name, "helper");

        let tools = client.list_tools().await.expect("tools");
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "middle", "zeta"]
        );

        let output = client
            .call_tool("middle", Some(json!({"x": 2})))
            .await
            .expect("call");
        assert_eq!(output, "stdio:middle:{\"x\":2}");
        assert!(client.call_tool("fail", None).await.is_err());

        client.close().await.expect("close");
        client.close().await.expect("second close");
    }

    #[tokio::test]
    async fn stdio_client_setup_failure_is_reported() {
        let client = Client::new(ServerConfig {
            name: "broken".to_string(),
            command: "/nonexistent/tern-mcp-server".to_string(),
            timeout: Some(Duration::from_secs(1)),
            ..ServerConfig::default()
        })
        .expect("client");
        assert!(client.initialize().await.is_err());
        let _ = client.close().await;
    }

    #[cfg(unix)]
    #[test]
    fn stdio_timeout_kills_the_process_group() {
        let dir = tempfile::tempdir().expect("dir");
        let script = write_script(
            dir.path(),
            "hold.sh",
            "#!/bin/sh\nsleep 30 &\nexec cat >/dev/null\n",
        );
        let client = Arc::new(
            Client::new(ServerConfig {
                name: "hold".to_string(),
                command: script.to_string_lossy().into_owned(),
                timeout: Some(Duration::from_millis(500)),
                ..ServerConfig::default()
            })
            .expect("client"),
        );

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let started = std::time::Instant::now();
            let error = client.initialize().await.expect_err("timeout");
            assert!(error.to_string().contains("timed out"), "{error}");
            assert!(started.elapsed() < Duration::from_secs(10));
            let close = tokio::time::timeout(Duration::from_secs(5), client.close()).await;
            assert!(close.is_ok(), "close deadlocked after killing the group");
        });
    }

    // -----------------------------------------------------------------------
    // Manager tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn manager_connects_namespaces_and_calls() {
        let alpha = MockServer::new(&["zulu", "alpha"], false);
        let beta = MockServer::new(&["beta_tool"], true);
        let manager = Manager::new([mock_config("beta", &beta), mock_config("alpha_srv", &alpha)]);
        let errors = manager.connect().await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(beta.notified.load(Ordering::SeqCst), 1);

        let status = manager.status();
        assert_eq!(status.len(), 2);
        assert_eq!(status[0].name, "alpha_srv");
        assert_eq!(status[1].name, "beta");
        for status in &status {
            assert!(status.connected, "{status:?}");
            assert!(status.error.is_none());
        }
        assert_eq!(status[0].tool_count, 2);
        assert_eq!(status[1].tool_count, 1);

        let (tools, errors) = manager.tools().await;
        assert!(errors.is_empty(), "{errors:?}");
        let names = tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "mcp_alpha_srv_alpha",
                "mcp_alpha_srv_zulu",
                "mcp_beta_beta_tool"
            ]
        );
        assert!(tools.iter().all(|tool| tool.server.is_some()));

        let output = manager
            .call_tool("mcp_alpha_srv_zulu", Some(json!({"q": "x"})))
            .await
            .expect("call alpha tool");
        assert_eq!(output, "http:zulu:{\"q\":\"x\"}");

        let output = manager
            .call_tool("mcp_beta_beta_tool", None)
            .await
            .expect("call beta tool");
        assert!(output.starts_with("http:beta_tool:"), "{output}");

        assert!(matches!(
            manager.call_tool("alpha", None).await,
            Err(McpError::UnknownTool(_))
        ));
        assert!(matches!(
            manager.call_tool("mcp_unknown_tool", None).await,
            Err(McpError::UnknownTool(_))
        ));

        assert!(manager.close().await.is_empty());
        assert!(manager.close().await.is_empty());
    }

    #[tokio::test]
    async fn manager_reports_partial_failure() {
        let healthy = MockServer::new(&["good"], false);
        let manager = Manager::new([
            ServerConfig::stdio("broken", "/nonexistent/tern-mcp-server"),
            mock_config("ok", &healthy),
        ]);
        let errors = manager.connect().await;
        assert_eq!(errors.len(), 1, "{errors:?}");

        let status = manager.status();
        let broken = status.iter().find(|s| s.name == "broken").expect("broken");
        assert!(!broken.connected);
        assert!(broken.error.is_some());
        let ok = status.iter().find(|s| s.name == "ok").expect("ok");
        assert!(ok.connected);
        assert_eq!(ok.tool_count, 1);

        let (tools, errors) = manager.tools().await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "mcp_ok_good");
        let _ = manager.close().await;
    }

    #[tokio::test]
    async fn manager_without_servers_is_empty() {
        let manager = Manager::new([]);
        assert!(manager.connect().await.is_empty());
        let (tools, errors) = manager.tools().await;
        assert!(tools.is_empty());
        assert!(errors.is_empty());
        assert!(manager.status().is_empty());
        assert!(manager.close().await.is_empty());
    }

    #[tokio::test]
    async fn manager_and_config_use_injected_http_client() {
        let server = MockServer::new(&["echo"], false);
        let manager = Manager::new([ServerConfig {
            name: "remote".to_string(),
            transport: Some(Transport::Http),
            url: "http://remote.test/mcp".to_string(),
            ..ServerConfig::default()
        }]);
        manager.set_http_client(Some(shared(&server)));
        assert!(manager.connect().await.is_empty());
        assert!(server.calls.load(Ordering::SeqCst) > 0);
        let _ = manager.close().await;

        let direct = MockServer::new(&["echo"], false);
        let client = Client::new(mock_config("remote", &direct)).expect("client");
        client.list_tools().await.expect("tools");
        assert!(direct.calls.load(Ordering::SeqCst) > 0);
        let _ = client.close().await;
    }

    // -----------------------------------------------------------------------
    // Protocol and validation tests
    // -----------------------------------------------------------------------

    #[test]
    fn validates_new_clients() {
        assert!(
            Client::new(ServerConfig {
                command: "x".to_string(),
                ..ServerConfig::default()
            })
            .is_err()
        );
        assert!(
            Client::new(ServerConfig {
                name: "a".to_string(),
                transport: Some(Transport::Stdio),
                ..ServerConfig::default()
            })
            .is_err()
        );
        assert!(
            Client::new(ServerConfig {
                name: "a".to_string(),
                transport: Some(Transport::Http),
                ..ServerConfig::default()
            })
            .is_err()
        );
        assert!("carrier-pigeon".parse::<Transport>().is_err());

        let client = Client::new(ServerConfig {
            name: "a".to_string(),
            url: "http://localhost:1".to_string(),
            ..ServerConfig::default()
        })
        .expect("inferred http");
        assert_eq!(client.config().transport, Some(Transport::Http));
        assert_eq!(client.config().timeout, Some(DEFAULT_MCP_TIMEOUT));
    }

    #[test]
    fn namespaces_tool_names() {
        assert_eq!(namespaced_tool("srv", "tool"), "mcp_srv_tool");
    }

    #[test]
    fn parses_batch_responses() {
        let body = br#"[{"jsonrpc":"2.0","method":"notifications/message"},{"jsonrpc":"2.0","id":7,"result":{"ok":true}},{"jsonrpc":"2.0","id":8,"result":{"ok":false}}]"#;
        let response = parse_rpc_response(body, "7")
            .expect("parse")
            .expect("match");
        assert_eq!(response_id_string(response.id.as_ref()), "7");
        assert_eq!(response.result, Some(json!({"ok": true})));
        assert!(parse_rpc_response(body, "9").expect("parse").is_none());
    }

    #[test]
    fn converts_request_ids_to_strings() {
        assert_eq!(response_id_string(Some(&json!(3))), "3");
        assert_eq!(response_id_string(Some(&json!(4))), "4");
        assert_eq!(response_id_string(Some(&json!("abc"))), "abc");
        assert_eq!(response_id_string(Some(&Value::Null)), "");
        assert_eq!(response_id_string(None), "");
    }

    #[test]
    fn loads_mcp_configs_with_trust_gating_and_overrides() {
        let global = tempfile::tempdir().expect("global");
        let work = tempfile::tempdir().expect("work");
        std::fs::write(
            global.path().join("mcp.toml"),
            "[[servers]]\nname = \"global\"\ncommand = \"global-server\"\ntimeout = \"3s\"\n\n[[servers]]\nname = \"shared\"\ncommand = \"global-shared\"\n",
        )
        .expect("write");
        std::fs::create_dir_all(work.path().join(".tern")).expect("mkdir");
        std::fs::write(
            work.path().join(".tern/mcp.toml"),
            "[[servers]]\nname = \"shared\"\ncommand = \"project-shared\"\n\n[[servers]]\nname = \"project\"\ntransport = \"http\"\nurl = \"https://example.test/mcp\"\n",
        )
        .expect("write");

        let (servers, warnings) = load_mcp_configs(global.path(), Some(work.path()), false);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            servers
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            ["global", "shared"]
        );
        assert_eq!(servers[0].timeout, Some(Duration::from_secs(3)));
        assert_eq!(servers[1].command, "global-shared");

        let (servers, warnings) = load_mcp_configs(global.path(), Some(work.path()), true);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            servers
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            ["global", "shared", "project"]
        );
        assert_eq!(servers[1].command, "project-shared");
        assert_eq!(servers[2].resolved_transport(), Transport::Http);
    }

    #[test]
    fn loads_json_config_directory_layout() {
        let global = tempfile::tempdir().expect("global");
        std::fs::write(
            global.path().join("mcp.json"),
            r#"{"servers":[{"name":"json-global","command":"srv","timeout":5}]}"#,
        )
        .expect("write");
        let (servers, warnings) = load_mcp_configs(global.path(), None, false);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "json-global");
        assert_eq!(servers[0].timeout, Some(Duration::from_secs(5)));

        // `mcp.toml` wins when both exist.
        std::fs::write(
            global.path().join("mcp.toml"),
            "[[servers]]\nname = \"toml-global\"\ncommand = \"srv\"\n",
        )
        .expect("write");
        let (servers, _) = load_mcp_configs(global.path(), None, false);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "toml-global");
    }

    #[test]
    fn loads_mcp_json_and_warns_on_broken_entries() {
        let dir = tempfile::tempdir().expect("dir");
        let json = dir.path().join("mcp.json");
        std::fs::write(
            &json,
            r#"{"servers":[{"name":"json-server","transport":"stdio","command":"srv"},{"name":"  ","command":"x"}]}"#,
        )
        .expect("write");
        let (servers, warnings) = load_mcp_file(&json);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "json-server");
        assert_eq!(warnings.len(), 1);

        let broken = dir.path().join("mcp.toml");
        std::fs::write(&broken, "[[servers]\n").expect("write");
        let (servers, warnings) = load_mcp_file(&broken);
        assert!(servers.is_empty());
        assert_eq!(warnings.len(), 1);
    }
}
