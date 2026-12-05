//! The core agent loop.
//!
//! Ported from Go's `internal/agent/agent.go`. The loop is deliberately small
//! and explicit: it builds a stable request prefix (system prompt + tool
//! definitions + append-only history), streams a response, runs tool calls under
//! the permission engine, checkpoints file mutations, and persists every message
//! to the session transcript.
//!
//! # Lock discipline
//!
//! A running turn holds only [`tokio::sync::Mutex`] `run` and never a
//! configuration or state lock across an `.await`. Configuration
//! (`set_model`, `set_reasoning_effort`, `set_provider`, `set_permissions`),
//! read-only inspection (`history`, `context_tokens`, `total_usage`) and
//! [`Agent::steer`] therefore stay responsive even while a turn is blocked in
//! an interactive approval prompt.
//!
//! Steering is interruptive: [`Agent::steer`] queues the text and immediately
//! cancels the *step* token of the active stream or tool batch. The turn's own
//! cancellation token is untouched, so the current turn pivots to the new
//! instruction instead of ending.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use futures::future::BoxFuture;
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use tern_checkpoint::{RestoreResult, Store as CheckpointStore};
use tern_config::{Config, DEFAULT_AUTO_COMPACT_THRESHOLD, DEFAULT_MAX_STEPS, config_dir};
use tern_ext::{HookEvent, HookInput, Runner};
use tern_permission::{CheckRequest, Engine, Mode, unified_diff};
use tern_provider::{
    ChatRequest, ContentPart, DEFAULT_CONTEXT_WINDOW, Message, Provider, ProviderError, Role,
    StreamEvent, ToolCall, Usage, prefix_hash, prepare_messages_for_request, system_tools_hash,
};
use tern_session::{CompactionEvent, Session, SessionError};
use tern_tools::{
    AskUser, CheckpointCallback, DEFAULT_OUTPUT_CAP, JobManager, LspManager, Registry,
    SandboxPolicy, TOOL_BASH, TOOL_EDIT, TOOL_MULTI_EDIT, TOOL_TODO, TOOL_WRITE, TodoStore,
    TodoTool, Tool, ToolContext, ToolResult, truncate_once,
};

use crate::compact::{
    COMPACTION_SYSTEM_PROMPT, CompactResult, add_usage, cache_hit_rate, estimate_tokens,
    format_transcript, message_chars, prune_compacted_tool_outputs, safe_compact_keep_from,
    summarizer_user_prompt, usage_diff,
};
use crate::events::{CompactInfo, Event, EventType};
use crate::model_guidance::effective_default_system_prompt;
use crate::prompt::{SYSTEM_PROMPT, compose_user_message, has_image_parts, project_instructions};

/// Bounds provider-supplied tool-call indices. A real turn never comes close to
/// this many concurrent calls; the limit only protects against malformed or
/// hostile streams.
pub const MAX_TOOL_CALL_INDEX: usize = 1024;

/// Placeholder used for external tool output.
const UNTRUSTED_TAG: &str = "untrusted_external_content";

/// Errors surfaced by the agent loop.
#[derive(Debug, Error)]
pub enum AgentError {
    /// No provider was configured.
    #[error("agent: no provider configured")]
    NoProvider,
    /// No provider was configured for compaction.
    #[error("agent: no provider configured for compaction")]
    NoProviderForCompaction,
    /// The turn was cancelled by its caller.
    #[error("agent: cancelled")]
    Cancelled,
    /// The prompt exceeded the model's context window.
    #[error("agent: context window exceeded")]
    ContextTooLong,
    /// No checkpoint store is attached.
    #[error("agent: no checkpoint store configured")]
    NoCheckpoints,
    /// A generic agent failure.
    #[error("agent: {0}")]
    Message(String),
    /// A provider failure.
    #[error("agent: {0}")]
    Provider(#[from] ProviderError),
    /// A session persistence failure.
    #[error("agent: {0}")]
    Session(#[from] SessionError),
    /// A checkpoint failure.
    #[error("agent: {0}")]
    Checkpoint(#[from] tern_checkpoint::CheckpointError),
}

impl AgentError {
    /// Whether this error represents a cancellation.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, AgentError::Cancelled)
            || matches!(self, AgentError::Provider(ProviderError::Cancelled))
    }

    /// Whether the provider rejected the request because the context was too
    /// long.
    pub fn is_context_too_long(&self) -> bool {
        matches!(self, AgentError::Provider(err) if err.is_context_too_long())
            || matches!(self, AgentError::ContextTooLong)
    }
}

/// Explains why a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model produced a final answer.
    #[default]
    Complete,
    /// The step budget was exhausted.
    MaxSteps,
    /// The cost budget was exhausted.
    Budget,
    /// The caller cancelled the turn.
    Cancelled,
    /// The turn failed.
    Error,
}

impl StopReason {
    /// The wire representation of the stop reason.
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::Complete => "complete",
            StopReason::MaxSteps => "max_steps",
            StopReason::Budget => "budget",
            StopReason::Cancelled => "cancelled",
            StopReason::Error => "error",
        }
    }
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Describes a tool call that needs explicit user approval.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    /// Tool being called.
    pub tool_name: String,
    /// Decoded tool arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
    /// Why approval is required.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// Target path, for file tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Shell command, for the bash tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Unified diff preview for mutating file tools.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub diff: String,
    /// Whether the call reaches the public network.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_web: bool,
    /// Whether the call cannot mutate local state.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// Active session identifier, when known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    /// Turn number.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub turn: usize,
    /// Step number.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub step: usize,
}

/// Summarizes a completed [`Agent::run_turn`] call.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TurnResult {
    /// Turn number (1-based).
    pub turn: usize,
    /// Assistant answer text across every step.
    pub text: String,
    /// Assistant reasoning text across every step.
    pub reasoning: String,
    /// Number of model steps.
    pub steps: usize,
    /// Number of tool calls issued by the model.
    pub tool_calls: usize,
    /// Token usage for this turn.
    pub usage: Usage,
    /// Cost of this turn in USD.
    pub cost_usd: f64,
    /// Cumulative session usage.
    pub total_usage: Usage,
    /// Cumulative session cost in USD.
    pub total_cost_usd: f64,
    /// Cumulative prompt-cache hit rate.
    pub cache_hit_rate: f64,
    /// Current single-request context size in tokens.
    pub context_tokens: usize,
    /// Whether a compaction ran during the turn.
    pub compacted: bool,
    /// Why the turn stopped.
    pub stop_reason: StopReason,
    /// Total provider stream duration in milliseconds.
    pub duration_ms: i64,
    /// Answer-text generation speed in tokens per second.
    pub tokens_per_sec: f64,

    #[serde(skip)]
    stream_duration: Duration,
    #[serde(skip)]
    text_duration: Duration,
    #[serde(skip)]
    text_tokens: usize,
}

impl TurnResult {
    /// The assistant answer text produced by the turn.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether the turn completed normally.
    pub fn is_complete(&self) -> bool {
        self.stop_reason == StopReason::Complete
    }
}

/// Callback receiving agent events.
pub type EventHandler = Arc<dyn Fn(&Event) + Send + Sync>;
/// Callback answering an approval request.
pub type ApprovalHandler =
    Arc<dyn Fn(ApprovalRequest) -> BoxFuture<'static, Result<bool, AgentError>> + Send + Sync>;

/// Configuration for [`Agent::new`].
///
/// Every field has a sensible default except `provider`; an agent without a
/// provider fails [`Agent::run_turn`] with [`AgentError::NoProvider`].
pub struct AgentOptions {
    /// Effective configuration.
    pub config: Config,
    /// Model backend.
    pub provider: Option<Arc<dyn Provider>>,
    /// Tool registry. Defaults to an empty registry, matching Go.
    pub registry: Registry,
    /// Permission engine. Defaults to one derived from the config.
    pub permissions: Option<Arc<Engine>>,
    /// Checkpoint store for file mutations.
    pub checkpoints: Option<CheckpointStore>,
    /// Active session transcript.
    pub session: Option<Arc<Session>>,
    /// Lifecycle hooks.
    pub hooks: Option<Arc<Runner>>,
    /// Structured todo list shared with the `todo` tool.
    pub todos: Option<Arc<TodoStore>>,
    /// Language-server manager for diagnostics and code navigation.
    pub lsp: Option<Arc<LspManager>>,
    /// OS-level sandbox applied to shell commands. Defaults to disabled so
    /// callers opt in explicitly.
    pub sandbox: SandboxPolicy,
    /// Workspace root.
    pub work_dir: PathBuf,
    /// Custom system prompt. Empty selects tern's default.
    pub system_prompt: String,
    /// Per-result character budget; zero selects [`DEFAULT_OUTPUT_CAP`].
    pub output_cap: usize,
    /// Event observer.
    pub on_event: Option<EventHandler>,
    /// Interactive approval handler.
    pub on_approve: Option<ApprovalHandler>,
    /// Interactive question handler used by the `ask_user` tool.
    pub ask_user: Option<Arc<dyn AskUser>>,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            config: Config::default(),
            provider: None,
            registry: Registry::empty(),
            permissions: None,
            checkpoints: None,
            session: None,
            hooks: None,
            todos: None,
            lsp: None,
            sandbox: SandboxPolicy::default(),
            work_dir: PathBuf::new(),
            system_prompt: String::new(),
            output_cap: 0,
            on_event: None,
            on_approve: None,
            ask_user: None,
        }
    }
}

impl std::fmt::Debug for AgentOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentOptions")
            .field("config", &self.config)
            .field("has_provider", &self.provider.is_some())
            .field("registry", &self.registry)
            .field("has_permissions", &self.permissions.is_some())
            .field("has_checkpoints", &self.checkpoints.is_some())
            .field("has_session", &self.session.is_some())
            .field("has_hooks", &self.hooks.is_some())
            .field("has_lsp", &self.lsp.is_some())
            .field("sandbox", &self.sandbox)
            .field("work_dir", &self.work_dir)
            .field("system_prompt_is_custom", &!self.system_prompt.is_empty())
            .field("output_cap", &self.output_cap)
            .field("has_on_event", &self.on_event.is_some())
            .field("has_on_approve", &self.on_approve.is_some())
            .field("has_ask_user", &self.ask_user.is_some())
            .finish()
    }
}

impl AgentOptions {
    pub fn with_config(mut self, config: Config) -> Self {
        self.config = config;
        self
    }

    pub fn with_provider(mut self, provider: Arc<dyn Provider>) -> Self {
        self.provider = Some(provider);
        self
    }

    pub fn with_registry(mut self, registry: Registry) -> Self {
        self.registry = registry;
        self
    }

    pub fn with_permissions(mut self, permissions: Arc<Engine>) -> Self {
        self.permissions = Some(permissions);
        self
    }

    pub fn with_checkpoints(mut self, checkpoints: CheckpointStore) -> Self {
        self.checkpoints = Some(checkpoints);
        self
    }

    pub fn with_session(mut self, session: Arc<Session>) -> Self {
        self.session = Some(session);
        self
    }

    pub fn with_hooks(mut self, hooks: Arc<Runner>) -> Self {
        self.hooks = Some(hooks);
        self
    }

    pub fn with_todos(mut self, todos: Arc<TodoStore>) -> Self {
        self.todos = Some(todos);
        self
    }

    pub fn with_lsp(mut self, lsp: Arc<LspManager>) -> Self {
        self.lsp = Some(lsp);
        self
    }

    pub fn with_lsp_opt(mut self, lsp: Option<Arc<LspManager>>) -> Self {
        self.lsp = lsp;
        self
    }

    pub fn with_sandbox(mut self, sandbox: SandboxPolicy) -> Self {
        self.sandbox = sandbox;
        self
    }

    pub fn with_work_dir(mut self, work_dir: impl Into<PathBuf>) -> Self {
        self.work_dir = work_dir.into();
        self
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }

    pub fn with_output_cap(mut self, cap: usize) -> Self {
        self.output_cap = cap;
        self
    }

    pub fn with_on_event(mut self, handler: EventHandler) -> Self {
        self.on_event = Some(handler);
        self
    }

    pub fn with_on_approve(mut self, handler: ApprovalHandler) -> Self {
        self.on_approve = Some(handler);
        self
    }

    pub fn with_ask_user(mut self, ask_user: Arc<dyn AskUser>) -> Self {
        self.ask_user = Some(ask_user);
        self
    }
}

struct Handlers {
    on_event: Option<EventHandler>,
    on_approve: Option<ApprovalHandler>,
    ask_user: Option<Arc<dyn AskUser>>,
}

struct ConfigState {
    config: Config,
    provider: Option<Arc<dyn Provider>>,
    permissions: Arc<Engine>,
    system_prompt: String,
    default_prompt: bool,
    sandbox: SandboxPolicy,
    /// Sandbox policy saved when super-yolo mode disables it, restored when
    /// super-yolo mode is turned off again.
    sandbox_before_yolo: Option<SandboxPolicy>,
}

struct AgentState {
    history: Vec<Message>,
    total_usage: Usage,
    total_cost: f64,
    turn: usize,
    first_user_sent: bool,
    last_prefix_hash: String,
    last_system_tools_hash: String,
    last_req_messages: Option<Vec<Message>>,
    last_prompt_tokens: usize,
    last_completion_tokens: usize,
    last_reasoning_tokens: usize,
    pending_context_chars: usize,
    in_turn: bool,
}

impl Default for AgentState {
    fn default() -> Self {
        Self {
            history: Vec::new(),
            total_usage: Usage::default(),
            total_cost: 0.0,
            turn: 0,
            first_user_sent: false,
            last_prefix_hash: String::new(),
            last_system_tools_hash: String::new(),
            last_req_messages: None,
            last_prompt_tokens: 0,
            last_completion_tokens: 0,
            last_reasoning_tokens: 0,
            pending_context_chars: 0,
            in_turn: false,
        }
    }
}

#[derive(Default)]
struct SteerState {
    pending: Vec<String>,
    step_cancel: Option<CancellationToken>,
}

struct AgentInner {
    cfg: RwLock<ConfigState>,
    state: RwLock<AgentState>,
    steer: Mutex<SteerState>,
    prompt: RwLock<Option<String>>,
    run: tokio::sync::Mutex<()>,
    registry: Registry,
    lsp: Option<Arc<LspManager>>,
    checkpoints: Option<CheckpointStore>,
    session: RwLock<Option<Arc<Session>>>,
    hooks: Option<Arc<Runner>>,
    todos: Arc<TodoStore>,
    work_dir: PathBuf,
    output_cap: usize,
    handlers: Handlers,
}

/// The core agent loop.
///
/// [`Agent`] is cheap to clone: clones share one loop, one history, and one
/// steering queue, which lets tools and callbacks call [`Agent::steer`] while a
/// turn is running.
#[derive(Clone)]
pub struct Agent {
    inner: Arc<AgentInner>,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("model", &self.model())
            .field("work_dir", &self.inner.work_dir)
            .field("in_turn", &self.in_turn())
            .field("turn", &self.lock_state().turn)
            .finish()
    }
}

impl Agent {
    /// Builds an agent and restores any existing session history.
    pub fn new(options: AgentOptions) -> Self {
        let AgentOptions {
            config,
            provider,
            registry,
            permissions,
            checkpoints,
            session,
            hooks,
            todos,
            lsp,
            sandbox,
            work_dir,
            system_prompt,
            output_cap,
            on_event,
            on_approve,
            ask_user,
        } = options;

        let work_dir = if work_dir.as_os_str().is_empty() {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        } else {
            work_dir
        };
        let work_dir = std::path::absolute(&work_dir).unwrap_or(work_dir);
        let output_cap = if output_cap == 0 {
            DEFAULT_OUTPUT_CAP
        } else {
            output_cap
        };

        let (system_prompt, default_prompt) = if system_prompt.is_empty() {
            (SYSTEM_PROMPT.to_string(), true)
        } else {
            (system_prompt, false)
        };

        let mut engine = permissions.unwrap_or_else(|| {
            let mode = Mode::parse(&config.permission_mode).unwrap_or_default();
            Arc::new(Engine::new(tern_permission::Policy {
                mode,
                web: tern_permission::WebPolicy::parse(&config.web_permission).unwrap_or_default(),
                work_dir: Some(work_dir.clone()),
                ..tern_permission::Policy::default()
            }))
        });
        // Bind the policy to the workspace so relative paths resolve correctly
        // even when the caller supplied its own engine.
        if engine.policy().work_dir.is_none() {
            engine = Arc::new(engine.as_ref().clone().with_work_dir(work_dir.clone()));
        }
        let model = config.model.clone();

        let todos = todos.unwrap_or_else(|| Arc::new(TodoStore::new()));
        // Keep the todo tool and the agent's view of the list in sync.
        if registry.contains(TOOL_TODO) {
            registry.register(Arc::new(TodoTool::with_store(todos.clone())));
        }

        let mut state = AgentState::default();
        if let Some(session) = &session {
            state.history = session.replay_messages();
            let (usage, cost) = session.usage();
            state.total_usage = usage;
            state.total_cost = cost;
            state.turn = count_user_messages(&state.history);
            state.first_user_sent = state.turn > 0;
        }

        let prompt = if default_prompt {
            Some(effective_default_system_prompt(&model))
        } else {
            None
        };

        Self {
            inner: Arc::new(AgentInner {
                cfg: RwLock::new(ConfigState {
                    config,
                    provider,
                    permissions: engine,
                    system_prompt,
                    default_prompt,
                    sandbox,
                    sandbox_before_yolo: None,
                }),
                state: RwLock::new(state),
                steer: Mutex::new(SteerState::default()),
                prompt: RwLock::new(prompt),
                run: tokio::sync::Mutex::new(()),
                registry,
                lsp,
                checkpoints,
                session: RwLock::new(session),
                hooks,
                todos,
                work_dir,
                output_cap,
                handlers: Handlers {
                    on_event,
                    on_approve,
                    ask_user,
                },
            }),
        }
    }

    // -----------------------------------------------------------------------
    // Accessors
    // -----------------------------------------------------------------------

    fn lock_state(&self) -> std::sync::RwLockReadGuard<'_, AgentState> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn lock_state_mut(&self) -> std::sync::RwLockWriteGuard<'_, AgentState> {
        self.inner
            .state
            .write()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn lock_cfg(&self) -> std::sync::RwLockReadGuard<'_, ConfigState> {
        self.inner.cfg.read().unwrap_or_else(|err| err.into_inner())
    }

    fn lock_cfg_mut(&self) -> std::sync::RwLockWriteGuard<'_, ConfigState> {
        self.inner
            .cfg
            .write()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn lock_steer(&self) -> std::sync::MutexGuard<'_, SteerState> {
        self.inner
            .steer
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn config_snapshot(&self) -> Config {
        self.lock_cfg().config.clone()
    }

    fn provider(&self) -> Option<Arc<dyn Provider>> {
        self.lock_cfg().provider.clone()
    }

    /// Returns a snapshot of the active permission engine.
    pub fn permissions(&self) -> Arc<Engine> {
        self.lock_cfg().permissions.clone()
    }

    /// The current session transcript, if any.
    pub fn session(&self) -> Option<Arc<Session>> {
        self.inner
            .session
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// The active workspace root.
    pub fn work_dir(&self) -> &Path {
        &self.inner.work_dir
    }

    /// The tool registry in use.
    pub fn registry(&self) -> &Registry {
        &self.inner.registry
    }

    /// The shared todo store.
    pub fn todos(&self) -> &Arc<TodoStore> {
        &self.inner.todos
    }

    /// The language-server manager installed on the agent, if any.
    pub fn lsp(&self) -> Option<Arc<LspManager>> {
        self.inner.lsp.clone()
    }

    /// The job manager shared by the registry's background bash jobs.
    pub fn job_manager(&self) -> Arc<JobManager> {
        self.inner.registry.job_manager()
    }

    /// The current OS sandbox policy applied to shell commands.
    pub fn sandbox(&self) -> SandboxPolicy {
        self.lock_cfg().sandbox
    }

    /// Replaces the OS sandbox policy. Safe to call while a turn is running.
    pub fn set_sandbox(&self, sandbox: SandboxPolicy) {
        self.lock_cfg_mut().sandbox = sandbox;
    }

    /// Whether super-yolo mode is currently active.
    pub fn is_super_yolo(&self) -> bool {
        self.lock_cfg().permissions.is_super_yolo()
    }

    /// Enables or disables super-yolo mode.
    ///
    /// Enabling it switches the permission mode to `yolo` and disables the OS
    /// sandbox; disabling it restores the sandbox policy that was active before.
    pub fn set_super_yolo(&self, enabled: bool) {
        let mut cfg = self.lock_cfg_mut();
        cfg.permissions.set_super_yolo(enabled);
        if enabled {
            cfg.config.permission_mode = "yolo".to_string();
            if cfg.sandbox_before_yolo.is_none() {
                cfg.sandbox_before_yolo = Some(cfg.sandbox);
            }
            cfg.sandbox = SandboxPolicy::disabled();
        } else if let Some(sandbox) = cfg.sandbox_before_yolo.take() {
            cfg.sandbox = sandbox;
        }
    }

    /// The configured model name.
    pub fn model(&self) -> String {
        self.lock_cfg().config.model.clone()
    }

    /// The configured reasoning effort (empty when unset).
    pub fn reasoning_effort(&self) -> String {
        self.lock_cfg().config.reasoning_effort.clone()
    }

    /// Cumulative token usage and estimated cost for the session.
    pub fn total_usage(&self) -> (Usage, f64) {
        let state = self.lock_state();
        (state.total_usage.clone(), state.total_cost)
    }

    /// A copy of the active history.
    pub fn history(&self) -> Vec<Message> {
        self.lock_state().history.clone()
    }

    /// The number of completed user turns.
    pub fn turn(&self) -> usize {
        self.lock_state().turn
    }

    /// Whether a turn is currently executing.
    pub fn in_turn(&self) -> bool {
        self.lock_state().in_turn
    }

    /// Alias for [`Agent::in_turn`].
    pub fn is_running(&self) -> bool {
        self.in_turn()
    }

    /// The system prompt that will be sent with the next request.
    pub fn system_prompt(&self) -> String {
        let (custom, default_prompt) = {
            let cfg = self.lock_cfg();
            (cfg.system_prompt.clone(), cfg.default_prompt)
        };
        if !custom.trim().is_empty() && (!default_prompt || custom != SYSTEM_PROMPT) {
            return custom;
        }
        if let Some(cached) = self
            .inner
            .prompt
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
        {
            return cached;
        }
        // Resolve the model before taking the prompt lock so lock ordering
        // stays cfg -> prompt everywhere and can never invert.
        let text = effective_default_system_prompt(&self.model());
        let mut guard = self
            .inner
            .prompt
            .write()
            .unwrap_or_else(|err| err.into_inner());
        guard.get_or_insert_with(|| text.clone()).clone()
    }

    // -----------------------------------------------------------------------
    // Runtime configuration
    // -----------------------------------------------------------------------

    /// Switches the model used for subsequent provider requests.
    pub fn set_model(&self, model: impl Into<String>) {
        {
            let mut cfg = self.lock_cfg_mut();
            cfg.config.model = model.into();
        }
        self.refresh_default_prompt();
    }

    /// Updates the reasoning effort sent with provider requests.
    ///
    /// An empty effort clears the setting.
    pub fn set_reasoning_effort(&self, effort: impl Into<String>) {
        self.lock_cfg_mut().config.reasoning_effort = effort.into();
    }

    /// Replaces the permission engine used for subsequent tool calls.
    ///
    /// Safe to call while a turn is running.
    pub fn set_permissions(&self, permissions: Arc<Engine>) {
        self.lock_cfg_mut().permissions = permissions;
    }

    /// Replaces the permission mode, preserving the rest of the policy.
    pub fn set_permission_mode(&self, mode: Mode) {
        let mut cfg = self.lock_cfg_mut();
        let mut policy = cfg.permissions.policy().clone();
        policy.mode = mode;
        let engine = Engine::new(policy);
        for grant in cfg.permissions.session_grants() {
            engine.allow_key_for_session(grant);
        }
        cfg.permissions = Arc::new(engine);
        cfg.config.permission_mode = mode.as_str().to_string();
    }

    /// Replaces the model provider. A running turn finishes with the provider it
    /// started with.
    pub fn set_provider(&self, provider: Option<Arc<dyn Provider>>) {
        self.lock_cfg_mut().provider = provider;
    }

    fn refresh_default_prompt(&self) {
        let text = effective_default_system_prompt(&self.model());
        *self
            .inner
            .prompt
            .write()
            .unwrap_or_else(|err| err.into_inner()) = Some(text);
    }

    // -----------------------------------------------------------------------
    // Steering
    // -----------------------------------------------------------------------

    /// Queues a mid-turn steering message and immediately interrupts the active
    /// stream or tool batch so the model pivots right away.
    ///
    /// Returns `false` for empty or whitespace-only text. Safe to call from any
    /// thread, including from an event, approval, or tool callback.
    pub fn steer(&self, text: impl AsRef<str>) -> bool {
        let text = text.as_ref().trim();
        if text.is_empty() {
            return false;
        }
        let cancel = {
            let mut steer = self.lock_steer();
            steer.pending.push(text.to_string());
            steer.step_cancel.clone()
        };
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
        true
    }

    /// Number of steering messages waiting to be drained.
    pub fn pending_steers(&self) -> usize {
        self.lock_steer().pending.len()
    }

    /// Drops queued steering messages without injecting them.
    pub fn clear_steers(&self) {
        self.lock_steer().pending.clear();
    }

    fn set_step_cancel(&self, cancel: Option<CancellationToken>) {
        self.lock_steer().step_cancel = cancel;
    }

    fn drain_steers(&self, turn: usize, step: usize) -> bool {
        let steers = {
            let mut steer = self.lock_steer();
            if steer.pending.is_empty() {
                return false;
            }
            std::mem::take(&mut steer.pending)
        };
        let combined = steers.join("\n\n");
        if let Err(err) = self.append_message(Message::user(combined.clone()), false) {
            self.emit(
                Event::new(EventType::Error)
                    .at(turn, step)
                    .with_message(err.to_string()),
            );
            return false;
        }
        self.emit(
            Event::new(EventType::Steer)
                .at(turn, step)
                .with_message(combined),
        );
        true
    }

    // -----------------------------------------------------------------------
    // Session lifecycle
    // -----------------------------------------------------------------------

    /// Makes `session` the active transcript, restoring history and accounting.
    ///
    /// A fresh empty session is treated as a new conversation and will receive
    /// the dynamic initial context again; a populated session will not.
    pub async fn switch_session(&self, session: Option<Arc<Session>>) {
        let _run = self.inner.run.lock().await;
        self.clear_steers();
        self.set_step_cancel(None);
        *self
            .inner
            .session
            .write()
            .unwrap_or_else(|err| err.into_inner()) = session.clone();

        let Some(session) = session else {
            let mut state = self.lock_state_mut();
            state.history.clear();
            state.total_usage = Usage::default();
            state.total_cost = 0.0;
            state.turn = 0;
            state.first_user_sent = false;
            reset_context_tracking(&mut state);
            return;
        };

        let history = session.replay_messages();
        let (usage, cost) = session.usage();
        let mut state = self.lock_state_mut();
        state.turn = count_user_messages(&history);
        state.first_user_sent = state.turn > 0;
        state.history = history;
        state.total_usage = usage;
        state.total_cost = cost;
        reset_context_tracking(&mut state);
    }

    /// Reloads history and accounting from the active session transcript.
    pub async fn restore_from_session(&self) -> Result<(), AgentError> {
        let _run = self.inner.run.lock().await;
        let Some(session) = self.session() else {
            return Err(AgentError::Message(
                "no active session to restore".to_string(),
            ));
        };
        let history = session.replay_messages();
        let (usage, cost) = session.usage();
        let mut state = self.lock_state_mut();
        state.turn = count_user_messages(&history);
        state.first_user_sent = state.turn > 0;
        state.history = history;
        state.total_usage = usage;
        state.total_cost = cost;
        reset_context_tracking(&mut state);
        Ok(())
    }

    /// Clears the in-memory history and session accounting.
    ///
    /// The on-disk transcript is left untouched; use [`Agent::switch_session`]
    /// or [`Agent::restore_from_session`] to reload it.
    pub fn clear_history(&self) {
        let mut state = self.lock_state_mut();
        state.history.clear();
        state.total_usage = Usage::default();
        state.total_cost = 0.0;
        state.turn = 0;
        state.first_user_sent = false;
        reset_context_tracking(&mut state);
    }

    /// Restores the workspace to the state before checkpoint `turn_id` and, when
    /// a session is attached, rewinds the transcript to the matching user turn.
    pub async fn rewind_to(&self, turn_id: i64) -> Result<RestoreResult, AgentError> {
        let _run = self.inner.run.lock().await;
        let Some(checkpoints) = &self.inner.checkpoints else {
            return Err(AgentError::NoCheckpoints);
        };
        let result = checkpoints.rewind_to(turn_id)?;
        if let Some(session) = self.session() {
            let target = usize::try_from(turn_id.saturating_sub(1)).unwrap_or(0);
            session.truncate_to_turn(target)?;
            let history = session.replay_messages();
            let (usage, cost) = session.usage();
            let mut state = self.lock_state_mut();
            state.turn = count_user_messages(&history);
            state.first_user_sent = state.turn > 0;
            state.history = history;
            state.total_usage = usage;
            state.total_cost = cost;
            reset_context_tracking(&mut state);
        }
        Ok(result)
    }

    /// Undoes the latest committed checkpoint turn.
    pub async fn rewind_last(&self) -> Result<RestoreResult, AgentError> {
        let _run = self.inner.run.lock().await;
        let Some(checkpoints) = &self.inner.checkpoints else {
            return Err(AgentError::NoCheckpoints);
        };
        Ok(checkpoints.undo()?)
    }

    // -----------------------------------------------------------------------
    // Context accounting
    // -----------------------------------------------------------------------

    /// The parent agent's current single-request context size in tokens.
    ///
    /// When provider usage is known this anchors on the last request's exact
    /// `prompt_tokens` plus retained completion tokens and any subsequent
    /// user/tool message deltas. Sub-agent usage is never included.
    pub fn context_tokens(&self) -> usize {
        let (last_prompt, history) = {
            let state = self.lock_state();
            (state.last_prompt_tokens, state.history.clone())
        };
        if last_prompt > 0 {
            let state = self.lock_state();
            let mut retained = state.last_completion_tokens;
            if !state.in_turn && state.last_reasoning_tokens > 0 {
                retained = retained.saturating_sub(state.last_reasoning_tokens);
            }
            return last_prompt + retained + state.pending_context_chars / 4;
        }
        self.estimate_tokens_for(&history)
    }

    /// Estimates the current single-request token count from characters.
    pub fn estimate_tokens(&self) -> usize {
        let history = self.history();
        self.estimate_tokens_for(&history)
    }

    fn estimate_tokens_for(&self, history: &[Message]) -> usize {
        estimate_tokens(
            &self.system_prompt(),
            history,
            &self.inner.registry.definitions(),
        )
    }

    fn context_window(&self) -> usize {
        self.provider()
            .map(|provider| provider.model_info(&self.model()).context_window)
            .filter(|window| *window > 0)
            .unwrap_or(DEFAULT_CONTEXT_WINDOW)
    }

    fn should_auto_compact(&self) -> bool {
        if self.provider().is_none() {
            return false;
        }
        let config = self.config_snapshot();
        let threshold = if config.auto_compact_threshold <= 0.0 {
            DEFAULT_AUTO_COMPACT_THRESHOLD
        } else {
            config.auto_compact_threshold
        };
        let window = self.context_window();
        let tokens = self.context_tokens().max(self.estimate_tokens());
        tokens > 0 && tokens as f64 >= threshold * window as f64
    }

    // -----------------------------------------------------------------------
    // Event emission
    // -----------------------------------------------------------------------

    fn emit(&self, event: Event) {
        if let Some(handler) = &self.inner.handlers.on_event {
            handler(&event);
        }
    }

    fn session_id(&self) -> String {
        self.session()
            .map(|session| session.id().to_string())
            .unwrap_or_default()
    }

    // -----------------------------------------------------------------------
    // Run turn
    // -----------------------------------------------------------------------

    /// Runs one full user turn: appends the user message, streams model
    /// responses, executes tools, and persists everything.
    ///
    /// `cancel` aborts the whole turn. To pivot the turn without ending it use
    /// [`Agent::steer`].
    pub async fn run_turn(
        &self,
        user_input: impl Into<String>,
        attachments: Vec<ContentPart>,
        cancel: CancellationToken,
    ) -> Result<TurnResult, AgentError> {
        let _run = self.inner.run.lock().await;

        let user_input = user_input.into();
        let Some(provider) = self.provider() else {
            self.emit(
                Event::new(EventType::Error).with_message(AgentError::NoProvider.to_string()),
            );
            return Err(AgentError::NoProvider);
        };
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }

        // Steers queued while no turn was running must never leak into this or
        // a later turn.
        self.clear_steers();

        let config = self.config_snapshot();

        if has_image_parts(&attachments) {
            let capabilities = provider.model_info(&config.model);
            if !capabilities.supports_vision {
                let message = format!(
                    "agent: model {:?} does not support image attachments (vision is disabled for this model)",
                    config.model
                );
                self.emit(Event::new(EventType::Error).with_message(message.clone()));
                return Err(AgentError::Message(message));
            }
        }

        let (turn, start_usage, start_cost, first_turn) = {
            let mut state = self.lock_state_mut();
            let first_turn = !state.first_user_sent;
            state.turn += 1;
            state.first_user_sent = true;
            state.in_turn = true;
            (
                state.turn,
                state.total_usage.clone(),
                state.total_cost,
                first_turn,
            )
        };

        let global_config_dir = config_dir().ok();
        let text = compose_user_message(
            &self.inner.work_dir,
            &user_input,
            global_config_dir.as_deref(),
            first_turn,
        );
        let mut user_message = Message::user(text.clone());
        if !attachments.is_empty() {
            let mut parts = Vec::with_capacity(attachments.len() + 1);
            parts.push(ContentPart::text(text));
            parts.extend(attachments);
            user_message.parts = parts;
            user_message.content.clear();
        }
        let mut result = TurnResult {
            turn,
            stop_reason: StopReason::Complete,
            ..TurnResult::default()
        };

        if let Err(err) = self.append_message(user_message, false) {
            // Route through `finish_turn` so `in_turn` is cleared and a
            // turn_end event is emitted; returning early here used to leave
            // the agent permanently stuck inside a turn.
            return self.finish_turn(
                result,
                turn,
                &start_usage,
                start_cost,
                StopReason::Error,
                Some(err),
            );
        }

        self.emit(
            Event::new(EventType::TurnStart)
                .at(turn, 0)
                .with_message("turn started"),
        );

        let mut max_steps = config.max_steps;
        if max_steps <= 0 {
            max_steps = DEFAULT_MAX_STEPS;
        }
        if self.permissions().mode() == Mode::Yolo
            && (config.max_steps <= 0 || config.max_steps == DEFAULT_MAX_STEPS)
        {
            max_steps = 1000;
        }

        let mut steps = 0usize;
        let mut compacted = false;
        let mut last_auto_compact_tokens = 0usize;
        let mut auto_compact_disabled = false;

        loop {
            if cancel.is_cancelled() {
                result.compacted = compacted;
                return self.finish_turn(
                    result,
                    turn,
                    &start_usage,
                    start_cost,
                    StopReason::Cancelled,
                    Some(AgentError::Cancelled),
                );
            }
            if steps as i64 >= max_steps {
                result.compacted = compacted;
                return self.finish_turn(
                    result,
                    turn,
                    &start_usage,
                    start_cost,
                    StopReason::MaxSteps,
                    None,
                );
            }
            steps += 1;

            // A steer that arrived before the step cancel hook was installed
            // must be incorporated before building the request.
            if self.drain_steers(turn, steps) && cancel.is_cancelled() {
                result.compacted = compacted;
                return self.finish_turn(
                    result,
                    turn,
                    &start_usage,
                    start_cost,
                    StopReason::Cancelled,
                    Some(AgentError::Cancelled),
                );
            }

            let request = self.build_request();
            self.cache_debug(&request, steps);

            let step_cancel = cancel.child_token();
            self.set_step_cancel(Some(step_cancel.clone()));
            let mut outcome = self
                .stream_with_retry(
                    &provider,
                    &step_cancel,
                    cancel.clone(),
                    request,
                    turn,
                    steps,
                )
                .await;

            if let Some(err) = outcome.error.take() {
                self.set_step_cancel(None);
                // A steer interrupted this step while the turn context is
                // still alive: preserve partial text, inject the steer and
                // pivot to the next step. A genuine provider error with a
                // steer pending must never be swallowed.
                if !cancel.is_cancelled()
                    && step_cancel.is_cancelled()
                    && self.pending_steers() > 0
                    && err.is_cancelled()
                {
                    let stream = std::mem::take(&mut outcome.result);
                    if !stream.text.is_empty() || !stream.reasoning.is_empty() {
                        let partial = Message {
                            role: Role::Assistant,
                            content: stream.text.clone(),
                            reasoning_content: stream.reasoning.clone(),
                            ..Message::default()
                        };
                        if let Err(append_err) = self.append_message(partial, false) {
                            result.compacted = compacted;
                            return self.finish_turn(
                                result,
                                turn,
                                &start_usage,
                                start_cost,
                                StopReason::Error,
                                Some(append_err),
                            );
                        }
                        result.text.push_str(&stream.text);
                        result.reasoning.push_str(&stream.reasoning);
                        result.stream_duration += stream.duration;
                        result.text_duration += stream.text_duration;
                        result.text_tokens += stream.text_tokens;
                    }
                    result.steps = steps;
                    if self.drain_steers(turn, steps) && (steps as i64) < max_steps {
                        continue;
                    }
                }
                if cancel.is_cancelled() {
                    result.compacted = compacted;
                    return self.finish_turn(
                        result,
                        turn,
                        &start_usage,
                        start_cost,
                        StopReason::Cancelled,
                        Some(AgentError::Cancelled),
                    );
                }
                result.compacted = compacted || err.is_context_too_long();
                return self.finish_turn(
                    result,
                    turn,
                    &start_usage,
                    start_cost,
                    StopReason::Error,
                    Some(err),
                );
            }

            let stream = outcome.result;
            // The step token stays installed through the tool batch so a steer
            // can interrupt a running tool; it is cleared after the batch.
            if stream.compacted {
                compacted = true;
            }
            result.stream_duration += stream.duration;
            result.text_duration += stream.text_duration;
            result.text_tokens += stream.text_tokens;
            if stream.usage.total_tokens > 0
                || stream.usage.prompt_tokens > 0
                || stream.usage.completion_tokens > 0
            {
                let mut state = self.lock_state_mut();
                state.last_prompt_tokens = stream.usage.prompt_tokens;
                state.last_completion_tokens = stream.usage.completion_tokens;
                state.last_reasoning_tokens = stream.usage.reasoning_tokens;
                state.pending_context_chars = 0;
            }

            let assistant = Message {
                role: Role::Assistant,
                content: stream.text.clone(),
                reasoning_content: stream.reasoning.clone(),
                tool_calls: stream.tool_calls.clone(),
                ..Message::default()
            };
            if let Err(err) = self.append_message(assistant, false) {
                result.compacted = compacted;
                return self.finish_turn(
                    result,
                    turn,
                    &start_usage,
                    start_cost,
                    StopReason::Error,
                    Some(err),
                );
            }
            result.text.push_str(&stream.text);
            result.reasoning.push_str(&stream.reasoning);
            result.steps = steps;
            result.tool_calls += stream.tool_calls.len();

            // Budget is checked before tools run. Pending calls get explicit
            // "not executed" results so the transcript stays valid.
            let current_cost = self.lock_state().total_cost;
            if config.max_cost_usd > 0.0 && current_cost >= config.max_cost_usd {
                self.set_step_cancel(None);
                self.append_skipped_tool_results(
                    turn,
                    steps,
                    &stream.tool_calls,
                    "cost budget exceeded",
                )
                .await;
                result.compacted = compacted;
                return self.finish_turn(
                    result,
                    turn,
                    &start_usage,
                    start_cost,
                    StopReason::Budget,
                    None,
                );
            }

            if stream.tool_calls.is_empty() {
                self.set_step_cancel(None);
                // A steer that arrived while the final answer streamed keeps
                // the turn going so the model can respond immediately.
                let current_cost = self.lock_state().total_cost;
                let budget_exceeded =
                    config.max_cost_usd > 0.0 && current_cost >= config.max_cost_usd;
                if self.drain_steers(turn, steps)
                    && (steps as i64) < max_steps
                    && !cancel.is_cancelled()
                    && !budget_exceeded
                {
                    continue;
                }
                result.compacted = compacted;
                return self.finish_turn(
                    result,
                    turn,
                    &start_usage,
                    start_cost,
                    StopReason::Complete,
                    None,
                );
            }

            // If a steer already arrived before the tool batch started, skip
            // the stale calls so the model pivots immediately.
            if self.pending_steers() > 0 && !cancel.is_cancelled() {
                self.append_skipped_tool_results(
                    turn,
                    steps,
                    &stream.tool_calls,
                    "interrupted by user steer",
                )
                .await;
                self.drain_steers(turn, steps);
                continue;
            }

            self.run_tool_batch(&step_cancel, turn, steps, &stream.tool_calls)
                .await;
            self.set_step_cancel(None);
            self.drain_steers(turn, steps);

            // Auto compaction runs after the tool batch, before the next model
            // request. Remember how much it reduced so a turn whose context
            // cannot shrink further does not compact on every step.
            if !auto_compact_disabled && self.should_auto_compact() {
                let tokens_before = self.context_tokens();
                if last_auto_compact_tokens > 0 {
                    let margin = (self.context_window() / 50).max(1000);
                    if tokens_before < last_auto_compact_tokens + margin {
                        continue;
                    }
                }
                match self
                    .compact_internal(
                        &cancel,
                        "automatic compaction: context threshold reached",
                        "auto",
                    )
                    .await
                {
                    Err(err) => {
                        self.emit(
                            Event::new(EventType::Error)
                                .at(turn, steps)
                                .with_message(format!("auto compaction failed: {err}")),
                        );
                    }
                    Ok(_) => {
                        compacted = true;
                        let tokens_after = self.context_tokens();
                        last_auto_compact_tokens = tokens_after;
                        if tokens_before == 0
                            || tokens_after >= tokens_before
                            || tokens_after as f64 > tokens_before as f64 * 0.95
                        {
                            auto_compact_disabled = true;
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_turn(
        &self,
        mut result: TurnResult,
        turn: usize,
        start_usage: &Usage,
        start_cost: f64,
        reason: StopReason,
        error: Option<AgentError>,
    ) -> Result<TurnResult, AgentError> {
        let (total_usage, total_cost) = {
            let mut state = self.lock_state_mut();
            state.in_turn = false;
            (state.total_usage.clone(), state.total_cost)
        };
        // Any steer left over belongs to no active step; dropping it here
        // guarantees it can never leak into the next turn.
        self.clear_steers();
        self.set_step_cancel(None);

        result.stop_reason = reason;
        result.usage = usage_diff(&total_usage, start_usage);
        result.cost_usd = total_cost - start_cost;
        result.total_usage = total_usage;
        result.total_cost_usd = total_cost;
        result.cache_hit_rate = cache_hit_rate(&result.total_usage);
        result.context_tokens = self.context_tokens();
        result.duration_ms = duration_millis(result.stream_duration);
        if result.duration_ms == 0
            && (result.usage.total_tokens > 0
                || result.usage.prompt_tokens > 0
                || result.usage.completion_tokens > 0)
        {
            result.duration_ms = 1;
        }
        result.tokens_per_sec = tokens_per_sec(result.text_tokens, result.text_duration);

        if let Some(err) = &error {
            self.emit(
                Event::new(EventType::Error)
                    .at(turn, 0)
                    .with_reason(reason.as_str())
                    .with_message(err.to_string()),
            );
        }

        let mut event = Event::new(EventType::TurnEnd)
            .at(turn, 0)
            .with_reason(reason.as_str())
            .with_message(result.text.clone());
        event.usage = Some(result.usage.clone());
        event.cost_usd = result.cost_usd;
        event.total_cost_usd = result.total_cost_usd;
        event.cache_hit_rate = result.cache_hit_rate;
        event.context_tokens = result.context_tokens;
        event.duration_ms = result.duration_ms;
        event.tokens_per_sec = result.tokens_per_sec;
        self.emit(event);
        // Event handlers may attempt to steer in response to turn_end; there is
        // no active turn left to receive such a message.
        self.clear_steers();

        match error {
            Some(err) => Err(err),
            None => Ok(result),
        }
    }

    // -----------------------------------------------------------------------
    // Streaming
    // -----------------------------------------------------------------------

    /// Streams one response, compacting and retrying exactly once when the
    /// provider reports that the context window was exceeded.
    async fn stream_with_retry(
        &self,
        provider: &Arc<dyn Provider>,
        step_cancel: &CancellationToken,
        turn_cancel: CancellationToken,
        request: ChatRequest,
        turn: usize,
        step: usize,
    ) -> StreamOutcome {
        let outcome = self
            .stream_once(provider, step_cancel, &request, turn, step)
            .await;
        let Some(err) = outcome.error.as_ref() else {
            return outcome;
        };
        if !err.is_context_too_long() {
            return outcome;
        }

        self.emit(
            Event::new(EventType::Error)
                .at(turn, step)
                .with_reason("context_too_long")
                .with_message("context window exceeded; compacting and retrying once"),
        );
        if let Err(compact_err) = self
            .compact_internal(&turn_cancel, "context window exceeded", "context_too_long")
            .await
        {
            let error = if compact_err.is_cancelled() {
                AgentError::Cancelled
            } else {
                AgentError::Message(format!("agent: automatic compaction failed: {compact_err}"))
            };
            return StreamOutcome {
                result: outcome.result,
                error: Some(error),
            };
        }

        let request = self.build_request();
        self.cache_debug(&request, step);
        let mut retried = self
            .stream_once(provider, step_cancel, &request, turn, step)
            .await;
        if retried.error.is_none() {
            retried.result.compacted = true;
        }
        retried
    }

    /// Performs one provider stream and emits live deltas and usage.
    async fn stream_once(
        &self,
        provider: &Arc<dyn Provider>,
        cancel: &CancellationToken,
        request: &ChatRequest,
        turn: usize,
        step: usize,
    ) -> StreamOutcome {
        let start = Instant::now();
        let mut stream = match provider.stream(request.clone(), cancel.clone()).await {
            Ok(stream) => stream,
            Err(err) => {
                return StreamOutcome {
                    result: StreamResult::default(),
                    error: Some(map_provider_error(err)),
                };
            }
        };

        let mut result = StreamResult::default();
        let mut calls: Vec<Option<ToolCall>> = Vec::new();
        let mut text_start: Option<Instant> = None;
        let mut text_end: Option<Instant> = None;
        let mut text_chars = 0usize;

        while let Some(event) = stream.recv().await {
            match event {
                StreamEvent::ReasoningDelta(text) => {
                    result.reasoning.push_str(&text);
                    self.emit(
                        Event::new(EventType::ReasoningDelta)
                            .at(turn, step)
                            .with_text(text),
                    );
                }
                StreamEvent::TextDelta(text) => {
                    let now = Instant::now();
                    text_start.get_or_insert(now);
                    text_end = Some(now);
                    text_chars += text.chars().count();
                    result.text.push_str(&text);
                    self.emit(
                        Event::new(EventType::TextDelta)
                            .at(turn, step)
                            .with_text(text),
                    );
                }
                StreamEvent::ToolCallStart { index, id, name } => {
                    if index >= MAX_TOOL_CALL_INDEX {
                        continue;
                    }
                    let call = ensure_call(&mut calls, index);
                    if !id.is_empty() {
                        call.id = id;
                    }
                    if !name.is_empty() {
                        call.function.name = name;
                    }
                }
                StreamEvent::ToolCallDelta { index, arguments } => {
                    if index >= MAX_TOOL_CALL_INDEX {
                        continue;
                    }
                    let call = ensure_call(&mut calls, index);
                    call.function.arguments.push_str(&arguments);
                }
                StreamEvent::ToolCallDone {
                    index,
                    id,
                    name,
                    arguments,
                } => {
                    if index >= MAX_TOOL_CALL_INDEX {
                        continue;
                    }
                    let call = ensure_call(&mut calls, index);
                    if !id.is_empty() {
                        call.id = id;
                    }
                    if !name.is_empty() {
                        call.function.name = name;
                    }
                    call.function.arguments = arguments;
                }
                StreamEvent::Usage(usage) => {
                    result.usage = usage.clone();
                    let text_tokens = answer_text_tokens(&usage, text_chars, !calls.is_empty());
                    let text_elapsed = text_phase_duration(text_start, text_end, text_chars);
                    self.record_usage(
                        request,
                        &usage,
                        turn,
                        step,
                        start.elapsed(),
                        tokens_per_sec(text_tokens, text_elapsed),
                    );
                }
                StreamEvent::Done { .. } => break,
                StreamEvent::Error(err) => {
                    result.duration = start.elapsed();
                    result.text_duration = text_phase_duration(text_start, text_end, text_chars);
                    result.text_tokens =
                        answer_text_tokens(&result.usage, text_chars, !calls.is_empty());
                    return StreamOutcome {
                        result,
                        error: Some(map_provider_error(err)),
                    };
                }
            }
        }

        result.duration = start.elapsed();
        result.text_duration = text_phase_duration(text_start, text_end, text_chars);
        result.text_tokens = answer_text_tokens(&result.usage, text_chars, !calls.is_empty());

        if cancel.is_cancelled() {
            return StreamOutcome {
                result,
                error: Some(AgentError::Cancelled),
            };
        }

        for (index, call) in calls.into_iter().enumerate() {
            let Some(mut call) = call else { continue };
            if call.id.is_empty() {
                call.id = format!("call_{turn}_{index}");
            }
            if call.call_type.is_empty() {
                call.call_type = "function".to_string();
            }
            result.tool_calls.push(call);
        }
        StreamOutcome {
            result,
            error: None,
        }
    }

    // -----------------------------------------------------------------------
    // Request construction
    // -----------------------------------------------------------------------

    fn build_request(&self) -> ChatRequest {
        let history = self.history();
        let config = self.config_snapshot();
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.push(Message::system(self.system_prompt()));
        messages.extend(prepare_messages_for_request(&history));
        ChatRequest {
            model: config.model,
            messages,
            tools: self.inner.registry.definitions(),
            reasoning_effort: config.reasoning_effort,
            stream: true,
            ..ChatRequest::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn cache_debug(&self, request: &ChatRequest, step: usize) {
        let config = self.config_snapshot();
        if !config.debug_cache {
            return;
        }
        let prefix = prefix_hash(request).unwrap_or_default();
        let sys_tools = system_tools_hash(request).unwrap_or_default();

        let (turn, warning, hit_rate) = {
            let mut state = self.lock_state_mut();
            let mut warning = String::new();
            if !state.last_system_tools_hash.is_empty() && sys_tools != state.last_system_tools_hash
            {
                warning = "system prompt or tool definitions changed unexpectedly; cache prefix was invalidated".to_string();
            }
            if step > 1
                && let Some(previous) = &state.last_req_messages
                && !messages_prefix(previous, &request.messages)
                && warning.is_empty()
            {
                warning = "request prefix diverged from the previous step".to_string();
            }
            let turn = state.turn;
            let hit_rate = cache_hit_rate(&state.total_usage);
            state.last_prefix_hash = prefix.clone();
            state.last_system_tools_hash = sys_tools.clone();
            state.last_req_messages = Some(request.messages.clone());
            (turn, warning, hit_rate)
        };

        let mut event = Event::new(EventType::CacheDebug).at(turn, step);
        event.prefix_hash = prefix;
        event.system_tools_hash = sys_tools;
        event.cache_hit_rate = hit_rate;
        event.message = warning.clone();
        self.emit(event);

        if !warning.is_empty() {
            self.emit(
                Event::new(EventType::Error)
                    .at(turn, step)
                    .with_reason("cache_prefix_diverged")
                    .with_message(format!("cache warning: {warning}")),
            );
        }
    }

    fn record_usage(
        &self,
        request: &ChatRequest,
        usage: &Usage,
        turn: usize,
        step: usize,
        elapsed: Duration,
        speed: f64,
    ) {
        let cost = self.cost_for_usage(usage);
        let (total_cost, total_usage) = {
            let mut state = self.lock_state_mut();
            state.total_usage = add_usage(&state.total_usage, usage);
            state.total_cost += cost;
            state.last_prompt_tokens = usage.prompt_tokens;
            state.last_completion_tokens = usage.completion_tokens;
            state.last_reasoning_tokens = usage.reasoning_tokens;
            state.pending_context_chars = 0;
            (state.total_cost, state.total_usage.clone())
        };

        let prefix = prefix_hash(request).unwrap_or_default();
        if let Some(session) = self.session() {
            let _ = session.append_usage_with_duration(usage.clone(), cost, &prefix, elapsed);
        }

        let mut event = Event::new(EventType::Usage).at(turn, step);
        event.usage = Some(usage.clone());
        event.cost_usd = cost;
        event.total_cost_usd = total_cost;
        event.cache_hit_rate = cache_hit_rate(&total_usage);
        event.context_tokens = self.context_tokens();
        event.duration_ms = duration_millis(elapsed);
        event.tokens_per_sec = speed;
        let budget = self.config_snapshot().max_cost_usd;
        if budget > 0.0 {
            event.budget_ratio = total_cost / budget;
            event.budget_limit_usd = budget;
        }
        self.emit(event);
    }

    fn cost_for_usage(&self, usage: &Usage) -> f64 {
        let config = self.config_snapshot();
        let mut miss = usage.prompt_cache_miss_tokens;
        if miss == 0 {
            miss = usage
                .prompt_tokens
                .saturating_sub(usage.prompt_cache_hit_tokens);
        }
        config.estimate_cost(
            &config.model,
            usage.prompt_cache_hit_tokens as u64,
            miss as u64,
            usage.completion_tokens as u64,
            Utc::now(),
        )
    }

    // -----------------------------------------------------------------------
    // Tool execution
    // -----------------------------------------------------------------------

    async fn run_tool_batch(
        &self,
        cancel: &CancellationToken,
        turn: usize,
        step: usize,
        calls: &[ToolCall],
    ) {
        let config = self.config_snapshot();
        let on_approve = self.inner.handlers.on_approve.clone();
        let hooks = self.inner.hooks.clone();

        let mut prepared: Vec<PreparedCall> = calls
            .iter()
            .map(|call| PreparedCall {
                call: call.clone(),
                tool: None,
                ready: false,
                blocked: ToolResult::default(),
            })
            .collect();

        for index in 0..prepared.len() {
            // A steer or cancellation that arrived while an earlier approval
            // was pending must never produce ghost approval prompts.
            if cancel.is_cancelled() || self.pending_steers() > 0 {
                block_rest(
                    &mut prepared,
                    index,
                    if self.pending_steers() > 0 {
                        "skipped: interrupted by user steer"
                    } else {
                        "skipped: cancelled"
                    },
                );
                break;
            }

            let call = prepared[index].call.clone();
            let Some(tool) = self.inner.registry.get(&call.function.name) else {
                prepared[index].blocked =
                    ToolResult::failure(format!("unknown tool {:?}", call.function.name));
                continue;
            };
            prepared[index].tool = Some(tool.clone());

            let args = parse_arguments(&call.function.arguments);
            let path = extract_path(&args);
            let (command, is_read_only) =
                tool_permission_args(&call.function.name, &args, tool.is_read_only());
            let mut check = CheckRequest::new(call.function.name.clone())
                .in_work_dir(self.inner.work_dir.clone());
            check.is_read_only = is_read_only;
            check.is_web = tool.is_web();
            check.path = path.clone();
            check.command = command.clone();
            // Read the live permission engine on each tool call so toggling
            // YOLO (or another mode) mid-batch takes effect immediately.
            let permissions = self.permissions();
            let decision = permissions.check(&check);

            match decision.kind() {
                tern_permission::DecisionKind::Deny => {
                    prepared[index].blocked =
                        ToolResult::failure(format!("permission denied: {}", decision.reason()));
                    continue;
                }
                tern_permission::DecisionKind::Ask => {
                    let Some(on_approve) = on_approve.clone() else {
                        prepared[index].blocked = ToolResult::failure(format!(
                            "permission required but no interactive approver is available: {}",
                            decision.reason()
                        ));
                        continue;
                    };
                    // Re-check immediately before prompting: the previous
                    // approval may have taken long enough for a steer to
                    // arrive.
                    if cancel.is_cancelled() || self.pending_steers() > 0 {
                        block_rest(
                            &mut prepared,
                            index,
                            if self.pending_steers() > 0 {
                                "skipped: interrupted by user steer"
                            } else {
                                "skipped: cancelled"
                            },
                        );
                        break;
                    }
                    let mut approval = ApprovalRequest {
                        tool_name: call.function.name.clone(),
                        args: if args.is_null() {
                            None
                        } else {
                            Some(args.clone())
                        },
                        reason: decision.reason().to_string(),
                        path: path.clone(),
                        command: command.clone(),
                        is_web: tool.is_web(),
                        read_only: is_read_only,
                        session_id: self.session_id(),
                        turn,
                        step,
                        diff: String::new(),
                    };
                    if !is_read_only {
                        approval.diff = self.diff_preview(&call.function.name, &args);
                    }
                    let mut event = Event::new(EventType::ApprovalRequest).at(turn, step);
                    event.tool_name = approval.tool_name.clone();
                    event.args = approval.args.clone();
                    event.reason = approval.reason.clone();
                    event.diff = approval.diff.clone();
                    self.emit(event);

                    match on_approve(approval).await {
                        Err(err) => {
                            prepared[index].blocked =
                                ToolResult::failure(format!("approval failed: {err}"));
                            continue;
                        }
                        Ok(false) => {
                            prepared[index].blocked = ToolResult::failure(format!(
                                "user denied the tool call: {}",
                                decision.reason()
                            ));
                            continue;
                        }
                        Ok(true) => {}
                    }
                }
                tern_permission::DecisionKind::Allow => {}
            }

            if let Some(hooks) = &hooks {
                let (result, _run) = hooks
                    .run_before_tool(&call.function.name, Some(args.clone()))
                    .await;
                if !result.allow {
                    let mut message = result.message.trim().to_string();
                    if message.is_empty() {
                        message = "blocked by before_tool hook".to_string();
                    }
                    prepared[index].blocked = ToolResult::failure(message);
                    continue;
                }
            }
            prepared[index].ready = true;
        }

        let any_mutating = prepared
            .iter()
            .any(|call| call.ready && call.tool.as_ref().is_some_and(|tool| !tool.is_read_only()));

        let snapshot = if any_mutating {
            self.inner.checkpoints.as_ref().map(|checkpoints| {
                let turn_id = checkpoints.list().len() as i64 + 1;
                Arc::new(checkpoints.begin_turn(turn_id, tool_summary(&prepared)))
            })
        } else {
            None
        };

        let effective_sandbox = if self.permissions().is_super_yolo() {
            SandboxPolicy::disabled()
        } else {
            self.sandbox()
        };
        let mut context = ToolContext::new(self.inner.work_dir.clone())
            .with_cancellation(cancel.clone())
            .with_output_cap(self.inner.output_cap)
            .with_sandbox(effective_sandbox);
        if let Some(lsp) = &self.inner.lsp {
            context = context.with_lsp(lsp.clone());
        }
        if !config.shell.trim().is_empty() {
            context.shell = Some(config.shell.clone());
        }
        context.ask_user = self.inner.handlers.ask_user.clone();
        if let Some(snapshot) = &snapshot {
            let snapshot = snapshot.clone();
            let callback: CheckpointCallback = Arc::new(move |path: &Path| {
                snapshot.record_before(path).map_err(|err| err.to_string())
            });
            context.checkpoint = Some(callback);
        }

        let mut outcomes: Vec<Option<ToolOutcome>> = (0..prepared.len()).map(|_| None).collect();
        let mut index = 0;
        while index < prepared.len() {
            if !prepared[index].ready {
                index += 1;
                continue;
            }
            if cancel.is_cancelled() || self.pending_steers() > 0 {
                block_rest(
                    &mut prepared,
                    index,
                    if self.pending_steers() > 0 {
                        "skipped: interrupted by user steer"
                    } else {
                        "skipped: cancelled"
                    },
                );
                break;
            }
            if prepared[index]
                .tool
                .as_ref()
                .is_some_and(|tool| tool.is_parallel_safe())
            {
                let end = (index..prepared.len())
                    .take_while(|slot| {
                        prepared[*slot].ready
                            && prepared[*slot]
                                .tool
                                .as_ref()
                                .is_some_and(|tool| tool.is_parallel_safe())
                    })
                    .last()
                    .map(|slot| slot + 1)
                    .unwrap_or(index + 1);
                for call in prepared.iter().take(end).skip(index) {
                    self.emit_tool_start(turn, step, &call.call);
                }
                let futures = (index..end).map(|slot| {
                    let context = context.clone();
                    let prepared = &prepared[slot];
                    async move { (slot, self.execute_tool(&context, prepared).await) }
                });
                for (slot, outcome) in join_all(futures).await {
                    outcomes[slot] = Some(outcome);
                }
                index = end;
                continue;
            }
            self.emit_tool_start(turn, step, &prepared[index].call);
            let outcome = self.execute_tool(&context, &prepared[index]).await;
            outcomes[index] = Some(outcome);
            index += 1;
        }

        // A turn that only ran bash/todo/task calls may never have recorded a
        // file. Committing an empty checkpoint would make /undo pop it and
        // leave the previous real edit untouched, so skip empty snapshots.
        if let (Some(checkpoints), Some(snapshot)) = (&self.inner.checkpoints, &snapshot)
            && snapshot.record_count() > 0
            && let Err(err) = checkpoints.commit_turn(snapshot)
        {
            self.emit(
                Event::new(EventType::Error)
                    .at(turn, step)
                    .with_message(format!("checkpoint commit failed: {err}")),
            );
        }

        // Results are appended in exact tool_calls order, preserving
        // determinism even when read-only tools ran concurrently.
        for (slot, call) in prepared.iter().enumerate() {
            let outcome = if call.ready {
                outcomes[slot].take().unwrap_or_default()
            } else {
                ToolOutcome {
                    result: call.blocked.clone(),
                    executed: false,
                    ..ToolOutcome::default()
                }
            };
            self.finish_tool_call(turn, step, &call.call, call.tool.as_ref(), outcome)
                .await;
        }
    }

    fn emit_tool_start(&self, turn: usize, step: usize, call: &ToolCall) {
        let mut event = Event::new(EventType::ToolStart).at(turn, step);
        event.tool_call_id = call.id.clone();
        event.tool_name = call.function.name.clone();
        event.args = serde_json::from_str(&call.function.arguments).ok();
        self.emit(event);
    }

    async fn execute_tool(&self, context: &ToolContext, prepared: &PreparedCall) -> ToolOutcome {
        let start = Instant::now();
        let Some(tool) = &prepared.tool else {
            return ToolOutcome::default();
        };
        let args = match serde_json::from_str::<Value>(&prepared.call.function.arguments) {
            Ok(args) => args,
            Err(err) => {
                return ToolOutcome {
                    result: ToolResult::failure(format!(
                        "error: {}: invalid arguments: {err}",
                        prepared.call.function.name
                    )),
                    duration: start.elapsed(),
                    executed: true,
                };
            }
        };
        let result = match tool.execute(context, args).await {
            Ok(result) => result,
            Err(err) => ToolResult::failure(format!("error: {err}")),
        };
        ToolOutcome {
            result,
            duration: start.elapsed(),
            executed: true,
        }
    }

    async fn finish_tool_call(
        &self,
        turn: usize,
        step: usize,
        call: &ToolCall,
        tool: Option<&Arc<dyn Tool>>,
        outcome: ToolOutcome,
    ) {
        let result = outcome.result;
        let output = truncate_result(&result.output, self.inner.output_cap);
        let external = tool.is_some_and(|tool| tool.is_web())
            || result
                .metadata
                .get("external")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let display = if external {
            wrap_external(&output)
        } else {
            output
        };

        if outcome.executed
            && let Some(hooks) = &self.inner.hooks
        {
            let mut input = HookInput::new(HookEvent::AfterTool)
                .with_tool(call.function.name.clone())
                .with_session_id(self.session_id())
                .with_cwd(self.inner.work_dir.to_string_lossy().to_string());
            if let Ok(args) = serde_json::from_str::<Value>(&call.function.arguments) {
                input = input.with_args(args);
            }
            input = input
                .with_extra("output", Value::String(display.clone()))
                .with_extra("is_error", Value::Bool(result.is_error))
                .with_extra("external", Value::Bool(external));
            let _ = hooks.run(&input).await;
        }

        let mut event = Event::new(EventType::ToolEnd).at(turn, step);
        event.tool_call_id = call.id.clone();
        event.tool_name = call.function.name.clone();
        event.output = display.clone();
        event.is_error = result.is_error;
        event.external = external;
        event.duration_ms = duration_millis(outcome.duration);
        self.emit(event);

        let message = Message {
            role: Role::Tool,
            name: call.function.name.clone(),
            tool_call_id: call.id.clone(),
            content: display,
            ..Message::default()
        };
        if let Err(err) = self.append_message(message, external) {
            self.emit(
                Event::new(EventType::Error)
                    .at(turn, step)
                    .with_message(err.to_string()),
            );
        }
    }

    async fn append_skipped_tool_results(
        &self,
        turn: usize,
        step: usize,
        calls: &[ToolCall],
        reason: &str,
    ) {
        for call in calls {
            let tool = self.inner.registry.get(&call.function.name);
            self.finish_tool_call(
                turn,
                step,
                call,
                tool.as_ref(),
                ToolOutcome {
                    result: ToolResult::failure(format!("not executed: {reason}")),
                    executed: false,
                    ..ToolOutcome::default()
                },
            )
            .await;
        }
    }

    fn append_message(&self, message: Message, external: bool) -> Result<(), AgentError> {
        // Persist first so a failed session write never leaves the in-memory
        // history ahead of the transcript (no rollback or divergence needed).
        if let Some(session) = self.session() {
            session.append_message_external(message.clone(), external)?;
        }
        let mut state = self.lock_state_mut();
        if state.last_prompt_tokens > 0
            && (message.role == Role::User || message.role == Role::Tool)
        {
            state.pending_context_chars += message_chars(&message);
        }
        state.history.push(message);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Compaction
    // -----------------------------------------------------------------------

    /// Compacts the active history on demand.
    ///
    /// Older turns are replaced by a structured summary while the recent tail
    /// is kept verbatim. The original session records are preserved and the
    /// compaction is appended as a reversible session record.
    pub async fn compact(
        &self,
        instructions: impl Into<String>,
    ) -> Result<CompactResult, AgentError> {
        let _run = self.inner.run.lock().await;
        self.compact_internal(&CancellationToken::new(), &instructions.into(), "manual")
            .await
    }

    async fn compact_internal(
        &self,
        cancel: &CancellationToken,
        instructions: &str,
        reason: &str,
    ) -> Result<CompactResult, AgentError> {
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        let Some(provider) = self.provider() else {
            return Err(AgentError::NoProviderForCompaction);
        };

        let (history, before, turn) = {
            let state = self.lock_state();
            (state.history.clone(), state.history.len(), state.turn)
        };
        if before == 0 {
            return Err(AgentError::Message("nothing to compact".to_string()));
        }
        let config = self.config_snapshot();
        let tokens_before = self.estimate_tokens_for(&history);

        let mut keep_from = safe_compact_keep_from(&history);
        let mut older = history[..keep_from].to_vec();
        if older.is_empty() {
            // No earlier turn boundary: summarize the whole history so the
            // context shrinks even for a single long turn.
            keep_from = history.len();
            older = history.clone();
        }
        let tail = history[keep_from..].to_vec();
        let meaningful_older = older.len() > 1;

        let transcript = format_transcript(&older);
        let user_prompt = summarizer_user_prompt(&transcript, instructions);
        let request = ChatRequest {
            model: config.model.clone(),
            messages: vec![
                Message::system(COMPACTION_SYSTEM_PROMPT),
                Message::user(user_prompt),
            ],
            reasoning_effort: "none".to_string(),
            stream: true,
            ..ChatRequest::default()
        };

        let mut stream = provider
            .stream(request, cancel.child_token())
            .await
            .map_err(|err| AgentError::Message(format!("compaction request failed: {err}")))?;
        let mut summary = String::new();
        let mut usage = Usage::default();
        while let Some(event) = stream.recv().await {
            match event {
                StreamEvent::TextDelta(text) => summary.push_str(&text),
                StreamEvent::Usage(next) => usage = next,
                StreamEvent::Error(err) => {
                    return Err(AgentError::Message(format!(
                        "compaction stream failed: {err}"
                    )));
                }
                StreamEvent::Done { .. } => break,
                _ => {}
            }
        }
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        let text = summary.trim().to_string();
        if text.is_empty() {
            return Err(AgentError::Message(
                "compaction produced an empty summary".to_string(),
            ));
        }

        let summary_message = Message::user(self.build_summary_message(&text));
        let mut new_history = Vec::with_capacity(1 + tail.len());
        new_history.push(summary_message.clone());
        new_history.extend(tail.iter().cloned());

        // Keeping the entire latest turn verbatim can leave the context just as
        // large as before. In that case trim the oldest completed tool results
        // inside the retained tail; pairing stays valid because only tool
        // message content is replaced.
        let threshold = if config.auto_compact_threshold <= 0.0 {
            DEFAULT_AUTO_COMPACT_THRESHOLD
        } else {
            config.auto_compact_threshold
        };
        let mut tokens_after = self.estimate_tokens_for(&new_history);
        let still_over_threshold = tokens_after as f64 >= threshold * self.context_window() as f64;
        if !meaningful_older || tokens_after >= tokens_before || still_over_threshold {
            new_history = prune_compacted_tool_outputs(&new_history, 2, 1);
            tokens_after = self.estimate_tokens_for(&new_history);
        }
        if tokens_after >= tokens_before {
            new_history = prune_compacted_tool_outputs(&new_history, 0, 0);
        }

        {
            let mut state = self.lock_state_mut();
            state.history = new_history.clone();
            // A compaction resets the cached prefix: everything from here on is
            // a new conversation prefix.
            state.last_prefix_hash.clear();
            state.last_system_tools_hash.clear();
            state.last_req_messages = None;
            reset_context_tracking(&mut state);
        }

        let cost = self.cost_for_usage(&usage);
        if usage.total_tokens > 0 || usage.prompt_tokens > 0 || usage.completion_tokens > 0 {
            {
                let mut state = self.lock_state_mut();
                state.total_usage = add_usage(&state.total_usage, &usage);
                state.total_cost += cost;
            }
            if let Some(session) = self.session() {
                let _ = session.append_usage(usage.clone(), cost, "");
            }
        }

        if let Some(session) = self.session() {
            session.append_compaction(CompactionEvent {
                summary_message: summary_message.clone(),
                keep_from_index: keep_from as i64,
                reason: reason.to_string(),
                timestamp: Some(Utc::now()),
            })?;
        }

        let result = CompactResult {
            summary: text.clone(),
            summary_message,
            messages: new_history.clone(),
            messages_before: before,
            messages_after: new_history.len(),
            messages_summarized: older.len(),
            kept_tail: tail.len(),
            reason: reason.to_string(),
            usage,
            cost_usd: cost,
        };

        let mut event = Event::new(EventType::Compact).at(turn, 0);
        event.reason = reason.to_string();
        event.context_tokens = self.context_tokens();
        event.compact = Some(CompactInfo {
            reason: reason.to_string(),
            summary_chars: text.chars().count(),
            messages_before: before,
            messages_after: new_history.len(),
            messages_summarized: older.len(),
            kept_tail: tail.len(),
            cache_prefix_reset: true,
        });
        event.message = "context compacted; model cache prefix was reset".to_string();
        self.emit(event);

        Ok(result)
    }

    /// Renders the replacement message with the state that must survive
    /// compaction: the todo list, the permission/plan mode, and project
    /// instructions.
    fn build_summary_message(&self, summary: &str) -> String {
        let mut out = String::new();
        out.push_str("<conversation_summary>\n");
        out.push_str(summary.trim());
        out.push_str("\n</conversation_summary>\n");

        out.push_str("\n<todo_state>\n");
        let items = self.inner.todos.items();
        if items.is_empty() {
            out.push_str("No open todos.\n");
        } else {
            for item in items {
                out.push_str(&format!(
                    "- [{}] {} (id: {})\n",
                    item.status, item.content, item.id
                ));
            }
        }
        out.push_str("</todo_state>\n");

        out.push_str("\n<plan_state>\n");
        let mode = self.permissions().mode();
        out.push_str(&format!("permission mode: {}\n", mode.as_str()));
        out.push_str("</plan_state>\n");

        let global_config_dir = config_dir().ok();
        let instructions = project_instructions(&self.inner.work_dir, global_config_dir.as_deref());
        if !instructions.is_empty() {
            out.push_str("\n<project_instructions>\n");
            out.push_str(instructions.trim());
            out.push_str("\n</project_instructions>\n");
        }
        out
    }

    // -----------------------------------------------------------------------
    // Preview helpers
    // -----------------------------------------------------------------------

    fn abs_path(&self, path: &str) -> PathBuf {
        let path = PathBuf::from(path);
        if path.is_absolute() {
            path
        } else {
            self.inner.work_dir.join(path)
        }
    }

    /// Renders a best-effort unified diff for file-mutating tools. It is only
    /// used for approval prompts; the tool remains the authority on the edit.
    fn diff_preview(&self, tool_name: &str, args: &Value) -> String {
        match tool_name {
            TOOL_WRITE => {
                let Some(path) = args.get("path").and_then(Value::as_str) else {
                    return String::new();
                };
                let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                let old = std::fs::read_to_string(self.abs_path(path)).unwrap_or_default();
                unified_diff(path, &old, content)
            }
            TOOL_EDIT => {
                let Some(path) = args.get("path").and_then(Value::as_str) else {
                    return String::new();
                };
                let old_string = args.get("old_string").and_then(Value::as_str).unwrap_or("");
                if old_string.is_empty() {
                    return String::new();
                }
                let replace_all = args
                    .get("replace_all")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let Ok(content) = std::fs::read_to_string(self.abs_path(path)) else {
                    return String::new();
                };
                if !content.contains(old_string) {
                    return String::new();
                }
                let new_string = args.get("new_string").and_then(Value::as_str).unwrap_or("");
                let updated = if replace_all {
                    content.replace(old_string, new_string)
                } else {
                    content.replacen(old_string, new_string, 1)
                };
                unified_diff(path, &content, &updated)
            }
            TOOL_MULTI_EDIT => {
                let Some(path) = args.get("path").and_then(Value::as_str) else {
                    return String::new();
                };
                let Some(edits) = args.get("edits").and_then(Value::as_array) else {
                    return String::new();
                };
                if edits.is_empty() {
                    return String::new();
                }
                let Ok(original) = std::fs::read_to_string(self.abs_path(path)) else {
                    return String::new();
                };
                let mut content = original.clone();
                for edit in edits {
                    let old_string = edit.get("old_string").and_then(Value::as_str).unwrap_or("");
                    if old_string.is_empty() || !content.contains(old_string) {
                        return String::new();
                    }
                    let new_string = edit.get("new_string").and_then(Value::as_str).unwrap_or("");
                    let replace_all = edit
                        .get("replace_all")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    content = if replace_all {
                        content.replace(old_string, new_string)
                    } else {
                        content.replacen(old_string, new_string, 1)
                    };
                }
                unified_diff(path, &original, &content)
            }
            _ => String::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StreamResult {
    text: String,
    reasoning: String,
    tool_calls: Vec<ToolCall>,
    usage: Usage,
    duration: Duration,
    text_duration: Duration,
    text_tokens: usize,
    compacted: bool,
}

struct StreamOutcome {
    result: StreamResult,
    error: Option<AgentError>,
}

#[derive(Clone, Default)]
struct ToolOutcome {
    result: ToolResult,
    duration: Duration,
    executed: bool,
}

struct PreparedCall {
    call: ToolCall,
    tool: Option<Arc<dyn Tool>>,
    ready: bool,
    blocked: ToolResult,
}

fn block_rest(prepared: &mut [PreparedCall], from: usize, reason: &str) {
    for call in prepared.iter_mut().skip(from) {
        call.ready = false;
        call.blocked = ToolResult::failure(reason);
    }
}

fn ensure_call(calls: &mut Vec<Option<ToolCall>>, index: usize) -> &mut ToolCall {
    while calls.len() <= index {
        calls.push(None);
    }
    calls[index].get_or_insert_with(|| ToolCall {
        call_type: "function".to_string(),
        ..ToolCall::default()
    })
}

fn map_provider_error(err: ProviderError) -> AgentError {
    // Only an explicit cancellation becomes `AgentError::Cancelled`. A genuine
    // provider failure must never be rewritten just because a steer also
    // cancelled the step token.
    if matches!(err, ProviderError::Cancelled) {
        AgentError::Cancelled
    } else {
        AgentError::Provider(err)
    }
}

fn parse_arguments(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Null;
    }
    serde_json::from_str(raw).unwrap_or(Value::Null)
}

fn extract_path(args: &Value) -> Option<String> {
    args.get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .or_else(|| {
            args.get("file_path")
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
        })
        .map(str::to_string)
}

fn extract_command(args: &Value) -> Option<String> {
    args.get("command")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Returns the command and read-only status used for the permission check.
///
/// For bash the `action` matters: a kill (or unknown action) must never inherit
/// the read-only status of an unrelated command string in the same arguments
/// object.
fn tool_permission_args(
    tool_name: &str,
    args: &Value,
    base_read_only: bool,
) -> (Option<String>, bool) {
    let command = extract_command(args);
    if tool_name != TOOL_BASH {
        return (command, base_read_only);
    }
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match action.as_str() {
        "" | "run" => {
            let read_only = command
                .as_deref()
                .is_some_and(tern_permission::is_read_only_bash_command);
            (command, read_only)
        }
        "poll" => (None, true),
        // kill and anything unknown are mutating; their embedded command (if
        // any) must not be mistaken for a read-only inspection.
        _ => (None, false),
    }
}

fn tool_summary(prepared: &[PreparedCall]) -> String {
    let names: Vec<&str> = prepared
        .iter()
        .filter(|call| call.ready && call.tool.as_ref().is_some_and(|tool| !tool.is_read_only()))
        .map(|call| call.call.function.name.as_str())
        .collect();
    if names.is_empty() {
        "tool batch".to_string()
    } else {
        format!("tools: {}", names.join(", "))
    }
}

fn truncate_result(output: &str, max_chars: usize) -> String {
    // Tools may already have applied their own limit. Avoid stacking a second
    // truncation marker on top.
    if output.contains("[... truncated:") || output.contains("[pruned tool output:") {
        return output.to_string();
    }
    truncate_once(output, max_chars)
}

fn wrap_external(output: &str) -> String {
    format!("<{UNTRUSTED_TAG}>\n{output}\n</{UNTRUSTED_TAG}>")
}

fn count_user_messages(history: &[Message]) -> usize {
    history
        .iter()
        .filter(|message| message.role == Role::User)
        .count()
}

fn reset_context_tracking(state: &mut AgentState) {
    state.last_prompt_tokens = 0;
    state.last_completion_tokens = 0;
    state.last_reasoning_tokens = 0;
    state.pending_context_chars = 0;
    state.in_turn = false;
}

fn tokens_per_sec(token_count: usize, elapsed: Duration) -> f64 {
    if elapsed.is_zero() || token_count == 0 {
        return 0.0;
    }
    token_count as f64 / elapsed.as_secs_f64()
}

/// Measures the answer-text phase.
///
/// When only one text delta arrived (or timestamps tie), it falls back to
/// elapsed time since the first delta, with a 1ms floor for any non-empty text.
fn text_phase_duration(
    text_start: Option<Instant>,
    text_end: Option<Instant>,
    text_chars: usize,
) -> Duration {
    let Some(text_start) = text_start else {
        return Duration::ZERO;
    };
    if text_chars == 0 {
        return Duration::ZERO;
    }
    let mut elapsed = text_end
        .map(|end| end.saturating_duration_since(text_start))
        .unwrap_or_default();
    if elapsed.is_zero() {
        elapsed = text_start.elapsed();
    }
    if elapsed.is_zero() {
        elapsed = Duration::from_millis(1);
    }
    elapsed
}

/// Estimates how many tokens the model spent writing assistant answer text.
///
/// Reasoning tokens and tool-call-only steps contribute zero, so they never
/// inflate or dilute the speed metric.
fn answer_text_tokens(usage: &Usage, text_chars: usize, has_tool_calls: bool) -> usize {
    if text_chars == 0 {
        return 0;
    }
    if !has_tool_calls
        && usage.completion_tokens > 0
        && usage.reasoning_tokens > 0
        && usage.completion_tokens > usage.reasoning_tokens
    {
        return usage.completion_tokens - usage.reasoning_tokens;
    }
    if !has_tool_calls && usage.reasoning_tokens == 0 && usage.completion_tokens > 0 {
        return usage.completion_tokens;
    }
    text_chars.div_ceil(4).max(1)
}

fn duration_millis(duration: Duration) -> i64 {
    if duration.is_zero() {
        return 0;
    }
    let millis = duration.as_millis().min(i64::MAX as u128) as i64;
    millis.max(1)
}

fn messages_prefix(previous: &[Message], next: &[Message]) -> bool {
    if previous.len() > next.len() {
        return false;
    }
    previous.iter().zip(next.iter()).all(|(a, b)| a == b)
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use serde_json::json;
    use tempfile::TempDir;
    use tokio::sync::Notify;
    use tokio::sync::mpsc;

    use tern_checkpoint::Store as CheckpointStore;
    use tern_permission::{Policy, WebPolicy};
    use tern_provider::{
        ApiError, EventStream, MockProvider, ModelCapabilities, default_model_capabilities,
    };
    use tern_session::{SessionMeta, Store as SessionStore};
    use tern_tools::{TODO_IN_PROGRESS, TodoItem};

    use crate::model_guidance::effective_default_system_prompt;
    use crate::prompt::default_system_prompt;

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    fn test_config() -> Config {
        Config {
            permission_mode: "yolo".to_string(),
            web_permission: "allow".to_string(),
            max_steps: 20,
            ..Config::default()
        }
    }

    fn yolo(work_dir: &Path) -> Arc<Engine> {
        Arc::new(Engine::new(Policy {
            mode: Mode::Yolo,
            web: WebPolicy::Allow,
            work_dir: Some(work_dir.to_path_buf()),
            ..Policy::default()
        }))
    }

    fn ask(work_dir: &Path) -> Arc<Engine> {
        Arc::new(Engine::new(Policy {
            mode: Mode::Ask,
            work_dir: Some(work_dir.to_path_buf()),
            ..Policy::default()
        }))
    }

    fn plan(work_dir: &Path) -> Arc<Engine> {
        Arc::new(Engine::new(Policy {
            mode: Mode::Plan,
            work_dir: Some(work_dir.to_path_buf()),
            ..Policy::default()
        }))
    }

    fn write_file(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
        path
    }

    fn read_file(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    fn sse_line(value: serde_json::Value) -> String {
        format!("data: {}\n\n", serde_json::to_string(&value).unwrap())
    }

    fn sse_fixture(text: &str, calls: &[(&str, &str, &str)], usage: Option<Usage>) -> String {
        let mut out = String::new();
        if !text.is_empty() {
            out.push_str(&sse_line(json!({
                "choices": [{"index": 0, "delta": {"content": text}}]
            })));
        }
        for (index, (id, name, args)) in calls.iter().enumerate() {
            let (first, second) = if args.len() > 3 {
                args.split_at(args.len() / 2)
            } else {
                (*args, "")
            };
            out.push_str(&sse_line(json!({
                "choices": [{
                    "index": 0,
                    "delta": {"tool_calls": [{
                        "index": index,
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": first}
                    }]}
                }]
            })));
            if !second.is_empty() {
                out.push_str(&sse_line(json!({
                    "choices": [{
                        "index": 0,
                        "delta": {"tool_calls": [{
                            "index": index,
                            "function": {"arguments": second}
                        }]}
                    }]
                })));
            }
        }
        let finish = if calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        };
        out.push_str(&sse_line(json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]
        })));
        if let Some(usage) = usage {
            out.push_str(&sse_line(json!({
                "choices": [],
                "usage": serde_json::to_value(&usage).unwrap()
            })));
        }
        out.push_str("data: [DONE]\n\n");
        out
    }

    fn usage(prompt: usize, completion: usize) -> Usage {
        Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt + completion,
            ..Usage::default()
        }
    }

    fn events_sink() -> (EventHandler, Arc<Mutex<Vec<Event>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let handler: EventHandler = Arc::new(move |event: &Event| {
            sink.lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(event.clone());
        });
        (handler, events)
    }

    fn count_events(events: &[Event], kind: EventType) -> usize {
        events
            .iter()
            .filter(|event| event.event_type == kind)
            .count()
    }

    fn find_tool_message(history: &[Message], needle: &str) -> Option<Message> {
        history
            .iter()
            .find(|message| message.role == Role::Tool && message.content.contains(needle))
            .cloned()
    }

    fn tool_ids(history: &[Message]) -> Vec<String> {
        history
            .iter()
            .filter(|message| message.role == Role::Tool)
            .map(|message| message.tool_call_id.clone())
            .collect()
    }

    fn approve_with<F>(handler: F) -> ApprovalHandler
    where
        F: Fn(ApprovalRequest) -> BoxFuture<'static, Result<bool, AgentError>>
            + Send
            + Sync
            + 'static,
    {
        Arc::new(handler)
    }

    // -----------------------------------------------------------------------
    // Multi-step tool loop
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn multi_step_parallel_reads_then_sequential_edit() {
        let work_dir = TempDir::new().unwrap();
        write_file(work_dir.path(), "a.txt", "hello a\n");
        write_file(work_dir.path(), "b.txt", "hello b\n");

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[
                ("call_a", "read", r#"{"path":"a.txt"}"#),
                ("call_b", "read", r#"{"path":"b.txt"}"#),
            ],
            Some(usage(100, 10)),
        ));
        provider.queue_sse(sse_fixture(
            "",
            &[(
                "call_edit",
                "edit",
                r#"{"path":"a.txt","old_string":"hello a","new_string":"hello edited"}"#,
            )],
            Some(usage(200, 10)),
        ));
        provider.queue_sse(sse_fixture("All done.", &[], Some(usage(300, 5))));

        let (handler, events) = events_sink();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path())
                .with_on_event(handler),
        );

        let result = agent
            .run_turn(
                "please inspect and edit",
                Vec::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Complete);
        assert_eq!(result.steps, 3);
        assert_eq!(result.tool_calls, 3);
        assert!(result.text.contains("All done."));
        assert_eq!(read_file(&work_dir.path().join("a.txt")), "hello edited\n");

        let events = events.lock().unwrap();
        assert_eq!(count_events(&events, EventType::TurnStart), 1);
        assert_eq!(count_events(&events, EventType::TurnEnd), 1);
        assert_eq!(count_events(&events, EventType::ToolStart), 3);
        assert_eq!(count_events(&events, EventType::ToolEnd), 3);

        let history = agent.history();
        assert_eq!(tool_ids(&history), vec!["call_a", "call_b", "call_edit"]);
        assert_eq!(history[1].tool_calls.len(), 2);
    }

    // -----------------------------------------------------------------------
    // Prefix stability and session resume
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn prefix_stability_across_turns_and_session_resume() {
        let work_dir = TempDir::new().unwrap();
        let (_session_dir, store) = test_session_store();
        let session = Arc::new(
            store
                .create(SessionMeta {
                    name: "prefix".into(),
                    model: "deepseek-flash".into(),
                    work_dir: work_dir.path().to_string_lossy().to_string(),
                    ..SessionMeta::default()
                })
                .unwrap(),
        );

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture("first answer", &[], Some(usage(10, 2))));
        provider.queue_sse(sse_fixture("second answer", &[], Some(usage(20, 2))));
        provider.queue_sse(sse_fixture("third answer", &[], Some(usage(30, 2))));

        let mut config = test_config();
        config.debug_cache = true;
        let (handler, events) = events_sink();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(config.clone())
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_session(session.clone())
                .with_work_dir(work_dir.path())
                .with_on_event(handler),
        );
        agent
            .run_turn("one", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        agent
            .run_turn("two", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert!(count_events(&events.lock().unwrap(), EventType::CacheDebug) >= 2);

        let resumed = Arc::new(store.open(session.id()).unwrap());
        let agent2 = Agent::new(
            AgentOptions::default()
                .with_config(config)
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_session(resumed)
                .with_work_dir(work_dir.path()),
        );
        agent2
            .run_turn("three", Vec::new(), CancellationToken::new())
            .await
            .unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        let hashes: Vec<String> = requests
            .iter()
            .map(|request| system_tools_hash(request).unwrap())
            .collect();
        assert!(hashes.iter().all(|hash| hash == &hashes[0]), "{hashes:?}");

        let previous = prepare_messages_for_request(&requests[1].messages);
        let next = &requests[2].messages;
        assert!(next.len() >= previous.len());
        for (index, message) in previous.iter().enumerate() {
            assert_eq!(
                &next[index], message,
                "message {index} diverged after resume"
            );
        }
    }

    #[tokio::test]
    async fn session_append_error_clears_in_turn() {
        let work_dir = TempDir::new().unwrap();
        let (_session_dir, store) = test_session_store();
        let session = create_session(&store, "append-error", work_dir.path());

        // Replace the transcript with a directory so every append fails.
        let transcript = session.path().to_path_buf();
        std::fs::remove_file(&transcript).unwrap();
        std::fs::create_dir(&transcript).unwrap();

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture("never reached", &[], None));
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_session(session)
                .with_work_dir(work_dir.path()),
        );
        assert!(!agent.in_turn());

        let err = agent
            .run_turn("hello", Vec::new(), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::Session(_)), "{err}");
        // A failed append used to leave the state machine stuck in a turn.
        assert!(!agent.in_turn());
        assert!(agent.history().is_empty());
        // The provider was never asked, because the user message was not stored.
        assert!(provider.requests().is_empty());
    }

    // -----------------------------------------------------------------------
    // Budget, max steps, cancellation
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn budget_stops_turn_and_skips_tools() {
        let work_dir = TempDir::new().unwrap();
        write_file(work_dir.path(), "a.txt", "hello\n");

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[(
                "call_a",
                "edit",
                r#"{"path":"a.txt","old_string":"hello","new_string":"changed"}"#,
            )],
            Some(usage(100, 10)),
        ));
        provider.queue_sse(sse_fixture("should not run", &[], None));

        let mut config = test_config();
        let pricing = config.pricing.get_mut("deepseek-flash").unwrap();
        pricing.off_peak_cache_miss_per_m = 1_000_000.0;
        pricing.peak_cache_miss_per_m = 1_000_000.0;
        pricing.off_peak_cache_hit_per_m = 1_000_000.0;
        pricing.peak_cache_hit_per_m = 1_000_000.0;
        pricing.off_peak_output_per_m = 1_000_000.0;
        pricing.peak_output_per_m = 1_000_000.0;
        config.max_cost_usd = 0.000001;

        let agent = Agent::new(
            AgentOptions::default()
                .with_config(config)
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        let result = agent
            .run_turn("edit it", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Budget);
        assert_eq!(provider.requests().len(), 1);
        assert_eq!(read_file(&work_dir.path().join("a.txt")), "hello\n");
        assert!(
            find_tool_message(&agent.history(), "not executed: cost budget exceeded").is_some()
        );
    }

    #[tokio::test]
    async fn max_steps_stops_turn() {
        let work_dir = TempDir::new().unwrap();
        write_file(work_dir.path(), "a.txt", "hello\n");

        let provider = Arc::new(MockProvider::new());
        for index in 0..3 {
            provider.queue_sse(sse_fixture(
                "",
                &[(
                    Box::leak(format!("call_{index}").into_boxed_str()),
                    "read",
                    r#"{"path":"a.txt"}"#,
                )],
                Some(usage(10, 1)),
            ));
        }
        let mut config = test_config();
        config.max_steps = 2;
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(config)
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        let result = agent
            .run_turn("loop", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::MaxSteps);
        assert_eq!(result.steps, 2);
        assert_eq!(provider.requests().len(), 2);
    }

    #[tokio::test]
    async fn cancellation_stops_cleanly() {
        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(MockProvider::new());
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = agent
            .run_turn("cancel me", Vec::new(), cancel)
            .await
            .unwrap_err();
        assert!(error.is_cancelled(), "{error}");
        assert_eq!(provider.requests().len(), 0);
    }

    // -----------------------------------------------------------------------
    // Permissions
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn permission_plan_mode_denies_mutation() {
        let work_dir = TempDir::new().unwrap();
        let path = write_file(work_dir.path(), "a.txt", "hello\n");

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[(
                "call_edit",
                "edit",
                r#"{"path":"a.txt","old_string":"hello","new_string":"changed"}"#,
            )],
            Some(usage(10, 1)),
        ));
        provider.queue_sse(sse_fixture("still here", &[], None));

        let mut config = test_config();
        config.permission_mode = "plan".to_string();
        let (handler, events) = events_sink();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(config)
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(plan(work_dir.path()))
                .with_work_dir(work_dir.path())
                .with_on_event(handler),
        );
        let result = agent
            .run_turn("change it", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Complete);
        assert_eq!(read_file(&path), "hello\n");
        let message = find_tool_message(&agent.history(), "permission denied").unwrap();
        assert!(message.content.contains("plan mode"), "{}", message.content);
        let events = events.lock().unwrap();
        assert!(!events.iter().any(|event| {
            event.event_type == EventType::ToolEnd && event.tool_name == "edit" && !event.is_error
        }));
    }

    #[tokio::test]
    async fn ask_approval_allow_with_diff_preview() {
        let work_dir = TempDir::new().unwrap();
        let path = write_file(work_dir.path(), "a.txt", "hello\n");

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[(
                "call_edit",
                "edit",
                r#"{"path":"a.txt","old_string":"hello","new_string":"changed"}"#,
            )],
            Some(usage(10, 1)),
        ));
        provider.queue_sse(sse_fixture("approved done", &[], None));

        let approvals = Arc::new(Mutex::new(Vec::new()));
        let sink = approvals.clone();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(ask(work_dir.path()))
                .with_work_dir(work_dir.path())
                .with_on_approve(approve_with(move |request| {
                    let sink = sink.clone();
                    Box::pin(async move {
                        sink.lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .push(request);
                        Ok(true)
                    })
                })),
        );
        let result = agent
            .run_turn("edit", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Complete);

        let approvals = approvals.lock().unwrap();
        assert_eq!(approvals.len(), 1);
        assert_eq!(approvals[0].tool_name, "edit");
        assert_eq!(approvals[0].path.as_deref(), Some("a.txt"));
        assert!(
            approvals[0].diff.contains("-hello"),
            "{}",
            approvals[0].diff
        );
        assert!(
            approvals[0].diff.contains("+changed"),
            "{}",
            approvals[0].diff
        );
        assert_eq!(read_file(&path), "changed\n");
    }

    #[tokio::test]
    async fn ask_approval_deny_does_not_mutate() {
        let work_dir = TempDir::new().unwrap();
        let path = write_file(work_dir.path(), "a.txt", "hello\n");

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[(
                "call_edit",
                "edit",
                r#"{"path":"a.txt","old_string":"hello","new_string":"changed"}"#,
            )],
            Some(usage(10, 1)),
        ));
        provider.queue_sse(sse_fixture("denied done", &[], None));

        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(ask(work_dir.path()))
                .with_work_dir(work_dir.path())
                .with_on_approve(approve_with(|_request| Box::pin(async move { Ok(false) }))),
        );
        agent
            .run_turn("edit", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(read_file(&path), "hello\n");
        let message = find_tool_message(&agent.history(), "user denied").unwrap();
        assert!(message.content.to_lowercase().contains("denied"));
    }

    #[tokio::test]
    async fn ask_without_approver_reports_clear_error() {
        let work_dir = TempDir::new().unwrap();
        write_file(work_dir.path(), "a.txt", "hello\n");

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[(
                "call_edit",
                "edit",
                r#"{"path":"a.txt","old_string":"hello","new_string":"changed"}"#,
            )],
            Some(usage(10, 1)),
        ));
        provider.queue_sse(sse_fixture("done", &[], None));

        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(ask(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        agent
            .run_turn("edit", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert!(find_tool_message(&agent.history(), "no interactive approver").is_some());
    }

    // -----------------------------------------------------------------------
    // Compaction
    // -----------------------------------------------------------------------

    fn test_session_store() -> (TempDir, SessionStore) {
        let dir = TempDir::new().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        (dir, store)
    }

    fn test_checkpoint_store(session: &str) -> (TempDir, CheckpointStore) {
        let dir = TempDir::new().unwrap();
        let store = CheckpointStore::new(dir.path(), session).unwrap();
        (dir, store)
    }

    fn create_session(store: &SessionStore, name: &str, work_dir: &Path) -> Arc<Session> {
        Arc::new(
            store
                .create(SessionMeta {
                    name: name.into(),
                    model: "deepseek-flash".into(),
                    work_dir: work_dir.to_string_lossy().to_string(),
                    ..SessionMeta::default()
                })
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn compact_summarizes_history_and_persists() {
        let work_dir = TempDir::new().unwrap();
        write_file(work_dir.path(), "AGENTS.md", "Always run focused tests.");

        let (_session_dir, store) = test_session_store();
        let session = create_session(&store, "compact", work_dir.path());

        let todos = Arc::new(TodoStore::new());
        todos
            .replace(vec![TodoItem {
                id: "1".into(),
                content: "finish compaction".into(),
                status: TODO_IN_PROGRESS.into(),
            }])
            .unwrap();

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture("first answer", &[], Some(usage(10, 2))));
        provider.queue_sse(sse_fixture("second answer", &[], Some(usage(20, 2))));
        provider.queue_sse(sse_fixture(
            "1. Goal: keep working\n2. Decisions: none\n3. Files: a.txt\n4. Findings: none\n5. Open TODOs: finish\n6. Next steps: continue",
            &[],
            Some(usage(30, 20)),
        ));

        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_session(session.clone())
                .with_todos(todos)
                .with_work_dir(work_dir.path()),
        );
        agent
            .run_turn("first question", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        agent
            .run_turn("second question", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(agent.history().len(), 4);

        let result = agent.compact("focus on open work").await.unwrap();
        assert_eq!(result.messages_summarized, 2);
        assert_eq!(result.kept_tail, 2);
        assert!(result.summary.contains("Goal: keep working"));
        assert!(
            result
                .summary_message
                .content
                .contains("Always run focused tests.")
        );
        assert!(result.summary_message.content.contains("finish compaction"));
        assert!(result.summary_message.content.contains("permission mode:"));

        let history = agent.history();
        assert_eq!(history.len(), 3);
        assert!(history[0].content.contains("conversation_summary"));
        assert_eq!(history[1].content, "second question");
        assert_eq!(history[2].content, "second answer");

        assert_eq!(session.compactions().len(), 1);
        let replay = session.replay_messages();
        assert_eq!(replay.len(), 3);
        assert!(replay[0].content.contains("conversation_summary"));
    }

    #[tokio::test]
    async fn auto_compact_on_context_too_long_retries_once() {
        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(MockProvider::new());
        provider.queue_script([StreamEvent::Error(ProviderError::Api(ApiError {
            status_code: 400,
            message: "context length exceeded".into(),
            error_type: "invalid_request_error".into(),
            retryable: false,
            provider: "deepseek".into(),
            context_too_long: true,
            retry_after: None,
        }))]);
        provider.queue_sse(sse_fixture(
            "1. Goal: recover\n6. Next steps: retry",
            &[],
            None,
        ));
        provider.queue_sse(sse_fixture("Recovered.", &[], Some(usage(20, 2))));

        let (handler, events) = events_sink();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path())
                .with_on_event(handler),
        );
        let result = agent
            .run_turn("a very long request", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert!(result.compacted);
        assert_eq!(result.stop_reason, StopReason::Complete);
        assert!(result.text.contains("Recovered."));
        assert_eq!(provider.requests().len(), 3);
        assert_eq!(count_events(&events.lock().unwrap(), EventType::Compact), 1);
        let history = agent.history();
        assert!(history[0].content.contains("conversation_summary"));
    }

    #[tokio::test]
    async fn auto_compact_does_not_loop_on_every_step() {
        let work_dir = TempDir::new().unwrap();
        write_file(work_dir.path(), "big.txt", &"x".repeat(20_000));

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture("one", &[], None));
        provider.queue_sse(sse_fixture(
            "",
            &[("read_1", "read", r#"{"path":"big.txt"}"#)],
            Some(usage(100, 1)),
        ));
        provider.queue_sse(sse_fixture(
            "1. Goal: continue\n6. Next steps: retry",
            &[],
            None,
        ));
        provider.queue_sse(sse_fixture(
            "",
            &[("read_2", "read", r#"{"path":"big.txt"}"#)],
            Some(usage(100, 1)),
        ));
        provider.queue_sse(sse_fixture("finished", &[], None));

        let mut config = test_config();
        config.auto_compact_threshold = 0.000001;
        let (handler, events) = events_sink();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(config)
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path())
                .with_on_event(handler),
        );
        agent
            .run_turn("one", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        let result = agent
            .run_turn("two", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Complete);
        assert!(result.text.contains("finished"));
        assert_eq!(count_events(&events.lock().unwrap(), EventType::Compact), 1);
        assert_eq!(provider.requests().len(), 5);
    }

    #[tokio::test]
    async fn compact_fallback_preserves_tool_pairing() {
        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture("summary", &[], None));
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );

        let mut history = Vec::new();
        for id in ["a", "b", "c"] {
            history.push(Message {
                role: Role::Assistant,
                tool_calls: vec![ToolCall::function(id, "read", "{}")],
                ..Message::default()
            });
            history.push(Message {
                role: Role::Tool,
                tool_call_id: id.to_string(),
                name: "read".into(),
                content: id.to_string(),
                ..Message::default()
            });
            history.push(Message::assistant("note"));
        }
        history.push(Message::assistant("tail"));
        agent.lock_state_mut().history = history;

        let result = agent.compact("").await.unwrap();
        for (index, message) in result.messages.iter().enumerate() {
            if message.role != Role::Tool {
                continue;
            }
            let owner = result.messages[..index]
                .iter()
                .rev()
                .find(|candidate| candidate.role == Role::Assistant)
                .map(|candidate| {
                    candidate
                        .tool_calls
                        .iter()
                        .any(|call| call.id == message.tool_call_id)
                })
                .unwrap_or(false);
            assert!(owner, "tool message {index} is orphaned: {result:?}");
        }
    }

    #[tokio::test]
    async fn compact_without_provider_returns_clear_error() {
        let work_dir = TempDir::new().unwrap();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        let error = agent.compact("").await.unwrap_err();
        assert!(error.to_string().contains("provider"), "{error}");
    }

    // -----------------------------------------------------------------------
    // Vision gating
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn vision_gating() {
        let image = ContentPart::image_url("data:image/png;base64,AAAA");

        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture("I see it.", &[], None));
        let mut config = test_config();
        config.model = "deepseek-flash".into();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(config)
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        agent
            .run_turn(
                "what is this?",
                vec![image.clone()],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let requests = provider.requests();
        let last = requests[0].messages.last().unwrap();
        assert_eq!(last.parts.len(), 2);
        assert!(last.parts[1].image_url.is_some());

        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(MockProvider::new());
        let mut config = test_config();
        config.model = "deepseek-v4-pro".into();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(config)
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        let error = agent
            .run_turn("what is this?", vec![image], CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("does not support image"),
            "{error}"
        );
        assert_eq!(provider.requests().len(), 0);
    }

    // -----------------------------------------------------------------------
    // Metrics and runtime switching
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn stream_metrics_reported_on_usage_and_turn_end() {
        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture("speed test", &[], Some(usage(12, 8))));

        let (handler, events) = events_sink();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path())
                .with_on_event(handler),
        );
        let result = agent
            .run_turn("measure this", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert!(result.duration_ms > 0);
        assert!(result.tokens_per_sec > 0.0, "{}", result.tokens_per_sec);

        let events = events.lock().unwrap();
        let usage_event = events
            .iter()
            .find(|event| event.event_type == EventType::Usage)
            .expect("usage event");
        let end_event = events
            .iter()
            .find(|event| event.event_type == EventType::TurnEnd)
            .expect("turn_end event");
        for event in [usage_event, end_event] {
            assert!(event.duration_ms > 0);
            assert!(event.tokens_per_sec > 0.0);
        }

        let raw = serde_json::to_string(end_event).unwrap();
        assert!(raw.contains("\"duration_ms\""), "{raw}");
        assert!(raw.contains("\"tokens_per_sec\""), "{raw}");
    }

    #[tokio::test]
    async fn tokens_per_sec_is_zero_for_reasoning_only_steps() {
        struct EchoTool;

        #[async_trait]
        impl Tool for EchoTool {
            fn name(&self) -> &'static str {
                "echo_tool"
            }
            fn description(&self) -> &'static str {
                "Echoes."
            }
            fn parameters_schema(&self) -> Value {
                json!({"type": "object"})
            }
            fn is_read_only(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _ctx: &ToolContext,
                _args: Value,
            ) -> Result<ToolResult, tern_tools::ToolError> {
                Ok(ToolResult::new("done"))
            }
        }

        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(MockProvider::new());
        provider.queue_script([
            StreamEvent::ReasoningDelta("thinking about the tool call".into()),
            StreamEvent::ToolCallStart {
                index: 0,
                id: "call_echo".into(),
                name: "echo_tool".into(),
            },
            StreamEvent::ToolCallDelta {
                index: 0,
                arguments: "{}".into(),
            },
            StreamEvent::ToolCallDone {
                index: 0,
                id: "call_echo".into(),
                name: "echo_tool".into(),
                arguments: "{}".into(),
            },
            StreamEvent::Usage(Usage {
                prompt_tokens: 10,
                completion_tokens: 20,
                total_tokens: 30,
                reasoning_tokens: 20,
                ..Usage::default()
            }),
        ]);
        provider.queue_script([
            StreamEvent::ReasoningDelta("more private reasoning".into()),
            StreamEvent::Usage(Usage {
                prompt_tokens: 12,
                completion_tokens: 9,
                total_tokens: 21,
                reasoning_tokens: 9,
                ..Usage::default()
            }),
        ]);

        let registry = Registry::new();
        registry.register(Arc::new(EchoTool));
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(registry)
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        let result = agent
            .run_turn("call the tool", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert!(result.usage.completion_tokens > 0);
        assert_eq!(result.tokens_per_sec, 0.0);
    }

    #[tokio::test]
    async fn set_model_and_reasoning_effort() {
        let work_dir = TempDir::new().unwrap();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        agent.set_model("deepseek-v4-pro");
        assert_eq!(agent.model(), "deepseek-v4-pro");
        assert_eq!(agent.reasoning_effort(), "high");

        agent.set_reasoning_effort("none");
        assert_eq!(agent.reasoning_effort(), "none");
        assert_eq!(agent.build_request().reasoning_effort, "none");

        agent.set_reasoning_effort("");
        assert_eq!(agent.reasoning_effort(), "");
        assert_eq!(agent.build_request().reasoning_effort, "");
    }

    #[tokio::test]
    async fn sandbox_and_super_yolo_are_togglable() {
        let work_dir = TempDir::new().unwrap();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path())
                .with_sandbox(SandboxPolicy::enabled(false)),
        );

        assert_eq!(agent.sandbox(), SandboxPolicy::enabled(false));
        assert!(!agent.is_super_yolo());
        assert!(agent.lsp().is_none());
        let jobs = agent.job_manager();
        assert!(Arc::ptr_eq(&jobs, &agent.job_manager()));

        agent.set_super_yolo(true);
        assert!(agent.is_super_yolo());
        assert_eq!(agent.sandbox(), SandboxPolicy::disabled());
        assert_eq!(agent.config_snapshot().permission_mode, "yolo");

        agent.set_super_yolo(false);
        assert!(!agent.is_super_yolo());
        assert_eq!(agent.sandbox(), SandboxPolicy::enabled(false));

        agent.set_sandbox(SandboxPolicy::enabled(true));
        assert_eq!(agent.sandbox(), SandboxPolicy::enabled(true));
    }

    #[tokio::test]
    async fn switch_session_preserves_history_usage_and_first_turn_context() {
        let work_dir = TempDir::new().unwrap();
        write_file(
            work_dir.path(),
            "AGENTS.md",
            "Project convention: keep tests focused.",
        );

        let (_session_dir, store) = test_session_store();
        let populated = create_session(&store, "populated", work_dir.path());
        let fresh = create_session(&store, "fresh", work_dir.path());

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture("first answer", &[], Some(usage(10, 2))));
        provider.queue_sse(sse_fixture("fresh answer", &[], Some(usage(20, 3))));
        provider.queue_sse(sse_fixture("resumed answer", &[], Some(usage(30, 4))));

        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_session(populated.clone())
                .with_work_dir(work_dir.path()),
        );
        agent
            .run_turn("hello populated", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        let populated_history = agent.history();
        let (populated_usage, populated_cost) = agent.total_usage();
        assert_eq!(populated_history.len(), 2);
        assert_eq!(populated_usage.prompt_tokens, 10);
        assert_eq!(populated_usage.completion_tokens, 2);

        agent.switch_session(Some(fresh)).await;
        assert!(agent.history().is_empty());
        let (fresh_usage, fresh_cost) = agent.total_usage();
        assert_eq!(fresh_usage, Usage::default());
        assert_eq!(fresh_cost, 0.0);
        assert!(!agent.lock_state().first_user_sent);

        agent
            .run_turn("hello fresh", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let fresh_user = requests[1].messages.last().unwrap();
        assert!(
            fresh_user.content.contains("<environment>"),
            "{}",
            fresh_user.content
        );
        assert!(
            fresh_user.content.contains("keep tests focused"),
            "{}",
            fresh_user.content
        );
        assert_eq!(agent.history().len(), 2);
        assert_eq!(agent.total_usage().0.completion_tokens, 3);

        agent.switch_session(Some(populated.clone())).await;
        assert_eq!(agent.history(), populated_history);
        let (restored_usage, restored_cost) = agent.total_usage();
        assert_eq!(restored_usage, populated_usage);
        assert_eq!(restored_cost, populated_cost);
        assert!(agent.lock_state().first_user_sent);

        agent
            .run_turn("hello again", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        let resumed_user = requests[2].messages.last().unwrap();
        assert!(!resumed_user.content.contains("<environment>"));
        assert_eq!(resumed_user.content, "hello again");
        assert_eq!(agent.total_usage().0.completion_tokens, 6);
    }

    #[tokio::test]
    async fn restore_from_session_reloads_history() {
        let work_dir = TempDir::new().unwrap();
        let (_session_dir, store) = test_session_store();
        let session = create_session(&store, "restore", work_dir.path());
        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture("answer", &[], Some(usage(10, 2))));

        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_session(session)
                .with_work_dir(work_dir.path()),
        );
        agent
            .run_turn("hello", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(agent.history().len(), 2);
        agent.clear_history();
        assert!(agent.history().is_empty());
        agent.restore_from_session().await.unwrap();
        assert_eq!(agent.history().len(), 2);
        assert_eq!(agent.total_usage().0.completion_tokens, 2);
    }

    // -----------------------------------------------------------------------
    // Mid-turn steering
    // -----------------------------------------------------------------------

    struct SteerTool {
        steer: Arc<dyn Fn() + Send + Sync>,
    }

    #[async_trait]
    impl Tool for SteerTool {
        fn name(&self) -> &'static str {
            "steer_tool"
        }
        fn description(&self) -> &'static str {
            "Queues a steering message during execution."
        }
        fn parameters_schema(&self) -> Value {
            json!({"type": "object"})
        }
        fn is_read_only(&self) -> bool {
            true
        }
        async fn execute(
            &self,
            _ctx: &ToolContext,
            _args: Value,
        ) -> Result<ToolResult, tern_tools::ToolError> {
            (self.steer)();
            Ok(ToolResult::new("steer tool done"))
        }
    }

    #[tokio::test]
    async fn steer_mid_turn_after_tool() {
        let work_dir = TempDir::new().unwrap();
        let (_session_dir, store) = test_session_store();
        let session = create_session(&store, "steer-tool", work_dir.path());
        const STEER_TEXT: &str = "focus only on main.go";

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[("call_steer", "steer_tool", "{}")],
            Some(usage(10, 1)),
        ));
        provider.queue_sse(sse_fixture("Done after steering.", &[], Some(usage(20, 2))));

        let agent_slot = Arc::new(Mutex::new(None::<Agent>));
        let slot = agent_slot.clone();
        let (handler, events) = events_sink();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_session(session.clone())
                .with_work_dir(work_dir.path())
                .with_on_event(handler),
        );
        *agent_slot.lock().unwrap() = Some(agent.clone());
        agent.registry().register(Arc::new(SteerTool {
            steer: Arc::new(move || {
                let agent = slot.lock().unwrap().clone();
                if let Some(agent) = agent {
                    assert!(agent.steer(STEER_TEXT));
                }
            }),
        }));

        let result = agent
            .run_turn("run the tool", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Complete);
        assert_eq!(result.steps, 2);

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let steering = requests[1]
            .messages
            .iter()
            .find(|message| message.role == Role::User && message.content == STEER_TEXT)
            .expect("steering message in the next request");
        assert_eq!(steering.content, STEER_TEXT);
        assert_eq!(requests[1].messages.last().unwrap().content, STEER_TEXT);

        let events = events.lock().unwrap();
        let steer_event = events
            .iter()
            .find(|event| event.event_type == EventType::Steer)
            .expect("steer event");
        assert_eq!(steer_event.message, STEER_TEXT);
        assert_eq!(steer_event.turn, result.turn);
        assert!(steer_event.step > 0);

        let replay = session.replay_messages();
        assert!(
            replay
                .iter()
                .any(|message| message.role == Role::User && message.content == STEER_TEXT)
        );
        assert_eq!(agent.pending_steers(), 0);
    }

    struct SteerStreamProvider {
        texts: Vec<String>,
        calls: AtomicUsize,
        agent: Mutex<Option<Agent>>,
    }

    #[async_trait]
    impl Provider for SteerStreamProvider {
        async fn stream(
            &self,
            _request: ChatRequest,
            _cancel: CancellationToken,
        ) -> Result<EventStream, ProviderError> {
            let index = self.calls.fetch_add(1, Ordering::SeqCst);
            let Some(text) = self.texts.get(index).cloned() else {
                return Err(ProviderError::Request("no script".into()));
            };
            let agent = self
                .agent
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .clone();
            let (tx, rx) = mpsc::channel(8);
            tokio::spawn(async move {
                if tx.send(StreamEvent::TextDelta(text)).await.is_err() {
                    return;
                }
                if index == 0
                    && let Some(agent) = agent
                {
                    agent.steer("also add a summary");
                }
                let _ = tx
                    .send(StreamEvent::Usage(Usage {
                        prompt_tokens: 10,
                        completion_tokens: 1,
                        total_tokens: 11,
                        ..Usage::default()
                    }))
                    .await;
            });
            Ok(EventStream::new(rx))
        }

        fn model_info(&self, model: &str) -> ModelCapabilities {
            default_model_capabilities(model)
        }
    }

    #[tokio::test]
    async fn steer_during_final_stream_continues_turn() {
        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(SteerStreamProvider {
            texts: vec!["First answer.".into(), "Summary added.".into()],
            calls: AtomicUsize::new(0),
            agent: Mutex::new(None),
        });
        let (handler, events) = events_sink();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path())
                .with_on_event(handler),
        );
        *provider.agent.lock().unwrap() = Some(agent.clone());

        let result = agent
            .run_turn("answer this", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Complete);
        assert_eq!(result.steps, 2);
        assert!(result.text.contains("Summary added."));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
        assert_eq!(count_events(&events.lock().unwrap(), EventType::Steer), 1);

        let history = agent.history();
        let assistant = history
            .iter()
            .position(|message| {
                message.role == Role::Assistant && message.content.contains("First answer.")
            })
            .expect("first assistant answer");
        let steer = history
            .iter()
            .position(|message| {
                message.role == Role::User && message.content == "also add a summary"
            })
            .expect("steer message");
        assert!(steer > assistant, "{history:?}");
        assert_eq!(agent.pending_steers(), 0);
    }

    #[tokio::test]
    async fn steer_concurrent_calls_are_safe() {
        let work_dir = TempDir::new().unwrap();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(Arc::new(MockProvider::new()))
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        assert!(!agent.steer("   "));
        assert!(!agent.steer(""));

        const N: usize = 64;
        let mut handles = Vec::new();
        for index in 0..N {
            let agent = agent.clone();
            handles.push(tokio::spawn(async move {
                assert!(agent.steer(format!("steer {index}")));
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }
        assert_eq!(agent.pending_steers(), N);
        agent.clear_steers();
        assert_eq!(agent.pending_steers(), 0);
    }

    struct BlockingStreamProvider {
        started: Arc<Notify>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Provider for BlockingStreamProvider {
        async fn stream(
            &self,
            _request: ChatRequest,
            cancel: CancellationToken,
        ) -> Result<EventStream, ProviderError> {
            let index = self.calls.fetch_add(1, Ordering::SeqCst);
            let started = self.started.clone();
            let (tx, rx) = mpsc::channel(8);
            tokio::spawn(async move {
                if index == 0 {
                    let _ = tx
                        .send(StreamEvent::TextDelta("Working on old plan...".to_string()))
                        .await;
                    started.notify_one();
                    cancel.cancelled().await;
                } else {
                    let _ = tx
                        .send(StreamEvent::TextDelta("Pivoted immediately!".to_string()))
                        .await;
                    let _ = tx
                        .send(StreamEvent::Usage(Usage {
                            prompt_tokens: 20,
                            completion_tokens: 3,
                            total_tokens: 23,
                            ..Usage::default()
                        }))
                        .await;
                }
            });
            Ok(EventStream::new(rx))
        }

        fn model_info(&self, model: &str) -> ModelCapabilities {
            default_model_capabilities(model)
        }
    }

    #[tokio::test]
    async fn steer_interrupts_slow_stream() {
        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(BlockingStreamProvider {
            started: Arc::new(Notify::new()),
            calls: AtomicUsize::new(0),
        });
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );

        let runner = agent.clone();
        let task = tokio::spawn(async move {
            runner
                .run_turn("do the slow thing", Vec::new(), CancellationToken::new())
                .await
        });
        provider.started.notified().await;
        assert!(agent.steer("stop and pivot now"));

        let result = task.await.unwrap().unwrap();
        assert_eq!(result.stop_reason, StopReason::Complete);
        assert!(
            result.text.contains("Pivoted immediately!"),
            "{}",
            result.text
        );
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    }

    struct BlockingTool {
        name: &'static str,
        started: Option<Arc<Notify>>,
        ran: Option<Arc<AtomicBool>>,
    }

    #[async_trait]
    impl Tool for BlockingTool {
        fn name(&self) -> &'static str {
            self.name
        }
        fn description(&self) -> &'static str {
            "blocks until cancelled"
        }
        fn parameters_schema(&self) -> Value {
            json!({"type": "object"})
        }
        fn is_read_only(&self) -> bool {
            true
        }
        async fn execute(
            &self,
            ctx: &ToolContext,
            _args: Value,
        ) -> Result<ToolResult, tern_tools::ToolError> {
            if let Some(ran) = &self.ran {
                ran.store(true, Ordering::SeqCst);
            }
            if let Some(started) = &self.started {
                started.notify_one();
            }
            ctx.cancellation.cancelled().await;
            Ok(ToolResult::failure("cancelled by steer"))
        }
    }

    #[tokio::test]
    async fn steer_interrupts_slow_tool_and_skips_remaining() {
        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[
                ("call_1", "slow_tool", "{}"),
                ("call_2", "second_tool", "{}"),
            ],
            Some(usage(10, 1)),
        ));
        provider.queue_sse(sse_fixture(
            "Pivoted after tool interrupt.",
            &[],
            Some(usage(20, 3)),
        ));

        let started = Arc::new(Notify::new());
        let second_ran = Arc::new(AtomicBool::new(false));
        let registry = Registry::new();
        registry.register(Arc::new(BlockingTool {
            name: "slow_tool",
            started: Some(started.clone()),
            ran: None,
        }));
        registry.register(Arc::new(BlockingTool {
            name: "second_tool",
            started: None,
            ran: Some(second_ran.clone()),
        }));

        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider.clone())
                .with_registry(registry)
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        let runner = agent.clone();
        let task = tokio::spawn(async move {
            runner
                .run_turn("run both tools", Vec::new(), CancellationToken::new())
                .await
        });
        started.notified().await;
        agent.steer("abort tools and pivot");

        let result = task.await.unwrap().unwrap();
        assert_eq!(result.stop_reason, StopReason::Complete);
        assert!(!second_ran.load(Ordering::SeqCst));
        assert!(
            result.text.contains("Pivoted after tool interrupt."),
            "{}",
            result.text
        );
        assert_eq!(provider.requests().len(), 2);
    }

    // -----------------------------------------------------------------------
    // Hardening
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn concurrent_config_and_context_access_during_approval() {
        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[(
                "call_write",
                "write",
                r#"{"path":"marker.txt","content":"ok"}"#,
            )],
            Some(usage(10, 1)),
        ));
        provider.queue_sse(sse_fixture("done", &[], None));

        let approval_started = Arc::new(Notify::new());
        let release_approval = Arc::new(Notify::new());
        let started = approval_started.clone();
        let release = release_approval.clone();

        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(ask(work_dir.path()))
                .with_work_dir(work_dir.path())
                .with_on_approve(approve_with(move |_request| {
                    let started = started.clone();
                    let release = release.clone();
                    Box::pin(async move {
                        started.notify_one();
                        release.notified().await;
                        Ok(true)
                    })
                })),
        );

        let runner = agent.clone();
        let task = tokio::spawn(async move {
            runner
                .run_turn("run a command", Vec::new(), CancellationToken::new())
                .await
        });
        approval_started.notified().await;

        let mut handles = Vec::new();
        for index in 0..32 {
            let agent = agent.clone();
            let work_dir = work_dir.path().to_path_buf();
            handles.push(tokio::spawn(async move {
                agent.set_model("deepseek-v4-pro");
                agent.set_reasoning_effort(format!("effort-{index}"));
                agent.set_permissions(yolo(&work_dir));
                let _ = agent.model();
                let _ = agent.reasoning_effort();
                let _ = agent.context_tokens();
                let _ = agent.total_usage();
                let _ = agent.is_running();
                let _ = agent.in_turn();
                let _ = agent.history();
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }

        release_approval.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("turn deadlocked after approval")
            .unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn bash_kill_is_not_treated_as_read_only_in_plan_mode() {
        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[(
                "call_kill",
                "bash",
                r#"{"action":"kill","job_id":"job-1","command":"ls"}"#,
            )],
            Some(usage(10, 1)),
        ));
        provider.queue_sse(sse_fixture("finished", &[], None));

        let approvals = Arc::new(AtomicUsize::new(0));
        let counter = approvals.clone();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(plan(work_dir.path()))
                .with_work_dir(work_dir.path())
                .with_on_approve(approve_with(move |_request| {
                    let counter = counter.clone();
                    Box::pin(async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        Ok(true)
                    })
                })),
        );
        let result = agent
            .run_turn("kill the job", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Complete);
        assert_eq!(approvals.load(Ordering::SeqCst), 0);
        let message = find_tool_message(&agent.history(), "permission denied").unwrap();
        assert!(message.content.contains("plan mode"), "{}", message.content);
    }

    #[tokio::test]
    async fn steer_mid_approval_does_not_prompt_for_remaining_tools() {
        let work_dir = TempDir::new().unwrap();
        write_file(work_dir.path(), "a.txt", "a\n");
        write_file(work_dir.path(), "b.txt", "b\n");

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[
                (
                    "call_a",
                    "write",
                    r#"{"path":"a.txt","content":"changed a"}"#,
                ),
                (
                    "call_b",
                    "write",
                    r#"{"path":"b.txt","content":"changed b"}"#,
                ),
            ],
            Some(usage(10, 1)),
        ));
        provider.queue_sse(sse_fixture("pivoted", &[], None));

        let agent_slot = Arc::new(Mutex::new(None::<Agent>));
        let slot = agent_slot.clone();
        let approvals = Arc::new(AtomicUsize::new(0));
        let counter = approvals.clone();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(ask(work_dir.path()))
                .with_work_dir(work_dir.path())
                .with_on_approve(approve_with(move |_request| {
                    let slot = slot.clone();
                    let counter = counter.clone();
                    Box::pin(async move {
                        let previous = counter.fetch_add(1, Ordering::SeqCst);
                        if previous == 0
                            && let Some(agent) = slot.lock().unwrap().clone()
                        {
                            agent.steer("stop here and pivot");
                        }
                        Ok(true)
                    })
                })),
        );
        *agent_slot.lock().unwrap() = Some(agent.clone());

        let result = agent
            .run_turn("write both", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Complete);
        assert_eq!(approvals.load(Ordering::SeqCst), 1);
        assert_eq!(read_file(&work_dir.path().join("a.txt")), "a\n");
        assert_eq!(read_file(&work_dir.path().join("b.txt")), "b\n");
    }

    struct SteerThenErrorProvider {
        agent: Mutex<Option<Agent>>,
        error: ProviderError,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Provider for SteerThenErrorProvider {
        async fn stream(
            &self,
            _request: ChatRequest,
            _cancel: CancellationToken,
        ) -> Result<EventStream, ProviderError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
                return Err(ProviderError::Request("unexpected extra stream".into()));
            }
            let agent = self
                .agent
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .clone();
            let error = self.error.clone();
            let (tx, rx) = mpsc::channel(2);
            tokio::spawn(async move {
                if let Some(agent) = agent {
                    agent.steer("queued while failing");
                }
                let _ = tx.send(StreamEvent::Error(error)).await;
            });
            Ok(EventStream::new(rx))
        }

        fn model_info(&self, model: &str) -> ModelCapabilities {
            default_model_capabilities(model)
        }
    }

    #[tokio::test]
    async fn provider_error_is_not_swallowed_by_pending_steer() {
        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(SteerThenErrorProvider {
            agent: Mutex::new(None),
            error: ProviderError::Request("provider: HTTP 401 unauthorized".into()),
            calls: AtomicUsize::new(0),
        });
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        *provider.agent.lock().unwrap() = Some(agent.clone());

        let error = agent
            .run_turn("go", Vec::new(), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("401"), "{error}");
        assert_eq!(agent.pending_steers(), 0);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn parent_cancel_during_stream_returns_cancelled() {
        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(BlockingStreamProvider {
            started: Arc::new(Notify::new()),
            calls: AtomicUsize::new(0),
        });
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        let cancel = CancellationToken::new();
        let runner = agent.clone();
        let task_cancel = cancel.clone();
        let task =
            tokio::spawn(async move { runner.run_turn("wait", Vec::new(), task_cancel).await });
        provider.started.notified().await;
        cancel.cancel();
        let error = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("turn did not return after cancellation")
            .unwrap()
            .unwrap_err();
        assert!(error.is_cancelled(), "{error}");
    }

    #[tokio::test]
    async fn steer_queued_after_turn_does_not_leak_into_next_turn() {
        let work_dir = TempDir::new().unwrap();
        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture("first", &[], None));
        provider.queue_sse(sse_fixture("second", &[], None));
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider.clone())
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_work_dir(work_dir.path()),
        );
        agent
            .run_turn("one", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        agent.steer("orphan steer");
        agent
            .run_turn("two", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        let requests = provider.requests();
        assert!(
            !requests[1]
                .messages
                .iter()
                .any(|message| message.content.contains("orphan steer"))
        );
        assert_eq!(agent.pending_steers(), 0);
    }

    // -----------------------------------------------------------------------
    // Checkpoints
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn bash_only_turn_does_not_commit_empty_checkpoint() {
        let work_dir = TempDir::new().unwrap();
        let path = write_file(work_dir.path(), "a.txt", "original\n");
        let (_checkpoint_dir, checkpoints) = test_checkpoint_store("session");

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[(
                "edit",
                "edit",
                r#"{"path":"a.txt","old_string":"original","new_string":"edited"}"#,
            )],
            Some(usage(10, 1)),
        ));
        provider.queue_sse(sse_fixture("edited", &[], None));
        provider.queue_sse(sse_fixture(
            "",
            &[("bash", "bash", r#"{"command":"touch marker"}"#)],
            Some(usage(10, 1)),
        ));
        provider.queue_sse(sse_fixture("ran bash", &[], None));

        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_checkpoints(checkpoints.clone())
                .with_work_dir(work_dir.path()),
        );
        agent
            .run_turn("edit", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(checkpoints.list().len(), 1);

        agent
            .run_turn("run bash", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(checkpoints.list().len(), 1);

        agent.rewind_last().await.unwrap();
        assert_eq!(read_file(&path), "original\n");
    }

    #[tokio::test]
    async fn rewind_to_restores_workspace() {
        let work_dir = TempDir::new().unwrap();
        let path = write_file(work_dir.path(), "a.txt", "original\n");
        let (_checkpoint_dir, checkpoints) = test_checkpoint_store("rewind");

        let provider = Arc::new(MockProvider::new());
        provider.queue_sse(sse_fixture(
            "",
            &[(
                "edit",
                "edit",
                r#"{"path":"a.txt","old_string":"original","new_string":"edited"}"#,
            )],
            Some(usage(10, 1)),
        ));
        provider.queue_sse(sse_fixture("edited", &[], None));

        let agent = Agent::new(
            AgentOptions::default()
                .with_config(test_config())
                .with_provider(provider)
                .with_registry(Registry::new())
                .with_permissions(yolo(work_dir.path()))
                .with_checkpoints(checkpoints)
                .with_work_dir(work_dir.path()),
        );
        agent
            .run_turn("edit", Vec::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(read_file(&path), "edited\n");
        agent.rewind_to(1).await.unwrap();
        assert_eq!(read_file(&path), "original\n");
    }

    #[tokio::test]
    async fn config_snapshot_is_independent() {
        let config = test_config();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(config)
                .with_provider(Arc::new(MockProvider::new()))
                .with_work_dir(TempDir::new().unwrap().path()),
        );
        agent.set_model("deepseek-v4-pro");
        assert_eq!(agent.model(), "deepseek-v4-pro");
        assert_eq!(agent.config_snapshot().model, "deepseek-v4-pro");
    }

    // -----------------------------------------------------------------------
    // Prompt and guidance integration
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn default_prompt_appends_guidance_for_flash_only() {
        let mut config = test_config();
        config.model = "deepseek/deepseek-flash".into();
        let agent = Agent::new(AgentOptions::default().with_config(config.clone()));
        let prompt = agent.system_prompt();
        assert!(prompt.starts_with(default_system_prompt()));
        assert!(prompt.contains("# DeepSeek Flash Execution Playbook"));
        assert_eq!(
            prompt,
            effective_default_system_prompt("deepseek/deepseek-flash")
        );

        config.model = "deepseek-v4-pro".into();
        let agent = Agent::new(AgentOptions::default().with_config(config));
        assert_eq!(agent.system_prompt(), default_system_prompt());
    }

    #[tokio::test]
    async fn custom_system_prompt_is_never_altered() {
        let mut config = test_config();
        config.model = "deepseek-flash".into();
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(config)
                .with_system_prompt("custom test prompt"),
        );
        assert_eq!(agent.system_prompt(), "custom test prompt");
        assert_eq!(
            agent.build_request().messages[0].content,
            "custom test prompt"
        );
    }

    #[tokio::test]
    async fn system_prompt_is_stable_across_steps_and_turns() {
        let mut config = test_config();
        config.model = "deepseek-flash".into();
        let agent = Agent::new(AgentOptions::default().with_config(config));
        let first = agent.system_prompt();
        for _ in 0..5 {
            assert_eq!(agent.system_prompt(), first);
            assert_eq!(agent.build_request().messages[0].content, first);
        }

        agent.set_model("deepseek-v4-pro");
        let switched = agent.system_prompt();
        assert_eq!(switched, default_system_prompt());
        for _ in 0..3 {
            assert_eq!(agent.system_prompt(), switched);
        }
    }

    // -----------------------------------------------------------------------
    // Tool argument helpers
    // -----------------------------------------------------------------------

    #[test]
    fn tool_permission_args_handles_bash_actions() {
        let poll = json!({"action": "poll", "command": "ls"});
        assert_eq!(tool_permission_args(TOOL_BASH, &poll, false), (None, true));

        let kill = json!({"action": "kill", "command": "ls"});
        assert_eq!(tool_permission_args(TOOL_BASH, &kill, false), (None, false));

        let run = json!({"command": "ls -la"});
        let (command, read_only) = tool_permission_args(TOOL_BASH, &run, true);
        assert_eq!(command.as_deref(), Some("ls -la"));
        assert!(read_only);

        let write = json!({"command": "touch x"});
        let (_, read_only) = tool_permission_args(TOOL_BASH, &write, true);
        assert!(!read_only);

        let read = json!({"path": "a.txt"});
        assert_eq!(tool_permission_args(TOOL_EDIT, &read, false), (None, false));
    }

    #[test]
    fn argument_helpers_accept_path_aliases() {
        assert_eq!(
            extract_path(&json!({"path": "a.txt"})).as_deref(),
            Some("a.txt")
        );
        assert_eq!(
            extract_path(&json!({"file_path": "b.txt"})).as_deref(),
            Some("b.txt")
        );
        assert!(extract_path(&json!({"path": ""})).is_none());
        assert!(extract_path(&Value::Null).is_none());
        assert_eq!(
            extract_command(&json!({"command": "ls"})).as_deref(),
            Some("ls")
        );
        assert!(parse_arguments("not json").is_null());
        assert!(parse_arguments("  ").is_null());
        assert_eq!(parse_arguments(r#"{"a":1}"#), json!({"a": 1}));
    }

    #[test]
    fn answer_text_tokens_excludes_reasoning_and_tool_arguments() {
        let with_reasoning = Usage {
            prompt_tokens: 1000,
            completion_tokens: 600,
            reasoning_tokens: 100,
            ..Usage::default()
        };
        assert_eq!(answer_text_tokens(&with_reasoning, 500, false), 500);
        assert_eq!(answer_text_tokens(&with_reasoning, 0, false), 0);

        // Short preamble with a large tool call must not attribute every
        // non-reasoning completion token to the preamble.
        let estimate = answer_text_tokens(&with_reasoning, "Let me check.".len(), true);
        assert!(estimate <= 10, "{estimate}");

        let no_reasoning = Usage {
            completion_tokens: 40,
            ..Usage::default()
        };
        assert_eq!(answer_text_tokens(&no_reasoning, 400, false), 40);
    }

    #[test]
    fn context_tokens_include_retained_completion_and_reset_on_switch() {
        let agent = Agent::new(
            AgentOptions::default()
                .with_config(Config::default())
                .with_provider(Arc::new(MockProvider::new()))
                .with_work_dir(TempDir::new().unwrap().path()),
        );
        {
            let mut state = agent.lock_state_mut();
            state.last_prompt_tokens = 1000;
            state.last_completion_tokens = 300;
            state.last_reasoning_tokens = 200;
            state.in_turn = false;
            state.pending_context_chars = 0;
        }
        // After turn end, reasoning content is stripped on the next request, so
        // retained context is 1000 + (300 - 200) = 1100.
        assert_eq!(agent.context_tokens(), 1100);
    }

    #[test]
    fn uncommitted_stream_result_is_empty() {
        let result = StreamResult::default();
        assert!(result.tool_calls.is_empty());
        assert!(!result.compacted);
    }

    #[test]
    fn pace_helpers_are_sane() {
        let now = Instant::now();
        let duration = text_phase_duration(Some(now), Some(now), 10);
        assert!(!duration.is_zero());
        assert_eq!(text_phase_duration(None, None, 10), Duration::ZERO);
        assert_eq!(text_phase_duration(Some(now), Some(now), 0), Duration::ZERO);
        assert_eq!(tokens_per_sec(10, Duration::ZERO), 0.0);
        assert_eq!(tokens_per_sec(0, Duration::from_secs(1)), 0.0);
        assert!((tokens_per_sec(10, Duration::from_secs(1)) - 10.0).abs() < 1e-9);
        assert_eq!(duration_millis(Duration::ZERO), 0);
        assert!(duration_millis(Duration::from_nanos(1)) >= 1);
    }

    #[test]
    fn vecdeque_import_is_used_by_script_helpers() {
        // Keeps the scripted-provider helper imports exercised without adding
        // an artificial provider.
        let queue: VecDeque<StreamEvent> = VecDeque::new();
        assert!(queue.is_empty());
    }
}
