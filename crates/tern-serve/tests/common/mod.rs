//! Shared helpers for the `tern-serve` integration tests.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, Response, StatusCode, header};
use futures::StreamExt;
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

use tern_agent::{Agent, AgentOptions};
use tern_permission::{Engine, Mode, Policy, WebPolicy};
use tern_provider::{MockProvider, Provider, StreamEvent, Usage};
use tern_serve::{Options, Server};
use tern_session::{Session, SessionMeta, Store};
use tern_tools::{ReadTool, Registry, WriteTool};

/// A fully wired test server plus its agent and provider.
pub struct Env {
    pub server: Server,
    pub agent: Agent,
    pub mock: Arc<MockProvider>,
    pub session: Arc<Session>,
    pub store: Store,
    pub work_dir: PathBuf,
    _work: TempDir,
    _data: TempDir,
}

impl Env {
    pub fn app(&self) -> Router {
        self.server.router()
    }

    pub fn url(&self) -> &'static str {
        "http://localhost"
    }
}

/// Builds an environment with a mock provider, an empty tool registry plus
/// `read`/`write`, and the given password.
pub fn new_env(password: &str) -> Env {
    let work = TempDir::new().expect("work dir");
    let data = TempDir::new().expect("data dir");
    let work_dir = work.path().to_path_buf();
    let store = Store::new(data.path()).expect("session store");
    let session = Arc::new(
        store
            .create(SessionMeta {
                model: "deepseek-flash".to_string(),
                work_dir: work_dir.to_string_lossy().to_string(),
                ..SessionMeta::default()
            })
            .expect("create session"),
    );

    let config = mock_config();
    let permissions = Arc::new(Engine::new(Policy {
        mode: Mode::Ask,
        web: WebPolicy::Ask,
        work_dir: Some(work_dir.clone()),
        ..Policy::default()
    }));
    let registry = Registry::empty();
    registry.register(Arc::new(WriteTool::new()));
    registry.register(Arc::new(ReadTool::new()));
    let mock = Arc::new(MockProvider::new());

    let server = Server::new(Options {
        session: Some(session.clone()),
        store: Some(store.clone()),
        config: Some(config.clone()),
        permissions: Some(permissions.clone()),
        provider: Some(mock.clone() as Arc<dyn Provider>),
        version: "test-version".to_string(),
        work_dir: Some(work_dir.clone()),
        password: password.to_string(),
        auth_enabled: !password.is_empty(),
        ..Options::default()
    });

    let agent = Agent::new(
        server.wire_agent_options(
            AgentOptions::default()
                .with_config(config)
                .with_provider(mock.clone())
                .with_registry(registry)
                .with_permissions(permissions)
                .with_session(session.clone())
                .with_work_dir(work_dir.clone())
                .with_system_prompt("test system prompt"),
        ),
    );
    server.attach_agent(agent.clone());

    Env {
        server,
        agent,
        mock,
        session,
        store,
        work_dir,
        _work: work,
        _data: data,
    }
}

/// Builds a server with no agent, useful for parity/integration endpoints.
pub fn new_plain_server(work_dir: &Path) -> Server {
    Server::new(Options {
        version: "test-version".to_string(),
        work_dir: Some(work_dir.to_path_buf()),
        ..Options::default()
    })
}

pub fn mock_config() -> tern_config::Config {
    tern_config::Config {
        model: "deepseek-flash".to_string(),
        reasoning_effort: "high".to_string(),
        ..tern_config::Config::default()
    }
}

/// Performs an HTTP request against the router.
pub async fn request(
    app: &Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> Response<Body> {
    send(
        app,
        method,
        uri,
        body.map(|value| Body::from(value.to_string())),
        true,
        headers,
    )
    .await
}

/// Performs a raw request, optionally declaring a JSON content type.
pub async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    body: Option<Body>,
    json: bool,
    headers: &[(&str, &str)],
) -> Response<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if body.is_some() && json {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let body = body.unwrap_or_else(Body::empty);
    let request = builder.body(body).expect("request");
    app.clone().oneshot(request).await.expect("response")
}

pub async fn json_body(response: Response<Body>) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

pub async fn text_body(response: Response<Body>) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    String::from_utf8_lossy(&bytes).into_owned()
}

pub fn header_value(response: &Response<Body>, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string()
}

pub fn session_cookie(response: &Response<Body>) -> String {
    let header = header_value(response, "set-cookie");
    header.split(';').next().unwrap_or("").trim().to_string()
}

pub async fn wait_for_idle(app: &Router) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let response = request(app, Method::GET, "/api/status", None, &[]).await;
        let status = response.status();
        assert_eq!(status, StatusCode::OK, "status while waiting");
        let body = json_body(response).await;
        if body["running"] == Value::Bool(false) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "turn never finished: {body}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn wait_for_approval(app: &Router) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let response = request(app, Method::GET, "/api/status", None, &[]).await;
        let body = json_body(response).await;
        if body["pending_approval"]["id"].is_string() {
            return body["pending_approval"].clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for approval: {body}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn wait_for_running(app: &Router) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let response = request(app, Method::GET, "/api/status", None, &[]).await;
        let body = json_body(response).await;
        if body["running"] == Value::Bool(true) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "turn never started: {body}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A parsed SSE frame.
#[derive(Debug, Clone)]
pub struct SseFrame {
    pub event: String,
    pub data: String,
}

/// Reads SSE frames from a response body in the background.
pub struct SseReader {
    rx: tokio::sync::mpsc::UnboundedReceiver<SseFrame>,
}

impl SseReader {
    pub fn spawn(response: Response<Body>) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut stream = response.into_body().into_data_stream();
            let mut buffer = String::new();
            let mut event = String::new();
            let mut data = String::new();
            while let Some(chunk) = stream.next().await {
                let Ok(chunk) = chunk else { break };
                buffer.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(index) = buffer.find('\n') {
                    let line = buffer[..index].trim_end_matches('\r').to_string();
                    buffer.drain(..=index);
                    if line.is_empty() {
                        if !event.is_empty() {
                            let _ = tx.send(SseFrame {
                                event: std::mem::take(&mut event),
                                data: std::mem::take(&mut data),
                            });
                        }
                        event.clear();
                        data.clear();
                        continue;
                    }
                    if let Some(value) = line.strip_prefix("event:") {
                        event = value.trim().to_string();
                    } else if let Some(value) = line.strip_prefix("data:") {
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(value.trim_start());
                    }
                }
            }
        });
        Self { rx }
    }

    pub async fn next(&mut self) -> Option<SseFrame> {
        tokio::time::timeout(Duration::from_secs(10), self.rx.recv())
            .await
            .ok()
            .flatten()
    }

    /// Asserts that the stream closes promptly.
    pub async fn expect_closed(&mut self) {
        let result = tokio::time::timeout(Duration::from_secs(2), self.rx.recv()).await;
        assert!(
            matches!(result, Ok(None)),
            "SSE stream did not close: {result:?}"
        );
    }

    pub async fn wait_for(&mut self, name: &str) -> SseFrame {
        loop {
            let frame = self.next().await.unwrap_or_else(|| {
                panic!("SSE stream closed while waiting for {name}");
            });
            if frame.event == name {
                return frame;
            }
        }
    }
}

/// A simple text turn for the mock provider.
pub fn text_turn(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::Done {
            finish_reason: None,
        },
    ]
}

/// A tool-call turn for the mock provider.
pub fn tool_call_turn(path: &str, content: &str) -> Vec<StreamEvent> {
    let arguments = serde_json::json!({ "path": path, "content": content }).to_string();
    vec![
        StreamEvent::ToolCallStart {
            index: 0,
            id: "call_1".to_string(),
            name: "write".to_string(),
        },
        StreamEvent::ToolCallDelta {
            index: 0,
            arguments: arguments.clone(),
        },
        StreamEvent::ToolCallDone {
            index: 0,
            id: "call_1".to_string(),
            name: "write".to_string(),
            arguments,
        },
        StreamEvent::Done {
            finish_reason: None,
        },
    ]
}

pub fn usage_event() -> StreamEvent {
    StreamEvent::Usage(Usage {
        prompt_tokens: 100,
        completion_tokens: 10,
        total_tokens: 110,
        prompt_cache_hit_tokens: 50,
        prompt_cache_miss_tokens: 50,
        reasoning_tokens: 0,
    })
}
