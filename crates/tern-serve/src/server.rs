//! The `tern serve` HTTP server.
//!
//! This is the Rust port of Go's `internal/serve`. The server is a thin
//! transport over an already-wired [`Agent`]:
//!
//! * [`Server::events`](Server) streams the agent event bus to browsers over
//!   Server-Sent Events;
//! * prompts, steering messages, cancels, and approvals are accepted over JSON;
//! * the single-file web UI is embedded from `ui.html`.
//!
//! # Wiring an agent
//!
//! Agent callbacks can only be installed when the agent is constructed, so the
//! server exposes [`Server::wire_agent_options`]:
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use tern_agent::{Agent, AgentOptions};
//! # use tern_serve::{Options, Server};
//! let server = Server::new(Options::default());
//! let agent = Agent::new(server.wire_agent_options(AgentOptions::default()));
//! server.attach_agent(agent);
//! let app = server.router();
//! # let _ = app;
//! ```
//!
//! # Lock discipline
//!
//! [`Inner::state`] is a `std::sync::Mutex`. It is **never** held across an
//! `.await`: every handler copies the values it needs, drops the guard, and
//! only then awaits. This is what keeps approvals, SSE writes, and concurrent
//! mutations from deadlocking against a running turn.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::body::HttpBody as _;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

use tern_agent::{
    Agent, AgentError, AgentOptions, ApprovalHandler, ApprovalRequest, Event, EventHandler,
};
use tern_checkpoint::Store as CheckpointStore;
use tern_config::{
    AccountStore, Config, ProviderAccount, ProviderKind, builtin_providers, clear_account_cooldown,
    delete_api_key_for_provider, is_canonical_preset_base_url, load_account_store,
    load_api_key_for_provider, lookup_provider, mark_account_cooldown, mask_api_key,
    remove_account, sanitize_api_key, save_api_key_for_provider, set_active_account,
    set_auto_failover, slugify_account_id, upsert_account,
};
use tern_permission::{Engine, Mode, Policy};
use tern_provider::{
    AnthropicClient, BalanceChecker, ContentPart, DEFAULT_CONTEXT_WINDOW, DeepSeekClient,
    FailoverCallback, FailoverCandidate, FailoverProvider, Message, Provider, Usage,
    default_model_capabilities, fallback_models_for_provider,
};
use tern_session::{Session, SessionMeta, Store};
use tern_subagent::{ApprovalError, FnApprover};
use tern_tools::{
    AskUser, JobManager, LspManager, SandboxPolicy, TodoStore, ToolError, sandbox_backend,
};

use crate::auth::{
    AuthManager, clear_session_cookie, client_ip, generate_password, new_request_id,
    request_is_secure, session_token, set_retry_after, set_session_cookie,
};
use crate::security::{HostPolicy, add_security_headers, escape_style_text, request_host};

/// Embedded single-file web UI.
pub const UI_HTML: &str = include_str!("ui.html");

/// How often an idle SSE stream receives a comment frame.
pub const SSE_KEEP_ALIVE: Duration = Duration::from_secs(20);

/// Maximum JSON body size for regular API endpoints.
pub const JSON_BODY_LIMIT: usize = 1 << 20;

/// Maximum body size for `/api/prompt` (pasted screenshots are base64 data URLs).
pub const PROMPT_BODY_LIMIT: usize = 20 << 20;

/// Signature of the provider-switch callback.
pub type ConfigureProviderFn =
    Arc<dyn Fn(&str, &str, &str, &str) -> Result<(), String> + Send + Sync>;

/// Configuration for [`Server::new`].
#[derive(Default)]
pub struct Options {
    /// Agent to drive. It should be wired through
    /// [`Server::wire_agent_options`]; otherwise events and approvals are not
    /// forwarded to the browser.
    pub agent: Option<Agent>,
    /// Active session transcript.
    pub session: Option<Arc<Session>>,
    /// Session store used by the session and parity endpoints.
    pub store: Option<Store>,
    /// Effective configuration.
    pub config: Option<Config>,
    /// Permission evaluator.
    pub permissions: Option<Arc<Engine>>,
    /// Checkpoint store for rewind/undo.
    pub checkpoints: Option<CheckpointStore>,
    /// Sub-agent manager.
    pub subagents: Option<Arc<tern_subagent::Manager>>,
    /// MCP manager.
    pub mcp: Option<Arc<tern_ext::Manager>>,
    /// Structured todo list shared with the `todo` tool.
    pub todos: Option<Arc<TodoStore>>,
    /// Background shell job manager shared with the `bash` tool.
    pub jobs: Option<Arc<JobManager>>,
    /// Language-server manager shared with the agent.
    pub lsp: Option<Arc<LspManager>>,
    /// Version string reported by the update banner when non-empty.
    pub update_available: String,
    /// Called when the browser switches provider.
    pub on_configure_provider: Option<ConfigureProviderFn>,
    /// Provider handle used for model capabilities and provider switching.
    pub provider: Option<Arc<dyn Provider>>,
    /// Optional balance checker for `/api/balance`.
    pub balance_checker: Option<Arc<dyn BalanceChecker>>,
    /// Version string reported by `/api/status`.
    pub version: String,
    /// Workspace root.
    pub work_dir: Option<PathBuf>,
    /// Global configuration directory (themes, skills, credentials).
    pub global_config_dir: Option<PathBuf>,
    /// Enables password authentication when non-empty.
    pub password: String,
    /// Forces authentication on or off.
    pub auth_enabled: bool,
    /// Extra accepted `Host` names.
    pub allowed_hosts: Vec<String>,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("has_agent", &self.agent.is_some())
            .field("has_session", &self.session.is_some())
            .field("has_store", &self.store.is_some())
            .field("has_config", &self.config.is_some())
            .field("has_permissions", &self.permissions.is_some())
            .field("has_checkpoints", &self.checkpoints.is_some())
            .field("has_subagents", &self.subagents.is_some())
            .field("has_mcp", &self.mcp.is_some())
            .field("has_todos", &self.todos.is_some())
            .field("has_jobs", &self.jobs.is_some())
            .field("has_lsp", &self.lsp.is_some())
            .field("update_available", &self.update_available)
            .field(
                "has_on_configure_provider",
                &self.on_configure_provider.is_some(),
            )
            .field("has_provider", &self.provider.is_some())
            .field("has_balance_checker", &self.balance_checker.is_some())
            .field("version", &self.version)
            .field("work_dir", &self.work_dir)
            .field("global_config_dir", &self.global_config_dir)
            .field("auth_enabled", &self.auth_enabled)
            .field("allowed_hosts", &self.allowed_hosts)
            .finish()
    }
}

/// One tool-approval request as shown to the browser.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct ApprovalWire {
    pub id: String,
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub diff: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_web: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
}

/// One interactive question as shown to the browser.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct AskWire {
    pub id: String,
    pub question: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct SseFrame {
    pub event: String,
    pub data: String,
}

#[derive(Debug)]
struct PendingApproval {
    wire: ApprovalWire,
    tx: Option<oneshot::Sender<bool>>,
}

#[derive(Debug)]
struct PendingAsk {
    wire: AskWire,
    tx: Option<oneshot::Sender<String>>,
}

#[derive(Debug, Clone)]
struct QueuedPrompt {
    text: String,
    attachments: Vec<ContentPart>,
}

struct SseClient {
    tx: mpsc::Sender<SseFrame>,
    token: Option<String>,
}

#[derive(Debug)]
pub(crate) struct ServerState {
    running: bool,
    busy: bool,
    cancel_turn: Option<CancellationToken>,
    model: String,
    effort: String,
    usage: Usage,
    total_cost: f64,
    cache_hit: f64,
    context_tokens: usize,
    tokens_per_sec: f64,
    started_at: Instant,
    clients: HashMap<u64, SseClient>,
    next_client_id: u64,
    approvals: HashMap<String, PendingApproval>,
    approval_order: Vec<String>,
    pending: Option<ApprovalWire>,
    turn_auto_approve: bool,
    session_allow_all: bool,
    asks: HashMap<String, PendingAsk>,
    pending_ask: Option<AskWire>,
    queued: VecDeque<QueuedPrompt>,
    hold_queue: bool,
}

impl std::fmt::Debug for SseClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SseClient").finish_non_exhaustive()
    }
}

/// Shared server state.
pub(crate) struct Inner {
    agent: RwLock<Option<Agent>>,
    session: RwLock<Option<Arc<Session>>>,
    store: Option<Store>,
    config: RwLock<Config>,
    permissions: RwLock<Option<Arc<Engine>>>,
    checkpoints: RwLock<Option<CheckpointStore>>,
    subagents: Option<Arc<tern_subagent::Manager>>,
    mcp: Option<Arc<tern_ext::Manager>>,
    todos: Option<Arc<TodoStore>>,
    jobs: Option<Arc<JobManager>>,
    lsp: Option<Arc<LspManager>>,
    update_available: RwLock<String>,
    on_configure_provider: Option<ConfigureProviderFn>,
    provider: RwLock<Option<Arc<dyn Provider>>>,
    balance_checker: Option<Arc<dyn BalanceChecker>>,
    version: String,
    work_dir: PathBuf,
    repo_summary: RwLock<String>,
    global_config_dir: Option<PathBuf>,
    auth: AuthManager,
    host_policy: HostPolicy,
    state: Mutex<ServerState>,
    shutdown: CancellationToken,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inner")
            .field("version", &self.version)
            .field("work_dir", &self.work_dir)
            .field("global_config_dir", &self.global_config_dir)
            .field("has_store", &self.store.is_some())
            .field("has_subagents", &self.subagents.is_some())
            .field("has_mcp", &self.mcp.is_some())
            .field("has_jobs", &self.jobs.is_some())
            .field("has_lsp", &self.lsp.is_some())
            .field("host_policy", &self.host_policy)
            .finish_non_exhaustive()
    }
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, ServerState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn agent(&self) -> Option<Agent> {
        self.agent
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.session
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn config_snapshot(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn provider(&self) -> Option<Arc<dyn Provider>> {
        self.provider
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn checkpoints(&self) -> Option<CheckpointStore> {
        self.checkpoints
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn permissions(&self) -> Option<Arc<Engine>> {
        self.permissions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn job_manager(&self) -> Option<Arc<JobManager>> {
        self.jobs
            .clone()
            .or_else(|| self.agent().map(|agent| agent.job_manager()))
    }

    fn lsp_manager(&self) -> Option<Arc<LspManager>> {
        self.lsp
            .clone()
            .or_else(|| self.agent().and_then(|agent| agent.lsp()))
    }

    fn broadcast<T: Serialize>(&self, event: &str, payload: &T) {
        let data = match serde_json::to_string(payload) {
            Ok(data) => data,
            Err(_) => return,
        };
        self.broadcast_frame(SseFrame {
            event: event.to_string(),
            data,
        });
    }

    fn broadcast_frame(&self, frame: SseFrame) {
        let senders: Vec<mpsc::Sender<SseFrame>> = {
            let state = self.lock();
            state
                .clients
                .values()
                .map(|client| client.tx.clone())
                .collect()
        };
        for sender in senders {
            let _ = sender.try_send(frame.clone());
        }
    }

    fn broadcast_queue(&self, items: Option<Vec<String>>) {
        let items = items.unwrap_or_default();
        self.broadcast("queue_update", &json!({ "queued": items }));
    }

    fn queued_texts_locked(state: &ServerState) -> Vec<String> {
        state.queued.iter().map(|item| item.text.clone()).collect()
    }

    fn refresh_pending_locked(state: &mut ServerState) {
        state.pending = state
            .approval_order
            .iter()
            .find_map(|id| state.approvals.get(id).map(|pending| pending.wire.clone()));
    }

    fn remove_approval(&self, id: &str) -> Option<PendingApproval> {
        let mut state = self.lock();
        let pending = state.approvals.remove(id);
        state.approval_order.retain(|queued| queued != id);
        Self::refresh_pending_locked(&mut state);
        pending
    }

    fn pending_approval(&self) -> Option<ApprovalWire> {
        self.lock().pending.clone()
    }

    fn approve_all_pending(&self) {
        let resolved: Vec<PendingApproval> = {
            let mut state = self.lock();
            let mut resolved = Vec::new();
            for id in std::mem::take(&mut state.approval_order) {
                if let Some(mut pending) = state.approvals.remove(&id) {
                    if let Some(tx) = pending.tx.take() {
                        let _ = tx.send(true);
                    }
                    resolved.push(pending);
                }
            }
            state.approvals.clear();
            state.pending = None;
            resolved
        };
        for pending in resolved {
            self.broadcast(
                "approval_resolved",
                &json!({
                    "id": pending.wire.id,
                    "decision": "allow",
                    "allow": true,
                }),
            );
        }
    }

    fn deny_all_approvals(&self) {
        let resolved: Vec<PendingApproval> = {
            let mut state = self.lock();
            let mut resolved = Vec::new();
            for id in std::mem::take(&mut state.approval_order) {
                if let Some(mut pending) = state.approvals.remove(&id) {
                    if let Some(tx) = pending.tx.take() {
                        let _ = tx.send(false);
                    }
                    resolved.push(pending);
                }
            }
            state.approvals.clear();
            state.pending = None;
            resolved
        };
        for pending in resolved {
            self.broadcast(
                "approval_resolved",
                &json!({
                    "id": pending.wire.id,
                    "decision": "deny",
                    "allow": false,
                }),
            );
        }
    }

    fn cancel_all_asks(&self) {
        let resolved: Vec<PendingAsk> = {
            let mut state = self.lock();
            let mut resolved = Vec::new();
            for (_, mut pending) in state.asks.drain() {
                if let Some(tx) = pending.tx.take() {
                    let _ = tx.send(String::new());
                }
                resolved.push(pending);
            }
            state.pending_ask = None;
            resolved
        };
        for pending in resolved {
            self.broadcast(
                "ask_resolved",
                &json!({ "id": pending.wire.id, "answer": "" }),
            );
        }
    }

    async fn approve(
        &self,
        request: ApprovalRequest,
        cancel: CancellationToken,
    ) -> Result<bool, AgentError> {
        if self
            .permissions()
            .map(|engine| engine.mode() == Mode::Yolo)
            .unwrap_or(false)
        {
            return Ok(true);
        }
        {
            let state = self.lock();
            if state.session_allow_all || state.turn_auto_approve {
                return Ok(true);
            }
        }

        let wire = ApprovalWire {
            id: new_request_id(),
            tool_name: request.tool_name,
            args: request.args,
            reason: request.reason,
            path: request.path.unwrap_or_default(),
            command: request.command.unwrap_or_default(),
            diff: request.diff,
            is_web: request.is_web,
            read_only: request.read_only,
            session_id: request.session_id,
        };
        let (tx, mut rx) = oneshot::channel();
        let is_yolo = self
            .permissions()
            .map(|engine| engine.mode() == Mode::Yolo)
            .unwrap_or(false);
        {
            let mut state = self.lock();
            if is_yolo || state.session_allow_all || state.turn_auto_approve {
                return Ok(true);
            }
            state.approvals.insert(
                wire.id.clone(),
                PendingApproval {
                    wire: wire.clone(),
                    tx: Some(tx),
                },
            );
            state.approval_order.push(wire.id.clone());
            Self::refresh_pending_locked(&mut state);
        }
        self.broadcast("approval_request", &wire);

        let shutdown = self.shutdown.clone();
        let decision = tokio::select! {
            decision = &mut rx => decision.ok(),
            _ = cancel.cancelled() => None,
            _ = shutdown.cancelled() => None,
        };

        if decision.is_none() {
            self.remove_approval(&wire.id);
            self.broadcast(
                "approval_resolved",
                &json!({ "id": wire.id, "decision": "deny", "allow": false }),
            );
            if let Some(next) = self.pending_approval() {
                self.broadcast("approval_request", &next);
            }
            return Err(AgentError::Cancelled);
        }
        Ok(decision.unwrap_or(false))
    }

    async fn approve_subagent(
        &self,
        request: tern_subagent::ApprovalRequest,
        cancel: CancellationToken,
    ) -> Result<bool, ApprovalError> {
        let mut label = request.tool_name.clone();
        if !request.agent_type.is_empty() {
            label = format!(
                "[{}:{}] {}",
                request.agent_type, request.agent_id, request.tool_name
            );
        } else if !request.agent_id.is_empty() {
            label = format!("[sub-agent {}] {}", request.agent_id, request.tool_name);
        }
        let mut reason = request.reason.clone();
        if !request.task_description.is_empty() {
            reason = if reason.is_empty() {
                request.task_description.clone()
            } else {
                format!("{} — {}", request.task_description, reason)
            };
        }
        let approval = ApprovalRequest {
            tool_name: label,
            command: (!request.detail.is_empty()).then_some(request.detail),
            diff: request.diff_preview,
            reason,
            ..ApprovalRequest::default()
        };
        match self.approve(approval, cancel).await {
            Ok(allow) => Ok(allow),
            Err(AgentError::Cancelled) => Err(ApprovalError::Cancelled),
            Err(err) => Err(ApprovalError::Failed(err.to_string())),
        }
    }

    async fn ask(&self, question: String, options: Vec<String>) -> Result<String, ToolError> {
        let wire = AskWire {
            id: new_request_id(),
            question,
            options,
        };
        let (tx, mut rx) = oneshot::channel();
        {
            let mut state = self.lock();
            state.asks.insert(
                wire.id.clone(),
                PendingAsk {
                    wire: wire.clone(),
                    tx: Some(tx),
                },
            );
            state.pending_ask = Some(wire.clone());
        }
        self.broadcast("ask_user", &wire);

        let shutdown = self.shutdown.clone();
        let answer = tokio::select! {
            answer = &mut rx => answer.ok(),
            _ = shutdown.cancelled() => None,
        };

        {
            let mut state = self.lock();
            state.asks.remove(&wire.id);
            if state
                .pending_ask
                .as_ref()
                .map(|pending| pending.id == wire.id)
                .unwrap_or(false)
            {
                state.pending_ask = None;
            }
        }

        match answer {
            Some(answer) => Ok(answer),
            None => Err(ToolError::cancelled("ask_user")),
        }
    }
}

/// A running `tern serve` instance.
#[derive(Clone)]
pub struct Server {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("inner", &self.inner)
            .finish()
    }
}

impl Server {
    /// Builds a server from `options`.
    pub fn new(options: Options) -> Self {
        let Options {
            agent,
            session,
            store,
            config,
            permissions,
            checkpoints,
            subagents,
            mcp,
            todos,
            jobs,
            lsp,
            update_available,
            on_configure_provider,
            provider,
            balance_checker,
            version,
            work_dir,
            global_config_dir,
            password,
            auth_enabled,
            allowed_hosts,
        } = options;

        let config_was_none = config.is_none();
        let mut config = config.unwrap_or_default();
        if config_was_none && let Some(agent) = &agent {
            let model = agent.model();
            if !model.trim().is_empty() {
                config.model = model;
            }
            config.reasoning_effort = agent.reasoning_effort();
        }
        let auth = AuthManager::new(password, auth_enabled);
        let version = if version.trim().is_empty() {
            env!("CARGO_PKG_VERSION").to_string()
        } else {
            version
        };

        let agent_session = agent.as_ref().and_then(Agent::session);
        let agent_work_dir = agent.as_ref().map(|agent| agent.work_dir().to_path_buf());
        let session = session.or(agent_session);
        let work_dir = work_dir
            .or(agent_work_dir)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let todos = todos.or_else(|| agent.as_ref().map(|agent| agent.todos().clone()));

        let (usage, total_cost, context_tokens) = if let Some(session) = &session {
            let (usage, cost) = session.usage();
            (
                usage,
                cost,
                agent.as_ref().map(Agent::context_tokens).unwrap_or(0),
            )
        } else if let Some(agent) = &agent {
            let (usage, cost) = agent.total_usage();
            (usage, cost, agent.context_tokens())
        } else {
            (Usage::default(), 0.0, 0)
        };

        let model = if config_was_none {
            agent
                .as_ref()
                .map(Agent::model)
                .filter(|model| !model.trim().is_empty())
                .unwrap_or_else(|| config.model.clone())
        } else if !config.model.trim().is_empty() {
            config.model.clone()
        } else {
            agent
                .as_ref()
                .map(Agent::model)
                .unwrap_or_else(|| config.model.clone())
        };
        let effort = if config_was_none {
            agent
                .as_ref()
                .map(Agent::reasoning_effort)
                .unwrap_or_else(|| config.reasoning_effort.clone())
        } else {
            config.reasoning_effort.clone()
        };

        let state = Mutex::new(ServerState {
            running: false,
            busy: false,
            cancel_turn: None,
            model,
            effort,
            usage: usage.clone(),
            total_cost,
            cache_hit: cache_hit_rate(&usage),
            context_tokens,
            tokens_per_sec: 0.0,
            started_at: Instant::now(),
            clients: HashMap::new(),
            next_client_id: 1,
            approvals: HashMap::new(),
            approval_order: Vec::new(),
            pending: None,
            turn_auto_approve: false,
            session_allow_all: false,
            asks: HashMap::new(),
            pending_ask: None,
            queued: VecDeque::new(),
            hold_queue: false,
        });

        let inner = Arc::new(Inner {
            agent: RwLock::new(agent),
            session: RwLock::new(session),
            store,
            config: RwLock::new(config),
            permissions: RwLock::new(permissions),
            checkpoints: RwLock::new(checkpoints),
            subagents,
            mcp,
            todos,
            jobs,
            lsp,
            update_available: RwLock::new(update_available),
            on_configure_provider,
            provider: RwLock::new(provider),
            balance_checker,
            version,
            work_dir: work_dir.clone(),
            repo_summary: RwLock::new(String::new()),
            global_config_dir,
            auth,
            host_policy: HostPolicy::new(allowed_hosts),
            state,
            shutdown: CancellationToken::new(),
        });

        if !work_dir.as_os_str().is_empty() && work_dir.is_dir() {
            let weak = Arc::downgrade(&inner);
            std::thread::spawn(move || {
                if let Ok(index) = tern_context::index_repo(&work_dir, 0)
                    && index.file_count > 0
                    && let Some(inner) = weak.upgrade()
                {
                    let summary = index.summary();
                    if let Ok(mut slot) = inner.repo_summary.write() {
                        *slot = summary;
                    }
                    let srv = Server { inner };
                    let status = srv.status();
                    srv.inner.broadcast("status", &status);
                }
            });
        }

        if let Some(subagents) = &inner.subagents {
            let weak = Arc::downgrade(&inner);
            subagents.approvals().set_approver(Arc::new(FnApprover::new(
                move |request, cancel| {
                    let weak = weak.clone();
                    Box::pin(async move {
                        let Some(inner) = weak.upgrade() else {
                            return Err(ApprovalError::NoApprover);
                        };
                        inner.approve_subagent(request, cancel).await
                    })
                },
            )));
        }

        Self { inner }
    }

    /// Returns the manager's password-generation helper (for CLI banners).
    pub fn generate_password() -> String {
        generate_password()
    }

    /// Installs the agent used to run turns.
    ///
    /// The agent must have been built with [`Server::wire_agent_options`] for
    /// events and approvals to reach the browser.
    pub fn attach_agent(&self, agent: Agent) {
        let session = agent.session();
        let model = agent.model();
        let effort = agent.reasoning_effort();
        let (usage, cost) = agent.total_usage();
        let context_tokens = agent.context_tokens();
        *self
            .inner
            .agent
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(agent);
        if session.is_some() {
            *self
                .inner
                .session
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = session;
        }
        {
            let mut config = self.write_config();
            if !model.trim().is_empty() {
                config.model = model.clone();
            }
            config.reasoning_effort = effort.clone();
        }
        let mut state = self.inner.lock();
        if !model.trim().is_empty() {
            state.model = model;
        }
        state.effort = effort;
        state.usage = usage.clone();
        state.total_cost = cost;
        state.context_tokens = context_tokens;
        state.cache_hit = cache_hit_rate(&usage);
    }

    /// Publishes the newest available version, or clears the banner when empty.
    pub fn set_update_available(&self, version: impl Into<String>) {
        let version = version.into();
        if let Ok(mut slot) = self.inner.update_available.write() {
            *slot = version;
        }
        self.inner.broadcast("status", &self.status());
    }

    /// Adds the server's event, approval, and ask handlers to `options`.
    pub fn wire_agent_options(&self, options: AgentOptions) -> AgentOptions {
        let (event, approval, ask) = self.handlers();
        options
            .with_on_event(event)
            .with_on_approve(approval)
            .with_ask_user(ask)
    }

    /// Returns the event handler that forwards agent events to this server.
    pub fn event_handler(&self) -> EventHandler {
        let weak = Arc::downgrade(&self.inner);
        Arc::new(move |event| {
            if let Some(inner) = weak.upgrade() {
                on_event(&inner, event);
            }
        })
    }

    /// Returns a sub-agent event sink that pushes live sub-agent updates over SSE.
    pub fn subagent_event_handler(&self) -> tern_subagent::EventSink {
        let weak = Arc::downgrade(&self.inner);
        Arc::new(move |event: tern_subagent::Event| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let payload = json!({
                "type": event.event_type,
                "agent_id": event.agent_id,
                "agent_type": event.agent_type,
                "description": event.description,
                "status": event.status,
                "step": event.step,
                "current_tool": event.current_tool,
                "summary": event.summary,
                "detail": event.detail,
                "usage": event.usage,
                "cost_usd": event.cost_usd,
            });
            inner.broadcast("subagent_event", &payload);
        })
    }

    /// Returns the approval handler that resolves prompts through the browser.
    pub fn approval_handler(&self) -> ApprovalHandler {
        let weak = Arc::downgrade(&self.inner);
        Arc::new(move |request| {
            let weak = weak.clone();
            Box::pin(async move {
                let Some(inner) = weak.upgrade() else {
                    return Err(AgentError::Cancelled);
                };
                inner.approve(request, CancellationToken::new()).await
            })
        })
    }

    /// Returns the interactive question handler.
    pub fn ask_user(&self) -> Arc<dyn AskUser> {
        Arc::new(ServerAskUser {
            weak: Arc::downgrade(&self.inner),
        })
    }

    fn handlers(&self) -> (EventHandler, ApprovalHandler, Arc<dyn AskUser>) {
        (
            self.event_handler(),
            self.approval_handler(),
            self.ask_user(),
        )
    }

    /// Returns the complete axum router, including the security middleware.
    pub fn router(&self) -> Router {
        let router = Router::new()
            .route("/", get(handle_index))
            .route("/theme.css", get(handle_theme_css))
            .route("/api/auth/status", get(handle_auth_status))
            .route("/api/login", post(handle_login))
            .route("/api/logout", post(handle_logout))
            .route("/api/status", get(handle_status))
            .route("/api/history", get(handle_history))
            .route("/api/jobs", get(handle_jobs))
            .route("/api/jobs/kill", post(handle_jobs_kill))
            .route("/api/memory", get(handle_memory).post(handle_memory_save))
            .route("/api/memory/delete", post(handle_memory_delete))
            .route("/api/breakdown", get(handle_breakdown))
            .route("/api/events", get(handle_events))
            .route("/api/prompt", post(handle_prompt))
            .route("/api/steer", post(handle_steer))
            .route("/api/queue", get(handle_queue_get).post(handle_queue_post))
            .route("/api/cancel", post(handle_cancel))
            .route("/api/approve", post(handle_approve))
            .route("/api/ask", post(handle_ask))
            .route("/api/models", get(handle_models))
            .route("/api/model", post(handle_model))
            .route("/api/effort", post(handle_effort))
            .route("/api/mode", post(handle_mode))
            .route("/api/permission", post(handle_mode))
            .route("/api/providers", get(handle_providers))
            .route("/api/stats/full", get(handle_stats_full))
            .route("/api/transcribe", post(handle_transcribe))
            .route("/api/provider", post(handle_set_provider))
            .route("/api/provider/logout", post(handle_provider_logout))
            .route(
                "/api/accounts",
                get(handle_accounts).post(handle_accounts_add),
            )
            .route("/api/accounts/select", post(handle_accounts_select))
            .route("/api/accounts/delete", post(handle_accounts_delete))
            .route("/api/accounts/failover", post(handle_accounts_failover))
            .route("/api/balance", get(handle_balance))
            .route("/api/compact", post(handle_compact))
            .route("/api/clear", post(handle_clear))
            .route("/api/changelog", get(handle_changelog))
            .route("/api/config", get(handle_config))
            .route("/api/skills", get(handle_skills))
            .route("/api/plugins", get(handle_plugins))
            .route(
                "/api/commands",
                get(crate::commands::handle_commands).post(crate::commands::handle_command_run),
            )
            .route(
                "/api/commands/run",
                post(crate::commands::handle_command_run),
            )
            .route(
                "/api/commands/{name}",
                get(crate::commands::handle_command_get),
            )
            .route(
                "/api/sessions",
                get(handle_sessions)
                    .post(handle_sessions_post)
                    .delete(handle_sessions_delete),
            )
            .route("/api/sessions/resume", post(handle_resume_session))
            .route("/api/sessions/new", post(handle_new_session))
            .route("/api/sessions/clear", post(handle_clear_sessions))
            .route("/api/sessions/rename", post(handle_rename_session))
            .route("/api/sessions/search", get(handle_sessions_search))
            .route(
                "/api/sessions/fork",
                post(crate::parity::handle_fork_session),
            )
            .route(
                "/api/sessions/delete",
                post(crate::parity::handle_delete_session),
            )
            .route("/api/checkpoints", get(crate::parity::handle_checkpoints))
            .route("/api/rewind", post(crate::parity::handle_rewind))
            .route("/api/export", get(crate::parity::handle_export))
            .route("/api/mcp", get(crate::parity::handle_mcp))
            .route("/api/steps", get(handle_steps_get).post(handle_steps_post))
            .route("/api/agents", get(handle_agents))
            .route("/api/subagents", get(handle_agents))
            .route("/api/subagents/transcript", get(handle_subagent_transcript))
            .route("/api/subagents/cancel", post(handle_subagent_cancel))
            .route("/api/subagents/steer", post(handle_subagent_steer))
            .route("/api/todos", get(handle_todos))
            .route("/api/undo", post(crate::parity::handle_undo))
            .route(
                "/api/git/status",
                get(crate::integrations::handle_git_status),
            )
            .route("/api/git/diff", get(crate::integrations::handle_git_diff))
            .route(
                "/api/git/stage",
                post(crate::integrations::handle_git_stage),
            )
            .route(
                "/api/git/unstage",
                post(crate::integrations::handle_git_unstage),
            )
            .route(
                "/api/git/commit",
                post(crate::integrations::handle_git_commit),
            )
            .route("/api/git/push", post(crate::integrations::handle_git_push))
            .route(
                "/api/git/commit-message",
                post(crate::integrations::handle_git_commit_message),
            )
            .route(
                "/api/github/pr",
                post(crate::integrations::handle_github_pr),
            )
            .route(
                "/api/github/action",
                get(crate::integrations::handle_github_action)
                    .post(crate::integrations::handle_github_action),
            )
            .route(
                "/api/cloudflare/deploy",
                post(crate::integrations::handle_cloudflare_deploy),
            )
            .fallback(handle_not_found)
            .layer(DefaultBodyLimit::disable())
            .with_state(self.clone());
        router.layer(middleware::from_fn_with_state(
            self.clone(),
            security_middleware,
        ))
    }

    /// Consumes the server and returns its router.
    pub fn into_router(self) -> Router {
        self.router()
    }

    /// Serves the router on `listener` until the process stops.
    pub async fn serve(self, listener: tokio::net::TcpListener) -> std::io::Result<()> {
        axum::serve(
            listener,
            self.router()
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    }

    /// Cancels the active turn and closes every SSE stream.
    pub fn close(&self) {
        {
            let mut state = self.inner.lock();
            if let Some(cancel) = state.cancel_turn.take() {
                cancel.cancel();
            }
            state.clients.clear();
        }
        self.inner.shutdown.cancel();
        self.inner.deny_all_approvals();
        self.inner.cancel_all_asks();
    }

    // -----------------------------------------------------------------------
    // Accessors used by the endpoint modules
    // -----------------------------------------------------------------------

    pub(crate) fn agent(&self) -> Option<Agent> {
        self.inner.agent()
    }

    pub(crate) fn session(&self) -> Option<Arc<Session>> {
        self.inner.session()
    }

    pub(crate) fn store(&self) -> Option<Store> {
        self.inner.store.clone()
    }

    pub(crate) fn config(&self) -> Config {
        self.inner.config_snapshot()
    }

    pub(crate) fn write_config(&self) -> std::sync::RwLockWriteGuard<'_, Config> {
        self.inner
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn mcp(&self) -> Option<Arc<tern_ext::Manager>> {
        self.inner.mcp.clone()
    }

    pub(crate) fn subagents(&self) -> Option<Arc<tern_subagent::Manager>> {
        self.inner.subagents.clone()
    }

    pub(crate) fn todos(&self) -> Option<Arc<TodoStore>> {
        self.inner.todos.clone()
    }

    pub(crate) fn job_manager(&self) -> Option<Arc<JobManager>> {
        self.inner.job_manager()
    }

    pub(crate) fn lsp_manager(&self) -> Option<Arc<LspManager>> {
        self.inner.lsp_manager()
    }

    pub(crate) fn provider(&self) -> Option<Arc<dyn Provider>> {
        self.inner.provider()
    }

    pub(crate) fn balance_checker(&self) -> Option<Arc<dyn BalanceChecker>> {
        self.inner.balance_checker.clone()
    }

    pub(crate) fn version(&self) -> &str {
        &self.inner.version
    }

    pub(crate) fn work_dir(&self) -> &std::path::Path {
        &self.inner.work_dir
    }

    pub(crate) fn global_config_dir(&self) -> Option<&std::path::Path> {
        self.inner.global_config_dir.as_deref()
    }

    pub(crate) fn checkpoints(&self) -> Option<CheckpointStore> {
        self.inner.checkpoints()
    }

    pub(crate) fn set_checkpoints(&self, checkpoints: CheckpointStore) {
        *self
            .inner
            .checkpoints
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(checkpoints);
    }

    pub(crate) fn permissions(&self) -> Option<Arc<Engine>> {
        self.inner.permissions()
    }

    pub(crate) fn set_permissions(&self, engine: Arc<Engine>) {
        *self
            .inner
            .permissions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(engine);
    }

    pub(crate) fn set_session(&self, session: Arc<Session>) {
        *self
            .inner
            .session
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session);
    }

    pub(crate) fn on_configure_provider(&self) -> Option<ConfigureProviderFn> {
        self.inner.on_configure_provider.clone()
    }

    pub(crate) fn set_provider_handle(&self, provider: Option<Arc<dyn Provider>>) {
        *self
            .inner
            .provider
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = provider;
    }

    /// Rebuilds the live provider from the current config, account store and
    /// failover settings so account changes take effect on the next turn.
    pub(crate) fn refresh_live_provider(&self) {
        let config = self.config();
        let name = provider_name(&config);
        let Some(provider) = build_live_provider_for_config(
            &config,
            self.global_config_dir(),
            &name,
            &config.base_url,
            &config.api_key,
            &config.model,
        ) else {
            return;
        };
        self.set_provider_handle(Some(provider.clone()));
        if let Some(agent) = self.agent() {
            agent.set_provider(Some(provider));
        }
    }

    pub(crate) fn set_steps(&self, steps: i64) {
        self.write_config().max_steps = steps;
    }

    // -----------------------------------------------------------------------
    // Turn management
    // -----------------------------------------------------------------------

    pub(crate) fn begin_busy(&self) -> Option<BusyGuard> {
        let mut state = self.inner.lock();
        if state.running || state.busy {
            return None;
        }
        state.busy = true;
        Some(BusyGuard {
            inner: self.inner.clone(),
        })
    }

    pub(crate) fn begin_exclusive_turn(&self) -> Option<ExclusiveGuard> {
        let mut state = self.inner.lock();
        if state.running || state.busy {
            return None;
        }
        state.busy = true;
        state.running = true;
        Some(ExclusiveGuard {
            inner: self.inner.clone(),
        })
    }

    pub(crate) fn start_turn(&self, text: String, attachments: Vec<ContentPart>) {
        let Some(agent) = self.inner.agent() else {
            return;
        };
        let mut state = self.inner.lock();
        self.start_turn_with_agent(&mut state, agent, text, attachments);
    }

    pub(crate) fn start_turn_with_agent(
        &self,
        state: &mut ServerState,
        agent: Agent,
        text: String,
        attachments: Vec<ContentPart>,
    ) {
        let cancel = CancellationToken::new();
        state.running = true;
        state.turn_auto_approve = false;
        state.hold_queue = false;
        state.cancel_turn = Some(cancel.clone());

        let server = self.clone();
        tokio::spawn(async move {
            let mut guard = TurnGuard {
                server: server.clone(),
                cancel: cancel.clone(),
                finished: false,
            };
            let result = agent.run_turn(text, attachments, cancel.clone()).await;
            let cancelled = cancel.is_cancelled()
                || result
                    .as_ref()
                    .err()
                    .map(AgentError::is_cancelled)
                    .unwrap_or(false);
            let _ = result;
            guard.finish(cancelled);
        });
    }

    pub(crate) fn finish_turn(&self, cancelled: bool) {
        let mut next: Option<QueuedPrompt> = None;
        let mut remaining: Option<Vec<String>> = None;
        {
            let mut state = self.inner.lock();
            state.running = false;
            state.turn_auto_approve = false;
            state.cancel_turn = None;
            if state.hold_queue {
                state.hold_queue = false;
            } else if !cancelled && !state.queued.is_empty() {
                next = state.queued.pop_front();
                remaining = Some(Inner::queued_texts_locked(&state));
            }
        }
        if let Some(items) = remaining {
            self.inner.broadcast_queue(Some(items));
        }
        if let Some(next) = next {
            self.start_turn(next.text, next.attachments);
        }
    }

    pub(crate) async fn activate_session(&self, session: Arc<Session>) -> Result<(), String> {
        let agent = self.inner.agent();
        let current_checkpoints = self.inner.checkpoints();
        let next_checkpoints = current_checkpoints.as_ref().and_then(|store| {
            let base = store.dir().parent()?.to_path_buf();
            CheckpointStore::new(base, session.id()).ok()
        });

        if let Some(agent) = &agent {
            agent.switch_session(Some(session.clone())).await;
        }

        let (usage, cost, context_tokens) = if let Some(agent) = &agent {
            let (usage, cost) = agent.total_usage();
            (usage, cost, agent.context_tokens())
        } else {
            let (usage, cost) = session.usage();
            (usage, cost, 0)
        };

        self.set_session(session.clone());
        if let Some(store) = next_checkpoints {
            self.set_checkpoints(store);
        }
        {
            let mut state = self.inner.lock();
            state.session_allow_all = false;
            state.turn_auto_approve = false;
            state.usage = usage.clone();
            state.total_cost = cost;
            state.context_tokens = context_tokens;
            state.cache_hit = cache_hit_rate(&usage);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Session operations shared by /api/sessions and the parity endpoints
    // -----------------------------------------------------------------------

    pub(crate) async fn session_new(&self) -> Response {
        let Some(store) = self.store() else {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "session store is not available",
            );
        };
        let Some(_busy) = self.begin_busy() else {
            return error_response(
                StatusCode::CONFLICT,
                "cannot start a new session while a turn is running",
            );
        };
        let meta = SessionMeta {
            work_dir: self.work_dir().to_string_lossy().to_string(),
            model: self.inner.lock().model.clone(),
            ..SessionMeta::default()
        };
        match store.create(meta) {
            Ok(session) => {
                let session = Arc::new(session);
                if let Err(err) = self.activate_session(session).await {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err);
                }
                json_response(StatusCode::OK, &self.status())
            }
            Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
        }
    }

    pub(crate) async fn session_resume(&self, id: &str) -> Response {
        let Some(store) = self.store() else {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "session store is not available",
            );
        };
        if id.trim().is_empty() {
            return error_response(StatusCode::BAD_REQUEST, "id is required");
        }
        let Some(_busy) = self.begin_busy() else {
            return error_response(
                StatusCode::CONFLICT,
                "cannot switch sessions while a turn is running",
            );
        };
        match store.open(id.trim()) {
            Ok(session) => {
                if let Err(err) = self.activate_session(Arc::new(session)).await {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err);
                }
                json_response(StatusCode::OK, &self.status())
            }
            Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
        }
    }

    pub(crate) async fn session_delete(&self, id: &str) -> Response {
        let Some(store) = self.store() else {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "session store is not available",
            );
        };
        if id.trim().is_empty() {
            return error_response(StatusCode::BAD_REQUEST, "session id is required");
        }
        let Some(_busy) = self.begin_busy() else {
            return error_response(
                StatusCode::CONFLICT,
                "cannot delete sessions while a turn is running",
            );
        };
        let current = self.session().map(|session| session.id().to_string());
        if current.as_deref() == Some(id.trim()) {
            return error_response(
                StatusCode::CONFLICT,
                "cannot delete the currently active session",
            );
        }
        match store.delete(id.trim()) {
            Ok(()) => json_response(StatusCode::OK, &json!({ "deleted": id.trim() })),
            Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
        }
    }

    pub(crate) async fn session_clear(&self) -> Response {
        let Some(store) = self.store() else {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "session store is not available",
            );
        };
        let Some(_busy) = self.begin_busy() else {
            return error_response(
                StatusCode::CONFLICT,
                "cannot clear sessions while a turn is running",
            );
        };
        let current = self.session().map(|session| session.id().to_string());
        let list = match store.list("") {
            Ok(list) => list,
            Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
        };
        let mut deleted = 0;
        for item in list {
            if Some(item.id.as_str()) == current.as_deref() {
                continue;
            }
            if store.delete(&item.id).is_ok() {
                deleted += 1;
            }
        }
        json_response(StatusCode::OK, &json!({ "deleted": deleted }))
    }

    pub(crate) async fn session_fork(&self, id: Option<&str>, name: &str) -> Response {
        let Some(store) = self.store() else {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "session store is not available",
            );
        };
        let Some(_busy) = self.begin_busy() else {
            return error_response(
                StatusCode::CONFLICT,
                "cannot fork session while a turn is running",
            );
        };
        let source = id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .or_else(|| self.session().map(|session| session.id().to_string()));
        let Some(source) = source else {
            return error_response(StatusCode::BAD_REQUEST, "no active session to fork");
        };
        match store.fork(&source, name.trim()) {
            Ok(session) => {
                let session = Arc::new(session);
                let fork_id = session.id().to_string();
                let fork_name = session.name();
                if let Err(err) = self.activate_session(session).await {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err);
                }
                json_response(
                    StatusCode::OK,
                    &json!({
                        "id": fork_id,
                        "name": fork_name,
                        "status": self.status(),
                    }),
                )
            }
            Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
        }
    }

    // -----------------------------------------------------------------------
    // Prompt/steer/queue
    // -----------------------------------------------------------------------

    pub(crate) fn submit_prompt(
        &self,
        text: String,
        attachments: Vec<ContentPart>,
        mode: &str,
    ) -> Response {
        let Some(agent) = self.agent() else {
            return error_response(StatusCode::SERVICE_UNAVAILABLE, "agent is not available");
        };
        let mut state = self.inner.lock();
        if state.busy {
            return error_response(StatusCode::CONFLICT, "another operation is in progress");
        }
        if state.running {
            if mode == "steer" {
                drop(state);
                if !agent.steer(&text) {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        "could not steer the active turn",
                    );
                }
                return json_response(StatusCode::OK, &json!({ "steered": true }));
            }
            state.queued.push_back(QueuedPrompt { text, attachments });
            let items = Inner::queued_texts_locked(&state);
            drop(state);
            self.inner.broadcast_queue(Some(items.clone()));
            return json_response(StatusCode::OK, &json!({ "queued": true, "items": items }));
        }
        self.start_turn_with_agent(&mut state, agent, text, attachments);
        drop(state);
        json_response(StatusCode::OK, &json!({ "started": true }))
    }

    // -----------------------------------------------------------------------
    // Status
    // -----------------------------------------------------------------------

    pub(crate) fn permission_mode(&self) -> String {
        if let Some(engine) = self.permissions() {
            return engine.mode().as_str().to_string();
        }
        let config = self.config();
        if !config.permission_mode.trim().is_empty() {
            return config.permission_mode;
        }
        Mode::DEFAULT.as_str().to_string()
    }

    pub(crate) fn context_window(&self, model: &str) -> usize {
        if let Some(provider) = self.provider() {
            let window = provider.model_info(model).context_window;
            if window > 0 {
                return window;
            }
        }
        let config = self.config();
        if let Some(pricing) = config.pricing.get(model)
            && pricing.context_window > 0
        {
            return usize::try_from(pricing.context_window).unwrap_or(DEFAULT_CONTEXT_WINDOW);
        }
        default_model_capabilities(model).context_window
    }

    pub(crate) fn status(&self) -> StatusResponse {
        let config = self.config();
        let provider = if !config.provider.trim().is_empty() {
            config.provider.trim().to_ascii_lowercase()
        } else {
            "deepseek".to_string()
        };
        let session_id = self
            .session()
            .map(|session| session.id().to_string())
            .or_else(|| {
                self.agent()
                    .and_then(|agent| agent.session())
                    .map(|session| session.id().to_string())
            })
            .unwrap_or_default();

        let (
            model,
            effort,
            running,
            context_tokens,
            cache_hit,
            total_cost,
            tokens_per_sec,
            uptime_sec,
            usage,
            pending_approval,
            pending_ask,
            session_allow_all,
        ) = {
            let state = self.inner.lock();
            (
                state.model.clone(),
                state.effort.clone(),
                state.running,
                state.context_tokens,
                state.cache_hit,
                state.total_cost,
                state.tokens_per_sec,
                state.started_at.elapsed().as_secs() as i64,
                state.usage.clone(),
                state.pending.clone(),
                state.pending_ask.clone(),
                state.session_allow_all,
            )
        };

        let update_available = self
            .inner
            .update_available
            .read()
            .map(|version| version.clone())
            .unwrap_or_default();
        let super_yolo = self
            .agent()
            .map(|agent| agent.is_super_yolo())
            .or_else(|| self.permissions().map(|engine| engine.is_super_yolo()))
            .unwrap_or(false);
        let sandbox = config.sandbox;
        let sandbox_backend = sandbox_backend().to_string();
        let budget_ratio = if config.max_cost_usd > 0.0 {
            total_cost / config.max_cost_usd
        } else {
            0.0
        };
        let jobs = self
            .job_manager()
            .map(|manager| manager.list_snapshots())
            .unwrap_or_default();
        let lsp_servers = self
            .lsp_manager()
            .map(|manager| manager.status())
            .unwrap_or_default();

        let response_provider = provider.clone();
        let stt = resolve_stt_config(&config, self.inner.global_config_dir.as_deref());
        let (voice_stt_available, voice_stt_provider) = match stt {
            Some((label, _, _, _)) => (true, label),
            None => (false, String::new()),
        };
        let mut response = StatusResponse {
            version: self.version().to_string(),
            provider,
            model: model.clone(),
            effort,
            work_dir: self.work_dir().to_string_lossy().to_string(),
            repo_summary: self
                .inner
                .repo_summary
                .read()
                .map(|summary| summary.clone())
                .unwrap_or_default(),
            session_id,
            permission: self.permission_mode(),
            running,
            context_tokens,
            context_window: self.context_window(&model),
            cache_hit_rate: cache_hit,
            total_cost_usd: total_cost,
            tokens_per_sec,
            uptime_sec,
            usage,
            pending_approval,
            pending_ask,
            session_allow_all,
            max_steps: config.max_steps,
            subagents: None,
            todos: None,
            auth_enabled: self.inner.auth.enabled(),
            update_available,
            super_yolo,
            sandbox,
            sandbox_backend,
            max_cost_usd: config.max_cost_usd,
            budget_warn_ratio: config.budget_warn_ratio,
            budget_ratio,
            provider_kind: provider_kind_for(&response_provider),
            voice_stt_available,
            voice_stt_provider,
            jobs,
            lsp_servers,
        };

        if let Some(subagents) = self.subagents() {
            response.subagents = Some(subagents.list());
        }
        if let Some(todos) = self.todos() {
            response.todos = Some(todos.items().into_iter().map(todo_value).collect());
        }
        response
    }

    pub(crate) fn authorized(&self, headers: &HeaderMap) -> bool {
        if !self.inner.auth.enabled() {
            return true;
        }
        self.inner.auth.valid(&session_token(headers))
    }
}

struct ServerAskUser {
    weak: Weak<Inner>,
}

impl AskUser for ServerAskUser {
    fn ask<'a, 'async_trait>(
        &'a self,
        question: String,
        options: Vec<String>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<String, ToolError>> + Send + 'async_trait>>
    where
        'a: 'async_trait,
        Self: 'async_trait,
    {
        let weak = self.weak.clone();
        Box::pin(async move {
            let Some(inner) = weak.upgrade() else {
                return Err(ToolError::cancelled("ask_user"));
            };
            inner.ask(question, options).await
        })
    }
}

/// Releases the `busy` claim when dropped.
pub(crate) struct BusyGuard {
    inner: Arc<Inner>,
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.inner.lock().busy = false;
    }
}

/// Releases the `busy` and `running` claims when dropped.
pub(crate) struct ExclusiveGuard {
    inner: Arc<Inner>,
}

impl Drop for ExclusiveGuard {
    fn drop(&mut self) {
        let mut state = self.inner.lock();
        state.busy = false;
        state.running = false;
    }
}

/// Releases the running-turn claim if the spawned turn task unwinds.
///
/// `finish_turn` is normally called at the end of the task, but a panic in
/// `run_turn` or an event callback would otherwise leave `running` set forever
/// and wedge every subsequent provider or session mutation.
struct TurnGuard {
    server: Server,
    cancel: CancellationToken,
    finished: bool,
}

impl TurnGuard {
    fn finish(&mut self, cancelled: bool) {
        self.finished = true;
        self.server.finish_turn(cancelled);
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let cancelled = self.cancel.is_cancelled();
        self.server.finish_turn(cancelled);
    }
}

/// Response body for `/api/status`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct StatusResponse {
    pub version: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub effort: String,
    pub work_dir: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo_summary: String,
    pub session_id: String,
    pub permission: String,
    pub running: bool,
    pub context_tokens: usize,
    pub context_window: usize,
    pub cache_hit_rate: f64,
    pub total_cost_usd: f64,
    pub tokens_per_sec: f64,
    pub uptime_sec: i64,
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_approval: Option<ApprovalWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_ask: Option<AskWire>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_allow_all: bool,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub max_steps: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<Vec<tern_subagent::AgentStatus>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todos: Option<Vec<Value>>,
    pub auth_enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub update_available: String,
    #[serde(default)]
    pub super_yolo: bool,
    #[serde(default)]
    pub sandbox: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sandbox_backend: String,
    #[serde(default)]
    pub max_cost_usd: f64,
    #[serde(default)]
    pub budget_warn_ratio: f64,
    #[serde(default)]
    pub budget_ratio: f64,
    /// Provider category: `"api"` or `"local"`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_kind: String,
    /// Whether server-side speech-to-text is configured.
    #[serde(default)]
    pub voice_stt_available: bool,
    /// Speech-to-text provider label (`"groq"`, `"openai"` or `"custom"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub voice_stt_provider: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<tern_tools::JobSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lsp_servers: Vec<tern_tools::LspServerStatus>,
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

/// Maps a configured provider name to its category id (`api`, `local`).
fn provider_kind_for(provider: &str) -> String {
    lookup_provider(provider)
        .map(|preset| preset.kind.as_str().to_string())
        .unwrap_or_else(|| ProviderKind::Api.as_str().to_string())
}

fn on_event(inner: &Arc<Inner>, event: &Event) {
    // The agent emits a bare approval event before invoking the handler; the
    // server broadcasts the richer wire payload (with an id) instead.
    if event.event_type == tern_agent::EventType::ApprovalRequest {
        return;
    }
    {
        let mut state = inner.lock();
        match event.event_type {
            tern_agent::EventType::Usage => {
                if let Some(usage) = &event.usage {
                    state.usage = add_usage(&state.usage, usage);
                }
                state.total_cost = event.total_cost_usd;
                state.cache_hit = event.cache_hit_rate;
                if event.context_tokens > 0 {
                    state.context_tokens = event.context_tokens;
                }
                if event.tokens_per_sec > 0.0 {
                    state.tokens_per_sec = event.tokens_per_sec;
                }
            }
            tern_agent::EventType::TurnEnd => {
                state.total_cost = event.total_cost_usd;
                state.cache_hit = event.cache_hit_rate;
                if event.context_tokens > 0 {
                    state.context_tokens = event.context_tokens;
                }
                if event.tokens_per_sec > 0.0 {
                    state.tokens_per_sec = event.tokens_per_sec;
                }
            }
            tern_agent::EventType::Compact => {
                state.cache_hit = 0.0;
                if event.context_tokens > 0 {
                    state.context_tokens = event.context_tokens;
                }
            }
            _ => {}
        }
    }
    if event.event_type == tern_agent::EventType::Usage {
        let mut payload = serde_json::to_value(event).unwrap_or(Value::Null);
        if let Some(object) = payload.as_object_mut() {
            object.insert("budget_ratio".to_string(), json!(event.budget_ratio));
            object.insert(
                "budget_limit_usd".to_string(),
                json!(event.budget_limit_usd),
            );
        }
        inner.broadcast("usage", &payload);
        return;
    }
    inner.broadcast(event.event_type.as_str(), event);
}

pub(crate) fn add_usage(left: &Usage, right: &Usage) -> Usage {
    Usage {
        prompt_tokens: left.prompt_tokens + right.prompt_tokens,
        completion_tokens: left.completion_tokens + right.completion_tokens,
        total_tokens: left.total_tokens + right.total_tokens,
        prompt_cache_hit_tokens: left.prompt_cache_hit_tokens + right.prompt_cache_hit_tokens,
        prompt_cache_miss_tokens: left.prompt_cache_miss_tokens + right.prompt_cache_miss_tokens,
        reasoning_tokens: left.reasoning_tokens + right.reasoning_tokens,
    }
}

pub fn cache_hit_rate(usage: &Usage) -> f64 {
    let mut total = usage.prompt_cache_hit_tokens + usage.prompt_cache_miss_tokens;
    if total == 0 {
        total = usage.prompt_tokens;
    }
    if total == 0 {
        return 0.0;
    }
    usage.prompt_cache_hit_tokens as f64 / total as f64
}

// ---------------------------------------------------------------------------
// Response helpers
// ---------------------------------------------------------------------------

pub(crate) fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) fn error_response(status: StatusCode, message: &str) -> Response {
    json_response(status, &json!({ "error": message }))
}

/// Reads a JSON request body with an explicit size cap.
pub(crate) async fn read_json<T: serde::de::DeserializeOwned>(
    request: Request,
    limit: usize,
) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(request.into_body(), limit)
        .await
        .map_err(|_| error_response(StatusCode::BAD_REQUEST, "invalid JSON body"))?;
    if bytes.is_empty() {
        return Err(error_response(StatusCode::BAD_REQUEST, "invalid JSON body"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| error_response(StatusCode::BAD_REQUEST, "invalid JSON body"))
}

/// Reads an optional JSON body; an empty body yields `T::default()`.
pub(crate) async fn read_optional_json<T: serde::de::DeserializeOwned + Default>(
    request: Request,
    limit: usize,
) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(request.into_body(), limit)
        .await
        .map_err(|_| error_response(StatusCode::BAD_REQUEST, "invalid JSON body"))?;
    if bytes.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| error_response(StatusCode::BAD_REQUEST, "invalid JSON body"))
}

/// Parses `?a=b&c=d` into an owned map, percent-decoding values.
pub(crate) fn query_params(request: &Request) -> HashMap<String, String> {
    let mut params = HashMap::new();
    let Some(query) = request.uri().query() else {
        return params;
    };
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        params.insert(percent_decode(key), percent_decode(value));
    }
    params
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Security middleware
// ---------------------------------------------------------------------------

async fn security_middleware(
    State(server): State<Server>,
    request: Request,
    next: Next,
) -> Response {
    let host = request_host(request.headers());
    let mut failure: Option<(StatusCode, &'static str)> = None;

    if !server.inner.host_policy.is_valid(&host) {
        failure = Some((StatusCode::FORBIDDEN, "invalid Host header"));
    }

    if failure.is_none() {
        let path = request.uri().path();
        if path.starts_with("/api/") {
            let has_body = crate::security::request_has_body(request.headers())
                || request
                    .body()
                    .size_hint()
                    .exact()
                    .is_some_and(|size| size > 0);
            if let Err(reason) = crate::security::csrf_check_with_body(
                request.method(),
                request.headers(),
                &host,
                has_body,
                path,
            ) {
                failure = Some(reason);
            }
        }
    }

    if failure.is_none() {
        let path = request.uri().path();
        if path.starts_with("/api/")
            && path != "/api/login"
            && path != "/api/auth/status"
            && !server.authorized(request.headers())
        {
            failure = Some((StatusCode::UNAUTHORIZED, "authentication required"));
        }
    }

    let mut response = match failure {
        Some((status, message)) => error_response(status, message),
        None => next.run(request).await,
    };
    add_security_headers(response.headers_mut());
    response
}

// ---------------------------------------------------------------------------
// Static UI
// ---------------------------------------------------------------------------

async fn handle_index(State(server): State<Server>) -> Response {
    let mut html = UI_HTML.to_string();
    if let Some(theme) = load_theme(&server)
        && theme.has_custom()
    {
        let css = escape_style_text(&theme.raw_css);
        if !css.trim().is_empty() {
            let injection = format!("<style id=\"tern-theme\">\n{css}\n</style>\n</head>");
            html = html.replace("</head>", &injection);
        }
    }
    let mut response = Response::new(Body::from(html));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

async fn handle_theme_css(State(server): State<Server>, request: Request) -> Response {
    if !server.authorized(request.headers()) {
        return error_response(StatusCode::UNAUTHORIZED, "authentication required");
    }
    let css = load_theme(&server)
        .filter(|theme| theme.has_custom())
        .map(|theme| escape_style_text(&theme.raw_css))
        .unwrap_or_default();
    let mut response = Response::new(Body::from(css));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/css; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

pub(crate) fn load_theme(server: &Server) -> Option<tern_theme::LoadedTheme> {
    let global = server
        .global_config_dir()
        .unwrap_or_else(|| std::path::Path::new(""));
    tern_theme::load(global, server.work_dir()).ok()
}

async fn handle_not_found() -> Response {
    error_response(StatusCode::NOT_FOUND, "not found")
}

// ---------------------------------------------------------------------------
// Auth endpoints
// ---------------------------------------------------------------------------

async fn handle_auth_status(State(server): State<Server>, request: Request) -> Response {
    let enabled = server.inner.auth.enabled();
    json_response(
        StatusCode::OK,
        &json!({
            "auth_enabled": enabled,
            "authenticated": server.authorized(request.headers()),
        }),
    )
}

#[derive(Debug, Deserialize)]
struct LoginRequest {
    #[serde(default)]
    password: String,
}

async fn handle_login(State(server): State<Server>, request: Request) -> Response {
    if !server.inner.auth.enabled() {
        return json_response(
            StatusCode::OK,
            &json!({ "ok": true, "auth_enabled": false }),
        );
    }
    let headers = request.headers().clone();
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0);
    let ip = client_ip(&headers, peer);
    let wait = server.inner.auth.login_blocked(&ip);
    if wait > Duration::ZERO {
        let mut response = error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed login attempts; retry later",
        );
        set_retry_after(response.headers_mut(), wait);
        return response;
    }
    let body: LoginRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if !server.inner.auth.verify(&body.password) {
        server.inner.auth.record_login_failure(&ip);
        return error_response(StatusCode::UNAUTHORIZED, "invalid password");
    }
    server.inner.auth.record_login_success(&ip);
    let token = match server.inner.auth.issue() {
        Ok(token) => token,
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not create session",
            );
        }
    };
    let mut response = json_response(StatusCode::OK, &json!({ "ok": true, "auth_enabled": true }));
    set_session_cookie(response.headers_mut(), &token, request_is_secure(&headers));
    response
}

async fn handle_logout(State(server): State<Server>, request: Request) -> Response {
    let headers = request.headers().clone();
    let token = session_token(&headers);
    server.inner.auth.revoke(&token);
    close_sse_for_token(&server.inner, &token);
    let mut response = json_response(StatusCode::OK, &json!({ "ok": true }));
    clear_session_cookie(response.headers_mut(), request_is_secure(&headers));
    response
}

fn close_sse_for_token(inner: &Arc<Inner>, token: &str) {
    if token.is_empty() {
        return;
    }
    let mut state = inner.lock();
    let ids: Vec<u64> = state
        .clients
        .iter()
        .filter(|(_, client)| client.token.as_deref() == Some(token))
        .map(|(id, _)| *id)
        .collect();
    for id in ids {
        state.clients.remove(&id);
    }
}

// ---------------------------------------------------------------------------
// Status & history
// ---------------------------------------------------------------------------

async fn handle_status(State(server): State<Server>) -> Response {
    json_response(StatusCode::OK, &server.status())
}

#[derive(Debug, Clone, Serialize)]
struct ToolCallView {
    id: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    arguments: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize)]
struct MessageView {
    role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reasoning: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<ToolCallView>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    tool_call_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    external: bool,
}

async fn handle_history(State(server): State<Server>) -> Response {
    let (messages, flags) = if let Some(session) = server.session() {
        session.replay_messages_with_flags()
    } else if let Some(agent) = server.agent() {
        (agent.history(), Vec::new())
    } else {
        (Vec::new(), Vec::new())
    };
    let views: Vec<MessageView> = messages
        .iter()
        .enumerate()
        .map(|(index, message)| message_view(message, flags.get(index).copied().unwrap_or(false)))
        .collect();
    let session_id = server
        .session()
        .map(|session| session.id().to_string())
        .unwrap_or_default();
    json_response(
        StatusCode::OK,
        &json!({ "session_id": session_id, "messages": views }),
    )
}

fn message_view(message: &Message, external: bool) -> MessageView {
    let text = if message.parts.is_empty() {
        message.content.clone()
    } else {
        message
            .parts
            .iter()
            .filter(|part| !part.text.is_empty())
            .map(|part| part.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    MessageView {
        role: message.role.as_str().to_string(),
        text,
        reasoning: message.reasoning_content.clone(),
        tool_calls: message
            .tool_calls
            .iter()
            .map(|call| ToolCallView {
                id: call.id.clone(),
                name: call.function.name.clone(),
                arguments: serde_json::from_str(&call.function.arguments).ok(),
            })
            .collect(),
        tool_call_id: message.tool_call_id.clone(),
        name: message.name.clone(),
        external,
    }
}

// ---------------------------------------------------------------------------
// Server-Sent Events
// ---------------------------------------------------------------------------

async fn handle_events(State(server): State<Server>, request: Request) -> Response {
    let token = session_token(request.headers());
    let (tx, rx) = mpsc::channel(256);
    let client_id = {
        let mut state = server.inner.lock();
        let id = state.next_client_id;
        state.next_client_id = state.next_client_id.wrapping_add(1);
        state.clients.insert(
            id,
            SseClient {
                tx,
                token: if token.is_empty() {
                    None
                } else {
                    Some(token.clone())
                },
            },
        );
        id
    };

    let stream = SseClientStream {
        inner: server.inner.clone(),
        client_id,
        receiver: ReceiverStream::new(rx),
    };

    // Expired session tokens must tear down the stream even when no frames are
    // flowing; keepalive comments alone do not run application code.
    if !token.is_empty() {
        let weak = Arc::downgrade(&server.inner);
        let token = token.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(SSE_KEEP_ALIVE);
            loop {
                ticker.tick().await;
                let Some(inner) = weak.upgrade() else { break };
                let present = inner.lock().clients.contains_key(&client_id);
                if !present {
                    break;
                }
                if !inner.auth.valid(&token) {
                    inner.lock().clients.remove(&client_id);
                    break;
                }
            }
        });
    }
    let sse = Sse::new(stream).keep_alive(KeepAlive::new().interval(SSE_KEEP_ALIVE).text("ping"));
    let mut response = sse.into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

struct SseClientStream {
    inner: Arc<Inner>,
    client_id: u64,
    receiver: ReceiverStream<SseFrame>,
}

impl Stream for SseClientStream {
    type Item = Result<SseEvent, Infallible>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match Pin::new(&mut this.receiver).poll_next(cx) {
            Poll::Ready(Some(frame)) => Poll::Ready(Some(Ok(SseEvent::default()
                .event(frame.event)
                .data(frame.data)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for SseClientStream {
    fn drop(&mut self) {
        self.inner.lock().clients.remove(&self.client_id);
    }
}

// ---------------------------------------------------------------------------
// Prompt, steer, queue, cancel
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct PromptRequest {
    #[serde(default)]
    text: String,
    #[serde(default)]
    images: Vec<String>,
    #[serde(default)]
    mode: String,
}

async fn handle_prompt(State(server): State<Server>, request: Request) -> Response {
    let body: PromptRequest = match read_json(request, PROMPT_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let text = body.text.trim().to_string();
    if text.is_empty() && body.images.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "text is required");
    }
    if server.agent().is_none() {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "agent is not available");
    }
    let attachments: Vec<ContentPart> = body
        .images
        .iter()
        .map(|image| image.trim())
        .filter(|image| !image.is_empty())
        .map(ContentPart::image_url)
        .collect();
    let mode = body.mode.trim().to_ascii_lowercase();
    server.submit_prompt(text, attachments, &mode)
}

#[derive(Debug, Default, Deserialize)]
struct SteerRequest {
    #[serde(default)]
    text: String,
}

async fn handle_steer(State(server): State<Server>, request: Request) -> Response {
    let Some(agent) = server.agent() else {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "agent is not available");
    };
    let body: SteerRequest = match read_optional_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let text = body.text.trim().to_string();

    let mut state = server.inner.lock();
    if text.is_empty() {
        if state.queued.is_empty() {
            return error_response(
                StatusCode::BAD_REQUEST,
                "nothing to steer (type a message or queue one first)",
            );
        }
        let next = state.queued.pop_front().expect("checked non-empty");
        let remaining = Inner::queued_texts_locked(&state);
        if !state.running {
            if state.busy {
                state.queued.push_front(next);
                return error_response(StatusCode::CONFLICT, "another operation is in progress");
            }
            server.start_turn_with_agent(&mut state, agent, next.text.clone(), next.attachments);
            drop(state);
            server.inner.broadcast_queue(Some(remaining));
            return json_response(
                StatusCode::OK,
                &json!({ "started": true, "text": next.text }),
            );
        }
        drop(state);
        server.inner.broadcast_queue(Some(remaining));
        if !agent.steer(&next.text) {
            return error_response(StatusCode::BAD_REQUEST, "could not steer the active turn");
        }
        return json_response(
            StatusCode::OK,
            &json!({ "steered": true, "text": next.text }),
        );
    }

    if !state.running {
        if state.busy {
            return error_response(StatusCode::CONFLICT, "another operation is in progress");
        }
        server.start_turn_with_agent(&mut state, agent, text.clone(), Vec::new());
        drop(state);
        return json_response(StatusCode::OK, &json!({ "started": true, "text": text }));
    }
    drop(state);
    if !agent.steer(&text) {
        return error_response(StatusCode::BAD_REQUEST, "could not steer the active turn");
    }
    json_response(StatusCode::OK, &json!({ "steered": true, "text": text }))
}

async fn handle_queue_get(State(server): State<Server>) -> Response {
    let items = {
        let state = server.inner.lock();
        Inner::queued_texts_locked(&state)
    };
    json_response(StatusCode::OK, &json!({ "queued": items }))
}

#[derive(Debug, Default, Deserialize)]
struct QueueRequest {
    #[serde(default)]
    action: String,
}

async fn handle_queue_post(State(server): State<Server>, request: Request) -> Response {
    let body: QueueRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    match body.action.trim().to_ascii_lowercase().as_str() {
        "clear" => {
            let cleared = {
                let mut state = server.inner.lock();
                let count = state.queued.len();
                state.queued.clear();
                state.hold_queue = false;
                count
            };
            server.inner.broadcast_queue(None);
            json_response(
                StatusCode::OK,
                &json!({ "cleared": cleared, "queued": Vec::<String>::new() }),
            )
        }
        "run" => {
            let Some(agent) = server.agent() else {
                return error_response(StatusCode::SERVICE_UNAVAILABLE, "agent is not available");
            };
            let mut state = server.inner.lock();
            if state.running || state.busy || state.queued.is_empty() {
                let items = Inner::queued_texts_locked(&state);
                return json_response(
                    StatusCode::OK,
                    &json!({ "started": false, "queued": items }),
                );
            }
            let next = state.queued.pop_front().expect("checked non-empty");
            let remaining = Inner::queued_texts_locked(&state);
            server.start_turn_with_agent(&mut state, agent, next.text.clone(), next.attachments);
            drop(state);
            server.inner.broadcast_queue(Some(remaining.clone()));
            json_response(
                StatusCode::OK,
                &json!({ "started": true, "text": next.text, "queued": remaining }),
            )
        }
        _ => error_response(StatusCode::BAD_REQUEST, "action must be 'clear' or 'run'"),
    }
}

async fn handle_cancel(State(server): State<Server>) -> Response {
    let (cancel, running) = {
        let mut state = server.inner.lock();
        if !state.queued.is_empty() {
            state.hold_queue = true;
        }
        (state.cancel_turn.clone(), state.running)
    };
    let Some(cancel) = cancel.filter(|_| running) else {
        return error_response(StatusCode::CONFLICT, "no active turn to cancel");
    };
    cancel.cancel();
    server.inner.deny_all_approvals();
    server.inner.cancel_all_asks();
    json_response(StatusCode::OK, &json!({ "cancelled": true }))
}

// ---------------------------------------------------------------------------
// Approvals & ask_user
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ApproveRequest {
    #[serde(default)]
    id: String,
    #[serde(default)]
    decision: String,
}

async fn handle_approve(State(server): State<Server>, request: Request) -> Response {
    let body: ApproveRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let decision = body.decision.trim().to_ascii_lowercase();
    let allow = match decision.as_str() {
        "allow" | "allow_turn" | "allow_session" => true,
        "deny" => false,
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "decision must be allow, allow_turn, allow_session or deny",
            );
        }
    };
    let id = body.id.trim().to_string();

    let (target, extras, next) = {
        let mut state = server.inner.lock();
        if !state.approvals.contains_key(&id) {
            // An unknown id must not enable auto-approval or strand live requests.
            return error_response(StatusCode::NOT_FOUND, "no pending approval with that id");
        }
        if decision == "allow_turn" {
            state.turn_auto_approve = true;
        } else if decision == "allow_session" {
            state.session_allow_all = true;
        }
        let target = state.approvals.remove(&id);
        state.approval_order.retain(|queued| queued != &id);
        let mut extras = Vec::new();
        if decision == "allow_turn" || decision == "allow_session" {
            for queued in std::mem::take(&mut state.approval_order) {
                if let Some(pending) = state.approvals.remove(&queued) {
                    extras.push(pending);
                }
            }
        }
        Inner::refresh_pending_locked(&mut state);
        (target, extras, state.pending.clone())
    };

    let Some(mut target) = target else {
        return error_response(StatusCode::NOT_FOUND, "no pending approval with that id");
    };
    let target_id = target.wire.id.clone();
    if let Some(tx) = target.tx.take() {
        let _ = tx.send(allow);
    }
    server.inner.broadcast(
        "approval_resolved",
        &json!({ "id": target_id, "decision": decision, "allow": allow }),
    );
    for mut extra in extras {
        let id = extra.wire.id.clone();
        if let Some(tx) = extra.tx.take() {
            let _ = tx.send(true);
        }
        server.inner.broadcast(
            "approval_resolved",
            &json!({ "id": id, "decision": decision, "allow": true }),
        );
    }
    if let Some(next) = next {
        server.inner.broadcast("approval_request", &next);
    }
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "decision": decision,
            "session_allow_all": decision == "allow_session",
        }),
    )
}

#[derive(Debug, Deserialize)]
struct AskAnswerRequest {
    #[serde(default)]
    id: String,
    #[serde(default)]
    answer: String,
}

async fn handle_ask(State(server): State<Server>, request: Request) -> Response {
    let body: AskAnswerRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let id = body.id.trim().to_string();
    let answer = body.answer.trim().to_string();
    let pending = {
        let mut state = server.inner.lock();
        let pending = state.asks.remove(&id);
        if let Some(pending) = &pending
            && state
                .pending_ask
                .as_ref()
                .map(|ask| ask.id == pending.wire.id)
                .unwrap_or(false)
        {
            state.pending_ask = None;
        }
        pending
    };
    let Some(mut pending) = pending else {
        return error_response(StatusCode::NOT_FOUND, "no pending question with that id");
    };
    let pending_id = pending.wire.id.clone();
    if let Some(tx) = pending.tx.take() {
        let _ = tx.send(answer.clone());
    }
    server.inner.broadcast(
        "ask_resolved",
        &json!({ "id": pending_id, "answer": answer }),
    );
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

// ---------------------------------------------------------------------------
// Model, effort, permission
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ModelRequest {
    #[serde(default)]
    model: String,
    #[serde(default)]
    effort: Option<String>,
}

fn valid_effort(effort: &str) -> bool {
    matches!(effort, "none" | "low" | "high" | "max")
}

async fn handle_model(State(server): State<Server>, request: Request) -> Response {
    let body: ModelRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let model = body.model.trim().to_string();
    let effort = body
        .effort
        .as_deref()
        .map(|effort| effort.trim().to_ascii_lowercase());
    if let Some(effort) = &effort
        && !effort.is_empty()
        && !valid_effort(effort)
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "effort must be one of none, low, high, max",
        );
    }
    if model.is_empty() && effort.is_none() {
        return error_response(StatusCode::BAD_REQUEST, "model or effort is required");
    }
    let Some(agent) = server.agent() else {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "agent is not available");
    };
    let Some(_busy) = server.begin_busy() else {
        return error_response(
            StatusCode::CONFLICT,
            "cannot change model while a turn is running",
        );
    };
    if !model.is_empty() {
        agent.set_model(model.clone());
    }
    if let Some(effort) = &effort {
        agent.set_reasoning_effort(effort);
    }
    {
        let mut state = server.inner.lock();
        if !model.is_empty() {
            state.model = model.clone();
        }
        if let Some(effort) = &effort {
            state.effort = effort.clone();
        }
    }
    {
        let mut config = server.write_config();
        if !model.is_empty() {
            config.model = model;
        }
        if let Some(effort) = &effort {
            config.reasoning_effort = effort.clone();
        }
    }
    json_response(StatusCode::OK, &server.status())
}

#[derive(Debug, Default, Deserialize)]
struct EffortRequest {
    #[serde(default)]
    effort: String,
}

async fn handle_effort(State(server): State<Server>, request: Request) -> Response {
    let body: EffortRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let effort = body.effort.trim().to_ascii_lowercase();
    if !effort.is_empty() && !valid_effort(&effort) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "effort must be one of none, low, high, max",
        );
    }
    let Some(agent) = server.agent() else {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "agent is not available");
    };
    let Some(_busy) = server.begin_busy() else {
        return error_response(
            StatusCode::CONFLICT,
            "cannot change effort while a turn is running",
        );
    };
    agent.set_reasoning_effort(&effort);
    server.inner.lock().effort = effort.clone();
    server.write_config().reasoning_effort = effort;
    json_response(StatusCode::OK, &server.status())
}

#[derive(Debug, Default, Deserialize)]
struct ModeRequest {
    #[serde(default)]
    mode: String,
}

async fn handle_mode(State(server): State<Server>, request: Request) -> Response {
    let body: ModeRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let requested = body.mode.trim();
    if matches!(
        requested.to_ascii_lowercase().as_str(),
        "super-yolo" | "superyolo"
    ) {
        return handle_super_yolo(server);
    }
    let mode = match Mode::parse(requested) {
        Ok(mode) => mode,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    let config = server.config();
    let sandbox = sandbox_policy(config.sandbox);
    let engine = match server.permissions() {
        Some(engine) => {
            let mut policy = engine.policy().clone();
            policy.mode = mode;
            policy.super_yolo = false;
            let next = Engine::new(policy);
            for grant in engine.session_grants() {
                next.allow_key_for_session(grant);
            }
            Arc::new(next)
        }
        None => Arc::new(Engine::new(Policy {
            mode,
            work_dir: Some(server.work_dir().to_path_buf()),
            ..Policy::default()
        })),
    };
    engine.set_super_yolo(false);
    server.set_permissions(engine.clone());
    {
        let mut config = server.write_config();
        config.permission_mode = mode.as_str().to_string();
    }
    if matches!(mode, Mode::Ask | Mode::Plan) {
        server.inner.lock().session_allow_all = false;
    }
    if let Some(agent) = server.agent() {
        agent.set_super_yolo(false);
        agent.set_permissions(engine.clone());
        agent.set_sandbox(sandbox);
    }
    if let Some(subagents) = server.subagents() {
        subagents.set_permission(Some((*engine).clone()));
        subagents.set_sandbox(sandbox);
    }
    if mode == Mode::Yolo {
        server.inner.approve_all_pending();
    }
    json_response(StatusCode::OK, &server.status())
}

fn sandbox_policy(enabled: bool) -> SandboxPolicy {
    if enabled {
        SandboxPolicy::enabled(true)
    } else {
        SandboxPolicy::disabled()
    }
}

fn handle_super_yolo(server: Server) -> Response {
    let engine = if let Some(agent) = server.agent() {
        agent.set_super_yolo(true);
        agent.permissions()
    } else if let Some(engine) = server.permissions() {
        engine.set_super_yolo(true);
        engine
    } else {
        let mut policy = Policy {
            mode: Mode::Yolo,
            work_dir: Some(server.work_dir().to_path_buf()),
            ..Policy::default()
        };
        policy.super_yolo = true;
        Arc::new(Engine::new(policy))
    };
    server.set_permissions(engine.clone());
    {
        let mut config = server.write_config();
        config.permission_mode = Mode::Yolo.as_str().to_string();
    }
    if let Some(agent) = server.agent() {
        agent.set_permissions(engine.clone());
        agent.set_sandbox(SandboxPolicy::disabled());
    }
    if let Some(subagents) = server.subagents() {
        subagents.set_permission(Some((*engine).clone()));
        subagents.set_sandbox(SandboxPolicy::disabled());
    }
    server.inner.approve_all_pending();

    let status = server.status();
    let mut payload = serde_json::to_value(&status).unwrap_or(Value::Null);
    if let Some(object) = payload.as_object_mut() {
        object.insert("mode".to_string(), json!("yolo"));
    }
    json_response(StatusCode::OK, &payload)
}

// ---------------------------------------------------------------------------
// Providers & models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
struct ProviderWire {
    name: String,
    display_name: String,
    base_url: String,
    default_model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    env_var: String,
    local: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    free_tier: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    data_notice: String,
    recommended: bool,
    has_key: bool,
    active: bool,
    /// `"api"` or `"local"`.
    kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    docs_url: String,
}

async fn handle_providers(State(server): State<Server>) -> Response {
    let config = server.config();
    let active = provider_name(&config);
    let mut providers = Vec::new();
    for preset in builtin_providers() {
        let mut has_key = !preset.requires_key;
        if preset.requires_key
            && let Some(dir) = server.global_config_dir()
            && let Ok(key) = load_api_key_for_provider(dir, preset.name)
            && !key.trim().is_empty()
        {
            has_key = true;
        }
        providers.push(ProviderWire {
            name: preset.name.to_string(),
            display_name: preset.display_name.to_string(),
            base_url: preset.base_url.to_string(),
            default_model: preset.default_model.to_string(),
            env_var: preset.env_var.to_string(),
            local: !preset.requires_key,
            free_tier: preset.free_tier,
            data_notice: preset.data_notice.to_string(),
            recommended: preset.name == "deepseek",
            has_key,
            active: active.eq_ignore_ascii_case(preset.name),
            kind: preset.kind.as_str().to_string(),
            docs_url: preset.docs_url.to_string(),
        });
    }
    json_response(
        StatusCode::OK,
        &json!({
            "active": active,
            "active_kind": provider_kind_for(&active),
            "providers": providers,
        }),
    )
}

/// `GET /api/stats/full`
async fn handle_stats_full(State(server): State<Server>) -> Response {
    let breakdown = server
        .session()
        .map(|session| tern_session::session_breakdown(&session))
        .unwrap_or_default();
    let (cache_hit_rate, tokens_per_sec, model) = {
        let state = server.inner.lock();
        (state.cache_hit, state.tokens_per_sec, state.model.clone())
    };
    let provider = provider_name(&server.config());
    let mut session = serde_json::to_value(&breakdown).unwrap_or(Value::Null);
    if let Some(object) = session.as_object_mut() {
        object.insert("cache_hit_rate".to_string(), json!(cache_hit_rate));
        object.insert("tokens_per_sec".to_string(), json!(tokens_per_sec));
        object.insert("model".to_string(), json!(model));
        object.insert("provider".to_string(), json!(provider));
    }
    let environment = server
        .store()
        .and_then(|store| store.stats().ok())
        .unwrap_or_default();
    let (accounts, auto_failover) = stats_accounts(server.global_config_dir());
    json_response(
        StatusCode::OK,
        &json!({
            "session": session,
            "environment": environment,
            "accounts": accounts,
            "auto_failover": auto_failover,
        }),
    )
}

/// Summarizes configured API accounts for the stats dashboard. Secrets are
/// always masked before leaving the server.
fn stats_accounts(config_dir: Option<&Path>) -> (Vec<Value>, Value) {
    let store = config_dir
        .and_then(|dir| load_account_store(dir).ok())
        .unwrap_or_default();
    let accounts: Vec<Value> = store
        .accounts
        .iter()
        .map(|account| {
            json!({
                "id": account.id,
                "provider": account.provider,
                "label": account.label,
                "masked_key": mask_api_key(&account.api_key),
                "base_url": account.base_url,
                "priority": account.priority,
                "enabled": account.enabled,
                "active": store.active_account_id(&account.provider) == Some(account.id.as_str()),
                "cooldown_until": account.cooldown_until,
                "cooldown_reason": account.cooldown_reason,
            })
        })
        .collect();
    let mut auto_failover = store.auto_failover.clone();
    for account in &store.accounts {
        auto_failover
            .entry(account.provider.clone())
            .or_insert_with(|| store.is_auto_failover(&account.provider));
    }
    (accounts, json!(auto_failover))
}

/// Resolves the server-side speech-to-text configuration.
///
/// Preference order:
/// 1. `TERN_STT_URL` (any OpenAI/Whisper-compatible endpoint),
/// 2. a saved Groq key (fast `whisper-large-v3-turbo`),
/// 3. a saved OpenAI key (Whisper).
fn resolve_stt_config(
    _config: &Config,
    config_dir: Option<&Path>,
) -> Option<(String, String, String, String)> {
    if let Ok(raw_url) = std::env::var("TERN_STT_URL") {
        let raw_url = raw_url.trim();
        if !raw_url.is_empty() {
            // An explicitly configured custom endpoint must be a valid
            // http(s) URL; never silently fall back to another provider.
            let Ok(parsed) = reqwest::Url::parse(raw_url) else {
                return None;
            };
            if !matches!(parsed.scheme(), "http" | "https") {
                return None;
            }
            let key = std::env::var("TERN_STT_API_KEY")
                .ok()
                .map(|value| sanitize_api_key(&value))
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "local".to_string());
            let model = std::env::var("TERN_STT_MODEL")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "whisper-1".to_string());
            return Some(("custom".to_string(), stt_endpoint_url(raw_url), key, model));
        }
    }

    let env_key = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| sanitize_api_key(&value))
            .filter(|value| !value.is_empty())
    };
    let saved_key = |name: &str| {
        config_dir.and_then(|dir| {
            load_api_key_for_provider(dir, name)
                .ok()
                .map(|value| sanitize_api_key(&value))
                .filter(|value| !value.is_empty())
        })
    };

    if let Some(key) = env_key("GROQ_API_KEY").or_else(|| saved_key("groq")) {
        return Some((
            "groq".to_string(),
            "https://api.groq.com/openai/v1/audio/transcriptions".to_string(),
            key,
            "whisper-large-v3-turbo".to_string(),
        ));
    }
    if let Some(key) = env_key("OPENAI_API_KEY").or_else(|| saved_key("openai")) {
        return Some((
            "openai".to_string(),
            "https://api.openai.com/openai/v1/audio/transcriptions".to_string(),
            key,
            "whisper-1".to_string(),
        ));
    }
    None
}

/// Normalizes a custom transcription base URL to a full transcriptions path.
fn stt_endpoint_url(raw: &str) -> String {
    let mut url = raw.trim().trim_end_matches('/').to_string();
    if url.ends_with("/v1") || !url.contains("/audio/transcriptions") {
        url.push_str("/audio/transcriptions");
    }
    url
}

/// Builds an RFC 7578 `multipart/form-data` body for an audio upload.
fn build_multipart_body(
    boundary: &str,
    filename: &str,
    mime: &str,
    audio: &[u8],
    model: &str,
    language: Option<&str>,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(audio.len() + 512);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(audio);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n"
        )
        .as_bytes(),
    );
    if let Some(language) = language.map(str::trim).filter(|value| !value.is_empty()) {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{language}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

/// Largest accepted audio upload for `/api/transcribe` (10 MiB).
const TRANSCRIBE_BODY_LIMIT: usize = 10 * 1024 * 1024;

/// Validates the optional `lang` query parameter.
///
/// Accepts a BCP-47-ish primary tag (`2-3` ASCII letters) with an optional
/// `-` separator and `2-8` ASCII alphanumeric subtags. Crucially this rejects
/// CR/LF and every other control character before the value reaches the
/// upstream multipart body.
fn valid_transcribe_lang(value: &str) -> bool {
    let (primary, region) = match value.split_once('-') {
        Some((primary, region)) => (primary, Some(region)),
        None => (value, None),
    };
    if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|byte| byte.is_ascii_alphabetic())
    {
        return false;
    }
    match region {
        Some(region) => {
            (2..=8).contains(&region.len())
                && region.bytes().all(|byte| byte.is_ascii_alphanumeric())
        }
        None => true,
    }
}

/// Maps a request `Content-Type` to the upload filename and part MIME type.
fn transcribe_upload_kind(content_type: &str) -> (&'static str, &'static str) {
    let base = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => ("voice.m4a", "audio/m4a"),
        "audio/ogg" | "audio/opus" => ("voice.ogg", "audio/ogg"),
        "audio/wav" | "audio/x-wav" | "audio/wave" => ("voice.wav", "audio/wav"),
        _ => ("voice.webm", "audio/webm"),
    }
}

/// `POST /api/transcribe` — raw audio in, Whisper transcript out.
async fn handle_transcribe(State(server): State<Server>, request: Request) -> Response {
    let language = query_params(&request).get("lang").cloned();
    if let Some(lang) = language.as_deref()
        && !valid_transcribe_lang(lang)
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid lang parameter");
    }
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("audio/webm")
        .to_string();
    let bytes = match axum::body::to_bytes(request.into_body(), TRANSCRIBE_BODY_LIMIT).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return error_response(StatusCode::PAYLOAD_TOO_LARGE, "audio upload exceeds 10 MiB");
        }
    };
    if bytes.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "audio body is empty");
    }

    let config = server.config();
    let Some((provider, endpoint, api_key, model)) =
        resolve_stt_config(&config, server.global_config_dir())
    else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Voice transcription requires GROQ_API_KEY, OPENAI_API_KEY, or TERN_STT_URL.",
        );
    };

    let (filename, mime) = transcribe_upload_kind(&content_type);
    let boundary = format!("tern-{}", uuid::Uuid::new_v4().simple());
    let body = build_multipart_body(
        &boundary,
        filename,
        mime,
        &bytes,
        &model,
        language.as_deref(),
    );

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(client) => client,
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to initialize transcription client",
            );
        }
    };
    let mut upstream = client
        .post(&endpoint)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body);
    if !api_key.is_empty() && api_key != "local" {
        upstream = upstream.bearer_auth(&api_key);
    }

    let response = match upstream.send().await {
        Ok(response) => response,
        Err(_) => {
            // Never echo the underlying reqwest error: it can contain the full
            // upstream URL (including embedded credentials).
            return error_response(StatusCode::BAD_GATEWAY, "transcription request failed");
        }
    };
    let status = response.status();
    if !status.is_success() {
        return error_response(
            StatusCode::BAD_GATEWAY,
            &format!("transcription provider returned HTTP {}", status.as_u16()),
        );
    }
    let payload: Value = match response.json().await {
        Ok(payload) => payload,
        Err(_) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                "transcription provider returned invalid JSON",
            );
        }
    };
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if text.is_empty() {
        return error_response(
            StatusCode::BAD_GATEWAY,
            "transcription provider returned no text",
        );
    }
    json_response(
        StatusCode::OK,
        &json!({ "text": text, "provider": provider }),
    )
}

/// Normalized provider name for the current configuration.
fn provider_name(config: &Config) -> String {
    if config.provider.trim().is_empty() {
        "deepseek".to_string()
    } else {
        config.provider.trim().to_ascii_lowercase()
    }
}

/// Builds a provider for one account (or a plain single-provider config when
/// no accounts are configured).
fn build_provider_for_account(
    _config_dir: Option<&Path>,
    provider_name: &str,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> Option<Arc<dyn Provider>> {
    let provider_name = provider_name.trim().to_ascii_lowercase();
    if provider_name.is_empty() {
        return None;
    }
    let _ = model;
    if matches!(provider_name.as_str(), "claude" | "anthropic") {
        return Some(Arc::new(AnthropicClient::new(api_key, base_url)));
    }
    let extra_headers = lookup_provider(&provider_name)
        .map(|preset| preset.extra_headers_map())
        .unwrap_or_default();
    Some(Arc::new(DeepSeekClient::new_openai_compat(
        &provider_name,
        base_url,
        api_key,
        extra_headers,
    )))
}

/// Builds the live provider for `config`, honoring saved accounts and automatic
/// usage-limit failover. When no enabled account exists this falls back to a
/// single provider built from the explicit values.
fn build_live_provider_for_config(
    config: &Config,
    config_dir: Option<&Path>,
    provider_name: &str,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> Option<Arc<dyn Provider>> {
    let provider_name = provider_name.trim().to_ascii_lowercase();
    if provider_name.is_empty() {
        return None;
    }
    let base_url = if base_url.trim().is_empty() {
        config.base_url.clone()
    } else {
        base_url.trim().to_string()
    };
    let api_key = if api_key.trim().is_empty() {
        config.api_key.clone()
    } else {
        api_key.trim().to_string()
    };
    let model = if model.trim().is_empty() {
        config.model.clone()
    } else {
        model.trim().to_string()
    };

    let store = config_dir
        .and_then(|dir| load_account_store(dir).ok())
        .unwrap_or_default();
    let enabled: Vec<ProviderAccount> = store
        .accounts_for(&provider_name)
        .into_iter()
        .filter(|account| account.enabled)
        .cloned()
        .collect();

    if !enabled.is_empty() {
        let mut candidates = Vec::with_capacity(enabled.len());
        for account in &enabled {
            let account_url = if account.base_url.trim().is_empty() {
                base_url.as_str()
            } else {
                account.base_url.as_str()
            };
            let account_key = if account.api_key.trim().is_empty() {
                api_key.as_str()
            } else {
                account.api_key.as_str()
            };
            let provider = build_provider_for_account(
                config_dir,
                &provider_name,
                account_url,
                account_key,
                &model,
            )?;
            let mut candidate = FailoverCandidate::new(&account.id, &account.label, provider);
            if let Some(until) = account
                .cooldown_until
                .as_deref()
                .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
            {
                candidate.cooldown_until = Some(until.with_timezone(&chrono::Utc));
            }
            candidate.cooldown_reason = account.cooldown_reason.clone();
            candidates.push(candidate);
        }
        if candidates.len() == 1 {
            return candidates
                .into_iter()
                .next()
                .map(|candidate| candidate.provider);
        }

        let auto_failover = store.is_auto_failover(&provider_name);
        let dir = config_dir.map(Path::to_path_buf);
        let callback_provider = provider_name.clone();
        let callback: FailoverCallback = Arc::new(move |event| {
            if let Some(dir) = dir.as_deref() {
                let _ = mark_account_cooldown(
                    dir,
                    &callback_provider,
                    &event.from_account_id,
                    &event.cooldown_until,
                    &event.reason,
                );
                let _ = set_active_account(dir, &callback_provider, &event.to_account_id);
            }
        });
        return Some(Arc::new(
            FailoverProvider::new(&provider_name, candidates)
                .with_auto_failover(auto_failover)
                .with_on_failover(callback),
        ));
    }

    build_provider_for_account(config_dir, &provider_name, &base_url, &api_key, &model)
}

#[derive(Debug, Serialize)]
struct AccountWire {
    id: String,
    provider: String,
    label: String,
    masked_key: String,
    base_url: String,
    priority: u32,
    enabled: bool,
    active: bool,
    cooldown_until: Option<String>,
    cooldown_reason: String,
    has_key: bool,
}

fn account_wire(
    _config_dir: Option<&Path>,
    account: &ProviderAccount,
    active_id: Option<&str>,
) -> AccountWire {
    AccountWire {
        id: account.id.clone(),
        provider: account.provider.clone(),
        label: account.label.clone(),
        masked_key: mask_api_key(&account.api_key),
        base_url: account.base_url.clone(),
        priority: account.priority,
        enabled: account.enabled,
        active: active_id == Some(account.id.as_str()),
        cooldown_until: account.cooldown_until.clone(),
        cooldown_reason: account.cooldown_reason.clone(),
        has_key: !account.api_key.trim().is_empty(),
    }
}

fn provider_has_keyed_account(dir: &Path, provider: &str) -> bool {
    load_account_store(dir)
        .map(|store| {
            store.accounts.iter().any(|account| {
                account.provider.eq_ignore_ascii_case(provider)
                    && !account.api_key.trim().is_empty()
            })
        })
        .unwrap_or(false)
}

/// Returns the credential of the next enabled, keyed account for `provider`.
fn remaining_keyed_account_key(dir: &Path, provider: &str) -> Option<String> {
    let store = load_account_store(dir).ok()?;
    store
        .accounts_for(provider)
        .into_iter()
        .filter(|account| account.enabled && !account.api_key.trim().is_empty())
        .map(|account| account.api_key.clone())
        .next()
}

/// Keeps `config.api_key` in sync after a provider/account logout or delete.
///
/// The removed account's secret must never survive in the live config. Prefer
/// the next remaining keyed account, then clear it (and drop the live provider)
/// when no credentials remain.
fn apply_remaining_provider_key(server: &Server, dir: &Path, provider: &str) {
    if provider_name(&server.config()) != provider {
        return;
    }
    let is_local = lookup_provider(provider).is_some_and(|preset| !preset.requires_key);
    if let Some(key) = remaining_keyed_account_key(dir, provider) {
        server.write_config().api_key = key;
        server.refresh_live_provider();
    } else if is_local {
        server.refresh_live_provider();
    } else {
        server.write_config().api_key.clear();
        server.set_provider_handle(None);
        if let Some(agent) = server.agent() {
            agent.set_provider(None);
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct SetProviderRequest {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    model: String,
}

async fn handle_set_provider(State(server): State<Server>, request: Request) -> Response {
    let body: SetProviderRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let provider_name = body.provider.trim().to_ascii_lowercase();
    if provider_name.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "provider is required");
    }
    let mut base_url = body.base_url.trim().to_string();
    let mut model = body.model.trim().to_string();
    let mut api_key = sanitize_api_key(&body.api_key);

    if let Some(preset) = lookup_provider(&provider_name) {
        if base_url.is_empty() {
            base_url = preset.base_url.to_string();
        }
        if model.is_empty() {
            model = preset.default_model.to_string();
        }
        if !preset.requires_key {
            api_key = "local".to_string();
        } else if api_key.is_empty()
            && let Some(dir) = server.global_config_dir()
            && is_canonical_preset_base_url(&provider_name, &base_url)
            && let Ok(saved) = load_api_key_for_provider(dir, &provider_name)
            && !saved.is_empty()
        {
            // Only reuse the stored credential for the preset's canonical
            // endpoint. A custom base URL must supply its own key.
            api_key = saved;
        }
        if preset.requires_key && api_key.is_empty() {
            return error_response(
                StatusCode::BAD_REQUEST,
                &format!(
                    "API key is required for {} when using a custom base URL",
                    preset.display_name
                ),
            );
        }
    }

    let Some(_busy) = server.begin_busy() else {
        return error_response(
            StatusCode::CONFLICT,
            "cannot switch provider while a turn is running",
        );
    };

    if let Some(callback) = server.on_configure_provider() {
        if let Err(err) = callback(&provider_name, &base_url, &api_key, &model) {
            return error_response(StatusCode::BAD_REQUEST, &err);
        }
        let mut config = server.write_config();
        config.provider = provider_name.clone();
        if !base_url.is_empty() {
            config.base_url = base_url.clone();
        }
        if !model.is_empty() {
            config.model = model.clone();
        }
        config.api_key = api_key.clone();
    } else {
        {
            let mut config = server.write_config();
            config.provider = provider_name.clone();
            if !base_url.is_empty() {
                config.base_url = base_url.clone();
            }
            if !model.is_empty() {
                config.model = model.clone();
            }
            config.api_key = api_key.clone();
        }
        let config = server.config();
        let client = build_live_provider_for_config(
            &config,
            server.global_config_dir(),
            &provider_name,
            &base_url,
            &api_key,
            &model,
        );
        server.set_provider_handle(client.clone());
        if let Some(agent) = server.agent() {
            agent.set_provider(client);
            if !model.is_empty() {
                agent.set_model(model.clone());
            }
        }
    }

    if !model.is_empty() {
        server.inner.lock().model = model;
    }
    json_response(StatusCode::OK, &server.status())
}

#[derive(Debug, Default, Deserialize)]
struct ProviderLogoutRequest {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    account_id: String,
}

/// `POST /api/provider/logout` — sign out of a provider or one of its accounts.
async fn handle_provider_logout(State(server): State<Server>, request: Request) -> Response {
    let body: ProviderLogoutRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let config = server.config();
    let provider = if body.provider.trim().is_empty() {
        provider_name(&config)
    } else {
        body.provider.trim().to_ascii_lowercase()
    };
    let account_id = body.account_id.trim().to_string();
    let dir = server.global_config_dir();
    let Some(dir) = dir else {
        return error_response(StatusCode::BAD_REQUEST, "config directory is unavailable");
    };
    let Some(_busy) = server.begin_busy() else {
        return error_response(
            StatusCode::CONFLICT,
            "cannot change accounts while a turn is running",
        );
    };
    let message: String;

    if account_id.is_empty() {
        if let Ok(store) = load_account_store(dir) {
            for account in store
                .accounts
                .iter()
                .filter(|account| account.provider.eq_ignore_ascii_case(&provider))
                .cloned()
                .collect::<Vec<_>>()
            {
                let _ = remove_account(dir, &provider, &account.id);
            }
        }
        let _ = delete_api_key_for_provider(dir, &provider);
        message = format!("Logged out of {provider}. Run /provider to connect another account.");
    } else {
        let id = slugify_account_id(&account_id);
        match remove_account(dir, &provider, &id) {
            Ok(true) => message = format!("Logged out account {id} for {provider}."),
            Ok(false) => message = format!("No {id} account was saved for {provider}."),
            Err(err) => return error_response(StatusCode::BAD_REQUEST, &err.to_string()),
        }
        if !provider_has_keyed_account(dir, &provider) {
            let _ = delete_api_key_for_provider(dir, &provider);
        }
    }

    let active_provider = provider_name(&config);
    if active_provider == provider {
        apply_remaining_provider_key(&server, dir, &provider);
    }

    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "provider": provider,
            "account_id": account_id,
            "message": message,
            "status": server.status(),
        }),
    )
}

/// `GET /api/accounts` — list saved accounts with secrets masked.
async fn handle_accounts(State(server): State<Server>, request: Request) -> Response {
    let params = query_params(&request);
    let filter = params
        .get("provider")
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    let dir = server.global_config_dir();
    let store: AccountStore = match dir {
        Some(dir) => match load_account_store(dir) {
            Ok(store) => store,
            Err(err) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
            }
        },
        None => AccountStore::default(),
    };

    let mut accounts = Vec::new();
    for account in &store.accounts {
        if filter
            .as_deref()
            .is_some_and(|provider| !account.provider.eq_ignore_ascii_case(provider))
        {
            continue;
        }
        let active_id = store.active_account_id(&account.provider);
        accounts.push(account_wire(dir, account, active_id));
    }

    let mut auto_failover = store.auto_failover.clone();
    for account in &store.accounts {
        auto_failover
            .entry(account.provider.clone())
            .or_insert_with(|| store.is_auto_failover(&account.provider));
    }

    json_response(
        StatusCode::OK,
        &json!({
            "accounts": accounts,
            "auto_failover": auto_failover,
            "active": store.active,
        }),
    )
}

#[derive(Debug, Default, Deserialize)]
struct AddAccountRequest {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    priority: u32,
}

/// `POST /api/accounts` — add a multi-key API account.
async fn handle_accounts_add(State(server): State<Server>, request: Request) -> Response {
    let body: AddAccountRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let provider = body.provider.trim().to_ascii_lowercase();
    let label = body.label.trim().to_string();
    if provider.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "provider is required");
    }
    if label.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "label is required");
    }
    let Some(dir) = server.global_config_dir() else {
        return error_response(StatusCode::BAD_REQUEST, "config directory is unavailable");
    };

    let id = slugify_account_id(&label);
    let mut account = ProviderAccount {
        id: id.clone(),
        provider: provider.clone(),
        label,
        priority: body.priority,
        enabled: true,
        base_url: body.base_url.trim().to_string(),
        ..ProviderAccount::default()
    };

    let api_key = sanitize_api_key(&body.api_key);
    if api_key.is_empty() {
        if lookup_provider(&provider).is_some_and(|preset| !preset.requires_key) {
            account.api_key = "local".to_string();
        } else {
            return error_response(StatusCode::BAD_REQUEST, "api_key is required");
        }
    } else {
        account.api_key = api_key;
    }

    let store = match upsert_account(dir, account) {
        Ok(store) => store,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    let saved = match store
        .accounts
        .iter()
        .find(|account| account.provider.eq_ignore_ascii_case(&provider) && account.id == id)
        .cloned()
    {
        Some(account) => account,
        None => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "account was not persisted",
            );
        }
    };
    let active_id = store.active_account_id(&provider);
    if active_id == Some(saved.id.as_str()) {
        let _ = save_api_key_for_provider(dir, &provider, &saved.api_key);
    }
    if provider_name(&server.config()) == provider {
        server.refresh_live_provider();
    }

    let wire = account_wire(Some(dir), &saved, active_id);
    json_response(StatusCode::OK, &json!({ "ok": true, "account": wire }))
}

#[derive(Debug, Default, Deserialize)]
struct SelectAccountRequest {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    account_id: String,
}

/// `POST /api/accounts/select` — make one account sticky for its provider.
async fn handle_accounts_select(State(server): State<Server>, request: Request) -> Response {
    let body: SelectAccountRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let provider = body.provider.trim().to_ascii_lowercase();
    let account_id = body.account_id.trim().to_string();
    if provider.is_empty() || account_id.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "provider and account_id are required",
        );
    }
    let Some(dir) = server.global_config_dir() else {
        return error_response(StatusCode::BAD_REQUEST, "config directory is unavailable");
    };
    let store = match set_active_account(dir, &provider, &account_id) {
        Ok(store) => store,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    let id = slugify_account_id(&account_id);
    let selected = store
        .accounts
        .iter()
        .find(|account| account.provider.eq_ignore_ascii_case(&provider) && account.id == id)
        .cloned();
    if provider_name(&server.config()) == provider {
        if let Some(account) = &selected {
            let mut config = server.write_config();
            if !account.base_url.trim().is_empty() {
                config.base_url = account.base_url.clone();
            }
            if account.api_key.trim().is_empty() {
                config.api_key.clear();
            } else {
                config.api_key = account.api_key.clone();
                let _ = save_api_key_for_provider(dir, &provider, &account.api_key);
            }
        }
        server.refresh_live_provider();
    }
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "status": server.status() }),
    )
}

#[derive(Debug, Default, Deserialize)]
struct DeleteAccountRequest {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    account_id: String,
}

/// `POST /api/accounts/delete` — remove an account and its isolated profile.
async fn handle_accounts_delete(State(server): State<Server>, request: Request) -> Response {
    let body: DeleteAccountRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let provider = body.provider.trim().to_ascii_lowercase();
    let account_id = body.account_id.trim().to_string();
    if provider.is_empty() || account_id.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "provider and account_id are required",
        );
    }
    let Some(dir) = server.global_config_dir() else {
        return error_response(StatusCode::BAD_REQUEST, "config directory is unavailable");
    };
    let Some(_busy) = server.begin_busy() else {
        return error_response(
            StatusCode::CONFLICT,
            "cannot change accounts while a turn is running",
        );
    };
    let id = slugify_account_id(&account_id);
    let removed = match remove_account(dir, &provider, &id) {
        Ok(removed) => removed,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    };
    if provider_name(&server.config()) == provider {
        apply_remaining_provider_key(&server, dir, &provider);
    }
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "removed": removed, "status": server.status() }),
    )
}

#[derive(Debug, Default, Deserialize)]
struct FailoverAccountRequest {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    clear_cooldown_account_id: String,
}

/// `POST /api/accounts/failover` — toggle automatic failover or reset cooldowns.
async fn handle_accounts_failover(State(server): State<Server>, request: Request) -> Response {
    let body: FailoverAccountRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let provider = body.provider.trim().to_ascii_lowercase();
    if provider.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "provider is required");
    }
    let Some(dir) = server.global_config_dir() else {
        return error_response(StatusCode::BAD_REQUEST, "config directory is unavailable");
    };
    if let Some(enabled) = body.enabled
        && let Err(err) = set_auto_failover(dir, &provider, enabled)
    {
        return error_response(StatusCode::BAD_REQUEST, &err.to_string());
    }
    if !body.clear_cooldown_account_id.trim().is_empty()
        && let Err(err) =
            clear_account_cooldown(dir, &provider, body.clear_cooldown_account_id.trim())
    {
        return error_response(StatusCode::BAD_REQUEST, &err.to_string());
    }
    if provider_name(&server.config()) == provider {
        server.refresh_live_provider();
    }
    let store = load_account_store(dir).unwrap_or_default();
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "auto_failover": store.is_auto_failover(&provider),
            "active": store.active_account_id(&provider),
            "status": server.status(),
        }),
    )
}

#[derive(Debug, Clone, Serialize)]
struct ModelWire {
    id: String,
    context_length: usize,
    prompt_per_m: f64,
    output_per_m: f64,
    has_pricing: bool,
    is_free: bool,
    supports_vision: bool,
}

async fn handle_models(State(server): State<Server>) -> Response {
    let config = server.config();
    let provider_name = if config.provider.trim().is_empty() {
        "deepseek".to_string()
    } else {
        config.provider.trim().to_ascii_lowercase()
    };
    let current = server.inner.lock().model.clone();

    let mut models: Vec<ModelWire> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    // Try live `GET /models` for OpenAI-compatible HTTP providers when a key
    // (or local server URL) is configured.
    let is_local = matches!(provider_name.as_str(), "ollama" | "lmstudio")
        || config.base_url.contains("localhost")
        || config.base_url.contains("127.0.0.1");
    let can_fetch_live = !matches!(provider_name.as_str(), "claude" | "anthropic")
        && !config.base_url.trim().is_empty()
        && (!config.api_key.trim().is_empty() || is_local);
    if can_fetch_live {
        let key = if config.api_key.trim().is_empty() {
            "local"
        } else {
            config.api_key.as_str()
        };
        let client = tern_provider::DeepSeekClient::new_openai_compat(
            &provider_name,
            &config.base_url,
            key,
            lookup_provider(&provider_name)
                .map(|preset| preset.extra_headers_map())
                .unwrap_or_default(),
        );
        let timeout = if is_local {
            Duration::from_millis(1500)
        } else {
            Duration::from_secs(6)
        };
        if let Ok(Ok(remote)) =
            tokio::time::timeout(timeout, tern_provider::fetch_models(&client)).await
        {
            for model in remote {
                if seen.insert(model.id.clone()) {
                    models.push(ModelWire {
                        id: model.id,
                        context_length: model.context_length,
                        prompt_per_m: model.prompt_per_m,
                        output_per_m: model.output_per_m,
                        has_pricing: model.has_pricing,
                        is_free: model.is_free,
                        supports_vision: model.supports_vision,
                    });
                }
            }
        }
    }

    if provider_name == "deepseek" && !config.pricing.is_empty() {
        let mut names: Vec<&String> = config.pricing.keys().collect();
        names.sort();
        for name in names {
            if !seen.insert(name.clone()) {
                continue;
            }
            let pricing = &config.pricing[name];
            models.push(ModelWire {
                id: name.clone(),
                context_length: usize::try_from(pricing.context_window).unwrap_or(0),
                prompt_per_m: pricing.off_peak_cache_miss_per_m,
                output_per_m: pricing.off_peak_output_per_m,
                has_pricing: true,
                is_free: false,
                supports_vision: pricing.supports_vision,
            });
        }
    }

    for model in fallback_models_for_provider(&provider_name) {
        if !seen.insert(model.id.clone()) {
            continue;
        }
        models.push(ModelWire {
            id: model.id,
            context_length: model.context_length,
            prompt_per_m: model.prompt_per_m,
            output_per_m: model.output_per_m,
            has_pricing: model.has_pricing,
            is_free: model.is_free,
            supports_vision: model.supports_vision,
        });
    }

    if !current.is_empty() && !seen.contains(&current) {
        let caps = default_model_capabilities(&current);
        models.push(ModelWire {
            id: current.clone(),
            context_length: caps.context_window,
            prompt_per_m: 0.0,
            output_per_m: 0.0,
            has_pricing: false,
            is_free: current.to_ascii_lowercase().ends_with(":free"),
            supports_vision: caps.supports_vision,
        });
    }

    json_response(
        StatusCode::OK,
        &json!({ "provider": provider_name, "models": models }),
    )
}

async fn handle_balance(State(server): State<Server>) -> Response {
    let Some(checker) = server.balance_checker() else {
        return json_response(
            StatusCode::OK,
            &json!({
                "supported": false,
                "note": "Balance checking is not supported for this provider.",
            }),
        );
    };
    let result = tokio::time::timeout(Duration::from_secs(10), checker.get_balance()).await;
    match result {
        Ok(Ok(balance)) => json_response(
            StatusCode::OK,
            &json!({
                "supported": true,
                "compact": balance.format_compact(),
                "balance": balance,
            }),
        ),
        Ok(Err(tern_provider::ProviderError::BalanceUnsupported)) => json_response(
            StatusCode::OK,
            &json!({
                "supported": false,
                "note": "Balance checking is not supported for this provider.",
            }),
        ),
        Ok(Err(err)) => error_response(StatusCode::BAD_GATEWAY, &err.to_string()),
        Err(_) => error_response(StatusCode::BAD_GATEWAY, "balance request timed out"),
    }
}

// ---------------------------------------------------------------------------
// Compaction, clear, config, skills, plugins
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct CompactRequest {
    #[serde(default)]
    instructions: String,
}

async fn handle_compact(State(server): State<Server>, request: Request) -> Response {
    let Some(agent) = server.agent() else {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "agent is not available");
    };
    let body: CompactRequest = match read_optional_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(_exclusive) = server.begin_exclusive_turn() else {
        return error_response(
            StatusCode::CONFLICT,
            "cannot compact while a turn is running",
        );
    };
    let result = agent.compact(body.instructions).await;
    drop(_exclusive);
    match result {
        Ok(result) => json_response(
            StatusCode::OK,
            &json!({ "compacted": true, "result": result, "status": server.status() }),
        ),
        Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

async fn handle_clear(State(server): State<Server>) -> Response {
    let Some(agent) = server.agent() else {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "agent is not available");
    };
    let Some(_busy) = server.begin_busy() else {
        return error_response(StatusCode::CONFLICT, "cannot clear while a turn is running");
    };
    agent.clear_history();
    server
        .inner
        .broadcast("cleared", &json!({ "cleared": true }));
    json_response(StatusCode::OK, &json!({ "cleared": true }))
}

async fn handle_changelog(State(server): State<Server>) -> Response {
    json_response(
        StatusCode::OK,
        &json!({
            "version": server.version(),
            "changelog": include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../CHANGELOG.md")),
        }),
    )
}

async fn handle_config(State(server): State<Server>) -> Response {
    let config = server.config();
    let (model, effort) = {
        let state = server.inner.lock();
        (state.model.clone(), state.effort.clone())
    };
    let key_status = if config.api_key.trim().is_empty() {
        "[not set]"
    } else {
        "[set]"
    };
    json_response(
        StatusCode::OK,
        &json!({
            "provider": config.provider,
            "model": model,
            "base_url": config.base_url,
            "api_key": key_status,
            "reasoning_effort": effort,
            "permission_mode": server.permission_mode(),
            "max_steps": config.max_steps,
            "max_agents": config.max_agents,
            "work_dir": server.work_dir().to_string_lossy(),
        }),
    )
}

async fn handle_skills(State(server): State<Server>) -> Response {
    match tern_context::list_skills(server.work_dir(), server.global_config_dir()) {
        Ok(skills) => json_response(StatusCode::OK, &json!({ "skills": skills })),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn handle_plugins(State(server): State<Server>) -> Response {
    let (plugins, warnings) =
        tern_ext::list_all_extensions(Some(server.work_dir()), server.global_config_dir());
    let plugins: Vec<Value> = plugins
        .iter()
        .map(|plugin| {
            json!({
                "name": plugin.manifest.name,
                "version": plugin.manifest.version,
                "description": plugin.manifest.description,
                "enabled": plugin.manifest.is_enabled(),
                "dir": plugin.dir.to_string_lossy(),
            })
        })
        .collect();
    json_response(
        StatusCode::OK,
        &json!({ "plugins": plugins, "warnings": warnings }),
    )
}

// ---------------------------------------------------------------------------
// Steps, agents, todos
// ---------------------------------------------------------------------------

async fn handle_steps_get(State(server): State<Server>) -> Response {
    let max_steps = {
        let config = server.config();
        if config.max_steps > 0 {
            config.max_steps
        } else {
            tern_config::DEFAULT_MAX_STEPS
        }
    };
    json_response(StatusCode::OK, &json!({ "max_steps": max_steps }))
}

#[derive(Debug, Default, Deserialize)]
struct StepsRequest {
    #[serde(default)]
    max_steps: i64,
}

async fn handle_steps_post(State(server): State<Server>, request: Request) -> Response {
    let body: StepsRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.max_steps <= 0 || body.max_steps > 10000 {
        return error_response(
            StatusCode::BAD_REQUEST,
            "max_steps must be between 1 and 10000",
        );
    }
    let Some(_busy) = server.begin_busy() else {
        return error_response(
            StatusCode::CONFLICT,
            "cannot change max steps while a turn is running",
        );
    };
    server.set_steps(body.max_steps);
    json_response(StatusCode::OK, &json!({ "max_steps": body.max_steps }))
}

async fn handle_agents(State(server): State<Server>) -> Response {
    let agents = server
        .subagents()
        .map(|manager| manager.list())
        .unwrap_or_default();
    json_response(StatusCode::OK, &json!({ "agents": agents }))
}

async fn handle_subagent_transcript(State(server): State<Server>, request: Request) -> Response {
    let params = query_params(&request);
    let id = params.get("id").map(|id| id.trim()).unwrap_or("");
    if id.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "id query parameter is required");
    }
    let status = server.subagents().and_then(|manager| manager.get(id));
    let mut messages: Vec<Value> = Vec::new();
    if let Some(session) = server.session()
        && let Ok(children) = session.list_children()
    {
        let parent_id = session.id();
        for child in children {
            let child_id = child.id();
            if child_id == id
                || child_id == format!("{parent_id}.sub.{id}")
                || child_id.ends_with(&format!(".sub.{id}"))
                || child_id.ends_with(&format!(".{id}"))
            {
                for message in child.replay_messages() {
                    messages.push(json!({
                        "role": message.role.as_str(),
                        "content": message.content,
                        "reasoning": message.reasoning_content,
                        "tool_calls": message.tool_calls.iter().map(|call| json!({
                            "name": call.function.name,
                            "args": call.function.arguments,
                        })).collect::<Vec<_>>(),
                    }));
                }
                break;
            }
        }
    }
    json_response(
        StatusCode::OK,
        &json!({ "id": id, "status": status, "messages": messages }),
    )
}

#[derive(Debug, Default, Deserialize)]
struct SubagentCancelRequest {
    #[serde(default)]
    id: String,
}

async fn handle_subagent_cancel(State(server): State<Server>, request: Request) -> Response {
    let body: SubagentCancelRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let id = body.id.trim();
    if id.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "id is required");
    }
    let cancelled = server
        .subagents()
        .map(|manager| manager.cancel_one(id))
        .unwrap_or(false);
    json_response(StatusCode::OK, &json!({ "cancelled": cancelled }))
}

#[derive(Debug, Default, Deserialize)]
struct SubagentSteerRequest {
    #[serde(default)]
    id: String,
    #[serde(default)]
    text: String,
}

async fn handle_subagent_steer(State(server): State<Server>, request: Request) -> Response {
    let body: SubagentSteerRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let id = body.id.trim();
    let text = body.text.trim();
    if id.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "id is required");
    }
    if text.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "text is required");
    }
    let steered = server
        .subagents()
        .map(|manager| manager.steer(id, text))
        .unwrap_or(false);
    json_response(StatusCode::OK, &json!({ "steered": steered }))
}

async fn handle_todos(State(server): State<Server>) -> Response {
    let todos: Vec<Value> = server
        .todos()
        .map(|store| store.items().into_iter().map(todo_value).collect())
        .unwrap_or_default();
    json_response(StatusCode::OK, &json!({ "todos": todos }))
}

fn todo_value(item: tern_tools::TodoItem) -> Value {
    json!({ "id": item.id, "content": item.content, "status": item.status })
}

// ---------------------------------------------------------------------------
// Background jobs, memory & search
// ---------------------------------------------------------------------------

async fn handle_jobs(State(server): State<Server>) -> Response {
    let jobs = server
        .job_manager()
        .map(|manager| manager.list_snapshots())
        .unwrap_or_default();
    json_response(StatusCode::OK, &json!({ "jobs": jobs }))
}

#[derive(Debug, Default, Deserialize)]
struct KillJobRequest {
    #[serde(default)]
    id: String,
}

async fn handle_jobs_kill(State(server): State<Server>, request: Request) -> Response {
    let body: KillJobRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let id = body.id.trim();
    if id.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "id is required");
    }
    let killed = server
        .job_manager()
        .map(|manager| manager.kill_job(id))
        .unwrap_or(false);
    server.inner.broadcast("status", &server.status());
    json_response(StatusCode::OK, &json!({ "killed": killed }))
}

async fn handle_memory(State(server): State<Server>) -> Response {
    match tern_context::list_memories(server.work_dir(), server.global_config_dir()) {
        Ok(memories) => json_response(StatusCode::OK, &json!({ "memories": memories })),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
struct MemorySaveRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    scope: String,
}

async fn handle_memory_save(State(server): State<Server>, request: Request) -> Response {
    let body: MemorySaveRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let scope = match parse_memory_scope(&body.scope) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    match tern_context::save_memory(
        server.work_dir(),
        server.global_config_dir(),
        scope,
        &body.name,
        &body.content,
    ) {
        Ok(memory) => json_response(StatusCode::OK, &json!({ "memory": memory })),
        Err(err) => memory_error_response(&err),
    }
}

#[derive(Debug, Default, Deserialize)]
struct MemoryDeleteRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    scope: String,
}

async fn handle_memory_delete(State(server): State<Server>, request: Request) -> Response {
    let body: MemoryDeleteRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let scope = match parse_memory_scope(&body.scope) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    match tern_context::delete_memory(
        server.work_dir(),
        server.global_config_dir(),
        scope,
        &body.name,
    ) {
        Ok(deleted) => json_response(StatusCode::OK, &json!({ "deleted": deleted })),
        Err(err) => memory_error_response(&err),
    }
}

fn parse_memory_scope(raw: &str) -> Result<tern_context::agents::Scope, Response> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "project" => Ok(tern_context::agents::Scope::Project),
        "global" => Ok(tern_context::agents::Scope::Global),
        _ => Err(error_response(
            StatusCode::BAD_REQUEST,
            "scope must be project or global",
        )),
    }
}

fn memory_error_response(err: &tern_context::ContextError) -> Response {
    match err {
        tern_context::ContextError::Invalid(_) => {
            error_response(StatusCode::BAD_REQUEST, &err.to_string())
        }
        _ => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn handle_sessions_search(State(server): State<Server>, request: Request) -> Response {
    let params = query_params(&request);
    let query = params.get("q").map(|q| q.as_str()).unwrap_or("").trim();
    if query.is_empty() {
        return json_response(StatusCode::OK, &json!({ "hits": Vec::<Value>::new() }));
    }
    let Some(store) = server.store() else {
        return json_response(StatusCode::OK, &json!({ "hits": Vec::<Value>::new() }));
    };
    match store.search(query, Some(server.work_dir()), 25) {
        Ok(hits) => json_response(StatusCode::OK, &json!({ "hits": hits })),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn handle_breakdown(State(server): State<Server>) -> Response {
    let breakdown = server
        .session()
        .map(|session| tern_session::session_breakdown(&session))
        .unwrap_or_default();
    json_response(StatusCode::OK, &breakdown)
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

async fn handle_sessions(State(server): State<Server>) -> Response {
    let Some(store) = server.store() else {
        return json_response(StatusCode::OK, &json!({ "sessions": Vec::<Value>::new() }));
    };
    match store.list("") {
        Ok(sessions) => {
            let current = server
                .session()
                .map(|session| session.id().to_string())
                .unwrap_or_default();
            json_response(
                StatusCode::OK,
                &json!({ "current": current, "sessions": sessions }),
            )
        }
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
struct SessionAction {
    #[serde(default)]
    action: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
}

async fn handle_sessions_post(State(server): State<Server>, request: Request) -> Response {
    let body: SessionAction = match read_optional_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    match body.action.trim().to_ascii_lowercase().as_str() {
        "new" => server.session_new().await,
        "switch" | "resume" => {
            if body.id.trim().is_empty() {
                return error_response(StatusCode::BAD_REQUEST, "id is required");
            }
            server.session_resume(&body.id).await
        }
        "fork" => {
            let id = (!body.id.trim().is_empty()).then_some(body.id.as_str());
            server.session_fork(id, &body.name).await
        }
        "delete" => server.session_delete(&body.id).await,
        "clear" => server.session_clear().await,
        _ if !body.id.trim().is_empty() => server.session_resume(&body.id).await,
        _ => server.session_new().await,
    }
}

async fn handle_sessions_delete(State(server): State<Server>, request: Request) -> Response {
    let params = query_params(&request);
    let id = params.get("id").map(|id| id.as_str()).unwrap_or("");
    server.session_delete(id).await
}

async fn handle_resume_session(State(server): State<Server>, request: Request) -> Response {
    let body: SessionAction = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    server.session_resume(&body.id).await
}

async fn handle_new_session(State(server): State<Server>) -> Response {
    server.session_new().await
}

async fn handle_clear_sessions(State(server): State<Server>) -> Response {
    server.session_clear().await
}

#[derive(Debug, Default, Deserialize)]
struct RenameSessionRequest {
    #[serde(default)]
    name: String,
}

async fn handle_rename_session(State(server): State<Server>, request: Request) -> Response {
    let body: RenameSessionRequest = match read_json(request, JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let name = body.name.trim();
    if name.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "name is required");
    }
    let Some(session) = server.session() else {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "no active session");
    };
    match session.rename(name) {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true, "name": name })),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Misc helpers used by other modules
// ---------------------------------------------------------------------------

/// Formats a version banner for the CLI.
pub fn version_banner(version: &str) -> String {
    format!("tern serve {version}")
}
