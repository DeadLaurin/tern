//! The isolated child agent loop.
//!
//! Ported from `internal/subagent/runner.go`.
//!
//! A [`Runner`] executes exactly one [`Task`] with:
//!
//! * **derived permissions** — the child engine comes from
//!   [`Engine::derive_child`], so a task can only ever *restrict* the parent's
//!   mode, never escalate it;
//! * **budget tracking** — every turn adds to the shared [`Budget`];
//! * **depth limits** — enforced by the manager before a runner starts;
//! * **transcript persistence** — the child conversation is mirrored into a
//!   `tern-session` child transcript;
//! * **write isolation** — mutating tools take a cooperative path lock, and
//!   isolated tasks run against a [`Workcopy`];
//! * **event emission** — steps, deltas, approvals and the final report.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use tern_permission::{CheckRequest, Engine, Mode, is_read_only_bash_command, unified_diff};
use tern_provider::{
    ChatRequest, DEFAULT_CONTEXT_WINDOW, EventStream, Message, Provider, Role, StreamEvent,
    ToolCall, Usage, prepare_messages_for_request,
};
use tern_session::{ChildSpec, Session};
use tern_tools::{
    DEFAULT_OUTPUT_CAP, LspManager, Registry, SandboxPolicy, TOOL_BASH, Tool, ToolContext,
    ToolError, ToolResult, truncate_once,
};

use crate::approvals::{ApprovalError, ApprovalQueue, ApprovalRequest};
use crate::locks::{PathLocker, Workcopy};
use crate::task_tool::{ParentContext, with_parent_context};
use crate::tools_web::{TOOL_WEB_FETCH, TOOL_WEB_SEARCH, WebFetchTool, WebSearchTool};
use crate::types::{
    AgentReport, Budget, Cancellation, Definition, EVENT_SUBAGENT_APPROVAL, EVENT_SUBAGENT_DELTA,
    EVENT_SUBAGENT_STEP, Event, STATUS_CANCELLED, STATUS_DONE, STATUS_FAILED, STATUS_LIMIT_REACHED,
    STATUS_RUNNING, STATUS_WAITING_APPROVAL, SteeringQueue, Task,
};

/// Estimates the USD cost of one turn.
pub type CostFn = Arc<dyn Fn(&str, &Usage) -> f64 + Send + Sync>;
/// Receives live [`Event`]s.
pub type EventSink = Arc<dyn Fn(Event) + Send + Sync>;
/// Receives `(status, current_tool)` transitions.
pub type StatusSink = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Executes one sub-agent definition.
///
/// Every field is public so embedders and tests can assemble a runner without a
/// manager. Production code normally lets
/// [`Manager`](crate::Manager) build it.
#[derive(Clone)]
pub struct Runner {
    /// Agent identifier.
    pub id: String,
    /// Agent type being executed.
    pub definition: Definition,
    /// The delegated task.
    pub task: Task,
    /// Model provider.
    pub provider: Option<Arc<dyn Provider>>,
    /// Base tool registry (built-ins plus embedder tools).
    pub registry: Option<Registry>,
    /// Derived permission engine for this agent.
    pub permission: Option<Engine>,
    /// OS sandbox policy applied to shell commands.
    pub sandbox: SandboxPolicy,
    /// Optional LSP manager used for automatic diagnostics.
    pub lsp: Option<Arc<LspManager>>,
    /// Parent session used to persist the child transcript.
    pub session: Option<Arc<Session>>,
    /// Parent tool call that spawned this agent.
    pub parent_tool_call_id: String,
    /// Default workspace.
    pub work_dir: PathBuf,
    /// Shell override for the bash tool.
    pub shell: Option<String>,
    /// Search backend for `web_search`.
    pub search_backend: String,
    /// Search endpoint for `web_search`.
    pub search_endpoint: String,
    /// Serialized approval queue.
    pub approvals: Option<Arc<ApprovalQueue>>,
    /// Shared write-lock table.
    pub locker: Option<Arc<PathLocker>>,
    /// Shared cost budget.
    pub budget: Option<Arc<Budget>>,
    /// Step limit (`0` falls back to the definition, then 50).
    pub max_steps: usize,
    /// Context token limit (`0` uses the provider's model info).
    pub max_context_tokens: usize,
    /// Reasoning effort forwarded to the provider.
    pub reasoning_effort: String,
    /// Cost estimator.
    pub cost_fn: Option<CostFn>,
    /// Event sink.
    pub emit: Option<EventSink>,
    /// Status sink.
    pub on_status: Option<StatusSink>,
    /// Optional steering queue fed by [`Manager::steer`](crate::Manager::steer).
    pub steer: Option<Arc<SteeringQueue>>,
}

impl std::fmt::Debug for Runner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runner")
            .field("id", &self.id)
            .field("definition", &self.definition.name)
            .field("task", &self.task.description)
            .field("work_dir", &self.work_dir)
            .finish_non_exhaustive()
    }
}

impl Runner {
    /// Builds a runner for one task with no provider or registry attached.
    pub fn new(id: impl Into<String>, definition: Definition, task: Task) -> Self {
        Self {
            id: id.into(),
            definition,
            task,
            provider: None,
            registry: None,
            permission: None,
            sandbox: SandboxPolicy::default(),
            lsp: None,
            session: None,
            parent_tool_call_id: String::new(),
            work_dir: PathBuf::new(),
            shell: None,
            search_backend: String::new(),
            search_endpoint: String::new(),
            approvals: None,
            locker: None,
            budget: None,
            max_steps: 0,
            max_context_tokens: 0,
            reasoning_effort: String::new(),
            cost_fn: None,
            emit: None,
            on_status: None,
            steer: None,
        }
    }

    /// Executes the agent and always returns a structured report.
    ///
    /// The work runs on a child task so a panicking tool or provider cannot
    /// take down the parent turn; the panic is converted into a failed report.
    pub async fn run(
        self: Arc<Self>,
        cancel: Cancellation,
        timeout: Option<Duration>,
    ) -> AgentReport {
        let agent_id = self.id.clone();
        let agent_type = self.definition.name.clone();
        let description = self.task.description.clone();
        let runner = Arc::clone(&self);
        let task = tokio::spawn(async move {
            let start = Instant::now();
            let timer = timeout.map(|limit| {
                let cancel = cancel.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(limit).await;
                    cancel.cancel_timeout();
                })
            });
            let report = runner.run_inner(&cancel, start).await;
            if let Some(timer) = timer {
                timer.abort();
            }
            report
        });

        match task.await {
            Ok(report) => report,
            Err(err) => {
                let detail = if err.is_panic() {
                    format!("panic: {}", panic_message(err))
                } else {
                    "sub-agent task aborted".to_string()
                };
                AgentReport {
                    agent_id,
                    agent_type,
                    description,
                    status: STATUS_FAILED.to_string(),
                    summary: format!("Sub-agent crashed: {detail}"),
                    error: detail,
                    ..AgentReport::default()
                }
            }
        }
    }

    /// Returns the tool registry this runner would use.
    pub fn effective_registry(&self) -> Registry {
        self.build_registry()
    }

    /// Resolves the sandbox for this runner's shell commands.
    ///
    /// Super-yolo deliberately bypasses OS sandboxing, even when the caller
    /// configured a policy.
    fn effective_sandbox(&self) -> SandboxPolicy {
        if self
            .permission
            .as_ref()
            .map(Engine::is_super_yolo)
            .unwrap_or(false)
        {
            SandboxPolicy::disabled()
        } else {
            self.sandbox
        }
    }

    async fn run_inner(&self, cancel: &Cancellation, start: Instant) -> AgentReport {
        let mut report = AgentReport::new(
            &self.id,
            &self.definition.name,
            &self.task.description,
            STATUS_RUNNING,
        );
        report.files_read = Vec::new();
        report.files_changed = Vec::new();

        let mut steps = 0usize;
        let mut usage = Usage::default();
        let mut cost = 0.0f64;
        let mut status = STATUS_RUNNING.to_string();
        let mut limit_reason = String::new();
        let mut failure = String::new();
        let mut last_text = String::new();
        let mut files_read: Vec<String> = Vec::new();
        let mut files_changed: Vec<String> = Vec::new();

        let mut work_dir = if self.task.work_dir.trim().is_empty() {
            self.work_dir.clone()
        } else {
            PathBuf::from(self.task.work_dir.trim())
        };
        if work_dir.as_os_str().is_empty() {
            work_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        }

        let mut workcopy: Option<Workcopy> = None;
        if self.task.isolated && !self.definition.read_only {
            match Workcopy::prepare(&work_dir) {
                Ok(copy) => {
                    work_dir = copy.dir().to_path_buf();
                    workcopy = Some(copy);
                }
                Err(err) => {
                    status = STATUS_FAILED.to_string();
                    failure = err.to_string();
                    report.summary = format!("Could not create an isolated workcopy: {err}");
                }
            }
        }

        let model =
            crate::aliases::resolve_agent_model(&self.task.model, &self.definition.model, "");

        let mut registry = Registry::empty();
        let mut max_steps = 0usize;
        if status == STATUS_RUNNING {
            registry = self.build_registry();
            if registry.names().is_empty() {
                status = STATUS_FAILED.to_string();
                failure = "sub-agent has no available tools".to_string();
            } else {
                max_steps = self.effective_max_steps();
            }
        }

        if status == STATUS_RUNNING {
            let system = Message::system(&self.definition.system_prompt);
            let mut user_text = self.task.prompt.clone();
            if user_text.trim().is_empty() {
                user_text = self.task.description.clone();
            }
            let user = Message::user(user_text);
            let mut messages = vec![system.clone(), user.clone()];
            let child = self.open_child(&model, &system, &user);

            let max_tokens = {
                let mut tokens = self.max_context_tokens;
                if tokens == 0
                    && let Some(provider) = &self.provider
                {
                    tokens = provider.model_info(&model).context_window;
                }
                if tokens == 0 {
                    tokens = DEFAULT_CONTEXT_WINDOW;
                }
                tokens
            };

            for step in 1..=max_steps {
                if cancel.is_cancelled() {
                    let (next, reason) = cancellation_state(cancel);
                    status = next;
                    failure = reason;
                    break;
                }
                if let Some(budget) = &self.budget
                    && budget.exceeded()
                {
                    status = STATUS_LIMIT_REACHED.to_string();
                    limit_reason = format!("session cost budget of ${:.4} reached", budget.max());
                    break;
                }
                if estimate_tokens(&messages) > max_tokens * 95 / 100 {
                    status = STATUS_LIMIT_REACHED.to_string();
                    limit_reason = format!("context window of {max_tokens} tokens reached");
                    break;
                }

                steps = step;
                // Append user steering at the first safe boundary after it was
                // queued: before the next model request, which also covers the
                // moment right after a tool call completes.
                self.apply_steering(&mut messages, &child, step, start);
                self.set_status(STATUS_RUNNING, "");
                self.emit(
                    Event::new(EVENT_SUBAGENT_STEP, &self.id)
                        .with_status(STATUS_RUNNING)
                        .with_agent_type(&self.definition.name)
                        .with_description(&self.task.description),
                    |event| {
                        event.step = step;
                        event.elapsed = start.elapsed();
                    },
                );

                let request = ChatRequest {
                    model: model.clone(),
                    messages: prepare_messages_for_request(&messages),
                    tools: registry.definitions(),
                    reasoning_effort: self.reasoning_effort.clone(),
                    ..ChatRequest::default()
                };

                let mut stream = match self.stream(request, cancel).await {
                    Ok(stream) => stream,
                    Err(err) => {
                        status = if cancel.is_cancelled() {
                            cancellation_state(cancel).0
                        } else {
                            STATUS_FAILED.to_string()
                        };
                        failure = err;
                        break;
                    }
                };

                let consumed = self.consume(cancel, &mut stream, start, step).await;

                if let Some(turn_usage) = consumed.usage.clone() {
                    usage = add_usage(&usage, &turn_usage);
                    let turn_cost = self.estimate_cost(&model, &turn_usage);
                    cost += turn_cost;
                    let mut exceeded = false;
                    if let Some(budget) = &self.budget {
                        exceeded = budget.add(turn_cost);
                    }
                    if let Some(child) = &child {
                        let _ = child.append_usage(turn_usage, turn_cost, "");
                    }
                    if exceeded && let Some(budget) = &self.budget {
                        limit_reason =
                            format!("session cost budget of ${:.4} reached", budget.max());
                    }
                }

                if !consumed.text.is_empty() {
                    last_text = consumed.text.clone();
                    report.summary = consumed.text.clone();
                }

                let mut assistant = Message::assistant(&consumed.text);
                assistant.reasoning_content = consumed.reasoning.clone();
                if !consumed.calls.is_empty() {
                    assistant.tool_calls = consumed.calls.clone();
                }
                messages.push(assistant.clone());
                self.append_child(&child, &assistant, false);

                if let Some(err) = consumed.error {
                    status = if cancel.is_cancelled() {
                        cancellation_state(cancel).0
                    } else {
                        STATUS_FAILED.to_string()
                    };
                    failure = err;
                    break;
                }
                if cancel.is_cancelled() {
                    let (next, reason) = cancellation_state(cancel);
                    status = next;
                    failure = reason;
                    break;
                }
                if !limit_reason.is_empty() {
                    status = STATUS_LIMIT_REACHED.to_string();
                    break;
                }
                if consumed.calls.is_empty() {
                    status = STATUS_DONE.to_string();
                    break;
                }

                for call in &consumed.calls {
                    if cancel.is_cancelled() {
                        let (next, reason) = cancellation_state(cancel);
                        status = next;
                        failure = reason;
                        break;
                    }
                    if call.function.name.is_empty() {
                        continue;
                    }
                    let parent = ParentContext {
                        parent_tool_call_id: call.id.clone(),
                        depth: self.task.depth + 1,
                    };
                    let (result, output) = match with_parent_context(
                        parent,
                        self.execute_tool(cancel, &registry, call, &work_dir, start, step),
                    )
                    .await
                    {
                        Ok(result) => {
                            let output = result.output.clone();
                            (result, output)
                        }
                        Err(err) if err.is_cancelled() => {
                            let (next, reason) = cancellation_state(cancel);
                            status = next;
                            failure = reason;
                            break;
                        }
                        Err(err) => (ToolResult::default(), format!("Error: {err}")),
                    };
                    let output = if output.is_empty() && !result.is_error {
                        "(no output)".to_string()
                    } else {
                        output
                    };
                    let tool_message = Message {
                        role: Role::Tool,
                        content: truncate_once(&output, DEFAULT_OUTPUT_CAP),
                        tool_call_id: call.id.clone(),
                        name: call.function.name.clone(),
                        ..Message::default()
                    };
                    messages.push(tool_message.clone());
                    self.append_child(&child, &tool_message, true);
                    collect_files(
                        &result.metadata,
                        &work_dir,
                        &mut files_read,
                        &mut files_changed,
                    );
                    if status != STATUS_RUNNING {
                        break;
                    }
                }
                if status != STATUS_RUNNING {
                    break;
                }
                if step == max_steps {
                    status = STATUS_LIMIT_REACHED.to_string();
                    limit_reason = format!("step limit of {max_steps} reached");
                }
            }
        }

        if status == STATUS_RUNNING {
            status = STATUS_LIMIT_REACHED.to_string();
            limit_reason = "sub-agent stopped without a final answer".to_string();
        }

        report.status = status;
        if !limit_reason.is_empty() {
            report.error = limit_reason.clone();
            let note = format!("Sub-agent stopped early: {limit_reason}.");
            report.summary = if last_text.trim().is_empty() {
                note
            } else {
                format!("{}\n\n{note}", last_text.trim())
            };
        }
        if !failure.is_empty() {
            report.error = failure.clone();
            if report.summary.trim().is_empty() {
                report.summary = format!("Sub-agent failed: {failure}");
            }
        }
        if report.summary.is_empty() {
            report.summary = "(sub-agent produced no final summary)".to_string();
        }
        if let Some(copy) = &workcopy {
            match copy.patch() {
                Ok((patch, changed)) => {
                    report.patch = patch;
                    files_changed.extend(changed);
                }
                Err(err) => {
                    if report.error.is_empty() {
                        report.error = err.to_string();
                    }
                }
            }
        }

        report.files_read = unique_sorted(files_read);
        report.files_changed = unique_sorted(files_changed);
        report.steps = steps;
        report.usage = usage;
        report.cost_usd = cost;
        report.duration = start.elapsed();
        report
    }

    /// Resolves the effective step limit for this run.
    fn effective_max_steps(&self) -> usize {
        let mut max_steps = self.max_steps;
        if max_steps == 0 {
            max_steps = self.definition.max_steps;
        }
        if max_steps == 0 {
            max_steps = crate::types::RUNNER_DEFAULT_MAX_STEPS;
        }
        let yolo = self
            .permission
            .as_ref()
            .map(|engine| engine.mode() == Mode::Yolo)
            .unwrap_or(false);
        if yolo
            && self.task.max_steps == 0
            && (self.max_steps == 0 || self.max_steps == crate::types::RUNNER_DEFAULT_MAX_STEPS)
        {
            max_steps = crate::types::YOLO_STEP_LIMIT;
        }
        max_steps
    }

    /// Returns the tool registry for this definition.
    fn build_registry(&self) -> Registry {
        let base = match &self.registry {
            Some(registry) => registry.clone(),
            None => {
                let registry = Registry::new();
                registry.register(Arc::new(WebSearchTool::new(
                    None,
                    &self.search_backend,
                    &self.search_endpoint,
                )));
                registry.register(Arc::new(WebFetchTool::new()));
                registry
            }
        };

        let out = Registry::empty();
        let mut names = self.definition.tools.clone();
        names.sort();
        for name in names {
            match name.as_str() {
                TOOL_WEB_SEARCH => out.register(Arc::new(WebSearchTool::new(
                    None,
                    &self.search_backend,
                    &self.search_endpoint,
                ))),
                TOOL_WEB_FETCH => out.register(Arc::new(WebFetchTool::new())),
                other => {
                    let Some(tool) = base.get(other) else {
                        continue;
                    };
                    if other == TOOL_BASH && self.definition.read_only {
                        // Read-only agents may only run foreground, allowlisted
                        // commands; the wrapper enforces this regardless of the
                        // permission engine.
                        out.register(Arc::new(ReadOnlyBashTool::new(tool)));
                    } else {
                        out.register(tool);
                    }
                }
            }
        }
        out
    }

    async fn stream(
        &self,
        request: ChatRequest,
        cancel: &Cancellation,
    ) -> Result<EventStream, String> {
        let Some(provider) = &self.provider else {
            return Err("subagent: no model provider configured".to_string());
        };
        provider
            .stream(request, cancel.token())
            .await
            .map_err(|err| err.to_string())
    }

    async fn consume(
        &self,
        cancel: &Cancellation,
        stream: &mut EventStream,
        start: Instant,
        step: usize,
    ) -> Consumed {
        let mut consumed = Consumed::default();
        let mut partial: BTreeMap<usize, PartialCall> = BTreeMap::new();

        loop {
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                event = stream.recv() => event,
            };
            let Some(event) = event else {
                break;
            };
            match event {
                StreamEvent::TextDelta(text) => {
                    consumed.text.push_str(&text);
                    self.emit(
                        Event::new(EVENT_SUBAGENT_DELTA, &self.id)
                            .with_status(STATUS_RUNNING)
                            .with_agent_type(&self.definition.name)
                            .with_description(&self.task.description),
                        |event| {
                            event.step = step;
                            event.elapsed = start.elapsed();
                            event.detail = text.clone();
                        },
                    );
                }
                StreamEvent::ReasoningDelta(text) => consumed.reasoning.push_str(&text),
                StreamEvent::ToolCallStart { index, id, name } => {
                    let call = partial.entry(index).or_default();
                    if !id.is_empty() {
                        call.id = id;
                    }
                    if !name.is_empty() {
                        call.name = name;
                    }
                }
                StreamEvent::ToolCallDelta { index, arguments } => {
                    partial.entry(index).or_default().args.push_str(&arguments);
                }
                StreamEvent::ToolCallDone {
                    index,
                    id,
                    name,
                    arguments,
                } => {
                    let call = partial.entry(index).or_default();
                    if !id.is_empty() {
                        call.id = id;
                    }
                    if !name.is_empty() {
                        call.name = name;
                    }
                    if !arguments.trim().is_empty() {
                        call.args = arguments;
                    }
                }
                StreamEvent::Usage(mut usage) => {
                    normalize_usage(&mut usage);
                    consumed.usage = Some(usage);
                }
                StreamEvent::Done { .. } => {}
                StreamEvent::Error(err) => {
                    consumed.error = Some(err.to_string());
                }
            }
        }

        consumed.calls = tool_calls_from(partial);
        consumed
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_tool(
        &self,
        cancel: &Cancellation,
        registry: &Registry,
        call: &ToolCall,
        work_dir: &Path,
        start: Instant,
        step: usize,
    ) -> Result<ToolResult, ToolError> {
        let Some(tool) = registry.get(&call.function.name) else {
            return Err(ToolError::Failed(format!(
                "unknown tool {:?}",
                call.function.name
            )));
        };
        let raw = parse_arguments(&call.function.arguments);
        let (path, command, detail) = tool_request_fields(tool.name(), &raw);

        // A read-only definition may never run a mutating tool, even when no
        // permission engine is attached to this runner.
        if self.definition.read_only && !tool.is_read_only() {
            return Ok(ToolResult::failure(format!(
                "Permission denied: read-only agent cannot run {}",
                tool.name()
            )));
        }

        if let Some(permission) = &self.permission {
            let mut request = CheckRequest::new(tool.name());
            request.is_read_only = tool.is_read_only();
            request.is_web = tool.is_web();
            if !path.is_empty() {
                request.path = Some(path.clone());
            }
            if !command.is_empty() {
                request.command = Some(command.clone());
            }
            request.work_dir = Some(work_dir.to_path_buf());
            request.agent_name = Some(self.definition.name.clone());

            let decision = permission.check(&request);
            if decision.is_deny() {
                return Ok(ToolResult::failure(format!(
                    "Permission denied: {}",
                    decision.reason()
                )));
            }
            if decision.is_ask() {
                let diff = if !path.is_empty() && !tool.is_read_only() {
                    preview_diff(work_dir, tool.name(), &raw)
                } else {
                    String::new()
                };
                let Some(approvals) = &self.approvals else {
                    return Ok(ToolResult::failure(
                        "Permission denied: approval required but no approval queue is configured",
                    ));
                };
                self.set_status(STATUS_WAITING_APPROVAL, tool.name());
                self.emit(
                    Event::new(EVENT_SUBAGENT_APPROVAL, &self.id)
                        .with_status(STATUS_WAITING_APPROVAL)
                        .with_agent_type(&self.definition.name)
                        .with_description(&self.task.description),
                    |event| {
                        event.step = step;
                        event.current_tool = tool.name().to_string();
                        event.detail = detail.clone();
                        event.elapsed = start.elapsed();
                    },
                );
                let answered = approvals
                    .ask(
                        &cancel.token(),
                        ApprovalRequest {
                            agent_id: self.id.clone(),
                            agent_type: self.definition.name.clone(),
                            task_description: self.task.description.clone(),
                            tool_name: tool.name().to_string(),
                            detail: detail.clone(),
                            diff_preview: diff,
                            reason: decision.reason().to_string(),
                        },
                    )
                    .await;
                match answered {
                    Ok(true) => self.set_status(STATUS_RUNNING, tool.name()),
                    Ok(false) => {
                        return Ok(ToolResult::failure(format!(
                            "Permission denied by user for {}",
                            tool.name()
                        )));
                    }
                    Err(ApprovalError::Cancelled) => {
                        return Err(ToolError::cancelled(tool.name()));
                    }
                    Err(ApprovalError::NoApprover) => {
                        return Ok(ToolResult::failure(
                            "Permission denied: approval required but no approval queue is configured",
                        ));
                    }
                    Err(ApprovalError::Failed(message)) => {
                        return Err(ToolError::Failed(message));
                    }
                }
            }
        }

        self.emit(
            Event::new(EVENT_SUBAGENT_STEP, &self.id)
                .with_status(STATUS_RUNNING)
                .with_agent_type(&self.definition.name)
                .with_description(&self.task.description),
            |event| {
                event.step = step;
                event.current_tool = tool.name().to_string();
                event.elapsed = start.elapsed();
            },
        );
        self.set_status(STATUS_RUNNING, tool.name());

        let _release = if !tool.is_read_only() && !path.is_empty() {
            match &self.locker {
                Some(locker) => {
                    // Lock the canonical path resolved against the agent's own
                    // work dir. Resolving against the process CWD would let two
                    // agents editing the same file take different keys.
                    let lock_path = if Path::new(&path).is_absolute() {
                        PathBuf::from(&path)
                    } else {
                        work_dir.join(&path)
                    };
                    match locker.try_acquire_as(&lock_path, &format!("sub-agent {}", self.id)) {
                        Ok(release) => Some(release),
                        Err(err) => return Ok(ToolResult::failure(err.to_string())),
                    }
                }
                None => None,
            }
        } else {
            None
        };

        let mut ctx = ToolContext::new(work_dir)
            .with_cancellation(cancel.token())
            .with_sandbox(self.effective_sandbox());
        if let Some(lsp) = &self.lsp {
            ctx = ctx.with_lsp(Arc::clone(lsp));
        }
        if let Some(shell) = &self.shell
            && !shell.trim().is_empty()
        {
            ctx = ctx.with_shell(shell);
        }
        tool.execute(&ctx, raw).await
    }

    fn open_child(&self, model: &str, system: &Message, user: &Message) -> Option<Session> {
        let session = self.session.as_ref()?;
        let child = session
            .create_child(ChildSpec {
                parent_tool_call_id: self.parent_tool_call_id.clone(),
                agent_id: self.id.clone(),
                agent_type: self.definition.name.clone(),
                description: self.task.description.clone(),
                system_prompt: self.definition.system_prompt.clone(),
                model: model.to_string(),
            })
            .ok()?;
        let _ = child.append_message(system.clone());
        let _ = child.append_message(user.clone());
        Some(child)
    }

    fn append_child(&self, child: &Option<Session>, message: &Message, external: bool) {
        if let Some(child) = child {
            let _ = child.append_message_external(message.clone(), external);
        }
    }

    /// Drains queued steering messages into the child conversation.
    ///
    /// Each message becomes a user turn prefixed with `[User steering]:`, is
    /// persisted to the child session when one is attached, and emits a
    /// [`EVENT_SUBAGENT_STEP`] event with `Steering: ...` as the detail so both
    /// UIs can show it inline.
    fn apply_steering(
        &self,
        messages: &mut Vec<Message>,
        child: &Option<Session>,
        step: usize,
        start: Instant,
    ) {
        let Some(queue) = &self.steer else {
            return;
        };
        for message in queue.drain() {
            let user = Message::user(format!("[User steering]: {message}"));
            messages.push(user.clone());
            self.append_child(child, &user, false);
            self.emit(
                Event::new(EVENT_SUBAGENT_STEP, &self.id)
                    .with_status(STATUS_RUNNING)
                    .with_agent_type(&self.definition.name)
                    .with_description(&self.task.description),
                |event| {
                    event.step = step;
                    event.elapsed = start.elapsed();
                    event.detail = format!("Steering: {message}");
                },
            );
        }
    }

    fn set_status(&self, status: &str, current_tool: &str) {
        if let Some(sink) = &self.on_status {
            sink(status, current_tool);
        }
    }

    fn emit(&self, event: Event, customize: impl FnOnce(&mut Event)) {
        let Some(sink) = &self.emit else {
            return;
        };
        let mut event = event;
        customize(&mut event);
        sink(event);
    }

    fn estimate_cost(&self, model: &str, usage: &Usage) -> f64 {
        match &self.cost_fn {
            Some(cost_fn) => cost_fn(model, usage),
            None => 0.0,
        }
    }
}

/// A tool that only allows foreground, allowlisted, read-only bash commands.
pub struct ReadOnlyBashTool {
    inner: Arc<dyn Tool>,
}

impl std::fmt::Debug for ReadOnlyBashTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadOnlyBashTool")
            .field("inner", &self.inner.name())
            .finish()
    }
}

impl ReadOnlyBashTool {
    /// Wraps `inner`, which must be the built-in bash tool.
    pub fn new(inner: Arc<dyn Tool>) -> Self {
        Self { inner }
    }
}

#[derive(Debug, Default, serde::Deserialize)]
struct BashArguments {
    #[serde(default)]
    command: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    background: bool,
}

#[async_trait::async_trait]
impl Tool for ReadOnlyBashTool {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn description(&self) -> &'static str {
        self.inner.description()
    }

    fn parameters_schema(&self) -> Value {
        self.inner.parameters_schema()
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_web(&self) -> bool {
        false
    }

    fn is_parallel_safe(&self) -> bool {
        false
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let parsed: BashArguments = serde_json::from_value(args.clone())
            .map_err(|err| ToolError::new(TOOL_BASH, format!("invalid arguments: {err}")))?;
        let action = if parsed.action.trim().is_empty() {
            "run"
        } else {
            parsed.action.trim()
        };
        // Read-only agents may only run foreground read-only commands. In
        // particular "kill" must never reach the parent's job manager: it is not
        // a read operation and would let an explore agent terminate sibling
        // jobs.
        if action != "run" {
            return Ok(ToolResult::failure(format!(
                "read-only agent: bash action {:?} is not permitted",
                parsed.action
            )));
        }
        if parsed.background {
            return Ok(ToolResult::failure(
                "read-only agent: background bash jobs are not permitted",
            ));
        }
        if !is_read_only_bash_command(&parsed.command) {
            return Ok(ToolResult::failure(format!(
                "read-only agent: command {:?} is not on the read-only allowlist",
                parsed.command
            )));
        }
        self.inner.execute(ctx, args).await
    }
}

#[derive(Debug, Default)]
struct PartialCall {
    id: String,
    name: String,
    args: String,
}

#[derive(Debug, Default)]
struct Consumed {
    text: String,
    reasoning: String,
    calls: Vec<ToolCall>,
    usage: Option<Usage>,
    error: Option<String>,
}

fn tool_calls_from(partial: BTreeMap<usize, PartialCall>) -> Vec<ToolCall> {
    let mut calls = Vec::with_capacity(partial.len());
    for (index, call) in partial {
        if call.name.is_empty() {
            continue;
        }
        let id = if call.id.is_empty() {
            format!("call_{index}")
        } else {
            call.id
        };
        let arguments =
            if call.args.trim().is_empty() || serde_json::from_str::<Value>(&call.args).is_err() {
                "{}".to_string()
            } else {
                call.args
            };
        calls.push(ToolCall::function(id, call.name, arguments));
    }
    calls
}

fn normalize_usage(usage: &mut Usage) {
    if usage.prompt_cache_hit_tokens == 0
        && usage.prompt_cache_miss_tokens == 0
        && usage.prompt_tokens > 0
    {
        usage.prompt_cache_miss_tokens = usage.prompt_tokens;
    }
}

fn parse_arguments(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(raw).unwrap_or_else(|_| json!({}))
}

fn tool_request_fields(tool_name: &str, args: &Value) -> (String, String, String) {
    let field = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let path = field("path");
    let command = field("command");
    let url = field("url");
    let query = field("query");
    match tool_name {
        TOOL_BASH => (String::new(), command.clone(), command),
        TOOL_WEB_FETCH => (String::new(), String::new(), url),
        TOOL_WEB_SEARCH => (String::new(), String::new(), query),
        _ => (path.clone(), String::new(), path),
    }
}

fn preview_diff(work_dir: &Path, tool_name: &str, args: &Value) -> String {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if path.is_empty() {
        return String::new();
    }
    let resolved = if Path::new(&path).is_absolute() {
        PathBuf::from(&path)
    } else {
        work_dir.join(&path)
    };
    let old_content = std::fs::read(&resolved)
        .map(|data| String::from_utf8_lossy(&data).into_owned())
        .unwrap_or_default();
    let mut new_content = old_content.clone();
    match tool_name {
        tern_tools::TOOL_WRITE => {
            new_content = args
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
        }
        tern_tools::TOOL_EDIT => {
            let old_string = args
                .get("old_string")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let new_string = args
                .get("new_string")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let replace_all = args
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            new_content = replace_n(&old_content, old_string, new_string, replace_all);
        }
        tern_tools::TOOL_MULTI_EDIT => {
            if let Some(edits) = args.get("edits").and_then(Value::as_array) {
                for edit in edits {
                    let old_string = edit
                        .get("old_string")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let new_string = edit
                        .get("new_string")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let replace_all = edit
                        .get("replace_all")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    new_content = replace_n(&new_content, old_string, new_string, replace_all);
                }
            }
        }
        _ => return String::new(),
    }

    let diff = unified_diff(&path, &old_content, &new_content);
    if diff.len() > 6000 {
        truncate_once(&diff, 6000)
    } else {
        diff
    }
}

fn replace_n(haystack: &str, needle: &str, replacement: &str, replace_all: bool) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    if replace_all {
        haystack.replace(needle, replacement)
    } else {
        haystack.replacen(needle, replacement, 1)
    }
}

/// Records the file metadata a tool reported, normalizing paths that point
/// inside the workspace to workspace-relative form.
fn collect_files(
    metadata: &serde_json::Map<String, Value>,
    work_dir: &Path,
    read: &mut Vec<String>,
    changed: &mut Vec<String>,
) {
    read.extend(
        strings_from_metadata(metadata.get("files_read"))
            .iter()
            .map(|path| relativize(path, work_dir)),
    );
    changed.extend(
        strings_from_metadata(metadata.get("files_changed"))
            .iter()
            .map(|path| relativize(path, work_dir)),
    );
}

/// Returns `path` relative to `work_dir` when it lives inside it.
fn relativize(path: &str, work_dir: &Path) -> String {
    let candidate = Path::new(path);
    if !candidate.is_absolute() {
        return path.to_string();
    }
    if let Ok(relative) = candidate.strip_prefix(work_dir) {
        return relative.to_string_lossy().replace('\\', "/");
    }
    // `work_dir` may itself be reached through a symlink (for example
    // `/tmp` -> `/private/tmp` on macOS), so compare canonical roots too.
    if let Ok(root) = std::fs::canonicalize(work_dir)
        && let Ok(relative) = candidate.strip_prefix(&root)
    {
        return relative.to_string_lossy().replace('\\', "/");
    }
    path.to_string()
}

fn strings_from_metadata(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        Some(Value::String(text)) if !text.is_empty() => vec![text.clone()],
        _ => Vec::new(),
    }
}

/// Adds two usage snapshots.
pub fn add_usage(a: &Usage, b: &Usage) -> Usage {
    Usage {
        prompt_tokens: a.prompt_tokens + b.prompt_tokens,
        completion_tokens: a.completion_tokens + b.completion_tokens,
        total_tokens: a.total_tokens + b.total_tokens,
        prompt_cache_hit_tokens: a.prompt_cache_hit_tokens + b.prompt_cache_hit_tokens,
        prompt_cache_miss_tokens: a.prompt_cache_miss_tokens + b.prompt_cache_miss_tokens,
        reasoning_tokens: a.reasoning_tokens + b.reasoning_tokens,
    }
}

/// Estimates the token count of a message list.
///
/// It is deliberately cheap and conservative: roughly four characters per
/// token plus a fixed per-message overhead.
pub fn estimate_tokens(messages: &[Message]) -> usize {
    let mut chars = 0usize;
    for message in messages {
        chars += message.content.len() + message.reasoning_content.len();
        for call in &message.tool_calls {
            chars += call.function.name.len() + call.function.arguments.len();
        }
    }
    chars / 4 + messages.len() * 4
}

/// Sorts and de-duplicates a path list.
pub fn unique_sorted(mut paths: Vec<String>) -> Vec<String> {
    paths.sort();
    paths.dedup();
    paths
}

/// Returns the status and failure text for a cancelled run.
fn cancellation_state(cancel: &Cancellation) -> (String, String) {
    if cancel.timed_out() {
        (
            STATUS_LIMIT_REACHED.to_string(),
            "sub-agent timed out: deadline elapsed".to_string(),
        )
    } else {
        (
            STATUS_CANCELLED.to_string(),
            "sub-agent cancelled".to_string(),
        )
    }
}

fn panic_message(err: tokio::task::JoinError) -> String {
    let payload = err.into_panic();
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Serializes a duration as nanoseconds, matching the JSON contract used by
/// [`Event`] and [`AgentReport`].
pub fn duration_to_nanos(duration: Duration) -> i64 {
    i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use tern_provider::{MockProvider, StreamEvent};

    #[derive(Clone)]
    struct CaptureTool {
        seen: Arc<Mutex<Option<ParentContext>>>,
        read_only: bool,
    }

    #[async_trait::async_trait]
    impl Tool for CaptureTool {
        fn name(&self) -> &'static str {
            "capture"
        }

        fn description(&self) -> &'static str {
            "records the parent context"
        }

        fn parameters_schema(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }

        fn is_read_only(&self) -> bool {
            self.read_only
        }

        async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolResult, ToolError> {
            *self.seen.lock().unwrap() = Some(crate::task_tool::parent_context());
            Ok(ToolResult::new("captured"))
        }
    }

    #[tokio::test]
    async fn runner_installs_parent_context_for_tool_calls() {
        let seen = Arc::new(Mutex::new(None));
        let registry = Registry::empty();
        registry.register(Arc::new(CaptureTool {
            seen: Arc::clone(&seen),
            read_only: true,
        }));

        let provider = Arc::new(MockProvider::new());
        provider.queue_script(vec![
            StreamEvent::ToolCallDone {
                index: 0,
                id: "call-42".to_string(),
                name: "capture".to_string(),
                arguments: "{}".to_string(),
            },
            StreamEvent::Done {
                finish_reason: Some("tool_calls".to_string()),
            },
        ]);
        provider.queue_script(vec![
            StreamEvent::TextDelta("done".to_string()),
            StreamEvent::Done {
                finish_reason: Some("stop".to_string()),
            },
        ]);

        let mut definition = crate::manager::find_definition(
            &crate::types::builtin_definitions(),
            crate::types::AGENT_GENERAL,
        )
        .unwrap();
        definition.tools = vec!["capture".to_string()];
        let task = Task::new("context", "capture", crate::types::AGENT_GENERAL).with_depth(2);
        let mut runner = Runner::new("agent-1", definition, task);
        runner.provider = Some(provider);
        runner.registry = Some(registry);
        runner.max_steps = 4;

        let report = Arc::new(runner).run(Cancellation::new(), None).await;
        assert_eq!(report.status, STATUS_DONE, "{}", report.error);

        let context = seen.lock().unwrap().clone().expect("tool must run");
        assert_eq!(context.parent_tool_call_id, "call-42");
        assert_eq!(
            context.depth, 3,
            "a child of a depth-2 runner must be installed at depth 3"
        );
    }

    #[tokio::test]
    async fn read_only_definition_denies_mutating_tool_without_permission_engine() {
        let seen = Arc::new(Mutex::new(None));
        let registry = Registry::empty();
        registry.register(Arc::new(CaptureTool {
            seen: Arc::clone(&seen),
            read_only: false,
        }));

        let mut definition = crate::manager::find_definition(
            &crate::types::builtin_definitions(),
            crate::types::AGENT_GENERAL,
        )
        .unwrap();
        definition.read_only = true;
        let runner = Runner::new(
            "agent-1",
            definition,
            Task::new("deny", "capture", crate::types::AGENT_GENERAL),
        );

        let dir = tempfile::TempDir::new().unwrap();
        let call = ToolCall::function("call-1", "capture", "{}");
        let result = runner
            .execute_tool(
                &Cancellation::new(),
                &registry,
                &call,
                dir.path(),
                Instant::now(),
                1,
            )
            .await
            .unwrap();
        assert!(result.is_error);
        assert!(
            result.output.contains("read-only agent"),
            "{}",
            result.output
        );
        assert!(seen.lock().unwrap().is_none(), "the tool must not execute");
    }

    #[test]
    fn estimates_tokens_from_content() {
        let messages = vec![Message::system("12345678"), Message::user("1234")];
        // 12 content chars / 4 + 2 * 4
        assert_eq!(estimate_tokens(&messages), 3 + 8);
    }

    #[test]
    fn unique_sorted_dedups() {
        assert_eq!(
            unique_sorted(vec!["b".into(), "a".into(), "b".into()]),
            vec!["a", "b"]
        );
        assert!(unique_sorted(Vec::new()).is_empty());
    }

    #[test]
    fn parses_tool_arguments_defensively() {
        assert_eq!(parse_arguments(""), json!({}));
        assert_eq!(parse_arguments("not json"), json!({}));
        assert_eq!(parse_arguments("{\"path\":\"a\"}"), json!({"path": "a"}));
    }

    #[test]
    fn tool_calls_default_ids_and_arguments() {
        let mut partial = BTreeMap::new();
        partial.insert(
            0,
            PartialCall {
                id: String::new(),
                name: "read".into(),
                args: String::new(),
            },
        );
        partial.insert(
            1,
            PartialCall {
                id: "x".into(),
                name: String::new(),
                args: "{}".into(),
            },
        );
        let calls = tool_calls_from(partial);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_0");
        assert_eq!(calls[0].function.arguments, "{}");
    }

    #[test]
    fn tool_request_fields_are_tool_specific() {
        let args = json!({"path": "a.txt", "command": "ls", "url": "https://x", "query": "q"});
        assert_eq!(
            tool_request_fields(TOOL_BASH, &args),
            (String::new(), "ls".into(), "ls".into())
        );
        assert_eq!(
            tool_request_fields(TOOL_WEB_FETCH, &args),
            (String::new(), String::new(), "https://x".into())
        );
        assert_eq!(
            tool_request_fields("read", &args),
            ("a.txt".into(), String::new(), "a.txt".into())
        );
    }

    #[test]
    fn usage_normalization_backfills_cache_miss() {
        let mut usage = Usage {
            prompt_tokens: 100,
            ..Usage::default()
        };
        normalize_usage(&mut usage);
        assert_eq!(usage.prompt_cache_miss_tokens, 100);
        assert_eq!(add_usage(&usage, &usage).prompt_tokens, 200);
    }
}
