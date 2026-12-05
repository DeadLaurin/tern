//! The parent agent's `task` tool.
//!
//! Ported from `internal/subagent/task_tool.go` and the parent-context helpers
//! that Go carries in `context.Context`.
//!
//! [`TaskTool`] implements [`tern_tools::Tool`], so the parent agent can spawn
//! parallel or sequential sub-agents by calling it. The tool description embeds
//! the currently available agent types, which is what teaches the parent model
//! how to delegate well.
//!
//! Because Rust has no `context.Context`, the parent tool-call id and recursion
//! depth travel in a Tokio task-local. Wrap a parent turn in
//! [`with_parent_tool_call_id`] / [`with_depth`] to make them visible.

use std::future::Future;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use tern_tools::{Tool, ToolContext, ToolError, ToolResult, truncate_once};

use crate::manager::Manager;
use crate::types::{
    AGENT_GENERAL, AgentInfo, AgentReport, STATUS_FAILED, Task, agent_infos, builtin_definitions,
};

/// Tool name of the parent delegation tool.
pub const TOOL_TASK: &str = "task";

/// Parent-turn context carried through the task-local.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParentContext {
    /// Tool call that is spawning the sub-agent.
    pub parent_tool_call_id: String,
    /// Recursion depth of the calling agent.
    pub depth: usize,
}

tokio::task_local! {
    static PARENT_CONTEXT: ParentContext;
}

/// Returns the current parent context, or the default outside any scope.
pub fn parent_context() -> ParentContext {
    PARENT_CONTEXT.try_with(Clone::clone).unwrap_or_default()
}

/// Runs `future` with `context` installed as the parent context.
pub async fn with_parent_context<F: Future>(context: ParentContext, future: F) -> F::Output {
    PARENT_CONTEXT.scope(context, future).await
}

/// Runs `future` with the parent tool call id installed.
pub async fn with_parent_tool_call_id<F: Future>(
    parent_tool_call_id: impl Into<String>,
    future: F,
) -> F::Output {
    let mut context = parent_context();
    context.parent_tool_call_id = parent_tool_call_id.into();
    PARENT_CONTEXT.scope(context, future).await
}

/// Runs `future` with the agent depth installed.
pub async fn with_depth<F: Future>(depth: usize, future: F) -> F::Output {
    let mut context = parent_context();
    context.depth = depth;
    PARENT_CONTEXT.scope(context, future).await
}

/// Delegates work to a sub-agent and returns that agent's structured report.
pub struct TaskTool {
    manager: Option<Arc<Manager>>,
    description_cache: Mutex<Option<(&'static str, String)>>,
}

impl std::fmt::Debug for TaskTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskTool")
            .field("has_manager", &self.manager.is_some())
            .finish()
    }
}

impl TaskTool {
    /// Returns a task tool backed by `manager`.
    pub fn new(manager: Arc<Manager>) -> Self {
        Self {
            manager: Some(manager),
            description_cache: Mutex::new(None),
        }
    }

    /// Returns a task tool with no manager; every call fails with a clear error.
    pub fn without_manager() -> Self {
        Self {
            manager: None,
            description_cache: Mutex::new(None),
        }
    }

    /// Returns the manager backing this tool.
    pub fn manager(&self) -> Option<&Arc<Manager>> {
        self.manager.as_ref()
    }

    /// Returns the available agents sorted by name.
    pub fn agents(&self) -> Vec<AgentInfo> {
        let definitions = match &self.manager {
            Some(manager) => match manager.definitions() {
                Ok(definitions) if !definitions.is_empty() => definitions,
                _ => builtin_definitions(),
            },
            None => builtin_definitions(),
        };
        agent_infos(&definitions)
    }
}

#[async_trait]
impl Tool for TaskTool {
    fn name(&self) -> &'static str {
        TOOL_TASK
    }

    fn description(&self) -> &'static str {
        let infos = self.agents();
        let key = infos
            .iter()
            .map(|info| info.name.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let mut cache = self
            .description_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((description, cached_key)) = cache.as_ref()
            && *cached_key == key
        {
            return description;
        }
        // The tool trait exposes `&'static str`, so the rendered description is
        // leaked once per distinct agent set. There is only a handful of those
        // in a session.
        let description: &'static str = Box::leak(build_description(&infos).into_boxed_str());
        *cache = Some((description, key));
        description
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "description": {"type": "string", "description": "Short 3-8 word label shown in the UI."},
                "prompt": {"type": "string", "description": "Complete, self-contained instructions for the sub-agent."},
                "agent": {"type": "string", "description": "Agent type name. Defaults to general."},
                "model": {"type": "string", "description": "Optional model override."},
                "tools": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional subset of the agent type's tools."
                },
                "max_steps": {"type": "integer", "minimum": 1, "description": "Optional step limit for this agent."},
                "isolated": {
                    "type": "boolean",
                    "description": "Run a write agent against a temporary workspace copy and return a patch."
                },
                "isolation": {
                    "type": "string",
                    "enum": ["worktree"],
                    "description": "Optional isolation mode. Set to worktree to run the agent in a temporary git worktree; edits never touch the parent checkout. Dirty worktrees are retained and their path is returned."
                }
            },
            "required": ["description", "prompt"],
            "additionalProperties": false
        })
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_web(&self) -> bool {
        false
    }

    fn is_parallel_safe(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let Some(manager) = &self.manager else {
            return Err(ToolError::new(TOOL_TASK, "no sub-agent manager configured"));
        };
        let args: TaskArgs = if args.is_null() {
            TaskArgs::default()
        } else {
            serde_json::from_value(args)
                .map_err(|err| ToolError::new(TOOL_TASK, format!("invalid arguments: {err}")))?
        };
        if args.description.trim().is_empty() {
            return Err(ToolError::new(
                TOOL_TASK,
                "missing required argument \"description\"",
            ));
        }
        if args.prompt.trim().is_empty() {
            return Err(ToolError::new(
                TOOL_TASK,
                "missing required argument \"prompt\"",
            ));
        }

        let agent = {
            let agent = args.agent.trim();
            if agent.is_empty() {
                AGENT_GENERAL.to_string()
            } else {
                agent.to_string()
            }
        };
        let context = parent_context();
        let task = Task {
            description: args.description.trim().to_string(),
            prompt: args.prompt,
            agent,
            model: args.model.trim().to_string(),
            tools: args.tools,
            max_steps: args.max_steps,
            isolated: args.isolated,
            depth: context.depth,
            parent_tool_call_id: context.parent_tool_call_id,
            approval_mode: String::new(),
            timeout: None,
            work_dir: ctx.work_dir.to_string_lossy().into_owned(),
            isolation: args.isolation.trim().to_string(),
        };

        let report = manager.run(&ctx.cancellation, task).await;
        let output = truncate_once(&format_report(&report), ctx.output_limit());
        let metadata = report_metadata(&report);
        Ok(ToolResult {
            output,
            is_error: report.status == STATUS_FAILED,
            metadata,
            diff: None,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskArgs {
    #[serde(default)]
    description: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    agent: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    max_steps: usize,
    #[serde(default)]
    isolated: bool,
    #[serde(default)]
    isolation: String,
}

/// Renders the tool description shown to the parent model.
pub fn build_description(infos: &[AgentInfo]) -> String {
    let mut out = String::new();
    out.push_str("Delegate a focused task to a sub-agent. Use this when the work is self-contained, would otherwise flood the main context, or benefits from parallel execution.\n\n");
    out.push_str("Delegate when:\n");
    out.push_str("- You need to explore many files just to answer one question.\n");
    out.push_str("- You need web research with sources.\n");
    out.push_str("- An implementation is independent and can be described completely up front.\n");
    out.push_str("- You want an independent review of a diff or file set.\n");
    out.push_str("- Several independent tasks can run at the same time (multiple task calls in one turn run concurrently).\n\n");
    out.push_str("Do NOT delegate when:\n");
    out.push_str("- The work needs information only you have from the ongoing conversation (unless you include it in the prompt).\n");
    out.push_str("- A quick direct read, grep or edit is enough.\n");
    out.push_str("- The task depends on another sub-agent's result; wait for that result first.\n");
    out.push_str("- You need to ask the user a question.\n\n");
    out.push_str("The prompt must be completely self-contained: the sub-agent does not see this conversation. Include goals, constraints, relevant file paths, and what the final report must contain. The description is only a short UI label.\n\n");
    out.push_str("Available agents (sorted):\n");
    for info in infos {
        out.push_str(&format!("- {}: {}\n", info.name, info.description));
    }
    out.push_str("\nSet isolated=true for write-capable agents when you want their changes returned as a unified patch instead of applied directly to the workspace.");
    out.push_str("\nOr set isolation=\"worktree\" to run the agent in an isolated git worktree; changes are left there (never in your checkout) and the worktree path plus changed files are reported back.");
    out
}

fn report_metadata(report: &AgentReport) -> serde_json::Map<String, Value> {
    let mut metadata = serde_json::Map::new();
    metadata.insert("agent_id".to_string(), json!(report.agent_id));
    metadata.insert("agent_type".to_string(), json!(report.agent_type));
    metadata.insert("status".to_string(), json!(report.status));
    metadata.insert("steps".to_string(), json!(report.steps));
    metadata.insert("files_read".to_string(), json!(report.files_read));
    metadata.insert("files_changed".to_string(), json!(report.files_changed));
    metadata.insert("cost_usd".to_string(), json!(report.cost_usd));
    if !report.worktree_path.is_empty() {
        metadata.insert("worktree_path".to_string(), json!(report.worktree_path));
    }
    metadata.insert(
        "usage".to_string(),
        serde_json::to_value(&report.usage).unwrap_or_else(|_| json!({})),
    );
    metadata.insert(
        "duration_ms".to_string(),
        json!(u64::try_from(report.duration.as_millis()).unwrap_or(u64::MAX)),
    );
    metadata
}

/// Renders a sub-agent report for the parent model.
pub fn format_report(report: &AgentReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Sub-agent {} ({}) · {}\n",
        report.agent_id, report.agent_type, report.status
    ));
    out.push_str(&format!(
        "Steps: {} · tokens: {} · cost: ${:.6} · duration: {}\n",
        report.steps,
        report.usage.total_tokens,
        report.cost_usd,
        format_duration(report.duration)
    ));
    if !report.error.is_empty() {
        out.push_str(&format!("Error: {}\n", report.error));
    }
    out.push_str("\nSummary:\n");
    out.push_str(report.summary.trim());
    out.push('\n');
    if !report.files_read.is_empty() {
        out.push_str("\nFiles read:\n");
        for path in &report.files_read {
            out.push_str(&format!("- {path}\n"));
        }
    }
    if !report.files_changed.is_empty() {
        out.push_str("\nFiles changed:\n");
        for path in &report.files_changed {
            out.push_str(&format!("- {path}\n"));
        }
    }
    if !report.patch.is_empty() {
        out.push_str("\nPatch:\n");
        out.push_str(&report.patch);
        if !report.patch.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// Formats a duration the way Go's `time.Duration` does after rounding to
/// milliseconds.
pub fn format_duration(duration: std::time::Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1_000 {
        return format!("{millis}ms");
    }
    if millis < 60_000 {
        return trim_seconds(millis / 1_000, millis % 1_000);
    }
    let minutes = millis / 60_000;
    let remainder = millis % 60_000;
    format!(
        "{minutes}m{}",
        trim_seconds(remainder / 1_000, remainder % 1_000)
    )
}

fn trim_seconds(seconds: u128, millis: u128) -> String {
    if millis == 0 {
        return format!("{seconds}s");
    }
    let mut fraction = format!("{millis:03}");
    while fraction.ends_with('0') {
        fraction.pop();
    }
    format!("{seconds}.{fraction}s")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn description_lists_every_agent() {
        let tool = TaskTool::without_manager();
        let description = tool.description();
        for name in ["explore", "general", "research", "review"] {
            assert!(description.contains(name), "missing {name}: {description}");
        }
        assert!(description.contains("Do NOT delegate"));
        assert!(description.contains("self-contained"));
        // Repeated calls reuse the cached string.
        assert!(std::ptr::eq(description, tool.description()));
    }

    #[test]
    fn task_schema_is_strict() {
        let tool = TaskTool::without_manager();
        let schema = tool.parameters_schema();
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(schema["required"], json!(["description", "prompt"]));
        assert_eq!(tool.name(), "task");
        assert!(tool.is_parallel_safe());
        assert!(!tool.is_read_only());
    }

    #[test]
    fn formats_reports_with_patch_and_files() {
        let report = AgentReport {
            agent_id: "agent-1".into(),
            agent_type: "general".into(),
            status: "done".into(),
            summary: "did the thing".into(),
            files_read: vec!["a.txt".into()],
            files_changed: vec!["b.txt".into()],
            patch: "--- a/b.txt\n".into(),
            steps: 2,
            ..AgentReport::default()
        };
        let text = format_report(&report);
        assert!(text.starts_with("Sub-agent agent-1 (general) · done\n"));
        assert!(text.contains("Steps: 2 · tokens: 0"));
        assert!(text.contains("\nSummary:\ndid the thing\n"));
        assert!(text.contains("\nFiles read:\n- a.txt\n"));
        assert!(text.contains("\nFiles changed:\n- b.txt\n"));
        assert!(text.contains("\nPatch:\n--- a/b.txt\n"));
    }

    #[test]
    fn formats_durations_like_go() {
        assert_eq!(format_duration(Duration::from_millis(0)), "0ms");
        assert_eq!(format_duration(Duration::from_millis(12)), "12ms");
        assert_eq!(format_duration(Duration::from_millis(1_500)), "1.5s");
        assert_eq!(format_duration(Duration::from_millis(2_000)), "2s");
        assert_eq!(format_duration(Duration::from_millis(75_250)), "1m15.25s");
    }

    #[tokio::test]
    async fn execute_requires_arguments_and_manager() {
        let ctx = ToolContext::new(".");
        let tool = TaskTool::without_manager();
        let err = tool
            .execute(&ctx, json!({"description": "x", "prompt": "y"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no sub-agent manager"), "{err}");
    }

    #[tokio::test]
    async fn parent_context_is_scoped() {
        let seen =
            with_parent_tool_call_id("call-7", with_depth(2, async { parent_context() })).await;
        assert_eq!(seen.parent_tool_call_id, "call-7");
        assert_eq!(seen.depth, 2);
        assert_eq!(parent_context(), ParentContext::default());
    }
}
