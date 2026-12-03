//! Shared helpers for the `tern-subagent` integration tests.

#![allow(dead_code)]

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use tern_permission::{Engine, Mode, Policy};
use tern_provider::{
    ChatRequest, EventStream, ModelCapabilities, Provider, ProviderError, StreamEvent, Usage,
    default_model_capabilities,
};
use tern_subagent::{DEFAULT_MAX_DEPTH, Manager, ManagerConfig, WebFetchTool, WebSearchTool};
use tern_tools::Registry;

/// Builds a usage snapshot with cache hit/miss split.
pub fn usage(hit: usize, miss: usize, completion: usize) -> Usage {
    Usage {
        prompt_tokens: hit + miss,
        completion_tokens: completion,
        total_tokens: hit + miss + completion,
        prompt_cache_hit_tokens: hit,
        prompt_cache_miss_tokens: miss,
        reasoning_tokens: 0,
    }
}

/// Builds a text-only turn script.
pub fn text_script(text: &str, u: Usage) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::Usage(u),
        StreamEvent::Done {
            finish_reason: Some("stop".to_string()),
        },
    ]
}

/// One tool call inside a [`tool_script`].
#[derive(Debug, Clone)]
pub struct Call {
    /// Explicit tool call id.
    pub id: Option<String>,
    /// Tool name.
    pub name: String,
    /// JSON arguments.
    pub args: Value,
}

/// Builds a tool call with an automatic id.
pub fn call(name: &str, args: Value) -> Call {
    Call {
        id: None,
        name: name.to_string(),
        args,
    }
}

/// Builds a tool call with an explicit id.
pub fn call_id(id: &str, name: &str, args: Value) -> Call {
    Call {
        id: Some(id.to_string()),
        name: name.to_string(),
        args,
    }
}

/// Builds a turn script that emits tool calls.
pub fn tool_script(calls: &[Call], text: &str, u: Usage) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    if !text.is_empty() {
        events.push(StreamEvent::TextDelta(text.to_string()));
    }
    for (index, call) in calls.iter().enumerate() {
        let id = call.id.clone().unwrap_or_else(|| format!("call-{index}"));
        events.push(StreamEvent::ToolCallStart {
            index,
            id,
            name: call.name.clone(),
        });
        events.push(StreamEvent::ToolCallDelta {
            index,
            arguments: call.args.to_string(),
        });
    }
    events.push(StreamEvent::Usage(u));
    events.push(StreamEvent::Done {
        finish_reason: Some("tool_calls".to_string()),
    });
    events
}

/// Returns a registry with the built-in tools plus the sub-agent web tools.
pub fn test_registry() -> Registry {
    let registry = Registry::new();
    registry.register(Arc::new(WebSearchTool::new(None, "duckduckgo", "")));
    registry.register(Arc::new(WebFetchTool::new()));
    registry
}

/// Returns a yolo-mode permission engine rooted at `work_dir`.
pub fn yolo(work_dir: &Path) -> Engine {
    Engine::new(Policy {
        mode: Mode::Yolo,
        work_dir: Some(work_dir.to_path_buf()),
        ..Policy::default()
    })
}

/// Returns an engine in `mode` rooted at `work_dir`.
pub fn engine(work_dir: &Path, mode: Mode) -> Engine {
    Engine::new(Policy {
        mode,
        work_dir: Some(work_dir.to_path_buf()),
        ..Policy::default()
    })
}

/// Queues every script on a fresh [`MockProvider`](tern_provider::MockProvider).
pub fn mock_with(scripts: Vec<Vec<StreamEvent>>) -> Arc<tern_provider::MockProvider> {
    let mock = Arc::new(tern_provider::MockProvider::new());
    for script in scripts {
        mock.queue_script(script);
    }
    mock
}

/// Builds a manager for `work_dir` with sensible test defaults.
pub fn manager_with(
    work_dir: &Path,
    provider: Arc<dyn Provider>,
    mutate: impl FnOnce(&mut ManagerConfig),
) -> Arc<Manager> {
    let mut config = ManagerConfig {
        max_agents: 4,
        max_depth: DEFAULT_MAX_DEPTH,
        work_dir: work_dir.to_path_buf(),
        provider: Some(provider),
        registry: Some(test_registry()),
        permission: Some(yolo(work_dir)),
        ..ManagerConfig::default()
    };
    mutate(&mut config);
    Arc::new(Manager::new(config))
}

/// Builds a manager backed by a mock provider with `scripts` queued.
pub fn mock_manager(
    work_dir: &Path,
    scripts: Vec<Vec<StreamEvent>>,
    mutate: impl FnOnce(&mut ManagerConfig),
) -> (Arc<Manager>, Arc<tern_provider::MockProvider>) {
    let mock = mock_with(scripts);
    let provider: Arc<dyn Provider> = mock.clone();
    (manager_with(work_dir, provider, mutate), mock)
}

/// A provider whose stream can block, delay, or fail on demand.
///
/// It makes concurrency, cancellation and timeout behaviour observable.
pub struct ControlledProvider {
    calls: AtomicUsize,
    requests: Mutex<Vec<ChatRequest>>,
    started: mpsc::UnboundedSender<()>,
    release: Arc<Notify>,
    block: bool,
    delay: Duration,
}

impl std::fmt::Debug for ControlledProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlledProvider")
            .field("calls", &self.calls.load(Ordering::SeqCst))
            .field("block", &self.block)
            .field("delay", &self.delay)
            .finish_non_exhaustive()
    }
}

impl ControlledProvider {
    /// Returns the number of stream calls observed so far.
    pub fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// Returns a copy of every recorded request.
    pub fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().clone()
    }

    /// Releases every blocked stream.
    pub fn release(&self) {
        self.release.notify_waiters();
        // Keep one stored permit so a stream that starts blocking after this
        // call still completes immediately.
        self.release.notify_one();
    }
}

/// Creates a [`ControlledProvider`] plus the channel that reports starts.
pub fn controlled(
    block: bool,
    delay: Duration,
) -> (Arc<ControlledProvider>, mpsc::UnboundedReceiver<()>) {
    let (started, receiver) = mpsc::unbounded_channel();
    let provider = Arc::new(ControlledProvider {
        calls: AtomicUsize::new(0),
        requests: Mutex::new(Vec::new()),
        started,
        release: Arc::new(Notify::new()),
        block,
        delay,
    });
    (provider, receiver)
}

#[async_trait]
impl Provider for ControlledProvider {
    async fn stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(req);
        let _ = self.started.send(());

        let (tx, rx) = mpsc::channel(64);
        let block = self.block;
        let delay = self.delay;
        let release = Arc::clone(&self.release);
        tokio::spawn(async move {
            if block {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = tx.send(StreamEvent::Error(ProviderError::Cancelled)).await;
                        return;
                    }
                    _ = release.notified() => {}
                }
            } else if !delay.is_zero() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = tx.send(StreamEvent::Error(ProviderError::Cancelled)).await;
                        return;
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
            }

            let u = usage(0, 10, 5);
            for event in [
                StreamEvent::TextDelta("finished".to_string()),
                StreamEvent::Usage(u),
                StreamEvent::Done {
                    finish_reason: Some("stop".to_string()),
                },
            ] {
                if tx.send(event).await.is_err() {
                    return;
                }
            }
        });
        Ok(EventStream::new(rx))
    }

    fn model_info(&self, model: &str) -> ModelCapabilities {
        default_model_capabilities(model)
    }
}

/// Writes `contents` to `path`, creating parent directories.
pub fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

/// Reads `path` as UTF-8.
pub fn read_file(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// Spawns `manager.run(...)` on the current runtime.
pub fn spawn_run(
    manager: &Arc<Manager>,
    cancel: CancellationToken,
    task: tern_subagent::Task,
) -> JoinHandle<tern_subagent::AgentReport> {
    let manager = Arc::clone(manager);
    tokio::spawn(async move { manager.run(&cancel, task).await })
}

/// Collects every `tool` role message from the recorded requests.
pub fn tool_messages(provider: &tern_provider::MockProvider) -> Vec<String> {
    let mut out = Vec::new();
    for request in provider.requests() {
        for message in request.messages {
            if message.role == tern_provider::Role::Tool {
                out.push(message.content);
            }
        }
    }
    out
}
