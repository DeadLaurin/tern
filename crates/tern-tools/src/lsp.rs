//! Language-server integration: diagnostics, definitions, references, and
//! hover information.
//!
//! No external LSP client crate is used. Servers are spawned with
//! [`tokio::process::Command`] and spoken to through JSON-RPC 2.0 messages
//! framed with `Content-Length` headers, which is all the protocol requires
//! for the handful of requests the tools need.
//!
//! Language servers are optional: when no server binary for a file is
//! installed, [`LspManager::diagnostics`] simply returns an empty list instead
//! of failing the edit that triggered it.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex as AsyncMutex;

use tern_safepath::resolve_workspace_path;

use crate::error::ToolError;
use crate::registry::{TOOL_LSP, Tool, ToolContext, ToolResult};
use crate::sandbox::find_in_path;

/// Timeout used when waiting for a server to publish diagnostics.
pub const DEFAULT_DIAGNOSTICS_TIMEOUT_MS: u64 = 1_500;
/// Timeout used for `initialize` and other code-navigation requests.
const REQUEST_TIMEOUT_MS: u64 = 3_000;
/// Largest accepted `Content-Length` for an incoming message. Anything bigger
/// is rejected before allocating the body buffer.
pub const MAX_LSP_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

// ---------------------------------------------------------------------------
// language detection
// ---------------------------------------------------------------------------

struct LanguageSpec {
    language: &'static str,
    command: &'static str,
    args: &'static [&'static str],
    language_id: &'static str,
    extensions: &'static [&'static str],
}

static RUST: LanguageSpec = LanguageSpec {
    language: "rust",
    command: "rust-analyzer",
    args: &[],
    language_id: "rust",
    extensions: &["rs"],
};

static TYPESCRIPT: LanguageSpec = LanguageSpec {
    language: "typescript",
    command: "typescript-language-server",
    args: &["--stdio"],
    language_id: "typescript",
    extensions: &["ts", "tsx", "js", "jsx", "mjs", "cjs"],
};

static PYRIGHT: LanguageSpec = LanguageSpec {
    language: "python",
    command: "pyright-langserver",
    args: &["--stdio"],
    language_id: "python",
    extensions: &["py"],
};

static RUFF: LanguageSpec = LanguageSpec {
    language: "python",
    command: "ruff",
    args: &["server"],
    language_id: "python",
    extensions: &["py"],
};

static GO: LanguageSpec = LanguageSpec {
    language: "go",
    command: "gopls",
    args: &[],
    language_id: "go",
    extensions: &["go"],
};

/// Candidate servers per language, most preferred first.
const LANGUAGE_GROUPS: &[&[&LanguageSpec]] =
    &[&[&RUST], &[&TYPESCRIPT], &[&PYRIGHT, &RUFF], &[&GO]];

/// Extra directories that never contain first-party sources.
const SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "dist",
    "build",
    "vendor",
    "out",
    ".git",
];

fn group_for_extension(ext: &str) -> Option<&'static [&'static LanguageSpec]> {
    LANGUAGE_GROUPS
        .iter()
        .copied()
        .find(|group| group.iter().any(|spec| spec.extensions.contains(&ext)))
}

/// Returns the preferred server specification for a file extension.
fn primary_spec_for_extension(ext: &str) -> Option<&'static LanguageSpec> {
    group_for_extension(ext).and_then(|group| group.first().copied())
}

fn extension_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
}

fn candidates_for_path(path: &str) -> Vec<&'static LanguageSpec> {
    match extension_of(Path::new(path))
        .as_deref()
        .and_then(group_for_extension)
    {
        Some(group) => group.to_vec(),
        None => Vec::new(),
    }
}

/// Picks the first installed candidate for `path`.
fn choose_spec(path: &str) -> Option<&'static LanguageSpec> {
    candidates_for_path(path)
        .into_iter()
        .find(|spec| find_in_path(spec.command).is_some())
}

/// Walks (a bounded part of) the workspace to find which languages are in use.
fn detect_languages(root: &Path) -> Vec<&'static str> {
    let mut languages: BTreeSet<&'static str> = BTreeSet::new();
    let mut budget = 4_000usize;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if budget == 0 {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if depth < 4 && !SKIP_DIRS.contains(&name.as_ref()) {
                    stack.push((entry.path(), depth + 1));
                }
                continue;
            }
            if let Some(spec) = extension_of(Path::new(name.as_ref()))
                .as_deref()
                .and_then(primary_spec_for_extension)
            {
                languages.insert(spec.language);
            }
        }
    }
    languages.into_iter().collect()
}

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 framing
// ---------------------------------------------------------------------------

/// Encodes `value` as a `Content-Length`-framed JSON-RPC message.
pub(crate) fn frame_message(value: &Value) -> Vec<u8> {
    let body = value.to_string();
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(body.as_bytes());
    out
}

/// Writes one framed message and flushes the writer.
pub(crate) async fn write_message<W>(writer: &mut W, value: &Value) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(&frame_message(value)).await?;
    writer.flush().await
}

/// Reads one framed message. `Ok(None)` reports a clean end of stream.
pub(crate) async fn read_message<R>(reader: &mut R) -> io::Result<Option<Value>>
where
    R: AsyncBufRead + Unpin,
{
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().ok();
        }
    }
    let length = content_length.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "JSON-RPC message without a Content-Length header",
        )
    })?;
    if length > MAX_LSP_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "JSON-RPC message of {length} bytes exceeds the {MAX_LSP_MESSAGE_BYTES} byte limit"
            ),
        ));
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await?;
    let value = serde_json::from_slice(&body)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(Some(value))
}

fn request_message(id: i64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn notification_message(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

// ---------------------------------------------------------------------------
// URIs
// ---------------------------------------------------------------------------

fn is_unreserved(byte: u8) -> bool {
    matches!(byte,
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~')
}

/// Converts a filesystem path into a `file://` URI, percent-encoding bytes that
/// are not URI-unreserved.
pub(crate) fn path_to_uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !text.starts_with('/') {
        out.push('/');
    }
    for byte in text.bytes() {
        if is_unreserved(byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Converts a `file://` URI back into a filesystem path.
pub(crate) fn uri_to_path(uri: &str) -> PathBuf {
    let rest = uri.strip_prefix("file://").unwrap_or(uri);
    let raw = rest.as_bytes();
    let mut decoded = Vec::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        if raw[index] == b'%'
            && let Some(hex) = rest.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            decoded.push(byte);
            index += 3;
            continue;
        }
        decoded.push(raw[index]);
        index += 1;
    }
    PathBuf::from(String::from_utf8_lossy(&decoded).into_owned())
}

fn display_path(work_dir: &Path, absolute: &Path) -> String {
    let base = work_dir
        .canonicalize()
        .unwrap_or_else(|_| work_dir.to_path_buf());
    let path = absolute
        .canonicalize()
        .unwrap_or_else(|_| absolute.to_path_buf());
    match path.strip_prefix(&base) {
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => path.to_string_lossy().replace('\\', "/"),
    }
}

// ---------------------------------------------------------------------------
// diagnostics and statuses
// ---------------------------------------------------------------------------

/// One diagnostic reported by a language server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspDiagnostic {
    /// Path relative to the workspace when possible.
    pub path: String,
    /// One-based line number.
    pub line: u32,
    /// One-based column number.
    pub column: u32,
    /// One of `error`, `warning`, `info`, or `hint`.
    pub severity: String,
    /// Human-readable message.
    pub message: String,
    /// Reporting server or linter name, when provided.
    pub source: String,
}

fn severity_name(value: &Value) -> String {
    match value.as_u64() {
        Some(1) => "error",
        Some(2) => "warning",
        Some(3) => "info",
        Some(4) => "hint",
        _ => "error",
    }
    .to_string()
}

fn parse_diagnostics(work_dir: &Path, uri: &str, payload: Option<&Value>) -> Vec<LspDiagnostic> {
    let path = display_path(work_dir, &uri_to_path(uri));
    let Some(items) = payload.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| LspDiagnostic {
            path: path.clone(),
            line: item["range"]["start"]["line"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(1) as u32,
            column: item["range"]["start"]["character"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(1) as u32,
            severity: severity_name(&item["severity"]),
            message: item["message"].as_str().unwrap_or_default().to_string(),
            source: item["source"].as_str().unwrap_or_default().to_string(),
        })
        .collect()
}

/// State of one language server for this workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspServerStatus {
    /// Language identifier, for example `rust`.
    pub language: String,
    /// Server executable used (or preferred when not installed).
    pub command: String,
    /// Whether a server binary was found in `PATH`.
    pub installed: bool,
    /// Whether a server process is currently running.
    pub running: bool,
    /// Whether the workspace contains files for this language.
    pub detected: bool,
}

// ---------------------------------------------------------------------------
// server handles
// ---------------------------------------------------------------------------

struct ServerHandle {
    spec: &'static LanguageSpec,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    work_dir: PathBuf,
    next_id: i64,
    opened: HashMap<String, u32>,
    diagnostics: HashMap<String, Vec<LspDiagnostic>>,
}

impl ServerHandle {
    async fn initialize(&mut self) -> io::Result<()> {
        let root = self
            .work_dir
            .canonicalize()
            .unwrap_or_else(|_| self.work_dir.clone());
        let root_uri = path_to_uri(&root);
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "tern", "version": env!("CARGO_PKG_VERSION")},
            "rootUri": root_uri.clone(),
            "rootPath": root.display().to_string(),
            "workspaceFolders": [{"uri": root_uri, "name": "workspace"}],
            "capabilities": {
                "textDocument": {
                    "publishDiagnostics": {"relatedInformation": false},
                    "hover": {"contentFormat": ["markdown", "plaintext"]},
                    "definition": {"linkSupport": true},
                    "references": {}
                },
                "workspace": {"workspaceFolders": true}
            }
        });
        self.request("initialize", params)
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;
        self.send_notification("initialized", json!({})).await
    }

    async fn send_notification(&mut self, method: &str, params: Value) -> io::Result<()> {
        let message = notification_message(method, params);
        write_message(&mut self.stdin, &message).await
    }

    async fn reply_null(&mut self, message: &Value) -> Result<(), ToolError> {
        let Some(id) = message.get("id") else {
            return Ok(());
        };
        let reply = json!({"jsonrpc": "2.0", "id": id, "result": Value::Null});
        write_message(&mut self.stdin, &reply)
            .await
            .map_err(|err| ToolError::new(TOOL_LSP, format!("reply to server: {err}")))
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, ToolError> {
        self.next_id += 1;
        let id = self.next_id;
        let message = request_message(id, method, params);
        write_message(&mut self.stdin, &message)
            .await
            .map_err(|err| ToolError::new(TOOL_LSP, format!("send {method}: {err}")))?;
        match tokio::time::timeout(
            Duration::from_millis(REQUEST_TIMEOUT_MS),
            self.read_response(id),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(ToolError::new(
                TOOL_LSP,
                format!("{method} timed out after {REQUEST_TIMEOUT_MS}ms"),
            )),
        }
    }

    async fn read_response(&mut self, id: i64) -> Result<Value, ToolError> {
        loop {
            let message = read_message(&mut self.stdout)
                .await
                .map_err(|err| ToolError::new(TOOL_LSP, format!("read: {err}")))?;
            let Some(message) = message else {
                return Err(ToolError::new(
                    TOOL_LSP,
                    format!("{} closed its output", self.spec.command),
                ));
            };
            let has_method = message.get("method").is_some();
            let has_id = message.get("id").is_some();
            if has_method && has_id {
                // Server-initiated request (configuration, progress): answer
                // with `null` so the server never stalls waiting on us.
                self.reply_null(&message).await?;
                continue;
            }
            if has_id {
                if message.get("id").and_then(Value::as_i64) == Some(id) {
                    if let Some(error) = message.get("error") {
                        return Err(ToolError::new(
                            TOOL_LSP,
                            format!("request {id} failed: {error}"),
                        ));
                    }
                    return Ok(message.get("result").cloned().unwrap_or(Value::Null));
                }
                continue;
            }
            self.record_notification(&message);
        }
    }

    fn record_notification(&mut self, message: &Value) {
        if message.get("method").and_then(Value::as_str) != Some("textDocument/publishDiagnostics")
        {
            return;
        }
        let params = message.get("params").unwrap_or(&Value::Null);
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return;
        };
        let diagnostics = parse_diagnostics(&self.work_dir, uri, params.get("diagnostics"));
        self.diagnostics.insert(uri.to_string(), diagnostics);
    }

    fn cached(&self, uri: &str) -> Vec<LspDiagnostic> {
        if let Some(diagnostics) = self.diagnostics.get(uri) {
            return diagnostics.clone();
        }
        let target = uri_to_path(uri);
        self.diagnostics
            .iter()
            .find(|(key, _)| uri_to_path(key) == target)
            .map(|(_, diagnostics)| diagnostics.clone())
            .unwrap_or_default()
    }

    async fn wait_diagnostics(&mut self, uri: &str) -> Result<Vec<LspDiagnostic>, ToolError> {
        let target = uri_to_path(uri);
        loop {
            let message = read_message(&mut self.stdout)
                .await
                .map_err(|err| ToolError::new(TOOL_LSP, format!("read: {err}")))?;
            let Some(message) = message else {
                return Ok(self.cached(uri));
            };
            let has_id = message.get("id").is_some();
            if message.get("method").is_some() && has_id {
                self.reply_null(&message).await?;
                continue;
            }
            if has_id {
                continue;
            }
            if message.get("method").and_then(Value::as_str)
                == Some("textDocument/publishDiagnostics")
            {
                let params = message.get("params").unwrap_or(&Value::Null);
                if let Some(published) = params.get("uri").and_then(Value::as_str) {
                    let diagnostics =
                        parse_diagnostics(&self.work_dir, published, params.get("diagnostics"));
                    self.diagnostics
                        .insert(published.to_string(), diagnostics.clone());
                    if uri_to_path(published) == target {
                        return Ok(diagnostics);
                    }
                    continue;
                }
            }
            self.record_notification(&message);
        }
    }

    async fn open_or_change(
        &mut self,
        uri: &str,
        language_id: &str,
        text: &str,
    ) -> Result<(), ToolError> {
        if let Some(version) = self.opened.get_mut(uri) {
            *version = version.saturating_add(1);
            let version = *version;
            self.send_notification(
                "textDocument/didChange",
                json!({
                    "textDocument": {"uri": uri, "version": version},
                    "contentChanges": [{"text": text}]
                }),
            )
            .await
        } else {
            self.opened.insert(uri.to_string(), 1);
            self.send_notification(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": language_id,
                        "version": 1,
                        "text": text
                    }
                }),
            )
            .await
        }
        .map_err(|err| ToolError::new(TOOL_LSP, format!("send document: {err}")))
    }
}

async fn spawn_server(spec: &'static LanguageSpec, work_dir: &Path) -> io::Result<ServerHandle> {
    let mut command = Command::new(spec.command);
    command.args(spec.args);
    command.current_dir(work_dir);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("language server has no stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("language server has no stdout"))?;
    let mut handle = ServerHandle {
        spec,
        child,
        stdin,
        stdout: BufReader::new(stdout),
        work_dir: work_dir.to_path_buf(),
        next_id: 0,
        opened: HashMap::new(),
        diagnostics: HashMap::new(),
    };
    handle.initialize().await?;
    Ok(handle)
}

// ---------------------------------------------------------------------------
// manager
// ---------------------------------------------------------------------------

type ServerCell = Arc<AsyncMutex<ServerHandle>>;

/// Owns the language-server processes for one workspace.
///
/// Servers are started lazily on first use and reused afterwards. Dropping the
/// manager kills every child process it spawned.
pub struct LspManager {
    work_dir: PathBuf,
    servers: Mutex<HashMap<&'static str, ServerCell>>,
    shutdown: AtomicBool,
}

impl std::fmt::Debug for LspManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspManager")
            .field("work_dir", &self.work_dir)
            .field("running", &self.running_languages())
            .finish()
    }
}

impl LspManager {
    /// Creates a manager rooted at `work_dir`.
    pub fn new(work_dir: impl Into<PathBuf>) -> Self {
        Self {
            work_dir: work_dir.into(),
            servers: Mutex::new(HashMap::new()),
            shutdown: AtomicBool::new(false),
        }
    }

    /// Returns the workspace root this manager serves.
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    fn lock_servers(&self) -> std::sync::MutexGuard<'_, HashMap<&'static str, ServerCell>> {
        self.servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn running_languages(&self) -> Vec<&'static str> {
        self.lock_servers().keys().copied().collect()
    }

    /// Reports which language servers are detected and running.
    pub fn status(&self) -> Vec<LspServerStatus> {
        let detected = detect_languages(&self.work_dir);
        let running = self.running_languages();
        let mut out = Vec::new();
        for group in LANGUAGE_GROUPS {
            let Some(primary) = group.first().copied() else {
                continue;
            };
            let is_detected = detected.contains(&primary.language);
            let is_running = running.contains(&primary.language);
            if !is_detected && !is_running {
                continue;
            }
            let active = group
                .iter()
                .copied()
                .find(|spec| find_in_path(spec.command).is_some());
            out.push(LspServerStatus {
                language: primary.language.to_string(),
                command: active.unwrap_or(primary).command.to_string(),
                installed: active.is_some(),
                running: is_running,
                detected: is_detected,
            });
        }
        out
    }

    async fn server_for(
        &self,
        spec: &'static LanguageSpec,
    ) -> Result<Option<ServerCell>, ToolError> {
        if self.shutdown.load(Ordering::SeqCst) {
            return Ok(None);
        }
        if let Some(cell) = self.lock_servers().get(spec.language).cloned() {
            return Ok(Some(cell));
        }
        if find_in_path(spec.command).is_none() {
            return Ok(None);
        }
        let handle = match spawn_server(spec, &self.work_dir).await {
            Ok(handle) => handle,
            Err(_) => return Ok(None),
        };
        let cell = Arc::new(AsyncMutex::new(handle));
        let mut servers = self.lock_servers();
        if let Some(existing) = servers.get(spec.language).cloned() {
            return Ok(Some(existing));
        }
        servers.insert(spec.language, Arc::clone(&cell));
        drop(servers);
        if self.shutdown.load(Ordering::SeqCst) {
            self.shutdown_all();
            return Ok(None);
        }
        Ok(Some(cell))
    }

    /// Resolves a tool-supplied path and guarantees it stays inside the
    /// workspace. `lsp` is read-only, so it must never open `../..` or
    /// absolute paths outside `work_dir`.
    fn resolve(&self, rel_path: &str) -> Result<(String, PathBuf), ToolError> {
        let trimmed = rel_path.trim();
        let absolute = resolve_workspace_path(&self.work_dir, trimmed).map_err(|err| {
            ToolError::new(
                TOOL_LSP,
                format!("path {trimmed:?} is not inside the workspace: {err}"),
            )
        })?;
        Ok((display_path(&self.work_dir, &absolute), absolute))
    }

    /// Collects diagnostics for `rel_path` from the matching language server.
    ///
    /// Returns an empty list when no server is installed, the file is missing,
    /// or the server does not answer before `timeout`. This method never fails
    /// because of a missing language server.
    pub async fn diagnostics(
        &self,
        rel_path: &str,
        timeout: Duration,
    ) -> Result<Vec<LspDiagnostic>, ToolError> {
        let (rel, absolute) = self.resolve(rel_path)?;
        let Some(spec) = choose_spec(&rel) else {
            return Ok(Vec::new());
        };
        let Ok(text) = std::fs::read_to_string(&absolute) else {
            return Ok(Vec::new());
        };
        let Some(cell) = self.server_for(spec).await? else {
            return Ok(Vec::new());
        };
        let uri = path_to_uri(&absolute);
        let mut handle = cell.lock().await;
        let language_id = handle.spec.language_id;
        handle.open_or_change(&uri, language_id, &text).await?;
        let waited = tokio::time::timeout(timeout, handle.wait_diagnostics(&uri)).await;
        match waited {
            Ok(result) => result,
            Err(_) => Ok(handle.cached(&uri)),
        }
    }

    async fn position_request(
        &self,
        rel_path: &str,
        line: u32,
        character: u32,
        method: &str,
    ) -> Result<Value, String> {
        let (rel, absolute) = self.resolve(rel_path).map_err(|err| err.to_string())?;
        if choose_spec(&rel).is_none() {
            return Err(format!("no language server available for {rel}"));
        }
        let spec = choose_spec(&rel).ok_or_else(|| format!("no language server for {rel}"))?;
        let cell = self
            .server_for(spec)
            .await
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("no language server available for {rel}"))?;
        let uri = path_to_uri(&absolute);
        let mut handle = cell.lock().await;
        if let Ok(text) = std::fs::read_to_string(&absolute) {
            let language_id = handle.spec.language_id;
            handle
                .open_or_change(&uri, language_id, &text)
                .await
                .map_err(|err| err.to_string())?;
        }
        let params = json!({
            "textDocument": {"uri": uri},
            "position": {
                "line": line.saturating_sub(1),
                "character": character
            }
        });
        handle
            .request(method, params)
            .await
            .map_err(|err| err.to_string())
    }

    /// Returns the definition location(s) for a one-based `line`.
    pub async fn definition(
        &self,
        rel_path: &str,
        line: u32,
        character: u32,
    ) -> Result<String, ToolError> {
        let (rel, _) = self.resolve(rel_path)?;
        match self
            .position_request(&rel, line, character, "textDocument/definition")
            .await
        {
            Ok(value) => {
                let mut locations = Vec::new();
                collect_locations(&value, &self.work_dir, &mut locations);
                if locations.is_empty() {
                    Ok(format!("no definition found for {rel}:{line}:{character}"))
                } else {
                    Ok(locations.join("\n"))
                }
            }
            Err(message) => Ok(message),
        }
    }

    /// Returns the reference locations for a one-based `line`.
    pub async fn references(
        &self,
        rel_path: &str,
        line: u32,
        character: u32,
    ) -> Result<String, ToolError> {
        let (rel, _) = self.resolve(rel_path)?;
        match self
            .position_request(&rel, line, character, "textDocument/references")
            .await
        {
            Ok(value) => {
                let mut locations = Vec::new();
                collect_locations(&value, &self.work_dir, &mut locations);
                if locations.is_empty() {
                    Ok(format!("no references found for {rel}:{line}:{character}"))
                } else {
                    Ok(locations.join("\n"))
                }
            }
            Err(message) => Ok(message),
        }
    }

    /// Returns hover text for a one-based `line`.
    pub async fn hover(
        &self,
        rel_path: &str,
        line: u32,
        character: u32,
    ) -> Result<String, ToolError> {
        let (rel, _) = self.resolve(rel_path)?;
        match self
            .position_request(&rel, line, character, "textDocument/hover")
            .await
        {
            Ok(value) => {
                let text = hover_text(value.get("contents").unwrap_or(&Value::Null));
                if text.trim().is_empty() {
                    Ok(format!("no hover information for {rel}:{line}:{character}"))
                } else {
                    Ok(text)
                }
            }
            Err(message) => Ok(message),
        }
    }

    /// Formats diagnostics as `path:line:column: severity: message (source)`.
    pub fn format_diagnostics(diagnostics: &[LspDiagnostic]) -> String {
        if diagnostics.is_empty() {
            return "no diagnostics".to_string();
        }
        diagnostics
            .iter()
            .map(|diagnostic| {
                let source = if diagnostic.source.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", diagnostic.source)
                };
                format!(
                    "{}:{}:{}: {}: {}{}",
                    diagnostic.path,
                    diagnostic.line,
                    diagnostic.column,
                    diagnostic.severity,
                    diagnostic.message,
                    source
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Kills every language-server process this manager spawned.
    pub fn shutdown_all(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let mut servers = self.lock_servers();
        for cell in servers.values() {
            if let Ok(mut handle) = cell.try_lock() {
                let _ = handle.child.start_kill();
            }
        }
        // Dropping the children also kills them (`kill_on_drop`), which covers
        // servers busy in another task.
        servers.clear();
    }
}

impl Drop for LspManager {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

fn collect_locations(value: &Value, work_dir: &Path, out: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_locations(item, work_dir, out);
            }
        }
        Value::Object(map) => {
            let uri = map
                .get("uri")
                .or_else(|| map.get("targetUri"))
                .and_then(Value::as_str);
            let Some(uri) = uri else {
                return;
            };
            let path = display_path(work_dir, &uri_to_path(uri));
            let range = map
                .get("range")
                .or_else(|| map.get("targetSelectionRange"))
                .or_else(|| map.get("targetRange"));
            let location = match range {
                Some(range) => format!(
                    "{path}:{}:{}",
                    range["start"]["line"]
                        .as_u64()
                        .unwrap_or(0)
                        .saturating_add(1),
                    range["start"]["character"]
                        .as_u64()
                        .unwrap_or(0)
                        .saturating_add(1)
                ),
                None => path,
            };
            if !out.contains(&location) {
                out.push(location);
            }
        }
        _ => {}
    }
}

fn hover_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(hover_text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        Value::Object(map) => match map.get("value").and_then(Value::as_str) {
            Some(text) => text.to_string(),
            None => value.to_string(),
        },
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// the lsp tool
// ---------------------------------------------------------------------------

/// Exposes diagnostics and code navigation through the `lsp` tool.
pub struct LspTool {
    lsp: Arc<LspManager>,
}

impl LspTool {
    /// Returns an lsp tool backed by `lsp`.
    pub fn new(lsp: Arc<LspManager>) -> Self {
        Self { lsp }
    }

    /// Returns the manager behind this tool.
    pub fn manager(&self) -> Arc<LspManager> {
        Arc::clone(&self.lsp)
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["diagnostics", "definition", "references", "hover", "status"],
                    "description": "diagnostics lists compiler/linter problems for a file; definition, references, and hover answer code-navigation queries; status lists detected language servers."
                },
                "path": {"type": "string", "description": "File path relative to the workspace. Required for every action except status."},
                "line": {"type": "integer", "minimum": 1, "description": "One-based line number for definition, references, and hover."},
                "character": {"type": "integer", "minimum": 0, "description": "Zero-based column number for definition, references, and hover."}
            },
            "additionalProperties": false
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LspArgs {
    #[serde(default)]
    action: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    character: Option<u32>,
}

fn format_status(statuses: &[LspServerStatus]) -> String {
    if statuses.is_empty() {
        return "no language servers detected for this workspace".to_string();
    }
    statuses
        .iter()
        .map(|status| {
            let state = match (status.installed, status.running) {
                (true, true) => "installed, running",
                (true, false) => "installed",
                (false, _) => "not installed",
            };
            format!("{}: {} ({state})", status.language, status.command)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[async_trait]
impl Tool for LspTool {
    fn name(&self) -> &'static str {
        TOOL_LSP
    }

    fn description(&self) -> &'static str {
        "Query language servers for diagnostics, definitions, references, and hover information. Use action=diagnostics to list errors and warnings for a file, or action=status to see which language servers are available. Returns an empty result instead of failing when no language server is installed."
    }

    fn parameters_schema(&self) -> Value {
        Self::schema()
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled(TOOL_LSP)?;
        let args: LspArgs = crate::files::parse_args(TOOL_LSP, &args)?;
        let path = args.path.trim().to_string();
        let action = match args.action.trim() {
            "" if path.is_empty() => "status",
            "" => "diagnostics",
            other => other,
        };
        let line = args.line.unwrap_or(1).max(1);
        let character = args.character.unwrap_or(0);

        match action {
            "status" => {
                let statuses = self.lsp.status();
                Ok(ToolResult::new(ctx.truncate(&format_status(&statuses)))
                    .with_metadata("servers", json!(statuses)))
            }
            "diagnostics" => {
                if path.is_empty() {
                    return Err(ToolError::new(
                        TOOL_LSP,
                        "action \"diagnostics\" requires \"path\"",
                    ));
                }
                let diagnostics = self
                    .lsp
                    .diagnostics(&path, Duration::from_millis(DEFAULT_DIAGNOSTICS_TIMEOUT_MS))
                    .await?;
                let message = if diagnostics.is_empty() {
                    format!("no diagnostics for {path}")
                } else {
                    LspManager::format_diagnostics(&diagnostics)
                };
                Ok(ToolResult::new(ctx.truncate(&message))
                    .with_metadata("path", json!(path))
                    .with_metadata("count", json!(diagnostics.len()))
                    .with_metadata("diagnostics", json!(diagnostics)))
            }
            "definition" => {
                if path.is_empty() {
                    return Err(ToolError::new(
                        TOOL_LSP,
                        "action \"definition\" requires \"path\"",
                    ));
                }
                let text = self.lsp.definition(&path, line, character).await?;
                Ok(ToolResult::new(ctx.truncate(&text))
                    .with_metadata("path", json!(path))
                    .with_metadata("line", json!(line)))
            }
            "references" => {
                if path.is_empty() {
                    return Err(ToolError::new(
                        TOOL_LSP,
                        "action \"references\" requires \"path\"",
                    ));
                }
                let text = self.lsp.references(&path, line, character).await?;
                Ok(ToolResult::new(ctx.truncate(&text))
                    .with_metadata("path", json!(path))
                    .with_metadata("line", json!(line)))
            }
            "hover" => {
                if path.is_empty() {
                    return Err(ToolError::new(
                        TOOL_LSP,
                        "action \"hover\" requires \"path\"",
                    ));
                }
                let text = self.lsp.hover(&path, line, character).await?;
                Ok(ToolResult::new(ctx.truncate(&text))
                    .with_metadata("path", json!(path))
                    .with_metadata("line", json!(line)))
            }
            other => Err(ToolError::new(
                TOOL_LSP,
                format!(
                    "unknown action {other:?} (want diagnostics, definition, references, hover, or status)"
                ),
            )),
        }
    }

    async fn shutdown(&self) -> Result<(), ToolError> {
        self.lsp.shutdown_all();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use serde_json::json;

    use super::*;
    use crate::registry::builtin_tools;
    use crate::test_support::{ctx_for, run_tool, workspace, write_file};

    #[tokio::test]
    async fn framing_roundtrips_through_a_reader() {
        let first = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
        let second = json!({"jsonrpc": "2.0", "method": "initialized", "params": {}});
        let mut bytes = frame_message(&first);
        bytes.extend_from_slice(&frame_message(&second));

        let mut reader = BufReader::new(Cursor::new(bytes));
        let decoded = read_message(&mut reader).await.unwrap().unwrap();
        assert_eq!(decoded, first);
        let decoded = read_message(&mut reader).await.unwrap().unwrap();
        assert_eq!(decoded, second);
        assert!(read_message(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn framing_rejects_missing_content_length() {
        let raw = b"X-Other: 1\r\n\r\n{}";
        let mut reader = BufReader::new(Cursor::new(raw.to_vec()));
        let err = read_message(&mut reader).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn framing_rejects_oversized_content_length() {
        let raw = format!("Content-Length: {}\r\n\r\n", MAX_LSP_MESSAGE_BYTES + 1);
        let mut reader = BufReader::new(Cursor::new(raw.into_bytes()));
        let err = read_message(&mut reader).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("byte limit"), "{err}");

        // A length far beyond any plausible message must not be allocated.
        let raw = format!("Content-Length: {}\r\n\r\n", usize::MAX);
        let mut reader = BufReader::new(Cursor::new(raw.into_bytes()));
        let err = read_message(&mut reader).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn framing_accepts_messages_at_the_limit_header_stage() {
        // The header alone is accepted; the body read then hits EOF instead of
        // being rejected as oversized.
        let raw = format!("Content-Length: {MAX_LSP_MESSAGE_BYTES}\r\n\r\n");
        let mut reader = BufReader::new(Cursor::new(raw.into_bytes()));
        let err = read_message(&mut reader).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn framing_rejects_malformed_body() {
        let raw = b"Content-Length: 3\r\n\r\nnope";
        let mut reader = BufReader::new(Cursor::new(raw.to_vec()));
        let err = read_message(&mut reader).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn write_message_emits_content_length_frames() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let message = json!({"jsonrpc": "2.0", "method": "test", "params": null});
        write_message(&mut client, &message).await.unwrap();
        let mut reader = BufReader::new(&mut server);
        let decoded = read_message(&mut reader).await.unwrap().unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn uri_roundtrip_encodes_special_characters() {
        let uri = path_to_uri(Path::new("/tmp/a b/c#d.rs"));
        assert_eq!(uri, "file:///tmp/a%20b/c%23d.rs");
        assert_eq!(uri_to_path(&uri), PathBuf::from("/tmp/a b/c#d.rs"));
        assert_eq!(
            uri_to_path("file:///tmp/plain.rs"),
            PathBuf::from("/tmp/plain.rs")
        );
    }

    #[test]
    fn extension_detection_prefers_known_servers() {
        assert_eq!(
            primary_spec_for_extension("rs").map(|spec| spec.command),
            Some("rust-analyzer")
        );
        assert_eq!(
            primary_spec_for_extension("tsx").map(|spec| spec.command),
            Some("typescript-language-server")
        );
        assert_eq!(
            candidates_for_path("main.py")
                .iter()
                .map(|spec| spec.command)
                .collect::<Vec<_>>(),
            vec!["pyright-langserver", "ruff"]
        );
        assert!(primary_spec_for_extension("txt").is_none());
        assert!(choose_spec("notes.txt").is_none());
    }

    #[test]
    fn detects_workspace_languages() {
        let dir = workspace();
        write_file(&dir.path().join("src/main.rs"), "fn main() {}");
        write_file(&dir.path().join("web/app.ts"), "export {};\n");
        write_file(&dir.path().join("script.py"), "print(1)\n");
        let mut detected = detect_languages(dir.path());
        detected.sort_unstable();
        assert_eq!(detected, vec!["python", "rust", "typescript"]);
    }

    #[test]
    fn status_reports_detected_languages() {
        let dir = workspace();
        write_file(&dir.path().join("src/lib.rs"), "");
        let manager = LspManager::new(dir.path());
        let statuses = manager.status();
        let rust = statuses
            .iter()
            .find(|status| status.language == "rust")
            .expect("rust status");
        assert_eq!(rust.command, "rust-analyzer");
        assert!(rust.detected);
        assert!(!rust.running);
        assert!(statuses.iter().all(|status| status.language != "go"));
        let text = format_status(&statuses);
        assert!(text.contains("rust: rust-analyzer"), "{text}");
    }

    #[test]
    fn empty_workspace_has_no_servers() {
        let dir = workspace();
        let manager = LspManager::new(dir.path());
        assert!(manager.status().is_empty());
        assert_eq!(
            format_status(&[]),
            "no language servers detected for this workspace"
        );
    }

    #[tokio::test]
    async fn diagnostics_without_a_server_are_empty() {
        let dir = workspace();
        write_file(&dir.path().join("notes.txt"), "hello\n");
        let manager = LspManager::new(dir.path());
        let diagnostics = manager
            .diagnostics("notes.txt", Duration::from_millis(50))
            .await
            .unwrap();
        assert!(diagnostics.is_empty());

        // A missing file is equally harmless.
        let diagnostics = manager
            .diagnostics("missing.txt", Duration::from_millis(50))
            .await
            .unwrap();
        assert!(diagnostics.is_empty());
    }

    #[tokio::test]
    async fn diagnostics_skip_missing_go_server() {
        if find_in_path("gopls").is_some() {
            return;
        }
        let dir = workspace();
        write_file(&dir.path().join("main.go"), "package main\n");
        let manager = LspManager::new(dir.path());
        let diagnostics = manager
            .diagnostics("main.go", Duration::from_millis(100))
            .await
            .unwrap();
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn format_diagnostics_includes_location_and_source() {
        let diagnostics = vec![
            LspDiagnostic {
                path: "src/main.rs".to_string(),
                line: 3,
                column: 5,
                severity: "error".to_string(),
                message: "cannot find value `x`".to_string(),
                source: "rust-analyzer".to_string(),
            },
            LspDiagnostic {
                path: "src/main.rs".to_string(),
                line: 9,
                column: 1,
                severity: "warning".to_string(),
                message: "unused import".to_string(),
                source: String::new(),
            },
        ];
        let text = LspManager::format_diagnostics(&diagnostics);
        assert_eq!(
            text,
            "src/main.rs:3:5: error: cannot find value `x` (rust-analyzer)\nsrc/main.rs:9:1: warning: unused import"
        );
        assert_eq!(LspManager::format_diagnostics(&[]), "no diagnostics");
    }

    #[test]
    fn parses_publish_diagnostics_payload() {
        let payload = json!([
            {
                "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 5}},
                "severity": 1,
                "message": "boom",
                "source": "rust-analyzer"
            },
            {
                "range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 1}},
                "message": "no severity"
            }
        ]);
        let diagnostics = parse_diagnostics(
            Path::new("/tmp/ws"),
            "file:///tmp/ws/src/main.rs",
            Some(&payload),
        );
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].path, "src/main.rs");
        assert_eq!(diagnostics[0].line, 1);
        assert_eq!(diagnostics[0].column, 5);
        assert_eq!(diagnostics[0].severity, "error");
        assert_eq!(diagnostics[0].message, "boom");
        assert_eq!(diagnostics[0].source, "rust-analyzer");
        assert_eq!(diagnostics[1].line, 3);
        assert_eq!(diagnostics[1].severity, "error");
    }

    #[test]
    fn location_and_hover_rendering() {
        let value = json!([
            {"uri": "file:///tmp/ws/src/a.rs", "range": {"start": {"line": 4, "character": 2}}},
            {"targetUri": "file:///tmp/ws/src/b.rs", "targetSelectionRange": {"start": {"line": 0, "character": 0}}}
        ]);
        let mut out = Vec::new();
        collect_locations(&value, Path::new("/tmp/ws"), &mut out);
        assert_eq!(out, vec!["src/a.rs:5:3", "src/b.rs:1:1"]);

        assert_eq!(hover_text(&json!("plain")), "plain");
        assert_eq!(
            hover_text(&json!({"kind": "markdown", "value": "**doc**"})),
            "**doc**"
        );
        assert_eq!(hover_text(&Value::Null), "");
        assert_eq!(hover_text(&json!(["a", {"value": "b"}])), "a\n\nb");
    }

    #[test]
    fn tool_schema_and_read_only_flags() {
        let manager = Arc::new(LspManager::new("."));
        let tool = LspTool::new(Arc::clone(&manager));
        assert_eq!(tool.name(), TOOL_LSP);
        assert!(tool.is_read_only());
        let schema = tool.parameters_schema();
        assert_eq!(schema["type"], json!("object"));
        assert_eq!(schema["additionalProperties"], json!(false));
        let actions: Vec<&str> = schema["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            actions,
            vec!["diagnostics", "definition", "references", "hover", "status"]
        );
        assert!(std::ptr::eq(
            Arc::as_ptr(&tool.manager()),
            Arc::as_ptr(&manager)
        ));
    }

    #[tokio::test]
    async fn tool_status_action_reports_workspace() {
        let dir = workspace();
        write_file(&dir.path().join("main.rs"), "fn main() {}");
        let ctx = ctx_for(dir.path());
        let manager = Arc::new(LspManager::new(dir.path()));
        let tool = LspTool::new(Arc::clone(&manager));

        let result = run_tool(&tool, &ctx, json!({"action": "status"}))
            .await
            .unwrap();
        assert!(result.output.contains("rust"), "{}", result.output);
        assert_eq!(result.metadata["servers"][0]["language"], json!("rust"));

        let result = run_tool(&tool, &ctx, json!({})).await.unwrap();
        assert!(result.output.contains("rust"), "{}", result.output);

        let result = run_tool(
            &tool,
            &ctx,
            json!({"action": "diagnostics", "path": "notes.txt"}),
        )
        .await
        .unwrap();
        assert!(
            result.output.contains("no diagnostics"),
            "{}",
            result.output
        );

        assert!(
            run_tool(&tool, &ctx, json!({"action": "diagnostics"}))
                .await
                .is_err()
        );
        assert!(
            run_tool(&tool, &ctx, json!({"action": "bogus"}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn lsp_tool_rejects_paths_outside_the_workspace() {
        let dir = workspace();
        write_file(&dir.path().join("main.rs"), "fn main() {}");
        let ctx = ctx_for(dir.path());
        let manager = Arc::new(LspManager::new(dir.path()));
        let tool = LspTool::new(manager);

        for path in ["../../../etc/passwd", "/etc/passwd"] {
            let err = run_tool(&tool, &ctx, json!({"action": "diagnostics", "path": path}))
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("not inside the workspace"),
                "{path}: {err}"
            );

            let err = run_tool(
                &tool,
                &ctx,
                json!({"action": "definition", "path": path, "line": 1}),
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("not inside the workspace"),
                "{path}: {err}"
            );
        }
    }

    #[test]
    fn lsp_tool_is_not_a_default_builtin() {
        let names: Vec<&str> = builtin_tools().iter().map(|tool| tool.name()).collect();
        assert!(!names.contains(&TOOL_LSP));
    }
}
