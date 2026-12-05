//! The sub-agent pool: concurrency limits, registry and lifecycle.
//!
//! Ported from `internal/subagent/manager.go` and `task_tool.go`.
//!
//! A [`Manager`] owns:
//!
//! * a fair semaphore enforcing `max_agents`, so a burst of task calls queues
//!   instead of spawning unbounded parallel agents;
//! * a creation-ordered registry of active agents plus a map of completed
//!   reports (what `/api/agents` and `/api/subagents/transcript` serve);
//! * a recursion cap: `max_depth` is clamped to [`HARD_MAX_DEPTH`] and every
//!   task carries its depth explicitly;
//! * the shared [`Budget`], [`PathLocker`] and [`ApprovalQueue`];
//! * transcript persistence: child transcripts live next to the parent and
//!   each finished run appends a [`SubagentLink`].

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use thiserror::Error;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use tern_config::{Config as AppConfig, DEFAULT_MAX_STEPS};
use tern_permission::{Engine, Mode};
use tern_provider::{Provider, Usage};
use tern_session::{SUB_MARKER, Session, SubagentLink};
use tern_tools::{LspManager, Registry, SandboxPolicy};

use crate::approvals::ApprovalQueue;
use crate::loader::{Loader, LoaderError, TrustCheck};
use crate::locks::PathLocker;
use crate::runner::{CostFn, EventSink, Runner};
use crate::types::{
    AGENT_GENERAL, AgentReport, AgentStatus, Budget, Cancellation, DEFAULT_MAX_AGENTS_LIMIT,
    DEFAULT_MAX_DEPTH, Definition, EVENT_SUBAGENT_END, EVENT_SUBAGENT_START, Event, HARD_MAX_DEPTH,
    STATUS_CANCELLED, STATUS_FAILED, STATUS_LIMIT_REACHED, STATUS_QUEUED, STATUS_RUNNING,
    SteeringQueue, Task, YOLO_STEP_LIMIT,
};

/// Configuration for a [`Manager`].
///
/// Zero values select the documented defaults, exactly like the Go manager.
#[derive(Clone, Default)]
pub struct Config {
    /// Maximum number of concurrently running agents.
    pub max_agents: usize,
    /// Maximum recursion depth (`0` means [`DEFAULT_MAX_DEPTH`]).
    pub max_depth: usize,
    /// Session cost budget in USD (`0` means unlimited).
    pub max_cost_usd: f64,
    /// Step limit forwarded to each agent (`0` means "use the definition").
    pub max_steps: usize,
    /// Default wall-clock timeout for one agent.
    pub default_timeout: Option<Duration>,
    /// Default model for agents without a model override.
    pub model: String,
    /// Default reasoning effort.
    pub reasoning_effort: String,
    /// Workspace root.
    pub work_dir: PathBuf,
    /// Shell override for bash.
    pub shell: Option<String>,
    /// Global config directory holding `agents/*.md`.
    pub global_config_dir: PathBuf,
    /// Model provider.
    pub provider: Option<Arc<dyn Provider>>,
    /// Base tool registry.
    pub registry: Option<Registry>,
    /// Parent permission engine; children are always derived from it.
    pub permission: Option<Engine>,
    /// Parent OS sandbox policy inherited by sub-agent shell commands.
    pub sandbox: SandboxPolicy,
    /// Optional LSP manager used for automatic diagnostics.
    pub lsp: Option<Arc<LspManager>>,
    /// Parent session used for child transcripts and sub-agent links.
    pub session: Option<Arc<Session>>,
    /// Shared cost budget.
    pub budget: Option<Arc<Budget>>,
    /// Shared approval queue.
    pub approvals: Option<Arc<ApprovalQueue>>,
    /// Shared write-lock table.
    pub locker: Option<Arc<PathLocker>>,
    /// Event sink.
    pub emit: Option<EventSink>,
    /// Cost estimator.
    pub cost_fn: Option<CostFn>,
    /// Pre-loaded definitions (bypasses the loader when non-empty).
    pub definitions: Vec<Definition>,
    /// Search backend for `web_search`.
    pub search_backend: String,
    /// Search endpoint for `web_search`.
    pub search_endpoint: String,
    /// Forces every sub-agent into read-only plan mode.
    pub plan_mode: bool,
    /// Optional workspace trust override used by the loader.
    pub trust_check: Option<TrustCheck>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("max_agents", &self.max_agents)
            .field("max_depth", &self.max_depth)
            .field("max_cost_usd", &self.max_cost_usd)
            .field("max_steps", &self.max_steps)
            .field("default_timeout", &self.default_timeout)
            .field("model", &self.model)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("work_dir", &self.work_dir)
            .field("shell", &self.shell)
            .field("global_config_dir", &self.global_config_dir)
            .field("provider", &self.provider.is_some())
            .field("registry", &self.registry.is_some())
            .field(
                "permission_mode",
                &self.permission.as_ref().map(Engine::mode),
            )
            .field("sandbox", &self.sandbox)
            .field("lsp", &self.lsp.is_some())
            .field("session", &self.session.is_some())
            .field("budget", &self.budget.is_some())
            .field("approvals", &self.approvals.is_some())
            .field("locker", &self.locker.is_some())
            .field("emit", &self.emit.is_some())
            .field("cost_fn", &self.cost_fn.is_some())
            .field("definitions", &self.definitions.len())
            .field("search_backend", &self.search_backend)
            .field("search_endpoint", &self.search_endpoint)
            .field("plan_mode", &self.plan_mode)
            .field("trust_check", &self.trust_check.is_some())
            .finish()
    }
}

/// Errors from waiting for the agent pool.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WaitError {
    /// The caller's cancellation token fired before the pool drained.
    #[error("subagent: wait cancelled")]
    Cancelled,
}

/// Lifecycle state of one registered agent.
#[derive(Debug)]
struct AgentRuntime {
    id: String,
    #[allow(dead_code)]
    definition: Definition,
    task: Task,
    cancel: Cancellation,
    status: String,
    step: usize,
    current_tool: String,
    started: DateTime<Utc>,
    report: Option<AgentReport>,
    steer: Arc<SteeringQueue>,
}

#[derive(Debug, Default)]
struct Inner {
    agents: BTreeMap<String, AgentRuntime>,
    order: Vec<String>,
    completed: HashMap<String, AgentReport>,
    seq: u64,
    stopped: bool,
    pending: usize,
}

/// Owns the concurrency pool and the active/completed agent registry.
pub struct Manager {
    cfg: RwLock<Config>,
    budget: Arc<Budget>,
    sem: Arc<Semaphore>,
    locker: Arc<PathLocker>,
    queue: Arc<ApprovalQueue>,
    inner: Mutex<Inner>,
    defs: Mutex<Option<Vec<Definition>>>,
    notify: Notify,
}

impl std::fmt::Debug for Manager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Manager")
            .field("config", &self.config())
            .field("agents", &self.list().len())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn read<T>(rwlock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    rwlock
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write<T>(rwlock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    rwlock
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A validated, registered agent ready to execute.
struct Registration {
    id: String,
    definition: Definition,
    task: Task,
    cancel: Cancellation,
    timeout: Option<Duration>,
    guard: PendingGuard,
}

impl Manager {
    /// Builds a manager from `config`, filling in safe defaults.
    pub fn new(mut config: Config) -> Self {
        if config.max_agents == 0 {
            config.max_agents = DEFAULT_MAX_AGENTS_LIMIT;
        }
        if config.max_depth == 0 {
            config.max_depth = DEFAULT_MAX_DEPTH;
        }
        config.max_depth = config.max_depth.min(HARD_MAX_DEPTH);
        if config.work_dir.as_os_str().is_empty() {
            config.work_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        }

        let budget = match config.budget.clone() {
            Some(budget) => budget,
            None => {
                let budget = Arc::new(Budget::new(config.max_cost_usd));
                if let Some(session) = &config.session
                    && config.max_cost_usd > 0.0
                {
                    let (_, prior_cost) = session.total_usage();
                    budget.add(prior_cost);
                }
                budget
            }
        };
        let locker = config
            .locker
            .clone()
            .unwrap_or_else(|| Arc::new(PathLocker::new()));
        let queue = config
            .approvals
            .clone()
            .unwrap_or_else(|| Arc::new(ApprovalQueue::new()));
        let sem = Arc::new(Semaphore::new(config.max_agents));
        let mut defs = None;
        if !config.definitions.is_empty() {
            defs = Some(clone_definitions(&config.definitions));
        }

        Self {
            cfg: RwLock::new(config),
            budget,
            sem,
            locker,
            queue,
            inner: Mutex::new(Inner::default()),
            defs: Mutex::new(defs),
            notify: Notify::new(),
        }
    }

    /// Builds a manager behind an [`Arc`], ready for [`Manager::spawn`].
    pub fn shared(config: Config) -> Arc<Self> {
        Arc::new(Self::new(config))
    }

    /// Returns the effective configuration.
    pub fn config(&self) -> Config {
        read(&self.cfg).clone()
    }

    /// Updates the provider and optional default model used by newly spawned
    /// agents.
    pub fn set_provider(&self, provider: Option<Arc<dyn Provider>>, model: &str) {
        let mut cfg = write(&self.cfg);
        if let Some(provider) = provider {
            cfg.provider = Some(provider);
        }
        if !model.trim().is_empty() {
            cfg.model = model.trim().to_string();
        }
    }

    /// Updates the parent permission engine inherited by new agents.
    pub fn set_permission(&self, permission: Option<Engine>) {
        let mut cfg = write(&self.cfg);
        cfg.plan_mode = permission
            .as_ref()
            .map(|engine| engine.mode() == Mode::Plan)
            .unwrap_or(false);
        cfg.permission = permission;
    }

    /// Updates the OS sandbox policy inherited by new agents.
    pub fn set_sandbox(&self, sandbox: SandboxPolicy) {
        write(&self.cfg).sandbox = sandbox;
    }

    /// Updates the default model used by new agents.
    pub fn set_model(&self, model: &str) {
        let mut cfg = write(&self.cfg);
        if !model.trim().is_empty() {
            cfg.model = model.trim().to_string();
        }
    }

    /// Updates the default reasoning effort used by new agents.
    pub fn set_reasoning_effort(&self, effort: &str) {
        let mut cfg = write(&self.cfg);
        if !effort.trim().is_empty() {
            cfg.reasoning_effort = effort.trim().to_string();
        }
    }

    /// Returns the shared cost budget.
    pub fn budget(&self) -> Arc<Budget> {
        Arc::clone(&self.budget)
    }

    /// Returns the shared write-lock table.
    pub fn locker(&self) -> Arc<PathLocker> {
        Arc::clone(&self.locker)
    }

    /// Returns the serialized approval queue.
    pub fn approvals(&self) -> Arc<ApprovalQueue> {
        Arc::clone(&self.queue)
    }

    /// Replaces the known agent definitions.
    pub fn set_definitions(&self, definitions: Vec<Definition>) {
        *lock(&self.defs) = Some(clone_definitions(&definitions));
    }

    /// Clears the definition cache so the next lookup re-reads disk.
    pub fn clear_definitions(&self) {
        *lock(&self.defs) = None;
    }

    /// Returns the loaded definitions sorted by name.
    pub fn definitions(&self) -> Result<Vec<Definition>, LoaderError> {
        let cached = lock(&self.defs).clone();
        if let Some(definitions) = cached {
            return Ok(definitions);
        }
        let cfg = self.config();
        let mut loader = Loader::new(&cfg.global_config_dir, &cfg.work_dir);
        if let Some(check) = cfg.trust_check.clone() {
            loader = loader.with_trust_check(check);
        }
        let loaded = loader.load()?;
        let mut cache = lock(&self.defs);
        if cache.is_none() {
            *cache = Some(loaded.clone());
        }
        Ok(cache.clone().unwrap_or(loaded))
    }

    /// Executes one task, waiting for a pool slot when necessary.
    pub async fn run(self: &Arc<Self>, cancel: &CancellationToken, task: Task) -> AgentReport {
        match self.register(cancel, task) {
            Ok(registration) => self.execute(registration).await,
            Err(report) => *report,
        }
    }

    /// Registers a task and runs it on the current Tokio runtime.
    ///
    /// The agent is visible in [`Manager::list`] before this method returns.
    pub fn spawn(
        self: &Arc<Self>,
        cancel: CancellationToken,
        task: Task,
    ) -> JoinHandle<AgentReport> {
        match self.register(&cancel, task) {
            Ok(registration) => {
                let manager = Arc::clone(self);
                tokio::spawn(async move { manager.execute(registration).await })
            }
            Err(report) => tokio::spawn(async move { *report }),
        }
    }

    /// Returns snapshots of every agent in creation order.
    pub fn list(&self) -> Vec<AgentStatus> {
        let inner = lock(&self.inner);
        let mut out = Vec::with_capacity(inner.order.len());
        for id in &inner.order {
            let Some(runtime) = inner.agents.get(id) else {
                continue;
            };
            out.push(AgentStatus {
                id: runtime.id.clone(),
                agent_type: runtime.definition.name.clone(),
                description: runtime.task.description.clone(),
                status: runtime.status.clone(),
                step: runtime.step,
                current_tool: runtime.current_tool.clone(),
                started_at: runtime.started,
                usage: runtime
                    .report
                    .as_ref()
                    .map(|report| report.usage.clone())
                    .unwrap_or_default(),
                cost_usd: runtime
                    .report
                    .as_ref()
                    .map(|report| report.cost_usd)
                    .unwrap_or(0.0),
                error: runtime
                    .report
                    .as_ref()
                    .map(|report| report.error.clone())
                    .unwrap_or_default(),
                summary: runtime
                    .report
                    .as_ref()
                    .map(|report| report.summary.clone())
                    .unwrap_or_default(),
                worktree_path: runtime
                    .report
                    .as_ref()
                    .map(|report| report.worktree_path.clone())
                    .unwrap_or_default(),
            });
        }
        out
    }

    /// Alias for [`Manager::list`].
    pub fn list_statuses(&self) -> Vec<AgentStatus> {
        self.list()
    }

    /// Returns one agent snapshot.
    pub fn get(&self, id: &str) -> Option<AgentStatus> {
        self.list().into_iter().find(|status| status.id == id)
    }

    /// Returns the final report for `id` once it has completed.
    pub fn get_report(&self, id: &str) -> Option<AgentReport> {
        lock(&self.inner).completed.get(id).cloned()
    }

    /// Alias for [`Manager::get_report`].
    pub fn report(&self, id: &str) -> Option<AgentReport> {
        self.get_report(id)
    }

    /// Returns completed reports sorted by agent id.
    pub fn reports(&self) -> Vec<AgentReport> {
        lock(&self.inner).completed.values().cloned().collect()
    }

    /// Returns the child transcript for `id`, when one was persisted.
    pub fn transcript(&self, id: &str) -> Option<Session> {
        let session = read(&self.cfg).session.clone()?;
        let suffix = format!("{SUB_MARKER}{id}");
        session
            .list_children()
            .ok()?
            .into_iter()
            .find(|child| child.id().ends_with(&suffix))
    }

    /// Reports whether `id` is a registered agent that has not finished yet.
    ///
    /// UI callers can use this to decide whether a sub-agent window should
    /// offer direct steering.
    pub fn is_active(&self, id: &str) -> bool {
        lock(&self.inner)
            .agents
            .get(id)
            .is_some_and(|runtime| runtime.report.is_none())
    }

    /// Queues a direct steering instruction for a running sub-agent.
    ///
    /// The runner drains the queue before its next model step (which includes
    /// the moment right after the current tool call), appends
    /// `[User steering]: <message>` to the child conversation, persists it to
    /// the child session when attached, and emits a `subagent_step` event with
    /// `Steering: ...` as the detail.
    ///
    /// Returns `false` when the message is empty after trimming, the agent id
    /// is unknown, or the agent has already finished.
    pub fn steer(&self, agent_id: &str, message: &str) -> bool {
        let message = message.trim();
        if message.is_empty() {
            return false;
        }
        let inner = lock(&self.inner);
        let Some(runtime) = inner.agents.get(agent_id) else {
            return false;
        };
        if runtime.report.is_some() {
            return false;
        }
        runtime.steer.push(message)
    }

    /// Alias for [`Manager::steer`], suitable for UI message senders.
    pub fn send_message(&self, agent_id: &str, message: &str) -> bool {
        self.steer(agent_id, message)
    }

    /// Cancels only the named agent.
    ///
    /// The parent turn and all other agents continue unaffected.
    pub fn cancel_one(&self, id: &str) -> bool {
        let inner = lock(&self.inner);
        match inner.agents.get(id) {
            Some(runtime) if runtime.report.is_none() => {
                runtime.cancel.cancel();
                true
            }
            _ => false,
        }
    }

    /// Cancels every active agent and prevents new work from starting.
    pub fn cancel_all(&self) -> usize {
        let mut inner = lock(&self.inner);
        inner.stopped = true;
        let mut cancelled = 0;
        for runtime in inner.agents.values() {
            if runtime.report.is_none() {
                runtime.cancel.cancel();
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Waits until every currently registered agent has finished.
    pub async fn wait(&self) {
        loop {
            // Register interest before checking `pending` so a `notify_waiters`
            // that fires between the check and the await is not lost.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if lock(&self.inner).pending == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Waits for the pool or until `cancel` fires.
    pub async fn wait_context(&self, cancel: &CancellationToken) -> Result<(), WaitError> {
        tokio::select! {
            _ = self.wait() => Ok(()),
            _ = cancel.cancelled() => Err(WaitError::Cancelled),
        }
    }

    /// Cancels every agent, waits for them and refuses new work.
    pub async fn shutdown(&self) {
        self.cancel_all();
        self.wait().await;
    }

    fn register(
        self: &Arc<Self>,
        parent: &CancellationToken,
        task: Task,
    ) -> Result<Registration, Box<AgentReport>> {
        let definitions = match self.definitions() {
            Ok(definitions) => definitions,
            Err(err) => {
                return Err(Box::new(failed_report(
                    "",
                    &task,
                    format!("load agent definitions: {err}"),
                )));
            }
        };

        let mut task = task;
        let name = if task.agent.trim().is_empty() {
            AGENT_GENERAL.to_string()
        } else {
            task.agent.trim().to_string()
        };
        task.agent = name.clone();
        let Some(definition) = find_definition(&definitions, &name) else {
            return Err(Box::new(failed_report(
                "",
                &task,
                format!("unknown agent type {name:?}"),
            )));
        };
        let definition = apply_task_overrides(definition, &task);

        let cfg = self.config();
        if task.depth >= cfg.max_depth {
            return Err(Box::new(failed_report(
                "",
                &task,
                format!("maximum sub-agent depth of {} reached", cfg.max_depth),
            )));
        }

        let mut inner = lock(&self.inner);
        if inner.stopped {
            return Err(Box::new(cancelled_report(
                "",
                &task,
                "manager has been cancelled",
            )));
        }
        inner.seq += 1;
        let id = format!("agent-{}", inner.seq);
        let cancel = Cancellation::child_of(parent);
        let timeout = task.timeout.or(cfg.default_timeout);
        if task.timeout.is_none() {
            task.timeout = timeout;
        }
        inner.agents.insert(
            id.clone(),
            AgentRuntime {
                id: id.clone(),
                definition: definition.clone(),
                task: task.clone(),
                cancel: cancel.clone(),
                status: STATUS_QUEUED.to_string(),
                step: 0,
                current_tool: String::new(),
                started: Utc::now(),
                report: None,
                steer: Arc::new(SteeringQueue::new()),
            },
        );
        inner.order.push(id.clone());
        inner.pending += 1;
        drop(inner);
        // The guard releases the pending slot even if `execute` panics or the
        // spawned task is aborted before `finish` runs.
        let guard = PendingGuard::new(Arc::clone(self));

        let mut event = Event::new(EVENT_SUBAGENT_START, &id)
            .with_status(STATUS_QUEUED)
            .with_agent_type(&definition.name)
            .with_description(&task.description);
        event.parent_tool_call_id = task.parent_tool_call_id.clone();
        self.emit(event);

        Ok(Registration {
            id,
            definition,
            task,
            cancel,
            timeout,
            guard,
        })
    }

    async fn execute(self: &Arc<Self>, registration: Registration) -> AgentReport {
        let Registration {
            id,
            definition,
            mut task,
            cancel,
            timeout,
            mut guard,
        } = registration;

        let permit = {
            let sem = Arc::clone(&self.sem);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return self.finish(
                        &id,
                        &definition,
                        &task,
                        &cancel,
                        &mut guard,
                        cancellation_report(&id, &task, &cancel),
                    );
                }
                permit = sem.acquire_owned() => permit,
            }
        };
        // The permit is held until this function returns, so the end event is
        // always emitted before the queued agent takes the slot.
        let _permit: OwnedSemaphorePermit = match permit {
            Ok(permit) => permit,
            Err(_) => {
                return self.finish(
                    &id,
                    &definition,
                    &task,
                    &cancel,
                    &mut guard,
                    cancelled_report(&id, &task, "manager has been cancelled"),
                );
            }
        };

        if cancel.is_cancelled() {
            return self.finish(
                &id,
                &definition,
                &task,
                &cancel,
                &mut guard,
                cancellation_report(&id, &task, &cancel),
            );
        }

        {
            let mut inner = lock(&self.inner);
            if let Some(runtime) = inner.agents.get_mut(&id) {
                runtime.status = STATUS_RUNNING.to_string();
                runtime.started = Utc::now();
            }
        }
        let mut event = Event::new(EVENT_SUBAGENT_START, &id)
            .with_status(STATUS_RUNNING)
            .with_agent_type(&definition.name)
            .with_description(&task.description);
        event.parent_tool_call_id = task.parent_tool_call_id.clone();
        self.emit(event);

        if self.budget.exceeded() {
            return self.finish(
                &id,
                &definition,
                &task,
                &cancel,
                &mut guard,
                limit_report(&id, &task, "session cost budget reached"),
            );
        }

        let cfg = self.config();

        // `isolation: "worktree"` gives the agent its own git worktree so its
        // edits can never touch the parent checkout. The worktree is inspected
        // and either cleaned up or retained after the run.
        let mut worktree = if task.isolation.trim().eq_ignore_ascii_case("worktree") {
            let source = if task.work_dir.trim().is_empty() {
                cfg.work_dir.clone()
            } else {
                PathBuf::from(task.work_dir.trim())
            };
            match Worktree::prepare(&source, &id) {
                Ok(worktree) => {
                    task.work_dir = worktree.path.to_string_lossy().into_owned();
                    Some(worktree)
                }
                Err(err) => {
                    return self.finish(
                        &id,
                        &definition,
                        &task,
                        &cancel,
                        &mut guard,
                        failed_report(&id, &task, format!("worktree isolation failed: {err}")),
                    );
                }
            }
        } else {
            None
        };

        let force_read_only = cfg.plan_mode
            || definition.read_only
            || cfg
                .permission
                .as_ref()
                .map(|engine| engine.mode() == Mode::Plan)
                .unwrap_or(false);
        let mut override_mode = definition.permission.trim().to_string();
        if !task.approval_mode.trim().is_empty() {
            override_mode = task.approval_mode.trim().to_string();
        }
        let mut child_permission = cfg.permission.clone().map(|engine| {
            engine.derive_child(
                if override_mode.is_empty() {
                    None
                } else {
                    Some(override_mode.as_str())
                },
                force_read_only,
            )
        });
        if let Some(worktree) = &worktree {
            child_permission =
                child_permission.map(|engine| engine.with_work_dir(worktree.path.clone()));
        }

        let mut max_steps = cfg.max_steps;
        if task.max_steps > 0 {
            max_steps = task.max_steps;
        } else if child_permission
            .as_ref()
            .map(|engine| engine.mode() == Mode::Yolo)
            .unwrap_or(false)
            && (max_steps == 0 || max_steps == DEFAULT_MAX_STEPS as usize)
        {
            max_steps = YOLO_STEP_LIMIT;
        }

        let mut model = task.model.trim().to_string();
        if model.is_empty() {
            model = definition.model.trim().to_string();
        }
        if model.is_empty() {
            model = cfg.model.trim().to_string();
        }

        let effective_sandbox = effective_sandbox(child_permission.as_ref(), cfg.sandbox);

        let mut runner = Runner::new(&id, definition.clone(), task.clone());
        runner.provider = cfg.provider.clone();
        runner.registry = cfg.registry.clone();
        runner.permission = child_permission;
        runner.sandbox = effective_sandbox;
        runner.lsp = cfg.lsp.clone();
        runner.session = cfg.session.clone();
        runner.parent_tool_call_id = task.parent_tool_call_id.clone();
        runner.work_dir = worktree
            .as_ref()
            .map(|worktree| worktree.path.clone())
            .unwrap_or_else(|| cfg.work_dir.clone());
        runner.steer = self.steering_queue(&id);
        runner.shell = cfg.shell.clone();
        runner.search_backend = cfg.search_backend.clone();
        runner.search_endpoint = cfg.search_endpoint.clone();
        runner.approvals = Some(Arc::clone(&self.queue));
        runner.locker = Some(Arc::clone(&self.locker));
        runner.budget = Some(Arc::clone(&self.budget));
        runner.max_steps = max_steps;
        runner.reasoning_effort = cfg.reasoning_effort.clone();
        runner.cost_fn = cfg.cost_fn.clone().or_else(|| Some(default_cost_fn()));
        if !model.is_empty() {
            runner.task.model = model;
        }

        let manager = Arc::clone(self);
        let event_id = id.clone();
        let parent_tool_call_id = task.parent_tool_call_id.clone();
        runner.emit = Some(Arc::new(move |mut event: Event| {
            event.parent_tool_call_id = parent_tool_call_id.clone();
            manager.update_runtime(&event_id, &event);
            manager.emit(event);
        }));

        let status_manager = Arc::clone(self);
        let status_id = id.clone();
        runner.on_status = Some(Arc::new(move |status: &str, current_tool: &str| {
            status_manager.set_runtime_status(&status_id, status, current_tool);
        }));

        let mut report = Arc::new(runner).run(cancel.clone(), timeout).await;
        if let Some(worktree) = &mut worktree {
            self.finalize_worktree(worktree, &mut report);
        }
        self.finish(&id, &definition, &task, &cancel, &mut guard, report)
    }

    /// Returns the shared steering queue for an active agent.
    fn steering_queue(&self, id: &str) -> Option<Arc<SteeringQueue>> {
        lock(&self.inner)
            .agents
            .get(id)
            .map(|runtime| Arc::clone(&runtime.steer))
    }

    /// Cleans up a clean worktree, or keeps a dirty one and records its path
    /// and changed files on the report.
    fn finalize_worktree(&self, worktree: &mut Worktree, report: &mut AgentReport) {
        match worktree.changes() {
            Ok(changes) if changes.trim().is_empty() => {
                worktree.remove();
                worktree.retained = true;
            }
            Ok(changes) => {
                worktree.retained = true;
                report.worktree_path = worktree.path.display().to_string();
                report.summary.push_str(&format!(
                    "\n\n[Worktree changes in {}]\n{}",
                    report.worktree_path,
                    changes.trim_end()
                ));
                let mut changed = report.files_changed.clone();
                for line in changes.lines() {
                    if let Some(path) = line.get(3..).map(str::trim)
                        && !path.is_empty()
                    {
                        changed.push(path.to_string());
                    }
                }
                report.files_changed = crate::runner::unique_sorted(changed);
            }
            Err(err) => {
                worktree.retained = true;
                report.worktree_path = worktree.path.display().to_string();
                if report.error.is_empty() {
                    report.error = format!("worktree status failed: {err}");
                }
                report.summary.push_str(&format!(
                    "\n\n[Worktree retained at {}: could not inspect changes: {err}]",
                    report.worktree_path
                ));
            }
        }
    }

    fn finish(
        &self,
        id: &str,
        definition: &Definition,
        task: &Task,
        cancel: &Cancellation,
        guard: &mut PendingGuard,
        mut report: AgentReport,
    ) -> AgentReport {
        report.agent_id = id.to_string();
        report.agent_type = definition.name.clone();
        if report.description.is_empty() {
            report.description = task.description.clone();
        }
        cancel.cancel();
        {
            let mut inner = lock(&self.inner);
            if let Some(runtime) = inner.agents.get_mut(id) {
                runtime.status = report.status.clone();
                runtime.report = Some(report.clone());
            }
            inner.completed.insert(id.to_string(), report.clone());
        }
        // Release the pending slot exactly once; the guard's `Drop` is a no-op
        // after this point.
        guard.release();
        self.record_link(task, &report);

        let mut event = Event::new(EVENT_SUBAGENT_END, id)
            .with_status(&report.status)
            .with_agent_type(&definition.name)
            .with_description(&task.description);
        event.parent_tool_call_id = task.parent_tool_call_id.clone();
        event.step = report.steps;
        event.usage = report.usage.clone();
        event.cost_usd = report.cost_usd;
        event.elapsed = report.duration;
        event.summary = report.summary.clone();
        event.detail = report.error.clone();
        self.emit(event);
        // Wake every waiter (`wait`, `shutdown`, timeouts), not just one.
        self.notify.notify_waiters();
        report
    }

    fn update_runtime(&self, id: &str, event: &Event) {
        let mut inner = lock(&self.inner);
        let Some(runtime) = inner.agents.get_mut(id) else {
            return;
        };
        if !event.status.is_empty() {
            runtime.status = event.status.clone();
        }
        if event.step > 0 {
            runtime.step = event.step;
        }
        if !event.current_tool.is_empty() {
            runtime.current_tool = event.current_tool.clone();
        }
    }

    fn set_runtime_status(&self, id: &str, status: &str, current_tool: &str) {
        let mut inner = lock(&self.inner);
        let Some(runtime) = inner.agents.get_mut(id) else {
            return;
        };
        runtime.status = status.to_string();
        runtime.current_tool = current_tool.to_string();
    }

    fn emit(&self, event: Event) {
        let sink = read(&self.cfg).emit.clone();
        if let Some(sink) = sink {
            sink(event);
        }
    }

    fn record_link(&self, task: &Task, report: &AgentReport) {
        let session = read(&self.cfg).session.clone();
        let Some(session) = session else {
            return;
        };
        let _ = session.append_subagent_link(SubagentLink {
            parent_tool_call_id: task.parent_tool_call_id.clone(),
            agent_id: report.agent_id.clone(),
            agent_type: report.agent_type.clone(),
            description: report.description.clone(),
            status: report.status.clone(),
            summary: report.summary.clone(),
            usage: report.usage.clone(),
            cost_usd: report.cost_usd,
            duration_ms: i64::try_from(report.duration.as_millis()).unwrap_or(i64::MAX),
        });
    }
}

/// Releases one slot of `Manager::pending`, even on panic or abort.
struct PendingGuard {
    manager: Arc<Manager>,
    armed: bool,
}

impl PendingGuard {
    fn new(manager: Arc<Manager>) -> Self {
        Self {
            manager,
            armed: true,
        }
    }

    /// Releases the slot and disarms the guard.
    fn release(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        {
            let mut inner = lock(&self.manager.inner);
            inner.pending = inner.pending.saturating_sub(1);
        }
        self.manager.notify.notify_waiters();
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// A temporary git worktree created for one sub-agent run.
#[derive(Debug)]
struct Worktree {
    repo_root: PathBuf,
    path: PathBuf,
    /// Set once the worktree has been removed or deliberately retained.
    retained: bool,
}

impl Drop for Worktree {
    fn drop(&mut self) {
        if !self.retained {
            self.remove();
        }
    }
}

impl Worktree {
    /// Verifies `work_dir` is inside a git repository and creates a detached
    /// worktree at `<temp_dir>/tern-wt-<agent_id>` from `HEAD`.
    fn prepare(work_dir: &Path, agent_id: &str) -> Result<Self, String> {
        let repo_root = git_output(
            work_dir,
            &[OsStr::new("rev-parse"), OsStr::new("--show-toplevel")],
        )
        .map_err(|err| {
            format!(
                "{} is not inside a git repository (git rev-parse --show-toplevel failed: {})",
                work_dir.display(),
                if err.is_empty() {
                    "not a git repository"
                } else {
                    err.as_str()
                }
            )
        })?;
        if repo_root.trim().is_empty() {
            return Err(format!(
                "{} is not inside a git repository",
                work_dir.display()
            ));
        }
        let repo_root = PathBuf::from(repo_root.trim());
        // Agent ids are only unique within one manager. Add the process id and
        // a process-wide sequence so concurrent managers (and stale leftovers
        // from earlier processes) never collide on a worktree path.
        static WORKTREE_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = WORKTREE_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("tern-wt-{agent_id}-{}-{seq}", std::process::id()));
        if path.exists() {
            let _ = std::fs::remove_dir_all(&path);
        }
        git_output(
            &repo_root,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                path.as_os_str(),
                OsStr::new("HEAD"),
            ],
        )
        .map_err(|err| format!("could not create worktree at {}: {err}", path.display()))?;
        Ok(Self {
            repo_root,
            path,
            retained: false,
        })
    }

    /// Returns `git status --porcelain` for the worktree.
    fn changes(&self) -> Result<String, String> {
        git_output(
            &self.path,
            &[OsStr::new("status"), OsStr::new("--porcelain")],
        )
    }

    /// Removes the worktree from git and deletes its directory.
    fn remove(&self) {
        let _ = git_output(
            &self.repo_root,
            &[
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--force"),
                self.path.as_os_str(),
            ],
        );
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Runs `git -C dir args...`, returning trimmed stdout on success.
fn git_output(dir: &Path, args: &[&OsStr]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|err| format!("failed to run git: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Err(if stderr.is_empty() { stdout } else { stderr });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Resolves the sandbox inherited by a child runner.
///
/// Super-yolo deliberately bypasses OS sandboxing, so the parent policy is
/// ignored whenever the effective permission engine has super-yolo active.
fn effective_sandbox(permission: Option<&Engine>, sandbox: SandboxPolicy) -> SandboxPolicy {
    if permission.map(Engine::is_super_yolo).unwrap_or(false) {
        SandboxPolicy::disabled()
    } else {
        sandbox
    }
}

/// Builds the default cost estimator from the built-in pricing table.
pub fn default_cost_fn() -> CostFn {
    let pricing = AppConfig::default();
    Arc::new(move |model: &str, usage: &Usage| {
        let mut miss = usage.prompt_cache_miss_tokens;
        if miss == 0 && usage.prompt_cache_hit_tokens == 0 {
            miss = usage.prompt_tokens;
        }
        pricing.estimate_cost(
            model,
            usage.prompt_cache_hit_tokens as u64,
            miss as u64,
            usage.completion_tokens as u64,
            Utc::now(),
        )
    })
}

/// Finds a definition by name, returning a copy.
pub fn find_definition(definitions: &[Definition], name: &str) -> Option<Definition> {
    definitions
        .iter()
        .find(|definition| definition.name == name)
        .cloned()
}

/// Applies per-task model, step and tool overrides to a definition.
pub fn apply_task_overrides(mut definition: Definition, task: &Task) -> Definition {
    if !task.model.trim().is_empty() {
        definition.model = task.model.trim().to_string();
    }
    if task.max_steps > 0 {
        definition.max_steps = task.max_steps;
    }
    if !task.tools.is_empty() {
        let allowed: Vec<String> = task
            .tools
            .iter()
            .map(|tool| tool.trim().to_string())
            .collect();
        definition.tools.retain(|tool| allowed.contains(tool));
    }
    definition.tools.sort();
    definition
}

/// Clones and sorts a definition list by name.
pub fn clone_definitions(definitions: &[Definition]) -> Vec<Definition> {
    let mut out: Vec<Definition> = definitions.to_vec();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Builds a failed report for a task that never started.
pub fn failed_report(id: &str, task: &Task, message: impl Into<String>) -> AgentReport {
    let message = message.into();
    AgentReport {
        agent_id: id.to_string(),
        agent_type: task.agent.clone(),
        description: task.description.clone(),
        status: STATUS_FAILED.to_string(),
        summary: format!("Sub-agent failed: {message}"),
        error: message,
        ..AgentReport::default()
    }
}

/// Builds a cancelled report for a task that never started.
pub fn cancelled_report(id: &str, task: &Task, message: impl Into<String>) -> AgentReport {
    let message = message.into();
    let message = if message.trim().is_empty() {
        "sub-agent cancelled".to_string()
    } else {
        message
    };
    AgentReport {
        agent_id: id.to_string(),
        agent_type: task.agent.clone(),
        description: task.description.clone(),
        status: STATUS_CANCELLED.to_string(),
        summary: format!("Sub-agent cancelled: {message}"),
        error: message,
        ..AgentReport::default()
    }
}

/// Builds a limit report for a task that never started.
pub fn limit_report(id: &str, task: &Task, message: impl Into<String>) -> AgentReport {
    let message = message.into();
    AgentReport {
        agent_id: id.to_string(),
        agent_type: task.agent.clone(),
        description: task.description.clone(),
        status: STATUS_LIMIT_REACHED.to_string(),
        summary: format!("Sub-agent stopped early: {message}"),
        error: message,
        ..AgentReport::default()
    }
}

fn cancellation_report(id: &str, task: &Task, cancel: &Cancellation) -> AgentReport {
    if cancel.timed_out() {
        limit_report(id, task, "sub-agent timed out: deadline elapsed")
    } else {
        cancelled_report(id, task, "sub-agent cancelled")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AGENT_EXPLORE;

    fn config(work_dir: &std::path::Path) -> Config {
        Config {
            work_dir: work_dir.to_path_buf(),
            ..Config::default()
        }
    }

    #[test]
    fn defaults_and_hard_depth_cap() {
        let dir = tempfile::TempDir::new().unwrap();
        let manager = Manager::new(config(dir.path()));
        let cfg = manager.config();
        assert_eq!(cfg.max_agents, DEFAULT_MAX_AGENTS_LIMIT);
        assert_eq!(cfg.max_depth, DEFAULT_MAX_DEPTH);

        let manager = Manager::new(Config {
            max_depth: 99,
            ..config(dir.path())
        });
        assert_eq!(manager.config().max_depth, HARD_MAX_DEPTH);
    }

    #[test]
    fn clone_definitions_sorts_and_apply_overrides_filters_tools() {
        let definitions = clone_definitions(&crate::types::builtin_definitions());
        let names: Vec<&str> = definitions.iter().map(|def| def.name.as_str()).collect();
        assert_eq!(names, vec!["explore", "general", "research", "review"]);

        let mut definition = find_definition(&definitions, AGENT_EXPLORE).unwrap();
        definition.tools = vec!["read".into(), "grep".into(), "bash".into()];
        let task = Task {
            model: " custom-model ".into(),
            max_steps: 3,
            tools: vec!["read".into(), "bash".into()],
            ..Task::default()
        };
        let definition = apply_task_overrides(definition, &task);
        assert_eq!(definition.model, "custom-model");
        assert_eq!(definition.max_steps, 3);
        assert_eq!(definition.tools, vec!["bash", "read"]);
    }

    #[tokio::test]
    async fn unknown_agent_and_depth_cap_fail_cleanly() {
        let dir = tempfile::TempDir::new().unwrap();
        let manager = Manager::shared(Config {
            max_depth: 1,
            ..config(dir.path())
        });
        let cancel = CancellationToken::new();
        let report = manager
            .run(
                &cancel,
                Task::new("nested", "x", AGENT_EXPLORE).with_depth(1),
            )
            .await;
        assert_eq!(report.status, STATUS_FAILED);
        assert!(report.error.contains("depth"), "{}", report.error);

        let report = manager
            .run(&cancel, Task::new("unknown", "x", "nope"))
            .await;
        assert_eq!(report.status, STATUS_FAILED);
        assert!(
            report.error.contains("unknown agent type"),
            "{}",
            report.error
        );
    }

    #[tokio::test]
    async fn cancel_all_refuses_late_work() {
        let dir = tempfile::TempDir::new().unwrap();
        let manager = Manager::shared(config(dir.path()));
        assert_eq!(manager.cancel_all(), 0);
        let cancel = CancellationToken::new();
        let report = manager
            .run(&cancel, Task::new("late", "x", AGENT_EXPLORE))
            .await;
        assert_eq!(report.status, STATUS_CANCELLED);
        assert!(report.summary.contains("manager has been cancelled"));
        manager.wait().await;
    }

    #[test]
    fn definitions_cache_and_clear() {
        let dir = tempfile::TempDir::new().unwrap();
        let manager = Manager::new(config(dir.path()));
        manager.set_definitions(crate::types::builtin_definitions());
        assert_eq!(manager.definitions().unwrap().len(), 4);
        manager.clear_definitions();
        assert!(manager.list().is_empty());
        assert!(manager.get_report("agent-1").is_none());
        assert!(manager.reports().is_empty());
    }

    #[test]
    fn set_sandbox_and_super_yolo_override() {
        let dir = tempfile::TempDir::new().unwrap();
        let manager = Manager::new(config(dir.path()));
        assert_eq!(manager.config().sandbox, SandboxPolicy::default());

        let policy = SandboxPolicy::enabled(false);
        manager.set_sandbox(policy);
        assert_eq!(manager.config().sandbox, policy);
        assert_eq!(effective_sandbox(None, policy), policy);

        let engine = Engine::default();
        assert_eq!(effective_sandbox(Some(&engine), policy), policy);

        engine.set_super_yolo(true);
        assert_eq!(
            effective_sandbox(Some(&engine), manager.config().sandbox),
            SandboxPolicy::disabled()
        );
        // Only the effective child policy is disabled; the manager keeps the
        // configured policy for later non-super-yolo children.
        assert_eq!(manager.config().sandbox, policy);
    }

    #[test]
    fn worktree_drop_removes_unretained_directory() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("worktree");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("file.txt"), "dirty").unwrap();
        let worktree = Worktree {
            repo_root: dir.path().to_path_buf(),
            path: path.clone(),
            retained: false,
        };
        drop(worktree);
        assert!(
            !path.exists(),
            "an unretained worktree must be removed on drop"
        );
    }

    #[test]
    fn retained_worktree_survives_drop() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("worktree");
        std::fs::create_dir_all(&path).unwrap();
        let worktree = Worktree {
            repo_root: dir.path().to_path_buf(),
            path: path.clone(),
            retained: true,
        };
        drop(worktree);
        assert!(path.exists(), "retained worktrees must not be deleted");
    }

    #[tokio::test]
    async fn finish_wakes_every_concurrent_waiter() {
        let dir = tempfile::TempDir::new().unwrap();
        let manager = Manager::shared(config(dir.path()));
        lock(&manager.inner).pending = 1;
        let mut guard = PendingGuard::new(Arc::clone(&manager));

        let w1 = {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move { manager.wait().await })
        };
        let w2 = {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move { manager.wait().await })
        };
        // Give both waiters a chance to park on `notified()`.
        tokio::task::yield_now().await;

        let definition =
            find_definition(&crate::types::builtin_definitions(), AGENT_EXPLORE).unwrap();
        let task = Task::new("waiter test", "x", AGENT_EXPLORE);
        manager.finish(
            "agent-1",
            &definition,
            &task,
            &Cancellation::new(),
            &mut guard,
            AgentReport::default(),
        );

        tokio::time::timeout(Duration::from_secs(2), async {
            w1.await.unwrap();
            w2.await.unwrap();
        })
        .await
        .expect("both waiters must wake after finish");
        assert_eq!(lock(&manager.inner).pending, 0);
    }

    #[test]
    fn cost_fn_reads_pricing_table() {
        let usage = Usage {
            prompt_cache_hit_tokens: 1_000_000,
            prompt_cache_miss_tokens: 1_000_000,
            completion_tokens: 1_000_000,
            ..Usage::default()
        };
        assert!(default_cost_fn()("deepseek-flash", &usage) > 0.0);
        assert_eq!(default_cost_fn()("unknown-model", &usage), 0.0);
    }
}
