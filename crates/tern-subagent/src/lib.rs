//! `tern-subagent` — Tern's sub-agent subsystem.
//!
//! Ported from Go's `internal/subagent`. The crate provides built-in and custom
//! agent definitions, a bounded concurrent runner pool, serialized permission
//! approvals, write isolation, live rendering and the parent-facing task tool.
//!
//! # A defining property: prompt-prefix stability
//!
//! Every built-in agent type has a constant system prompt and a
//! deterministically sorted tool subset, so two sub-agents of the same type
//! send byte-identical prefixes to the model. Task-specific text only ever
//! appears in the first user message, after that shared prefix.
//!
//! # Layering
//!
//! ```text
//! TaskTool ──► Manager ──► Runner ──► Provider / tools / session
//!                 │           │
//!                 │           ├── PathLocker      (write isolation)
//!                 │           ├── ApprovalQueue   (serialized prompts)
//!                 │           └── Budget          (shared USD cap)
//!                 ├── Loader      (built-in + .tern/agents/*.md)
//!                 └── render      (compact/expanded blocks)
//! ```
//!
//! # Security properties
//!
//! * child permissions are always derived with [`tern_permission::Engine::derive_child`],
//!   so a task can only restrict, never escalate, the parent's mode;
//! * `max_depth` is clamped to [`HARD_MAX_DEPTH`] and depth is tracked per task;
//! * read-only agent types get a read-only bash wrapper and a plan-mode engine;
//! * project agent files are only loaded from trusted workspaces and are
//!   resolved through [`tern_safepath`];
//! * mutating tools take a cooperative per-path lock, and isolated runs edit a
//!   temporary [`Workcopy`];
//! * a missing approver denies the call instead of blocking.
//!
//! # Example
//!
//! ```no_run
//! use std::sync::Arc;
//! use tokio_util::sync::CancellationToken;
//! use tern_subagent::{Manager, ManagerConfig, Task, AGENT_EXPLORE};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let manager = Arc::new(Manager::new(ManagerConfig {
//!     work_dir: ".".into(),
//!     ..ManagerConfig::default()
//! }));
//! let report = manager
//!     .run(
//!         &CancellationToken::new(),
//!         Task::new("find auth", "Where are auth tokens validated?", AGENT_EXPLORE),
//!     )
//!     .await;
//! println!("{}: {}", report.status, report.summary);
//! # Ok(())
//! # }
//! ```

pub mod aliases;
pub mod approvals;
pub mod loader;
pub mod locks;
pub mod manager;
pub mod render;
pub mod runner;
pub mod task_tool;
pub mod tools_web;
pub mod types;

pub use aliases::{
    AgentDefinition, ManagerConfig, Report, Step, SubagentEvent, SubagentTask, View,
    builtin_agents, isolate_workspace, load_agent, load_agents, render_agent_block,
    render_agent_group, render_block, resolve_agent_model,
};
pub use approvals::{
    ApprovalError, ApprovalFuture, ApprovalQueue, ApprovalRequest, Approver, ApproverFn,
    FnApprover, OnAsk,
};
pub use loader::{
    Loader, LoaderError, MAX_AGENT_FILE_BYTES, TrustCheck, has_mutating_tools, load_definitions,
};
pub use locks::{PathLockError, PathLocker, PathRelease, Workcopy, WorkcopyError, lock_key};
pub use manager::{
    Config, Manager, WaitError, apply_task_overrides, cancelled_report, clone_definitions,
    default_cost_fn, failed_report, find_definition, limit_report,
};
pub use render::{
    AgentView, StepView, no_color, render, render_agent, render_blocks, render_group,
};
pub use runner::{
    CostFn, EventSink, ReadOnlyBashTool, Runner, StatusSink, add_usage, estimate_tokens,
    unique_sorted,
};
pub use task_tool::{
    ParentContext, TOOL_TASK, TaskTool, build_description, format_report, parent_context,
    with_depth, with_parent_context, with_parent_tool_call_id,
};
pub use tools_web::{
    DEFAULT_SEARCH_BACKEND, DEFAULT_SEARCH_RESULTS, TOOL_WEB_FETCH, TOOL_WEB_SEARCH, WebFetchTool,
    WebSearchTool,
};
pub use types::{
    AGENT_EXPLORE, AGENT_GENERAL, AGENT_RESEARCH, AGENT_REVIEW, AgentInfo, AgentReport,
    AgentStatus, Budget, Cancellation, DEFAULT_AGENT_MODEL, DEFAULT_MAX_AGENTS_LIMIT,
    DEFAULT_MAX_DEPTH, DEFAULT_MAX_STEPS_LIMIT, Definition, EVENT_SUBAGENT_APPROVAL,
    EVENT_SUBAGENT_DELTA, EVENT_SUBAGENT_END, EVENT_SUBAGENT_START, EVENT_SUBAGENT_STEP, Event,
    HARD_MAX_DEPTH, RUNNER_DEFAULT_MAX_STEPS, STATUS_CANCELLED, STATUS_DONE, STATUS_FAILED,
    STATUS_LIMIT_REACHED, STATUS_QUEUED, STATUS_RUNNING, STATUS_WAITING_APPROVAL, SteeringQueue,
    Task, TaskResult, YOLO_STEP_LIMIT, agent_infos, builtin_definition, builtin_definitions,
    general_tools, normalize_tool_names,
};
