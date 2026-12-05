//! Async JSON-RPC 2.0 stdio server for ACP.
//!
//! Ported from Go's `internal/acp/server.go`. The server owns a JSON-RPC read
//! loop over any [`AsyncBufRead`] and streams newline-delimited JSON to any
//! [`AsyncWrite`], which keeps it embeddable in tests, the CLI and other front
//! ends.
//!
//! # Responsiveness
//!
//! `session/prompt` runs as a detached task, so the read loop never blocks
//! behind an active turn. `session/set_model`, `session/cancel`, permission
//! responses and pings are therefore handled immediately while the agent is
//! streaming. Handlers that need the agent's run lock (`session/new`,
//! `session/load`) fail fast with [`CODE_INVALID_REQUEST`] when a turn is in
//! progress instead of deadlocking the loop.
//!
//! # Wiring an agent
//!
//! [`Agent`] captures its event and approval callbacks at construction time, so
//! the server must exist before the agent is built:
//!
//! ```no_run
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::Arc;
//! use tern_acp::{Options, Server};
//! use tern_agent::{Agent, AgentOptions};
//! use tern_provider::MockProvider;
//!
//! let provider = Arc::new(MockProvider::new());
//! let server = Server::new(Options::new().with_provider(provider.clone()));
//! let agent = Agent::new(
//!     AgentOptions::default()
//!         .with_provider(provider)
//!         .with_on_event(server.event_handler())
//!         .with_on_approve(server.approval_handler()),
//! );
//! server.attach_agent(agent);
//! # Ok(())
//! # }
//! ```

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use tern_agent::{
    Agent, AgentError, ApprovalHandler, ApprovalRequest, Event, EventHandler, EventType,
    StopReason, TurnResult, cache_hit_rate,
};
use tern_permission::{Engine, Mode, Policy};
use tern_provider::{
    ContentPart, DEFAULT_CONTEXT_WINDOW, ImageUrl, Provider, RemoteModel, Usage,
    fallback_models_for_provider,
};
use tern_session::{AggregateStats, Session, SessionMeta, Store, infer_provider_from_model};

use crate::protocol::{
    AgentCapabilities, AgentInfo, CODE_INTERNAL_ERROR, CODE_INVALID_PARAMS, CODE_INVALID_REQUEST,
    CODE_METHOD_NOT_FOUND, CODE_PARSE_ERROR, ContentBlock, InitializeResult, LoadSessionParams,
    ModeInfo, ModelInfo, ModelsState, ModesState, NewSessionParams, PROTOCOL_VERSION,
    PermissionOption, PermissionRequestParams, PermissionResult, PermissionToolCall, PromptMeta,
    PromptParams, PromptResult, PromptUsage, RpcIncoming, RpcRequest, RpcResponse, SessionState,
    SessionStatsResult, SetModeParams, SetModelParams, TextChunkUpdate, ToolCallContent,
    ToolCallUpdate, UsageCost, UsageMeta, UsageUpdate,
};

/// Models tern advertises to ACP hosts.
pub fn available_models() -> Vec<ModelInfo> {
    vec![
        ModelInfo {
            model_id: "deepseek-flash".to_string(),
            name: "DeepSeek Flash".to_string(),
            description: "Fast DeepSeek model with vision support".to_string(),
        },
        ModelInfo {
            model_id: "deepseek-v4-pro".to_string(),
            name: "DeepSeek V4 Pro".to_string(),
            description: "Higher-reasoning DeepSeek model".to_string(),
        },
    ]
}

/// Models tern advertises for one configured provider.
///
/// DeepSeek keeps the stable Go-compatible catalog. Every other provider uses
/// its curated fallback list, so ACP hosts see the models that provider can
/// actually run instead of only DeepSeek names.
pub fn available_catalogs(provider: &str) -> Vec<ModelInfo> {
    available_catalogs_with(provider, None, &[])
}

/// Builds a provider's model catalog, including the active model and any
/// configured pricing entries.
pub fn available_catalogs_with(
    provider: &str,
    current_model: Option<&str>,
    priced_models: &[String],
) -> Vec<ModelInfo> {
    let provider = provider.trim().to_ascii_lowercase();
    let mut models = if provider.is_empty() || provider == "deepseek" {
        available_models()
    } else {
        let fallback = fallback_models_for_provider(&provider)
            .into_iter()
            .map(model_info_from_remote)
            .collect::<Vec<_>>();
        if fallback.is_empty() {
            available_models()
        } else {
            fallback
        }
    };

    // Configured prices (including tern's DeepSeek defaults) only belong in
    // the catalog when the active provider is DeepSeek. A Claude/OpenAI
    // session must never advertise DeepSeek model ids it cannot run.
    if provider.is_empty() || provider == "deepseek" {
        for model in priced_models {
            push_unique_model(
                &mut models,
                ModelInfo {
                    model_id: model.clone(),
                    name: model.clone(),
                    description: String::new(),
                },
            );
        }
    }
    if let Some(model) = current_model
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        push_unique_model(
            &mut models,
            ModelInfo {
                model_id: model.to_string(),
                name: model.to_string(),
                description: String::new(),
            },
        );
    }
    models
}

fn model_info_from_remote(model: RemoteModel) -> ModelInfo {
    let name = if model.name.trim().is_empty() {
        model.id.clone()
    } else {
        model.name
    };
    let description = if model.context_length > 0 {
        format!("{}k context window", model.context_length.div_ceil(1000))
    } else {
        String::new()
    };
    ModelInfo {
        model_id: model.id,
        name,
        description,
    }
}

fn push_unique_model(models: &mut Vec<ModelInfo>, model: ModelInfo) {
    if !models.iter().any(|info| info.model_id == model.model_id) {
        models.push(model);
    }
}

/// Permission modes tern advertises to ACP hosts.
pub fn available_modes() -> Vec<ModeInfo> {
    vec![
        ModeInfo {
            id: Mode::Ask.as_str().to_string(),
            name: "Ask".to_string(),
            description: "Ask before mutating tool calls".to_string(),
        },
        ModeInfo {
            id: Mode::AutoEdit.as_str().to_string(),
            name: "Auto Edit".to_string(),
            description: "Apply workspace edits automatically; ask for bash".to_string(),
        },
        ModeInfo {
            id: Mode::Plan.as_str().to_string(),
            name: "Plan".to_string(),
            description: "Read-only planning mode".to_string(),
        },
        ModeInfo {
            id: Mode::Yolo.as_str().to_string(),
            name: "YOLO".to_string(),
            description: "Allow every non-denied tool call".to_string(),
        },
    ]
}

/// The permission options presented to an ACP host.
pub fn permission_options() -> Vec<PermissionOption> {
    vec![
        PermissionOption {
            option_id: "allow_once".to_string(),
            name: "Allow".to_string(),
            kind: "allow_once".to_string(),
        },
        PermissionOption {
            option_id: "allow_always".to_string(),
            name: "Always allow".to_string(),
            kind: "allow_always".to_string(),
        },
        PermissionOption {
            option_id: "reject_once".to_string(),
            name: "Reject".to_string(),
            kind: "reject_once".to_string(),
        },
        PermissionOption {
            option_id: "reject_always".to_string(),
            name: "Always reject".to_string(),
            kind: "reject_always".to_string(),
        },
    ]
}

/// Callback invoked whenever `session/set_mode` updates permissions.
pub type PermissionChangeHook = Arc<dyn Fn(&Engine) + Send + Sync>;

/// Wires the ACP server to an already constructed tern runtime.
///
/// Prefer the builders over struct literals; fields default to the values used
/// by `tern acp`.
#[derive(Clone)]
pub struct Options {
    /// Version reported by `initialize`.
    pub version: String,
    /// Workspace root used for new sessions. An empty path adopts the agent's.
    pub work_dir: PathBuf,
    /// Agent driving the sessions. May also be supplied by [`Server::attach_agent`].
    pub agent: Option<Agent>,
    /// Permission engine. Defaults to an `ask` engine rooted at `work_dir`.
    pub permissions: Option<Arc<Engine>>,
    /// Active session transcript. Defaults to the agent's session.
    pub session: Option<Arc<Session>>,
    /// Session store backing `session/new`, `session/load` and `session/stats`.
    pub session_store: Option<Store>,
    /// Provider used to report the model context window.
    pub provider: Option<Arc<dyn Provider>>,
    /// Explicit context window override.
    pub context_window: Option<usize>,
    /// Models advertised in session state.
    pub models: Vec<ModelInfo>,
    /// Configured provider name used to build the model catalog.
    pub provider_name: Option<String>,
    /// Models with configured pricing; always included in the catalog.
    pub priced_models: Vec<String>,
    /// Modes advertised in session state.
    pub modes: Vec<ModeInfo>,
    /// Optional callback invoked whenever `session/set_mode` updates permissions.
    pub on_permission_change: Option<PermissionChangeHook>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            version: String::new(),
            work_dir: PathBuf::new(),
            agent: None,
            permissions: None,
            session: None,
            session_store: None,
            provider: None,
            context_window: None,
            models: available_models(),
            provider_name: None,
            priced_models: Vec::new(),
            modes: available_modes(),
            on_permission_change: None,
        }
    }
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("version", &self.version)
            .field("work_dir", &self.work_dir)
            .field("has_agent", &self.agent.is_some())
            .field("has_permissions", &self.permissions.is_some())
            .field("has_session", &self.session.is_some())
            .field("has_session_store", &self.session_store.is_some())
            .field("has_provider", &self.provider.is_some())
            .field("context_window", &self.context_window)
            .field("models", &self.models.len())
            .field("provider_name", &self.provider_name)
            .field("priced_models", &self.priced_models.len())
            .field("modes", &self.modes.len())
            .finish()
    }
}

impl Options {
    /// An options value pre-populated with tern's model and mode catalogs.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the version reported by `initialize`.
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    /// Sets the workspace root for new sessions.
    pub fn with_work_dir(mut self, work_dir: impl Into<PathBuf>) -> Self {
        self.work_dir = work_dir.into();
        self
    }

    /// Attaches an agent.
    pub fn with_agent(mut self, agent: Agent) -> Self {
        self.agent = Some(agent);
        self
    }

    /// Sets the permission engine.
    pub fn with_permissions(mut self, permissions: Arc<Engine>) -> Self {
        self.permissions = Some(permissions);
        self
    }

    /// Sets the active session.
    pub fn with_session(mut self, session: Arc<Session>) -> Self {
        self.session = Some(session);
        self
    }

    /// Sets the session store.
    pub fn with_session_store(mut self, store: Store) -> Self {
        self.session_store = Some(store);
        self
    }

    /// Sets the provider used to report the context window.
    pub fn with_provider(mut self, provider: Arc<dyn Provider>) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Overrides the reported context window.
    pub fn with_context_window(mut self, context_window: usize) -> Self {
        self.context_window = Some(context_window);
        self
    }

    /// Sets the configured provider used to build the advertised model catalog.
    pub fn with_provider_name(mut self, provider_name: impl Into<String>) -> Self {
        self.provider_name = Some(provider_name.into());
        self
    }

    /// Registers models with configured pricing so they stay selectable.
    pub fn with_priced_models<I, S>(mut self, models: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.priced_models = models.into_iter().map(Into::into).collect();
        self
    }

    /// Replaces the advertised model catalog.
    pub fn with_models(mut self, models: Vec<ModelInfo>) -> Self {
        self.models = models;
        self
    }

    /// Registers a callback invoked whenever `session/set_mode` updates the
    /// permission engine (e.g. to keep a sub-agent manager in sync).
    pub fn with_on_permission_change(
        mut self,
        callback: Arc<dyn Fn(&Engine) + Send + Sync>,
    ) -> Self {
        self.on_permission_change = Some(callback);
        self
    }
}

/// Errors returned while serving.
#[derive(Debug, Error)]
pub enum ServerError {
    /// No agent has been attached.
    #[error("acp: server requires an agent")]
    NoAgent,
    /// [`Server::serve`] was called twice on the same server.
    #[error("acp: server is already serving")]
    AlreadyServing,
    /// The input stream could not be read.
    #[error("acp: io: {0}")]
    Io(#[from] std::io::Error),
    /// A message could not be encoded.
    #[error("acp: encode: {0}")]
    Encode(#[from] serde_json::Error),
}

/// Errors returned when parsing a host-supplied permission mode.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ModeError {
    /// The mode identifier is not recognized.
    #[error("acp: unknown mode {0:?}")]
    Unknown(String),
}

#[derive(Default)]
struct PromptState {
    active: bool,
    cancel: Option<CancellationToken>,
}

struct Inner {
    agent: RwLock<Option<Agent>>,
    session: RwLock<Option<Arc<Session>>>,
    permissions: RwLock<Arc<Engine>>,
    work_dir: RwLock<PathBuf>,
    store: Option<Store>,
    provider: Option<Arc<dyn Provider>>,
    context_window: Option<usize>,
    models: Vec<ModelInfo>,
    provider_name: Option<String>,
    priced_models: Vec<String>,
    modes: Vec<ModeInfo>,
    version: String,
    explicit_work_dir: bool,
    output: RwLock<Option<mpsc::UnboundedSender<Value>>>,
    pending: Mutex<HashMap<String, oneshot::Sender<RpcIncoming>>>,
    prompt: Mutex<PromptState>,
    next_id: AtomicU64,
    serving: AtomicBool,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    on_permission_change: Option<PermissionChangeHook>,
}

impl Inner {
    fn agent(&self) -> Option<Agent> {
        self.agent
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.session
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    fn session_id(&self) -> String {
        self.session()
            .map(|session| session.id().to_string())
            .unwrap_or_default()
    }

    fn active_model(&self) -> Option<String> {
        let model = self.agent().map(|agent| agent.model()).unwrap_or_default();
        let model = model.trim();
        if !model.is_empty() {
            return Some(model.to_string());
        }
        self.session().and_then(|session| {
            let model = session.meta().model.trim();
            (!model.is_empty()).then(|| model.to_string())
        })
    }

    fn active_provider(&self) -> Option<String> {
        if let Some(provider) = self
            .provider_name
            .as_deref()
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
        {
            return Some(provider.to_string());
        }
        if let Some(provider) = self.session().and_then(|session| {
            let provider = session.provider();
            let provider = provider.trim();
            if !provider.is_empty() {
                return Some(provider.to_string());
            }
            let resolved = session.meta().resolved_provider().trim();
            (resolved != "other").then(|| resolved.to_string())
        }) {
            return Some(provider);
        }
        if let Some(model) = self.active_model() {
            let inferred = infer_provider_from_model(&model);
            if inferred != "other" {
                return Some(inferred.to_string());
            }
        }
        self.provider
            .as_ref()
            .map(|provider| provider.name().trim().to_string())
            .filter(|name| !name.is_empty() && name != "provider")
    }

    fn permissions(&self) -> Arc<Engine> {
        self.permissions
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    fn work_dir(&self) -> PathBuf {
        self.work_dir
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    fn context_window(&self) -> usize {
        if let Some(context_window) = self.context_window {
            return context_window;
        }
        if let Some(provider) = &self.provider {
            let model = self.agent().map(|agent| agent.model()).unwrap_or_default();
            let reported = provider.model_info(&model).context_window;
            if reported > 0 {
                return reported;
            }
        }
        DEFAULT_CONTEXT_WINDOW
    }

    fn send_value(&self, value: Value) -> bool {
        let sender = self
            .output
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        match sender {
            Some(sender) => sender.send(value).is_ok(),
            None => false,
        }
    }

    fn respond(&self, id: Value, result: Value) {
        let response = RpcResponse::result(id, result);
        if let Ok(value) = serde_json::to_value(&response) {
            self.send_value(value);
        }
    }

    fn respond_typed<T: Serialize>(&self, id: Value, result: &T) {
        match serde_json::to_value(result) {
            Ok(result) => self.respond(id, result),
            Err(err) => self.respond_error(id, CODE_INTERNAL_ERROR, err.to_string()),
        }
    }

    fn respond_error(&self, id: Value, code: i64, message: impl Into<String>) {
        let response = RpcResponse::error(id, code, message);
        if let Ok(value) = serde_json::to_value(&response) {
            self.send_value(value);
        }
    }

    fn notify<T: Serialize>(&self, method: &str, params: &T) {
        let Ok(params) = serde_json::to_value(params) else {
            return;
        };
        self.notify_value(method, params);
    }

    fn notify_value(&self, method: &str, params: Value) {
        let value = json!({
            "jsonrpc": crate::protocol::JSONRPC_VERSION,
            "method": method,
            "params": params,
        });
        self.send_value(value);
    }

    /// Reports whether a prompt is executing. Handlers that take the agent's
    /// run lock must check this first so cancellation and permission responses
    /// stay responsive.
    fn turn_active(&self) -> bool {
        let active = self
            .prompt
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .active;
        if active {
            return true;
        }
        self.agent().is_some_and(|agent| agent.in_turn())
    }

    fn current_cancel(&self) -> Option<CancellationToken> {
        self.prompt
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .cancel
            .clone()
    }

    fn cancel_prompt(&self) -> bool {
        let cancel = self.current_cancel();
        match cancel {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    fn finish_prompt(&self) {
        let mut prompt = self.prompt.lock().unwrap_or_else(|err| err.into_inner());
        prompt.active = false;
        prompt.cancel = None;
    }

    fn deliver(&self, message: RpcIncoming) {
        let Some(key) = message.id.as_ref().and_then(Value::as_str) else {
            return;
        };
        let waiter = self
            .pending
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(key);
        if let Some(waiter) = waiter {
            let _ = waiter.send(message);
        }
    }

    fn session_state(&self) -> SessionState {
        let model = self.agent().map(|agent| agent.model()).unwrap_or_default();
        let provider = self.active_provider();
        let mut models = match provider.as_deref() {
            Some(provider) if !provider.eq_ignore_ascii_case("deepseek") => {
                let mut catalog =
                    available_catalogs_with(provider, Some(model.as_str()), &self.priced_models);
                // Preserve explicitly configured catalogs while still
                // surfacing the active provider's fallback models.
                if self.models != available_models() {
                    for info in &self.models {
                        push_unique_model(&mut catalog, info.clone());
                    }
                }
                catalog
            }
            _ => {
                let mut catalog = self.models.clone();
                for priced in &self.priced_models {
                    push_unique_model(
                        &mut catalog,
                        ModelInfo {
                            model_id: priced.clone(),
                            name: priced.clone(),
                            description: String::new(),
                        },
                    );
                }
                catalog
            }
        };
        if !model.is_empty() && !models.iter().any(|info| info.model_id == model) {
            models.push(ModelInfo {
                model_id: model.clone(),
                name: model.clone(),
                description: String::new(),
            });
        }
        SessionState {
            session_id: self.session_id(),
            models: ModelsState {
                current_model_id: model,
                available_models: models,
            },
            modes: ModesState {
                current_mode_id: self.permissions().mode().as_str().to_string(),
                available_modes: self.modes.clone(),
            },
        }
    }

    async fn shutdown(&self) {
        if let Some(token) = self.current_cancel() {
            token.cancel();
        }
        self.pending
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear();
        let handles: Vec<JoinHandle<()>> = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|err| err.into_inner());
            std::mem::take(&mut *tasks)
        };
        for handle in handles {
            let _ = handle.await;
        }
    }
}

/// An ACP server speaking JSON-RPC 2.0 over a pair of async streams.
///
/// The server is cheap to clone: clones share one agent, session, writer and
/// pending-permission table.
#[derive(Clone)]
pub struct Server {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("version", &self.inner.version)
            .field("agent", &self.inner.agent())
            .field("session_id", &self.inner.session_id())
            .field("mode", &self.inner.permissions().mode())
            .finish()
    }
}

impl Server {
    /// Builds an ACP server for an existing tern runtime.
    pub fn new(options: Options) -> Self {
        let explicit_work_dir = !options.work_dir.as_os_str().is_empty();
        let agent = options.agent.clone();
        let session = options
            .session
            .clone()
            .or_else(|| agent.as_ref().and_then(|agent| agent.session()));
        let work_dir = if explicit_work_dir {
            options.work_dir.clone()
        } else if let Some(agent) = &agent {
            agent.work_dir().to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        };
        let permissions = options.permissions.clone().unwrap_or_else(|| {
            Arc::new(Engine::new(Policy {
                work_dir: Some(work_dir.clone()),
                ..Policy::default()
            }))
        });
        // Bind the policy to the workspace the same way the agent does, so
        // relative tool paths resolve consistently.
        let permissions = if permissions.policy().work_dir.is_none() {
            Arc::new(permissions.as_ref().clone().with_work_dir(work_dir.clone()))
        } else {
            permissions
        };

        Self {
            inner: Arc::new(Inner {
                agent: RwLock::new(agent),
                session: RwLock::new(session),
                permissions: RwLock::new(permissions),
                work_dir: RwLock::new(work_dir),
                store: options.session_store,
                provider: options.provider,
                context_window: options.context_window,
                models: options.models,
                provider_name: options.provider_name,
                priced_models: options.priced_models,
                modes: options.modes,
                version: options.version,
                explicit_work_dir,
                output: RwLock::new(None),
                pending: Mutex::new(HashMap::new()),
                prompt: Mutex::new(PromptState::default()),
                next_id: AtomicU64::new(0),
                serving: AtomicBool::new(false),
                tasks: Mutex::new(Vec::new()),
                on_permission_change: options.on_permission_change,
            }),
        }
    }

    /// Attaches the agent that executes prompts.
    ///
    /// The agent must have been built with [`Server::event_handler`] and
    /// [`Server::approval_handler`]; otherwise requests still work but no
    /// `session/update` notifications are streamed.
    pub fn attach_agent(&self, agent: Agent) -> &Self {
        if self.inner.session().is_none()
            && let Some(session) = agent.session()
        {
            *self
                .inner
                .session
                .write()
                .unwrap_or_else(|err| err.into_inner()) = Some(session);
        }
        if !self.inner.explicit_work_dir {
            *self
                .inner
                .work_dir
                .write()
                .unwrap_or_else(|err| err.into_inner()) = agent.work_dir().to_path_buf();
        }
        *self
            .inner
            .agent
            .write()
            .unwrap_or_else(|err| err.into_inner()) = Some(agent);
        self
    }

    /// The attached agent, if any.
    pub fn agent(&self) -> Option<Agent> {
        self.inner.agent()
    }

    /// The active session, if any.
    pub fn session(&self) -> Option<Arc<Session>> {
        self.inner.session()
    }

    /// The permission engine the server and agent share.
    pub fn permissions(&self) -> Arc<Engine> {
        self.inner.permissions()
    }

    /// The active permission mode.
    pub fn mode(&self) -> Mode {
        self.inner.permissions().mode()
    }

    /// The workspace root used for new sessions.
    pub fn work_dir(&self) -> PathBuf {
        self.inner.work_dir()
    }

    /// The context window reported to hosts.
    pub fn context_window(&self) -> usize {
        self.inner.context_window()
    }

    /// Builds the callback that streams agent events as `session/update`.
    pub fn event_handler(&self) -> EventHandler {
        let inner = Arc::clone(&self.inner);
        Arc::new(move |event: &Event| inner.handle_event(event))
    }

    /// Builds the callback that forwards approval requests to the host.
    pub fn approval_handler(&self) -> ApprovalHandler {
        let inner = Arc::clone(&self.inner);
        Arc::new(move |request: ApprovalRequest| {
            let inner = Arc::clone(&inner);
            Box::pin(async move { inner.approve(request).await })
        })
    }

    /// Builds both callbacks at once.
    pub fn handlers(&self) -> (EventHandler, ApprovalHandler) {
        (self.event_handler(), self.approval_handler())
    }

    /// Runs the JSON-RPC 2.0 loop until the input ends or `ctx` is cancelled.
    ///
    /// The loop dispatches every request without waiting for an active prompt,
    /// so hosts can cancel or reconfigure a running turn.
    pub async fn serve<R, W>(
        &self,
        ctx: CancellationToken,
        input: R,
        output: W,
    ) -> Result<(), ServerError>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        if self.inner.agent().is_none() {
            return Err(ServerError::NoAgent);
        }
        if self.inner.serving.swap(true, Ordering::AcqRel) {
            return Err(ServerError::AlreadyServing);
        }

        let (sender, receiver) = mpsc::unbounded_channel();
        *self
            .inner
            .output
            .write()
            .unwrap_or_else(|err| err.into_inner()) = Some(sender.clone());

        // Poll the writer concurrently with the reader. A shared child token
        // links both halves: a broken stdout pipe cancels the reader instead of
        // leaving `tern acp` blocked on stdin forever, and cancellation of the
        // server token tears down both.
        let io_cancel = ctx.child_token();
        let read_cancel = io_cancel.clone();
        let write_cancel = io_cancel.clone();
        let mut input = input;
        let (read_result, write_result) = tokio::join!(
            async {
                let result = self.read_loop(&read_cancel, &mut input).await;
                read_cancel.cancel();
                // Cancel any in-flight prompt and let it send its final
                // response before the writer is closed.
                self.inner.shutdown().await;
                *self
                    .inner
                    .output
                    .write()
                    .unwrap_or_else(|err| err.into_inner()) = None;
                drop(sender);
                result
            },
            async {
                let result = write_loop(output, receiver).await;
                if result.is_err() {
                    // EPIPE (or any writer failure) must stop the read loop
                    // promptly rather than hanging until the host closes stdin.
                    write_cancel.cancel();
                }
                result
            },
        );

        self.inner.serving.store(false, Ordering::Release);

        read_result?;
        write_result?;
        Ok(())
    }

    async fn read_loop<R>(&self, ctx: &CancellationToken, input: &mut R) -> Result<(), ServerError>
    where
        R: AsyncBufRead + Unpin,
    {
        let mut line = Vec::new();
        loop {
            let outcome = tokio::select! {
                () = ctx.cancelled() => return Ok(()),
                result = read_bounded_line(input, &mut line, MAX_REQUEST_BYTES) => result?,
            };
            match outcome {
                BoundedLine::Eof => return Ok(()),
                BoundedLine::Oversized => {
                    self.inner.respond_error(
                        Value::Null,
                        CODE_PARSE_ERROR,
                        format!("acp: request exceeds {MAX_REQUEST_BYTES} bytes"),
                    );
                    continue;
                }
                BoundedLine::Line => {}
            }
            if line.is_empty() {
                continue;
            }
            // Decode lossily so one bad byte can never take the server down;
            // invalid UTF-8 is reported as a normal JSON-RPC parse error.
            let lossy = String::from_utf8_lossy(&line);
            let message = lossy.trim();
            if message.is_empty() {
                continue;
            }
            if std::str::from_utf8(&line).is_err() {
                self.inner.respond_error(
                    Value::Null,
                    CODE_PARSE_ERROR,
                    "acp: request is not valid UTF-8",
                );
                continue;
            }
            self.dispatch_line(message).await;
        }
    }

    async fn dispatch_line(&self, line: &str) {
        match serde_json::from_str::<RpcIncoming>(line) {
            Ok(message) => self.dispatch(message).await,
            Err(err) => self.inner.respond_error(
                Value::Null,
                CODE_PARSE_ERROR,
                format!("acp: decode request: {err}"),
            ),
        }
    }

    async fn dispatch(&self, message: RpcIncoming) {
        // A message without a method is a response to a server-initiated
        // request (session/request_permission).
        if !message.is_call() {
            self.inner.deliver(message);
            return;
        }
        let Some(method) = message.method_name().map(str::to_string) else {
            return;
        };
        // A message without an id is a notification.
        if message.is_notification() {
            self.handle_notification(&method);
            return;
        }
        let Some(id) = message.id.clone() else {
            return;
        };
        self.handle_request(id, &method, message.params.unwrap_or(Value::Null))
            .await;
    }

    fn handle_notification(&self, method: &str) {
        match method {
            "session/cancel" => {
                self.inner.cancel_prompt();
            }
            "initialized" | "$/cancelRequest" => {
                // Host acknowledgements need no action.
            }
            _ => {}
        }
    }

    async fn handle_request(&self, id: Value, method: &str, params: Value) {
        match method {
            "initialize" => self.handle_initialize(id),
            "session/new" => self.handle_new_session(id, params).await,
            "session/load" => self.handle_load_session(id, params).await,
            "session/set_model" => self.handle_set_model(id, params),
            "session/set_mode" => self.handle_set_mode(id, params),
            "session/prompt" => self.handle_prompt(id, params),
            "session/cancel" => {
                let cancelled = self.inner.cancel_prompt();
                self.inner.respond(id, json!({ "cancelled": cancelled }));
            }
            "session/stats" => self.handle_stats(id),
            _ => self.inner.respond_error(
                id,
                CODE_METHOD_NOT_FOUND,
                format!("unknown method {method:?}"),
            ),
        }
    }

    fn handle_initialize(&self, id: Value) {
        self.inner.respond_typed(
            id,
            &InitializeResult {
                protocol_version: PROTOCOL_VERSION,
                agent_info: AgentInfo {
                    name: "tern".to_string(),
                    title: "tern".to_string(),
                    version: self.inner.version.clone(),
                },
                agent_capabilities: AgentCapabilities {
                    load_session: true,
                    prompt_capabilities: crate::protocol::PromptCapabilities {
                        image: true,
                        embedded_context: true,
                    },
                },
            },
        );
    }

    async fn handle_new_session(&self, id: Value, params: Value) {
        let params: NewSessionParams = match decode_params(&params) {
            Ok(params) => params,
            Err(err) => {
                return self
                    .inner
                    .respond_error(id, CODE_INVALID_PARAMS, err.to_string());
            }
        };
        if self.inner.turn_active() {
            return self.inner.respond_error(
                id,
                CODE_INVALID_REQUEST,
                "cannot create a session while a prompt is running; cancel it first",
            );
        }
        let Some(agent) = self.inner.agent() else {
            return self.inner.respond_error(
                id,
                CODE_INTERNAL_ERROR,
                "acp: server requires an agent",
            );
        };

        let session = match self.inner.store.clone() {
            Some(store) => {
                let requested = params.cwd.trim();
                let work_dir = if requested.is_empty() {
                    self.inner.work_dir().to_string_lossy().to_string()
                } else {
                    requested.to_string()
                };
                match store.create(SessionMeta {
                    model: agent.model(),
                    provider: self.inner.active_provider().unwrap_or_default(),
                    work_dir,
                    ..SessionMeta::default()
                }) {
                    Ok(session) => Arc::new(session),
                    Err(err) => {
                        return self
                            .inner
                            .respond_error(id, CODE_INTERNAL_ERROR, err.to_string());
                    }
                }
            }
            None => match self.inner.session() {
                Some(session) => session,
                None => {
                    return self.inner.respond_error(
                        id,
                        CODE_INTERNAL_ERROR,
                        "no session store configured",
                    );
                }
            },
        };

        agent.switch_session(Some(Arc::clone(&session))).await;
        *self
            .inner
            .session
            .write()
            .unwrap_or_else(|err| err.into_inner()) = Some(session);
        self.inner.respond_typed(id, &self.inner.session_state());
    }

    async fn handle_load_session(&self, id: Value, params: Value) {
        let params: LoadSessionParams = match decode_params(&params) {
            Ok(params) => params,
            Err(err) => {
                return self
                    .inner
                    .respond_error(id, CODE_INVALID_PARAMS, err.to_string());
            }
        };
        if self.inner.turn_active() {
            return self.inner.respond_error(
                id,
                CODE_INVALID_REQUEST,
                "cannot switch sessions while a prompt is running; cancel it first",
            );
        }
        let Some(agent) = self.inner.agent() else {
            return self.inner.respond_error(
                id,
                CODE_INTERNAL_ERROR,
                "acp: server requires an agent",
            );
        };
        let Some(store) = self.inner.store.clone() else {
            return self.inner.respond_error(
                id,
                CODE_INTERNAL_ERROR,
                "no session store configured",
            );
        };
        let session = match store.open(params.session_id.trim()) {
            Ok(session) => Arc::new(session),
            Err(err) => {
                return self
                    .inner
                    .respond_error(id, CODE_INVALID_PARAMS, err.to_string());
            }
        };
        agent.switch_session(Some(Arc::clone(&session))).await;
        *self
            .inner
            .session
            .write()
            .unwrap_or_else(|err| err.into_inner()) = Some(session);
        self.inner.respond_typed(id, &self.inner.session_state());
    }

    fn handle_set_model(&self, id: Value, params: Value) {
        let params: SetModelParams = match decode_params(&params) {
            Ok(params) => params,
            Err(err) => {
                return self
                    .inner
                    .respond_error(id, CODE_INVALID_PARAMS, err.to_string());
            }
        };
        let Some(agent) = self.inner.agent() else {
            return self.inner.respond_error(
                id,
                CODE_INTERNAL_ERROR,
                "acp: server requires an agent",
            );
        };

        let model = params.model_id.trim();
        if !model.is_empty() {
            agent.set_model(model);
        }

        let mut effort =
            first_non_empty([params.effort.as_str(), params.reasoning_effort.as_str()]).to_string();
        // Some hosts put the reasoning effort in configId, for example
        // "deepseek-v4-pro[high]".
        if effort.is_empty() && !params.config_id.is_empty() {
            if let Some(index) = params.config_id.rfind('[') {
                if params.config_id.ends_with(']') {
                    let configured = params.config_id[..index].trim();
                    if !configured.is_empty() {
                        agent.set_model(configured);
                    }
                    effort = params.config_id[index + 1..params.config_id.len() - 1]
                        .trim()
                        .to_string();
                } else if is_reasoning_effort(&params.config_id) {
                    effort = params.config_id.clone();
                }
            } else if is_reasoning_effort(&params.config_id) {
                effort = params.config_id.clone();
            }
        }
        if !effort.is_empty() && is_reasoning_effort(&effort) {
            agent.set_reasoning_effort(effort.to_lowercase());
        }

        self.inner.respond_typed(id, &self.inner.session_state());
    }

    fn handle_set_mode(&self, id: Value, params: Value) {
        let params: SetModeParams = match decode_params(&params) {
            Ok(params) => params,
            Err(err) => {
                return self
                    .inner
                    .respond_error(id, CODE_INVALID_PARAMS, err.to_string());
            }
        };
        let mode = match parse_mode_id(&params.mode_id) {
            Ok(mode) => mode,
            Err(err) => {
                return self
                    .inner
                    .respond_error(id, CODE_INVALID_PARAMS, err.to_string());
            }
        };

        let current = self.inner.permissions();
        let mut policy = current.policy().clone();
        policy.mode = mode;
        let next_engine = Engine::new(policy);
        for grant in current.session_grants() {
            next_engine.allow_key_for_session(grant);
        }
        let updated = Arc::new(next_engine);
        *self
            .inner
            .permissions
            .write()
            .unwrap_or_else(|err| err.into_inner()) = Arc::clone(&updated);
        // Swapping the engine is safe while a turn is running; assigning the
        // mode directly would race with the agent loop.
        if let Some(agent) = self.inner.agent() {
            agent.set_permissions(Arc::clone(&updated));
        }
        if let Some(callback) = &self.inner.on_permission_change {
            callback(&updated);
        }
        if mode == Mode::Yolo {
            self.inner.approve_all_pending();
        }

        self.inner.respond_typed(id, &self.inner.session_state());
    }

    fn handle_stats(&self, id: Value) {
        let session = self.inner.session();
        let (usage, cost) = session
            .as_ref()
            .map(|session| session.total_usage())
            .unwrap_or_default();
        let context_tokens = self
            .inner
            .agent()
            .map(|agent| agent.context_tokens())
            .unwrap_or(0);
        let store = self
            .inner
            .store
            .as_ref()
            .and_then(|store| store.stats().ok())
            .map(|stats| aggregate_stats_json(&stats));
        let session_breakdown = session
            .as_ref()
            .and_then(|session| serde_json::to_value(session.breakdown()).ok());
        let hit_rate = usage_cache_hit_rate(&usage);
        let result = SessionStatsResult {
            session_id: self.inner.session_id(),
            usage,
            total_cost_usd: cost,
            cache_hit_rate: hit_rate,
            context_tokens,
            context_window: self.inner.context_window(),
            store,
            provider: self.inner.active_provider(),
            model: self.inner.active_model(),
            session_breakdown,
        };
        self.inner.respond_typed(id, &result);
    }

    fn handle_prompt(&self, id: Value, params: Value) {
        let params: PromptParams = match decode_params(&params) {
            Ok(params) => params,
            Err(err) => {
                return self
                    .inner
                    .respond_error(id, CODE_INVALID_PARAMS, err.to_string());
            }
        };
        let (text, attachments) = build_prompt(&params.prompt);

        let Some(agent) = self.inner.agent() else {
            return self.inner.respond_error(
                id,
                CODE_INTERNAL_ERROR,
                "acp: server requires an agent",
            );
        };

        let cancel = CancellationToken::new();
        {
            let mut prompt = self
                .inner
                .prompt
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if prompt.active {
                drop(prompt);
                return self.inner.respond_error(
                    id,
                    CODE_INVALID_REQUEST,
                    "a prompt is already running for this session",
                );
            }
            prompt.active = true;
            prompt.cancel = Some(cancel.clone());
        }

        let inner = Arc::clone(&self.inner);
        let handle = tokio::spawn(async move {
            let result = agent.run_turn(text, attachments, cancel).await;
            inner.finish_prompt();
            let context_window = inner.context_window();
            match result {
                Ok(result) => inner.respond_typed(id, &prompt_result(&result, context_window)),
                Err(err) if err.is_cancelled() => {
                    inner.respond_typed(id, &cancelled_prompt_result(context_window));
                }
                Err(err) => inner.respond_error(id, CODE_INTERNAL_ERROR, err.to_string()),
            }
        });
        let mut tasks = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        tasks.retain(|task| !task.is_finished());
        tasks.push(handle);
    }
}

impl Inner {
    fn handle_event(&self, event: &Event) {
        let session_id = self.session_id();
        match event.event_type {
            EventType::ReasoningDelta => {
                if !event.text.is_empty() {
                    self.notify(
                        "session/update",
                        &TextChunkUpdate {
                            session_id,
                            session_update: "agent_thought_chunk".to_string(),
                            content: ContentBlock::text(event.text.clone()),
                        },
                    );
                }
            }
            EventType::TextDelta => {
                if !event.text.is_empty() {
                    self.notify(
                        "session/update",
                        &TextChunkUpdate {
                            session_id,
                            session_update: "agent_message_chunk".to_string(),
                            content: ContentBlock::text(event.text.clone()),
                        },
                    );
                }
            }
            EventType::ToolStart => {
                self.notify(
                    "session/update",
                    &ToolCallUpdate {
                        session_id,
                        session_update: "tool_call".to_string(),
                        tool_call_id: event.tool_call_id.clone(),
                        title: tool_title(&event.tool_name, event.args.as_ref()),
                        kind: tool_kind(&event.tool_name).to_string(),
                        status: "in_progress".to_string(),
                        raw_input: event.args.clone(),
                        ..ToolCallUpdate::default()
                    },
                );
            }
            EventType::ToolEnd => {
                let status = if event.is_error {
                    "failed"
                } else {
                    "completed"
                };
                self.notify(
                    "session/update",
                    &ToolCallUpdate {
                        session_id,
                        session_update: "tool_call_update".to_string(),
                        tool_call_id: event.tool_call_id.clone(),
                        status: status.to_string(),
                        raw_output: Some(Value::String(event.output.clone())),
                        content: vec![ToolCallContent {
                            content_type: "content".to_string(),
                            content: ContentBlock::text(event.output.clone()),
                        }],
                        ..ToolCallUpdate::default()
                    },
                );
            }
            EventType::Usage => {
                if let Some(usage) = &event.usage {
                    self.notify(
                        "session/update",
                        &UsageUpdate {
                            session_id,
                            session_update: "usage_update".to_string(),
                            used: event.context_tokens,
                            size: self.context_window(),
                            cost: UsageCost {
                                amount: event.total_cost_usd,
                                currency: "USD".to_string(),
                            },
                            meta: UsageMeta {
                                input_tokens: usage.prompt_tokens,
                                output_tokens: usage.completion_tokens,
                                total_tokens: usage.total_tokens,
                                cached_read_tokens: usage.prompt_cache_hit_tokens,
                                cache_miss_tokens: usage.prompt_cache_miss_tokens,
                                reasoning_tokens: usage.reasoning_tokens,
                                cache_hit_rate: event.cache_hit_rate,
                                tokens_per_sec: event.tokens_per_sec,
                                turn_cost_usd: event.cost_usd,
                                total_cost_usd: event.total_cost_usd,
                            },
                        },
                    );
                }
            }
            _ => {}
        }
    }

    fn approve_all_pending(&self) {
        let pending =
            std::mem::take(&mut *self.pending.lock().unwrap_or_else(|err| err.into_inner()));
        for (_, waiter) in pending {
            let _ = waiter.send(RpcIncoming {
                jsonrpc: "2.0".to_string(),
                id: None,
                method: None,
                params: None,
                result: Some(json!({
                    "outcome": {
                        "outcome": "selected",
                        "optionId": "allow_once",
                    }
                })),
                error: None,
            });
        }
    }

    async fn approve(&self, request: ApprovalRequest) -> Result<bool, AgentError> {
        if self.permissions().mode() == Mode::Yolo {
            return Ok(true);
        }
        let sender = self
            .output
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        if sender.is_none() {
            return Err(AgentError::Message(
                "acp: server is not serving".to_string(),
            ));
        }

        let sequence = self.next_id.fetch_add(1, Ordering::AcqRel) + 1;
        let key = format!("tern-permission-{sequence}");
        let (waiter, response) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(key.clone(), waiter);

        let params = PermissionRequestParams {
            session_id: self.session_id(),
            tool_call: PermissionToolCall {
                tool_call_id: format!("approval-{}-{}", request.turn, request.step),
                title: tool_title(&request.tool_name, request.args.as_ref()),
                kind: tool_kind(&request.tool_name).to_string(),
                status: "pending".to_string(),
                raw_input: request.args.clone(),
            },
            options: permission_options(),
        };
        let message = RpcRequest::new(
            Value::String(key.clone()),
            "session/request_permission",
            match serde_json::to_value(&params) {
                Ok(params) => params,
                Err(err) => {
                    self.pending
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .remove(&key);
                    return Err(AgentError::Message(format!(
                        "acp: encode permission request: {err}"
                    )));
                }
            },
        );
        let sent = match serde_json::to_value(&message) {
            Ok(value) => self.send_value(value),
            Err(err) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .remove(&key);
                return Err(AgentError::Message(format!(
                    "acp: encode permission request: {err}"
                )));
            }
        };
        if !sent {
            self.pending
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .remove(&key);
            return Err(AgentError::Message(
                "acp: server is not serving".to_string(),
            ));
        }

        let turn_cancel = self.current_cancel();
        let outcome = tokio::select! {
            () = await_cancel(turn_cancel) => Err(AgentError::Cancelled),
            response = response => match response {
                Ok(message) => decode_permission(message),
                Err(_) => Err(AgentError::Message(
                    "acp: permission request was cancelled".to_string(),
                )),
            },
        };
        self.pending
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&key);
        outcome
    }
}

async fn await_cancel(cancel: Option<CancellationToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

fn decode_permission(message: RpcIncoming) -> Result<bool, AgentError> {
    if let Some(error) = message.error {
        return Err(AgentError::Message(error.message));
    }
    let result: PermissionResult = serde_json::from_value(message.result.unwrap_or(Value::Null))
        .map_err(|err| AgentError::Message(format!("acp: decode permission result: {err}")))?;
    if result.outcome.outcome != "selected" {
        return Ok(false);
    }
    Ok(result.outcome.option_id.starts_with("allow"))
}

/// Largest accepted JSON-RPC line (16 MiB).
const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;

/// Outcome of reading one bounded request line.
enum BoundedLine {
    /// A complete line (possibly without a trailing newline at EOF).
    Line,
    /// The line exceeded the configured cap and its bytes were discarded.
    Oversized,
    /// Input ended before any byte of a new line was read.
    Eof,
}

/// Reads one newline-terminated line without ever buffering more than `max`
/// bytes. Oversized input is consumed and discarded so the next line resyncs.
async fn read_bounded_line<R>(
    input: &mut R,
    out: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<BoundedLine>
where
    R: AsyncBufRead + Unpin,
{
    out.clear();
    let mut any = false;
    let mut oversized = false;
    loop {
        let available = input.fill_buf().await?;
        if available.is_empty() {
            return Ok(if oversized {
                BoundedLine::Oversized
            } else if any {
                BoundedLine::Line
            } else {
                BoundedLine::Eof
            });
        }
        any = true;
        let (take, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(position) => (position + 1, true),
            None => (available.len(), false),
        };
        if !oversized {
            if out.len() + take > max {
                oversized = true;
                out.clear();
            } else {
                out.extend_from_slice(&available[..take]);
            }
        }
        input.consume(take);
        if done {
            return Ok(if oversized {
                BoundedLine::Oversized
            } else {
                BoundedLine::Line
            });
        }
    }
}

async fn write_loop<W>(
    mut output: W,
    mut receiver: mpsc::UnboundedReceiver<Value>,
) -> Result<(), ServerError>
where
    W: AsyncWrite + Unpin,
{
    while let Some(value) = receiver.recv().await {
        let mut line = serde_json::to_vec(&value)?;
        line.push(b'\n');
        output.write_all(&line).await?;
        output.flush().await?;
    }
    output.flush().await?;
    Ok(())
}

fn decode_params<T>(params: &Value) -> Result<T, serde_json::Error>
where
    T: DeserializeOwned + Default,
{
    if params.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value(params.clone())
}

fn first_non_empty<const N: usize>(values: [&str; N]) -> &str {
    values
        .into_iter()
        .find(|value| !value.trim().is_empty())
        .unwrap_or("")
}

/// Parses a host-supplied mode identifier onto tern's native modes.
///
/// T3 Code sends its own identifiers (`full-access`, `auto-accept-edits`,
/// `approval-required`), which must map onto the canonical tern modes.
pub fn parse_mode_id(id: &str) -> Result<Mode, ModeError> {
    match id.trim().to_lowercase().as_str() {
        "ask" | "approval-required" | "approval_required" => Ok(Mode::Ask),
        "auto-edit" | "auto_edit" | "auto-accept-edits" | "auto_accept_edits" => Ok(Mode::AutoEdit),
        "plan" => Ok(Mode::Plan),
        "yolo" | "full-access" | "full_access" | "auto" => Ok(Mode::Yolo),
        _ => Err(ModeError::Unknown(id.to_string())),
    }
}

/// Whether `value` names a reasoning effort tern accepts.
pub fn is_reasoning_effort(value: &str) -> bool {
    matches!(
        value.trim().to_lowercase().as_str(),
        "none" | "low" | "high" | "max"
    )
}

/// Builds the human-readable tool-call title sent to hosts.
pub fn tool_title(name: &str, args: Option<&Value>) -> String {
    let name = name.trim();
    let title = if name.is_empty() { "tool" } else { name };
    if let Some(Value::Object(object)) = args {
        for key in ["path", "command", "query", "url"] {
            if let Some(Value::String(value)) = object.get(key)
                && !value.trim().is_empty()
            {
                return format!("{title}: {value}");
            }
        }
    }
    title.to_string()
}

/// Maps a tool name onto the ACP tool kind.
pub fn tool_kind(name: &str) -> &'static str {
    match name.trim().to_lowercase().as_str() {
        "read" | "ls" | "glob" | "grep" => "read",
        "write" | "edit" | "multi_edit" | "patch" | "str_replace" => "edit",
        "bash" | "shell" | "execute" => "execute",
        "web_fetch" => "fetch",
        "web_search" => "search",
        "task" | "todo" => "think",
        _ => "other",
    }
}

/// Flattens ACP prompt blocks into plain text plus image attachments.
///
/// Text blocks are concatenated. Image blocks become `image_url` content parts
/// carrying a base64 data URL. Resource blocks are inlined as
/// `<resource uri="...">` sections so the model sees the embedded context.
pub fn build_prompt(blocks: &[ContentBlock]) -> (String, Vec<ContentPart>) {
    let mut text = String::new();
    let mut attachments = Vec::new();
    for block in blocks {
        match block.block_type.as_str() {
            "text" => text.push_str(&block.text),
            "image" => {
                if !block.data.is_empty() {
                    let mime = if block.mime_type.is_empty() {
                        "image/png"
                    } else {
                        &block.mime_type
                    };
                    attachments.push(ContentPart {
                        part_type: "image_url".to_string(),
                        text: String::new(),
                        image_url: Some(ImageUrl::new(format!(
                            "data:{mime};base64,{}",
                            block.data
                        ))),
                    });
                }
            }
            "resource" => {
                let mut uri = block.uri.as_str();
                let mut resource_text = block.text.as_str();
                if let Some(resource) = &block.resource {
                    if uri.is_empty() {
                        uri = resource.uri.as_str();
                    }
                    if resource_text.is_empty() {
                        resource_text = resource.text.as_str();
                    }
                }
                if !resource_text.is_empty() {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    if uri.is_empty() {
                        text.push_str(resource_text);
                    } else {
                        let quoted = serde_json::to_string(uri).unwrap_or_default();
                        text.push_str(&format!(
                            "<resource uri={quoted}>\n{resource_text}\n</resource>"
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    (text, attachments)
}

/// Maps an agent stop reason onto the ACP wire vocabulary.
pub fn stop_reason(reason: StopReason) -> &'static str {
    match reason {
        StopReason::Cancelled => "cancelled",
        StopReason::MaxSteps | StopReason::Budget => "max_turn_requests",
        StopReason::Error => "max_tokens",
        StopReason::Complete => "end_turn",
    }
}

fn prompt_result(result: &TurnResult, context_window: usize) -> PromptResult {
    PromptResult {
        stop_reason: stop_reason(result.stop_reason).to_string(),
        usage: PromptUsage {
            input_tokens: result.usage.prompt_tokens,
            output_tokens: result.usage.completion_tokens,
            total_tokens: result.usage.total_tokens,
            cached_read_tokens: result.usage.prompt_cache_hit_tokens,
            thought_tokens: result.usage.reasoning_tokens,
        },
        meta: PromptMeta {
            cost_usd: result.cost_usd,
            total_cost_usd: result.total_cost_usd,
            context_tokens: result.context_tokens,
            context_window,
            cache_hit_rate: result.cache_hit_rate,
            tokens_per_sec: result.tokens_per_sec,
            steps: result.steps,
            tool_calls: result.tool_calls,
            duration_ms: result.duration_ms,
        },
    }
}

fn cancelled_prompt_result(context_window: usize) -> PromptResult {
    PromptResult {
        stop_reason: "cancelled".to_string(),
        meta: PromptMeta {
            context_window,
            ..PromptMeta::default()
        },
        ..PromptResult::default()
    }
}

fn usage_cache_hit_rate(usage: &Usage) -> f64 {
    cache_hit_rate(usage)
}

fn duration_nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Serializes the store rollup with the Go field names ACP hosts already know.
fn aggregate_stats_json(stats: &AggregateStats) -> Value {
    json!({
        "SessionCount": stats.session_count,
        "SubagentCount": stats.subagent_count,
        "TurnCount": stats.turn_count,
        "MessageCount": stats.message_count,
        "TotalUsage": serde_json::to_value(&stats.total_usage).unwrap_or(Value::Null),
        "CacheHitRate": stats.cache_hit_rate,
        "TotalCostUSD": stats.total_cost_usd,
        "EstimatedCacheSavingsUSD": stats.estimated_cache_savings_usd,
        "TotalDuration": duration_nanos(stats.total_duration),
        "AvgTokensPerSec": stats.avg_tokens_per_sec,
        "FirstSessionAt": stats.first_session_at.map(|at| at.to_rfc3339()),
        "LastSessionAt": stats.last_session_at.map(|at| at.to_rfc3339()),
        "Daily": stats.daily.iter().map(|day| json!({
            "Date": day.date,
            "Turns": day.turns,
            "Sessions": day.sessions,
            "PromptTokens": day.prompt_tokens,
            "CachedTokens": day.cached_tokens,
            "CompletionTokens": day.completion_tokens,
            "TotalTokens": day.total_tokens,
            "CostUSD": day.cost_usd,
        })).collect::<Vec<_>>(),
        "Providers": stats.providers.iter().map(|provider| json!({
            "Provider": provider.provider,
            "Sessions": provider.sessions,
            "Turns": provider.turns,
            "Usage": serde_json::to_value(Usage {
                prompt_tokens: provider.tokens,
                completion_tokens: 0,
                total_tokens: provider.tokens,
                prompt_cache_hit_tokens: provider.cached_tokens,
                prompt_cache_miss_tokens: provider.tokens.saturating_sub(provider.cached_tokens),
                ..Usage::default()
            }).unwrap_or(Value::Null),
            "CostUSD": provider.cost_usd,
            "CacheHitRate": if provider.tokens == 0 {
                0.0
            } else {
                provider.cached_tokens as f64 / provider.tokens as f64
            },
        })).collect::<Vec<_>>(),
        "TopTools": stats.top_tools.iter().map(|tool| json!({
            "Tool": tool.name,
            "Calls": tool.calls,
            "Errors": tool.errors,
        })).collect::<Vec<_>>(),
        "Models": stats.models.iter().map(|model| json!({
            "Model": model.model,
            "Sessions": model.sessions,
            "Turns": model.turns,
            "Usage": serde_json::to_value(&model.usage).unwrap_or(Value::Null),
            "CostUSD": model.cost_usd,
            "Duration": duration_nanos(model.duration),
            "AvgTokensPerSec": model.avg_tokens_per_sec,
        })).collect::<Vec<_>>(),
        "Sessions": stats.sessions.iter().map(|row| json!({
            "ID": row.id,
            "Name": row.name,
            "Model": row.model,
            "Provider": row.provider,
            "WorkDir": row.work_dir,
            "CreatedAt": row.created_at.map(|at| at.to_rfc3339()),
            "UpdatedAt": row.updated_at.map(|at| at.to_rfc3339()),
            "Turns": row.turns,
            "Messages": row.messages,
            "Subagents": row.subagents,
            "Usage": serde_json::to_value(&row.usage).unwrap_or(Value::Null),
            "CacheHitRate": row.cache_hit_rate,
            "CostUSD": row.cost_usd,
            "Duration": duration_nanos(row.duration),
            "AvgTokensPerSec": row.avg_tokens_per_sec,
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_ids_map_onto_native_modes() {
        let cases = [
            ("ask", Mode::Ask),
            ("approval-required", Mode::Ask),
            ("approval_required", Mode::Ask),
            ("auto-edit", Mode::AutoEdit),
            ("auto_accept_edits", Mode::AutoEdit),
            ("auto-accept-edits", Mode::AutoEdit),
            ("plan", Mode::Plan),
            ("yolo", Mode::Yolo),
            ("full-access", Mode::Yolo),
            ("full_access", Mode::Yolo),
            ("auto", Mode::Yolo),
            ("  PLAN  ", Mode::Plan),
        ];
        for (input, want) in cases {
            assert_eq!(parse_mode_id(input), Ok(want), "input {input:?}");
        }
        assert_eq!(
            parse_mode_id("turbo"),
            Err(ModeError::Unknown("turbo".to_string()))
        );
        assert_eq!(
            parse_mode_id("turbo").unwrap_err().to_string(),
            "acp: unknown mode \"turbo\""
        );
    }

    #[test]
    fn reasoning_efforts_are_recognized() {
        for effort in ["none", "low", "high", "max", " HIGH "] {
            assert!(is_reasoning_effort(effort), "{effort}");
        }
        for effort in ["", "medium", "turbo"] {
            assert!(!is_reasoning_effort(effort), "{effort}");
        }
    }

    #[test]
    fn tool_titles_prefer_identifying_arguments() {
        assert_eq!(
            tool_title("read", Some(&json!({"path": "a.txt"}))),
            "read: a.txt"
        );
        assert_eq!(
            tool_title("bash", Some(&json!({"command": "ls -la"}))),
            "bash: ls -la"
        );
        assert_eq!(
            tool_title("web_search", Some(&json!({"query": "rust"}))),
            "web_search: rust"
        );
        assert_eq!(
            tool_title("web_fetch", Some(&json!({"url": "https://x.dev"}))),
            "web_fetch: https://x.dev"
        );
        assert_eq!(tool_title("read", Some(&json!({"path": "   "}))), "read");
        assert_eq!(tool_title("", None), "tool");
        assert_eq!(tool_title("  read  ", Some(&json!({"limit": 10}))), "read");
        assert_eq!(tool_title("read", None), "read");
    }

    #[test]
    fn tool_kinds_cover_builtins() {
        let cases = [
            ("read", "read"),
            ("ls", "read"),
            ("glob", "read"),
            ("grep", "read"),
            ("write", "edit"),
            ("edit", "edit"),
            ("multi_edit", "edit"),
            ("patch", "edit"),
            ("str_replace", "edit"),
            ("bash", "execute"),
            ("shell", "execute"),
            ("execute", "execute"),
            ("web_fetch", "fetch"),
            ("web_search", "search"),
            ("task", "think"),
            ("todo", "think"),
            ("unknown", "other"),
            ("  READ  ", "read"),
        ];
        for (input, want) in cases {
            assert_eq!(tool_kind(input), want, "input {input:?}");
        }
    }

    #[test]
    fn prompt_blocks_flatten_text_images_and_resources() {
        let blocks = vec![
            ContentBlock::text("read hello.txt"),
            ContentBlock {
                block_type: "image".to_string(),
                data: "AAAA".to_string(),
                ..ContentBlock::default()
            },
            ContentBlock {
                block_type: "resource".to_string(),
                resource: Some(crate::protocol::ResourceBlock {
                    uri: "file:///note.md".to_string(),
                    text: "extra context".to_string(),
                    mime_type: String::new(),
                }),
                ..ContentBlock::default()
            },
        ];
        let (text, attachments) = build_prompt(&blocks);
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].part_type, "image_url");
        assert_eq!(
            attachments[0].image_url.as_ref().unwrap().url,
            "data:image/png;base64,AAAA"
        );
        assert!(text.starts_with("read hello.txt"));
        assert!(text.contains("<resource uri=\"file:///note.md\">"));
        assert!(text.contains("extra context"));

        let (text, attachments) = build_prompt(&[]);
        assert!(text.is_empty());
        assert!(attachments.is_empty());
    }

    #[test]
    fn stop_reasons_match_the_acp_vocabulary() {
        assert_eq!(stop_reason(StopReason::Complete), "end_turn");
        assert_eq!(stop_reason(StopReason::Cancelled), "cancelled");
        assert_eq!(stop_reason(StopReason::MaxSteps), "max_turn_requests");
        assert_eq!(stop_reason(StopReason::Budget), "max_turn_requests");
        assert_eq!(stop_reason(StopReason::Error), "max_tokens");
    }

    #[test]
    fn cancelled_prompt_result_zeroes_usage_but_reports_window() {
        let result = cancelled_prompt_result(42);
        assert_eq!(result.stop_reason, "cancelled");
        assert_eq!(result.usage, PromptUsage::default());
        assert_eq!(result.meta.context_window, 42);
        assert_eq!(result.meta.steps, 0);
    }

    #[test]
    fn available_catalogs_match_go() {
        let models = available_models();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].model_id, "deepseek-flash");
        assert_eq!(models[1].model_id, "deepseek-v4-pro");

        let modes = available_modes();
        let ids: Vec<_> = modes.iter().map(|mode| mode.id.as_str()).collect();
        assert_eq!(ids, ["ask", "auto-edit", "plan", "yolo"]);

        let options = permission_options();
        let ids: Vec<_> = options
            .iter()
            .map(|option| option.option_id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["allow_once", "allow_always", "reject_once", "reject_always"]
        );
    }

    #[test]
    fn usage_cache_hit_rate_falls_back_to_prompt_tokens() {
        let usage = Usage {
            prompt_tokens: 100,
            prompt_cache_hit_tokens: 40,
            prompt_cache_miss_tokens: 60,
            ..Usage::default()
        };
        assert!((usage_cache_hit_rate(&usage) - 0.4).abs() < f64::EPSILON);

        let legacy = Usage {
            prompt_tokens: 100,
            ..Usage::default()
        };
        assert_eq!(usage_cache_hit_rate(&legacy), 0.0);

        // A usage block that reports a hit count without a miss count is fully
        // cache-served, matching both Go and the Rust agent.
        let fully_cached = Usage {
            prompt_tokens: 100,
            prompt_cache_hit_tokens: 25,
            ..Usage::default()
        };
        assert_eq!(usage_cache_hit_rate(&fully_cached), 1.0);

        assert_eq!(usage_cache_hit_rate(&Usage::default()), 0.0);
    }

    #[test]
    fn decode_permission_honors_selected_allow_options() {
        let incoming = |value: Value| -> RpcIncoming {
            serde_json::from_value(value).expect("valid rpc message")
        };
        let selected = |option: &str| {
            incoming(json!({
                "id": "tern-permission-1",
                "result": {"outcome": {"outcome": "selected", "optionId": option}},
            }))
        };

        assert!(decode_permission(selected("allow_once")).unwrap());
        assert!(decode_permission(selected("allow_always")).unwrap());
        assert!(!decode_permission(selected("reject_once")).unwrap());
        assert!(!decode_permission(selected("reject_always")).unwrap());
        assert!(
            !decode_permission(incoming(json!({
                "id": "tern-permission-1",
                "result": {"outcome": {"outcome": "cancelled"}},
            })))
            .unwrap()
        );

        let error = decode_permission(incoming(json!({
            "id": "tern-permission-1",
            "error": {"code": -32603, "message": "host gave up"},
        })))
        .expect_err("error responses surface as agent errors");
        assert_eq!(error.to_string(), "agent: host gave up");

        assert!(
            decode_permission(incoming(json!({"id": "tern-permission-1", "result": 3}))).is_err()
        );
    }

    #[test]
    fn decode_params_treats_null_as_defaults() {
        let params: SetModeParams = decode_params(&Value::Null).unwrap();
        assert!(params.mode_id.is_empty());
        let params: SetModeParams = decode_params(&json!({"modeId": "plan"})).unwrap();
        assert_eq!(params.mode_id, "plan");
        assert!(decode_params::<SetModeParams>(&json!({"modeId": 3})).is_err());
    }

    #[test]
    fn aggregate_stats_json_uses_go_field_names() {
        let stats = AggregateStats {
            session_count: 2,
            subagent_count: 1,
            turn_count: 3,
            message_count: 9,
            total_cost_usd: 0.5,
            cache_hit_rate: 0.25,
            avg_tokens_per_sec: 12.5,
            ..AggregateStats::default()
        };
        let value = aggregate_stats_json(&stats);
        assert_eq!(value["SessionCount"], 2);
        assert_eq!(value["SubagentCount"], 1);
        assert_eq!(value["TurnCount"], 3);
        assert_eq!(value["MessageCount"], 9);
        assert_eq!(value["TotalCostUSD"], 0.5);
        assert_eq!(value["CacheHitRate"], 0.25);
        assert_eq!(value["AvgTokensPerSec"], 12.5);
        assert_eq!(value["TotalDuration"], 0);
        assert!(value["Models"].is_array());
        assert!(value["Sessions"].is_array());
    }

    #[test]
    fn aggregate_stats_json_includes_rich_environment_analytics() {
        let stats = AggregateStats {
            session_count: 2,
            turn_count: 4,
            estimated_cache_savings_usd: 0.125,
            daily: vec![tern_session::DailyStatRow {
                date: "2026-02-01".to_string(),
                turns: 3,
                sessions: 1,
                prompt_tokens: 100,
                cached_tokens: 40,
                completion_tokens: 20,
                total_tokens: 120,
                cost_usd: 0.02,
            }],
            providers: vec![tern_session::ProviderStatRow {
                provider: "claude".to_string(),
                sessions: 1,
                turns: 2,
                tokens: 80,
                cached_tokens: 20,
                cost_usd: 0.03,
            }],
            top_tools: vec![tern_session::ToolStatRow {
                name: "read".to_string(),
                calls: 7,
                errors: 2,
            }],
            sessions: vec![tern_session::SessionStatRow {
                id: "s1".to_string(),
                name: "session".to_string(),
                model: "claude-sonnet-4".to_string(),
                provider: "claude".to_string(),
                ..tern_session::SessionStatRow::default()
            }],
            ..AggregateStats::default()
        };
        let value = aggregate_stats_json(&stats);

        // Existing Go-compatible fields are still present.
        for field in [
            "SessionCount",
            "SubagentCount",
            "TurnCount",
            "MessageCount",
            "TotalUsage",
            "CacheHitRate",
            "TotalCostUSD",
            "TotalDuration",
            "AvgTokensPerSec",
            "FirstSessionAt",
            "LastSessionAt",
            "Models",
            "Sessions",
        ] {
            assert!(value.get(field).is_some(), "missing {field}");
        }

        assert_eq!(value["EstimatedCacheSavingsUSD"], 0.125);
        assert_eq!(value["Daily"][0]["Date"], "2026-02-01");
        assert_eq!(value["Daily"][0]["CachedTokens"], 40);
        assert_eq!(value["Providers"][0]["Provider"], "claude");
        assert_eq!(value["Providers"][0]["Usage"]["total_tokens"], 80);
        assert!((value["Providers"][0]["CacheHitRate"].as_f64().unwrap() - 0.25).abs() < 1e-9);
        assert_eq!(value["TopTools"][0]["Tool"], "read");
        assert_eq!(value["TopTools"][0]["Calls"], 7);
        assert_eq!(value["Sessions"][0]["Provider"], "claude");
    }

    #[test]
    fn priced_deepseek_models_never_leak_into_non_deepseek_catalogs() {
        let prices = vec!["deepseek-flash".to_string(), "deepseek-v4-pro".to_string()];
        let claude = available_catalogs_with("claude", Some("claude-sonnet-4-5"), &prices);
        assert!(!claude.is_empty());
        assert!(
            claude
                .iter()
                .all(|model| !model.model_id.contains("deepseek")),
            "Claude catalog must not advertise DeepSeek models: {claude:?}"
        );
        assert!(
            claude
                .iter()
                .any(|model| model.model_id == "claude-sonnet-4-5")
        );
        assert!(claude.iter().any(|model| model.model_id.contains("claude")));

        // DeepSeek keeps the priced defaults.
        let deepseek = available_catalogs_with("deepseek", None, &prices);
        for price in &prices {
            assert!(
                deepseek.iter().any(|model| &model.model_id == price),
                "missing priced DeepSeek model {price}"
            );
        }
        let empty = available_catalogs_with("", None, &prices);
        for price in &prices {
            assert!(empty.iter().any(|model| &model.model_id == price));
        }
    }

    #[tokio::test]
    async fn non_utf8_stdin_emits_parse_error_and_keeps_serving() {
        let server = Server::new(Options::default());
        let (tx, mut rx) = mpsc::unbounded_channel();
        *server
            .inner
            .output
            .write()
            .unwrap_or_else(|err| err.into_inner()) = Some(tx);

        let mut data = vec![0xff, 0xfe, b'\n'];
        data.extend_from_slice(br#"{"jsonrpc":"2.0","id":7,"method":"no/such/method"}"#);
        data.push(b'\n');
        let mut input = tokio::io::BufReader::new(&data[..]);

        let result = server
            .read_loop(&CancellationToken::new(), &mut input)
            .await;
        assert!(result.is_ok(), "a bad byte must not terminate the server");

        let first = rx.recv().await.expect("parse error response");
        assert_eq!(first["error"]["code"], CODE_PARSE_ERROR);
        let second = rx
            .recv()
            .await
            .expect("the server must keep processing later lines");
        assert_eq!(second["error"]["code"], CODE_METHOD_NOT_FOUND);
    }

    #[test]
    fn available_catalogs_include_non_deepseek_provider_models() {
        let claude = available_catalogs("claude");
        assert!(!claude.is_empty());
        assert!(
            claude
                .iter()
                .all(|model| !model.model_id.starts_with("deepseek"))
        );
        assert!(claude.iter().any(|model| model.model_id.contains("claude")));

        let openai = available_catalogs("openai");
        assert!(openai.iter().any(|model| model.model_id.contains("gpt")));

        let openrouter = available_catalogs("openrouter");
        assert!(openrouter.iter().any(|model| model.model_id.contains('/')));

        let with_current = available_catalogs_with(
            "openrouter",
            Some("custom/model"),
            &["custom/model".to_string()],
        );
        assert_eq!(
            with_current
                .iter()
                .filter(|model| model.model_id == "custom/model")
                .count(),
            1
        );

        assert_eq!(
            available_catalogs("deepseek").len(),
            available_models().len()
        );
    }
}
