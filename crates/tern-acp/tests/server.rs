//! End-to-end tests for the ACP server, ported from Go's `internal/acp`.
//!
//! The harness mirrors `acp_test.go`: an in-memory duplex pipe replaces stdio,
//! a background task drains newline-delimited JSON, and `wait` buffers
//! notifications while auto-approving server-initiated permission requests.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use tern_acp::{Options, PROTOCOL_VERSION, Server};
use tern_agent::{Agent, AgentOptions, WebFetchTool};
use tern_permission::{Engine, Mode, Policy, WebPolicy};
use tern_provider::{
    ChatRequest, DEFAULT_CONTEXT_WINDOW, EventStream, MockProvider, ModelCapabilities, Provider,
    ProviderError, StreamEvent, Usage, default_model_capabilities,
};
use tern_session::{Session, SessionMeta, Store};

// ---------------------------------------------------------------------------
// Test harness
// ---------------------------------------------------------------------------

struct TestRuntime {
    server: Server,
    agent: Agent,
    session: Arc<Session>,
    work_dir: PathBuf,
    _store: Store,
    _temp: TempDir,
}

fn new_runtime_with(provider: Arc<dyn Provider>, mode: Mode, web: WebPolicy) -> TestRuntime {
    let temp = TempDir::new().expect("temp dir");
    let work_dir = temp.path().join("work");
    std::fs::create_dir_all(&work_dir).expect("work dir");

    let store = Store::new(temp.path()).expect("new store");
    let session = Arc::new(
        store
            .create(SessionMeta {
                model: "deepseek-flash".to_string(),
                work_dir: work_dir.to_string_lossy().to_string(),
                ..SessionMeta::default()
            })
            .expect("create session"),
    );

    let permissions = Arc::new(Engine::new(Policy {
        mode,
        web,
        work_dir: Some(work_dir.clone()),
        ..Policy::default()
    }));

    let server = Server::new(
        Options::new()
            .with_version("test-version")
            .with_work_dir(&work_dir)
            .with_permissions(Arc::clone(&permissions))
            .with_session(Arc::clone(&session))
            .with_session_store(store.clone())
            .with_provider(Arc::clone(&provider)),
    );
    let (on_event, on_approve) = server.handlers();

    // `tern-agent` re-exports the built-in tools and registry helpers, so the
    // tests need no direct `tern-tools` dependency.
    let options = AgentOptions::default()
        .with_provider(provider)
        .with_permissions(permissions)
        .with_session(Arc::clone(&session))
        .with_work_dir(&work_dir)
        .with_on_event(on_event)
        .with_on_approve(on_approve);
    tern_agent::register_skill_tool(&options.registry, &work_dir);
    options
        .registry
        .register(Arc::new(WebFetchTool::new(Default::default())));
    let agent = Agent::new(options);
    server.attach_agent(agent.clone());

    TestRuntime {
        server,
        agent,
        session,
        work_dir,
        _store: store,
        _temp: temp,
    }
}

fn new_runtime(provider: Arc<dyn Provider>) -> TestRuntime {
    new_runtime_with(provider, Mode::Yolo, WebPolicy::Allow)
}

struct TestClient {
    input: DuplexStream,
    messages: mpsc::UnboundedReceiver<Value>,
    notifications: Vec<Value>,
    requests: Vec<Value>,
    next: i64,
    approve_option: String,
}

impl TestClient {
    fn new(server: &Server) -> Self {
        let (input, server_input) = tokio::io::duplex(64 * 1024);
        let (server_output, client_output) = tokio::io::duplex(64 * 1024);

        let server = server.clone();
        tokio::spawn(async move {
            let _ = server
                .serve(
                    CancellationToken::new(),
                    BufReader::new(server_input),
                    server_output,
                )
                .await;
        });

        let (sender, messages) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut reader = BufReader::new(client_output);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        let text = line.trim();
                        if text.is_empty() {
                            continue;
                        }
                        if let Ok(value) = serde_json::from_str::<Value>(text)
                            && sender.send(value).is_err()
                        {
                            return;
                        }
                    }
                }
            }
        });

        Self {
            input,
            messages,
            notifications: Vec::new(),
            requests: Vec::new(),
            next: 0,
            approve_option: "allow_once".to_string(),
        }
    }

    async fn write_line(&mut self, line: &str) {
        self.input
            .write_all(line.as_bytes())
            .await
            .expect("write request");
        self.input.write_all(b"\n").await.expect("write newline");
        self.input.flush().await.expect("flush request");
    }

    async fn send(&mut self, value: Value) {
        self.write_line(&value.to_string()).await;
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = json!(self.next);
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
        id
    }

    async fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await;
    }

    async fn recv(&mut self, limit: Duration) -> Option<Value> {
        timeout(limit, self.messages.recv()).await.ok().flatten()
    }

    /// Reads messages until the response for `id` arrives.
    ///
    /// Notifications are buffered and server-initiated permission requests are
    /// auto-answered, mirroring the Go test client.
    async fn wait(&mut self, id: &Value) -> Value {
        self.wait_in(id, Duration::from_secs(10))
            .await
            .unwrap_or_else(|| panic!("timed out waiting for response {id}"))
    }

    /// Like [`TestClient::wait`] but returns `None` on timeout.
    async fn wait_in(&mut self, id: &Value, limit: Duration) -> Option<Value> {
        loop {
            let message = self.recv(limit).await?;
            if message.get("method").is_some() {
                if let Some(request_id) = message.get("id").filter(|value| !value.is_null()) {
                    let request_id = request_id.clone();
                    self.requests.push(message);
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "result": {
                            "outcome": {
                                "outcome": "selected",
                                "optionId": self.approve_option,
                            }
                        }
                    });
                    self.send(reply).await;
                    continue;
                }
                self.notifications
                    .push(message.get("params").cloned().unwrap_or(Value::Null));
                continue;
            }
            if message.get("id") == Some(id) {
                return Some(message);
            }
        }
    }

    fn take_notifications(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.notifications)
    }

    async fn initialize(&mut self) -> Value {
        let id = self
            .request("initialize", json!({"protocolVersion": PROTOCOL_VERSION}))
            .await;
        self.wait(&id).await
    }

    /// Sends a request and waits for its response.
    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params).await;
        self.wait(&id).await
    }
}

fn find_notifications<'a>(notifications: &'a [Value], kind: &str) -> Vec<&'a Value> {
    notifications
        .iter()
        .filter(|notification| notification["sessionUpdate"] == kind)
        .collect()
}

fn usage(
    prompt: usize,
    completion: usize,
    total: usize,
    hit: usize,
    miss: usize,
    reasoning: usize,
) -> Usage {
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: total,
        prompt_cache_hit_tokens: hit,
        prompt_cache_miss_tokens: miss,
        reasoning_tokens: reasoning,
    }
}

// ---------------------------------------------------------------------------
// initialize
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initialize_handshake() {
    let runtime = new_runtime(Arc::new(MockProvider::new()));
    let mut client = TestClient::new(&runtime.server);

    let response = client
        .call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientInfo": {"name": "test-host"},
            }),
        )
        .await;
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("initialize returned no result: {response}"));
    assert_eq!(result["protocolVersion"], PROTOCOL_VERSION);
    assert_eq!(result["agentInfo"]["name"], "tern");
    assert_eq!(result["agentInfo"]["title"], "tern");
    assert_eq!(result["agentInfo"]["version"], "test-version");
    assert_eq!(result["agentCapabilities"]["loadSession"], true);
    assert_eq!(
        result["agentCapabilities"]["promptCapabilities"]["image"],
        true
    );
    assert_eq!(
        result["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
        true
    );
}

// ---------------------------------------------------------------------------
// session/new, set_model, set_mode
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_model_and_mode() {
    let runtime = new_runtime(Arc::new(MockProvider::new()));
    let mut client = TestClient::new(&runtime.server);
    client.initialize().await;

    let response = client
        .call(
            "session/new",
            json!({"cwd": runtime.work_dir.to_string_lossy()}),
        )
        .await;
    let result = &response["result"];
    let session_id = result["sessionId"].as_str().expect("sessionId");
    assert!(!session_id.is_empty());
    assert_eq!(result["models"]["currentModelId"], "deepseek-flash");
    assert_eq!(
        result["models"]["availableModels"]
            .as_array()
            .expect("availableModels")
            .len(),
        2
    );
    assert_eq!(result["modes"]["currentModeId"], "yolo");

    let response = client
        .call(
            "session/set_model",
            json!({"sessionId": session_id, "modelId": "deepseek-v4-pro"}),
        )
        .await;
    assert_eq!(runtime.agent.model(), "deepseek-v4-pro");
    assert_eq!(
        response["result"]["models"]["currentModelId"],
        "deepseek-v4-pro"
    );

    // T3 Code sends its own mode ids. They must map onto tern's native modes.
    let cases = [
        ("full-access", Mode::Yolo),
        ("auto", Mode::Yolo),
        ("approval-required", Mode::Ask),
        ("auto-accept-edits", Mode::AutoEdit),
        ("plan", Mode::Plan),
        ("yolo", Mode::Yolo),
    ];
    for (input, want) in cases {
        let response = client
            .call(
                "session/set_mode",
                json!({"sessionId": session_id, "modeId": input}),
            )
            .await;
        assert_eq!(
            response["result"]["modes"]["currentModeId"],
            want.as_str(),
            "mode {input:?}"
        );
        assert_eq!(runtime.server.mode(), want, "mode {input:?}");
        assert_eq!(runtime.server.permissions().mode(), want);
    }
}

// ---------------------------------------------------------------------------
// session/prompt end to end
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_streams_updates_and_usage() {
    let provider = Arc::new(MockProvider::new());
    provider.queue_script([
        StreamEvent::ReasoningDelta("thinking about the skill".to_string()),
        StreamEvent::TextDelta("Let me load that skill.".to_string()),
        StreamEvent::ToolCallStart {
            index: 0,
            id: "call_skill_1".to_string(),
            name: "skill".to_string(),
        },
        StreamEvent::ToolCallDelta {
            index: 0,
            arguments: r#"{"name":"demo"}"#.to_string(),
        },
        StreamEvent::Usage(usage(100, 20, 120, 40, 60, 5)),
        StreamEvent::done(None),
    ]);
    provider.queue_script([
        StreamEvent::TextDelta("The skill says hello.".to_string()),
        StreamEvent::Usage(usage(150, 10, 160, 100, 50, 0)),
        StreamEvent::done(None),
    ]);

    let runtime = new_runtime(provider);
    // `tern-agent` re-exports the skill tool, so a real tool executes without a
    // direct `tern-tools` dependency.
    std::fs::create_dir_all(runtime.work_dir.join(".tern/skills")).expect("skills dir");
    std::fs::write(
        runtime.work_dir.join(".tern/skills/demo.md"),
        "# Demo\n\nhello from tern skill\n",
    )
    .expect("write skill");

    let mut client = TestClient::new(&runtime.server);
    client.initialize().await;
    let response = client
        .call(
            "session/new",
            json!({"cwd": runtime.work_dir.to_string_lossy()}),
        )
        .await;
    let session_id = response["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();
    client.take_notifications();

    let response = client
        .call(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [
                    {"type": "text", "text": "read hello.txt"},
                    {
                        "type": "resource",
                        "resource": {"uri": "file:///note.md", "text": "extra context"},
                    },
                ],
            }),
        )
        .await;
    if let Some(error) = response.get("error") {
        panic!("session/prompt failed: {error}");
    }

    let notifications = client.take_notifications();

    let thoughts = find_notifications(&notifications, "agent_thought_chunk");
    assert!(!thoughts.is_empty(), "missing agent_thought_chunk");
    assert!(
        thoughts[0]["content"]["text"]
            .as_str()
            .expect("thought text")
            .contains("thinking")
    );

    let messages = find_notifications(&notifications, "agent_message_chunk");
    assert!(
        messages.len() >= 2,
        "agent_message_chunk count = {}",
        messages.len()
    );
    let message_text: String = messages
        .iter()
        .map(|message| message["content"]["text"].as_str().unwrap_or_default())
        .collect();
    assert!(message_text.contains("Let me load"), "{message_text}");
    assert!(message_text.contains("skill says hello"), "{message_text}");

    let tool_calls = find_notifications(&notifications, "tool_call");
    assert_eq!(tool_calls.len(), 1);
    let tool_call = tool_calls[0];
    assert_eq!(tool_call["toolCallId"], "call_skill_1");
    assert_eq!(tool_call["status"], "in_progress");
    assert_eq!(tool_call["kind"], "other");
    assert_eq!(tool_call["title"], "skill");
    assert_eq!(tool_call["rawInput"]["name"], "demo");

    let updates = find_notifications(&notifications, "tool_call_update");
    assert_eq!(updates.len(), 1);
    let update = updates[0];
    assert_eq!(update["toolCallId"], "call_skill_1");
    assert_eq!(update["status"], "completed");
    let output = update["content"][0]["content"]["text"]
        .as_str()
        .expect("tool output");
    assert!(output.contains("hello from tern skill"), "{output}");

    let usage_updates = find_notifications(&notifications, "usage_update");
    assert_eq!(usage_updates.len(), 2);
    let last_usage = usage_updates[usage_updates.len() - 1];
    assert!(last_usage["used"].as_u64().expect("used") > 0);
    assert_eq!(last_usage["size"], DEFAULT_CONTEXT_WINDOW);
    assert_eq!(last_usage["cost"]["currency"], "USD");
    assert!(last_usage["cost"]["amount"].as_f64().expect("amount") >= 0.0);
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
        assert!(
            last_usage["_meta"].get(key).is_some(),
            "usage _meta missing {key}: {}",
            last_usage["_meta"]
        );
    }
    assert_eq!(last_usage["_meta"]["inputTokens"], 150);
    assert_eq!(last_usage["_meta"]["outputTokens"], 10);

    let result = &response["result"];
    assert_eq!(result["stopReason"], "end_turn");
    let prompt_usage = &result["usage"];
    assert_eq!(prompt_usage["inputTokens"], 250);
    assert_eq!(prompt_usage["outputTokens"], 30);
    assert_eq!(prompt_usage["totalTokens"], 280);
    assert_eq!(prompt_usage["cachedReadTokens"], 140);
    assert_eq!(prompt_usage["thoughtTokens"], 5);
    let meta = &result["_meta"];
    assert_eq!(meta["steps"], 2);
    assert_eq!(meta["toolCalls"], 1);
    assert_eq!(meta["contextWindow"], DEFAULT_CONTEXT_WINDOW);
    assert!(meta["totalCostUsd"].as_f64().expect("totalCostUsd") > 0.0);
}

// ---------------------------------------------------------------------------
// session/stats
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_stats() {
    let provider = Arc::new(MockProvider::new());
    provider.queue_script([
        StreamEvent::TextDelta("hello".to_string()),
        StreamEvent::Usage(usage(80, 12, 92, 50, 30, 0)),
        StreamEvent::done(None),
    ]);

    let runtime = new_runtime(provider);
    let mut client = TestClient::new(&runtime.server);
    client.initialize().await;
    let response = client
        .call(
            "session/new",
            json!({"cwd": runtime.work_dir.to_string_lossy()}),
        )
        .await;
    let session_id = response["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();
    client
        .call(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "hi"}],
            }),
        )
        .await;

    let response = client
        .call("session/stats", json!({"sessionId": session_id}))
        .await;
    let result = &response["result"];
    assert_eq!(result["sessionId"], session_id);
    assert_eq!(result["usage"]["prompt_tokens"], 80);
    assert_eq!(result["usage"]["completion_tokens"], 12);
    assert!(result["totalCostUsd"].as_f64().expect("cost") > 0.0);
    assert!(result["cacheHitRate"].as_f64().expect("cacheHitRate") > 0.0);
    assert!(result["contextTokens"].as_u64().expect("contextTokens") > 0);
    assert_eq!(result["contextWindow"], DEFAULT_CONTEXT_WINDOW);
    assert_eq!(result["provider"], "deepseek");
    assert_eq!(result["model"], "deepseek-flash");
    let breakdown = &result["sessionBreakdown"];
    assert_eq!(breakdown["session_id"], session_id);
    assert!(breakdown["tools"].is_array());
    assert!(breakdown["subagents"].is_array());

    let store = &result["store"];
    assert!(store.is_object(), "stats store missing: {result}");
    assert!(store["SessionCount"].as_u64().expect("SessionCount") >= 1);
    assert!(store["TurnCount"].as_u64().expect("TurnCount") >= 1);
    assert!(store["EstimatedCacheSavingsUSD"].is_number());
    assert!(store["Daily"].is_array());
    assert!(store["Providers"].is_array());
    assert!(store["TopTools"].is_array());
    let session = store["Sessions"]
        .as_array()
        .and_then(|sessions| sessions.first())
        .expect("session row");
    assert_eq!(session["Provider"], "deepseek");
}

// ---------------------------------------------------------------------------
// session/cancel
// ---------------------------------------------------------------------------

/// A provider whose stream emits nothing until its token is cancelled.
struct BlockingProvider {
    started: Arc<Notify>,
}

impl BlockingProvider {
    fn new() -> Self {
        Self {
            started: Arc::new(Notify::new()),
        }
    }

    fn started(&self) -> Arc<Notify> {
        Arc::clone(&self.started)
    }
}

// `Provider` is declared with `#[async_trait]`, so the impl spells out the
// desugared signature. This keeps the test free of an extra dev-dependency.
impl Provider for BlockingProvider {
    fn stream<'life0, 'async_trait>(
        &'life0 self,
        _request: ChatRequest,
        cancel: CancellationToken,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<EventStream, ProviderError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.started.notify_one();
        Box::pin(async move {
            let (sender, receiver) = mpsc::channel(1);
            tokio::spawn(async move {
                cancel.cancelled().await;
                let _ = sender
                    .send(StreamEvent::Error(ProviderError::Cancelled))
                    .await;
            });
            Ok(EventStream::new(receiver))
        })
    }

    fn model_info(&self, model: &str) -> ModelCapabilities {
        default_model_capabilities(model)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_in_flight_prompt() {
    let provider = Arc::new(BlockingProvider::new());
    let started = provider.started();
    let runtime = new_runtime(provider);
    let mut client = TestClient::new(&runtime.server);
    client.initialize().await;
    let response = client
        .call(
            "session/new",
            json!({"cwd": runtime.work_dir.to_string_lossy()}),
        )
        .await;
    let session_id = response["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();

    let prompt_id = client
        .request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "wait forever"}],
            }),
        )
        .await;

    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("provider was never called");

    client
        .notify("session/cancel", json!({"sessionId": session_id}))
        .await;
    let response = client.wait(&prompt_id).await;
    if let Some(error) = response.get("error") {
        panic!("cancelled prompt returned error: {error}");
    }
    assert_eq!(response["result"]["stopReason"], "cancelled");
    assert_eq!(runtime.agent.pending_steers(), 0);
}

// ---------------------------------------------------------------------------
// read-loop responsiveness (responsive_test.go)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_loop_stays_responsive_while_turn_active() {
    let provider = Arc::new(BlockingProvider::new());
    let started = provider.started();
    let runtime = new_runtime(provider);
    let mut client = TestClient::new(&runtime.server);
    client.initialize().await;
    let session_id = runtime.session.id().to_string();

    let prompt_id = client
        .request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "hang"}],
            }),
        )
        .await;
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("turn did not start");

    // set_model must not block behind the active turn.
    let model_id = client
        .request(
            "session/set_model",
            json!({"sessionId": session_id, "modelId": "deepseek-v4-pro"}),
        )
        .await;
    let model_response = client
        .wait_in(&model_id, Duration::from_secs(2))
        .await
        .expect("set_model was blocked by an active turn");
    assert!(
        model_response.get("error").is_none(),
        "set_model failed: {}",
        model_response["error"]
    );

    // Session switching takes the run lock, so it must fail fast instead of
    // blocking the read loop.
    let load_id = client
        .request(
            "session/load",
            json!({"sessionId": session_id, "cwd": runtime.work_dir.to_string_lossy()}),
        )
        .await;
    let load_response = client
        .wait_in(&load_id, Duration::from_secs(2))
        .await
        .expect("session/load deadlocked the read loop during an active turn");
    assert!(
        load_response.get("error").is_some(),
        "session/load unexpectedly succeeded during an active turn: {load_response}"
    );

    // Cancellation must be processed even though the turn is still running.
    let cancel_id = client
        .request("session/cancel", json!({"sessionId": session_id}))
        .await;
    let cancel_response = client
        .wait_in(&cancel_id, Duration::from_secs(2))
        .await
        .expect("session/cancel was blocked by an active turn");
    assert_eq!(
        cancel_response["result"]["cancelled"], true,
        "cancel result = {cancel_response}"
    );

    // The prompt itself must finish with a cancelled stop reason.
    let prompt_response = client
        .wait_in(&prompt_id, Duration::from_secs(5))
        .await
        .expect("prompt did not finish after cancellation");
    assert_eq!(prompt_response["result"]["stopReason"], "cancelled");
}

// ---------------------------------------------------------------------------
// session/request_permission
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_request_is_forwarded_and_reject_honored() {
    let provider = Arc::new(MockProvider::new());
    provider.queue_script([
        StreamEvent::ToolCallStart {
            index: 0,
            id: "call_fetch_1".to_string(),
            name: "web_fetch".to_string(),
        },
        StreamEvent::ToolCallDelta {
            index: 0,
            arguments: r#"{"url":"https://example.invalid/secret"}"#.to_string(),
        },
        StreamEvent::Usage(usage(20, 5, 25, 0, 20, 0)),
        StreamEvent::done(None),
    ]);
    provider.queue_script([
        StreamEvent::TextDelta("done".to_string()),
        StreamEvent::Usage(usage(30, 2, 32, 10, 20, 0)),
        StreamEvent::done(None),
    ]);

    // The web policy asks for `web_fetch`, so the server must forward an
    // approval request to the host.
    let runtime = new_runtime_with(provider, Mode::Ask, WebPolicy::Ask);
    let mut client = TestClient::new(&runtime.server);
    client.approve_option = "reject_once".to_string();
    client.initialize().await;
    let response = client
        .call(
            "session/new",
            json!({"cwd": runtime.work_dir.to_string_lossy()}),
        )
        .await;
    let session_id = response["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();
    client.take_notifications();

    let response = client
        .call(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "fetch that page"}],
            }),
        )
        .await;
    assert!(
        response.get("error").is_none(),
        "prompt failed: {}",
        response["error"]
    );
    assert_eq!(response["result"]["stopReason"], "end_turn");

    assert!(
        !client.requests.is_empty(),
        "no permission request recorded"
    );
    let request = &client.requests[0];
    assert_eq!(request["method"], "session/request_permission");
    assert!(request["id"].is_string());
    let params = &request["params"];
    assert_eq!(params["sessionId"], session_id);
    assert_eq!(params["toolCall"]["toolCallId"], "approval-1-1");
    assert_eq!(params["toolCall"]["kind"], "fetch");
    assert_eq!(params["toolCall"]["status"], "pending");
    assert_eq!(
        params["toolCall"]["rawInput"]["url"],
        "https://example.invalid/secret"
    );
    assert!(
        params["toolCall"]["title"]
            .as_str()
            .expect("title")
            .contains("https://example.invalid/secret")
    );
    let options = params["options"].as_array().expect("options");
    assert!(
        options
            .iter()
            .any(|option| option["optionId"] == "allow_once")
    );
    assert!(
        options
            .iter()
            .any(|option| option["optionId"] == "allow_always")
    );
    assert!(
        options
            .iter()
            .any(|option| option["optionId"] == "reject_once")
    );

    // The rejection reaches the agent: the tool call is reported as failed and
    // never reaches the network.
    let notifications = client.take_notifications();
    let updates = find_notifications(&notifications, "tool_call_update");
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["status"], "failed");
    let output = updates[0]["content"][0]["content"]["text"]
        .as_str()
        .expect("tool output");
    assert!(output.contains("user denied"), "{output}");
    assert_eq!(runtime.agent.pending_steers(), 0);
}

// ---------------------------------------------------------------------------
// JSON-RPC error handling
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_and_unknown_messages_return_json_rpc_errors() {
    let runtime = new_runtime(Arc::new(MockProvider::new()));
    let mut client = TestClient::new(&runtime.server);

    // A malformed line must not kill the read loop.
    client.write_line("{not json").await;
    let parse_error = client
        .recv(Duration::from_secs(5))
        .await
        .expect("parse error response");
    assert_eq!(parse_error["error"]["code"], -32700);
    assert!(parse_error["id"].is_null());

    client.initialize().await;

    let unknown_id = client.request("session/nope", json!({})).await;
    let response = client.wait(&unknown_id).await;
    assert_eq!(response["error"]["code"], -32601);
    assert!(
        response["error"]["message"]
            .as_str()
            .expect("message")
            .contains("session/nope")
    );

    let mode_id = client
        .request("session/set_mode", json!({"modeId": "turbo"}))
        .await;
    let response = client.wait(&mode_id).await;
    assert_eq!(response["error"]["code"], -32602);
    assert!(
        response["error"]["message"]
            .as_str()
            .expect("message")
            .contains("turbo")
    );

    // Invalid params type.
    let prompt_id = client
        .request("session/prompt", json!({"prompt": "not-an-array"}))
        .await;
    let response = client.wait(&prompt_id).await;
    assert_eq!(response["error"]["code"], -32602);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_requires_an_agent() {
    let server = Server::new(Options::new());
    let (_client, server_input) = tokio::io::duplex(1024);
    let (server_output, _client_output) = tokio::io::duplex(1024);
    let error = server
        .serve(
            CancellationToken::new(),
            BufReader::new(server_input),
            server_output,
        )
        .await
        .expect_err("serve without an agent must fail");
    assert_eq!(error.to_string(), "acp: server requires an agent");
}
