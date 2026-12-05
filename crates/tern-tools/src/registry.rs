//! Tool abstraction, execution context, and the tool registry.
//!
//! Ported from `internal/tools/registry.go`.
//!
//! Every tool exposes a strict JSON schema for its arguments and reports a
//! small set of behavioural flags (read-only, web access, parallel safety)
//! that the permission and scheduling layers use. Results carry a metadata map
//! and an optional unified diff so callers can distinguish local edits from
//! external content.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use tern_provider::ToolDef;

use crate::bash::{BashTool, JobManager};
use crate::error::ToolError;
use crate::files::{EditTool, GlobTool, GrepTool, LSTool, MultiEditTool, ReadTool, WriteTool};
use crate::lsp::{LspManager, LspTool};
use crate::misc::{AskUserTool, TodoItem, TodoTool};
use crate::sandbox::SandboxPolicy;

/// Built-in tool names.
pub const TOOL_READ: &str = "read";
pub const TOOL_WRITE: &str = "write";
pub const TOOL_EDIT: &str = "edit";
pub const TOOL_MULTI_EDIT: &str = "multi_edit";
pub const TOOL_LS: &str = "ls";
pub const TOOL_GLOB: &str = "glob";
pub const TOOL_GREP: &str = "grep";
pub const TOOL_BASH: &str = "bash";
pub const TOOL_TODO: &str = "todo";
pub const TOOL_ASK_USER: &str = "ask_user";
pub const TOOL_LSP: &str = "lsp";

/// Number of characters a single tool result may carry before it is truncated.
pub const DEFAULT_OUTPUT_CAP: usize = 32_768;
/// Number of lines [`ReadTool`](crate::files::ReadTool) returns without an
/// explicit limit.
pub const DEFAULT_READ_LIMIT: usize = 200;
/// Default cap on matching lines returned by grep.
pub const DEFAULT_GREP_MAX_RESULTS: usize = 200;
/// Hard cap on the number of paths returned by glob.
pub const MAX_GLOB_MATCHES: usize = 500;

/// Which output stream produced a streaming chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputStream {
    /// Standard output of a child process.
    Stdout,
    /// Standard error of a child process.
    Stderr,
}

impl OutputStream {
    /// The lowercase wire name (`stdout` / `stderr`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

impl fmt::Display for OutputStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Callback receiving incremental process output as it is produced.
pub type StreamCallback = Arc<dyn Fn(OutputStream, &str) + Send + Sync>;

/// Callback invoked with the absolute path of a file immediately before a tool
/// mutates it. It is used for checkpointing and may abort the edit by
/// returning an error message.
pub type CheckpointCallback = Arc<dyn Fn(&Path) -> Result<(), String> + Send + Sync>;

/// Callback observing changes to the structured todo list.
pub type TodoUpdateCallback = Arc<dyn Fn(&[TodoItem]) + Send + Sync>;

/// Asks the user a question and returns their answer.
///
/// Sessions without an interactive user simply never install an
/// implementation, which makes [`AskUserTool`](crate::misc::AskUserTool) fail
/// with a clear error instead of blocking.
#[async_trait]
pub trait AskUser: Send + Sync {
    /// Asks `question`, optionally offering `options` as suggested answers.
    async fn ask(&self, question: String, options: Vec<String>) -> Result<String, ToolError>;
}

/// The outcome of a tool invocation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolResult {
    /// Textual result shown to the model.
    pub output: String,
    /// Marks an output that reports a failed operation (for example a
    /// non-zero shell exit) while still being valid tool output.
    pub is_error: bool,
    /// Structured details such as `files_read` or `exit_code`.
    pub metadata: Map<String, Value>,
    /// Unified diff describing the change a mutating tool applied.
    pub diff: Option<String>,
}

impl ToolResult {
    /// Builds a successful result with the given output.
    pub fn new(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: false,
            metadata: Map::new(),
            diff: None,
        }
    }

    /// Builds a result that reports a failed (but valid) tool operation.
    pub fn failure(output: impl Into<String>) -> Self {
        Self {
            is_error: true,
            ..Self::new(output)
        }
    }

    /// Adds a structured metadata entry.
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Attaches a unified diff.
    pub fn with_diff(mut self, diff: impl Into<String>) -> Self {
        self.diff = Some(diff.into());
        self
    }

    /// Marks the result as an error result.
    pub fn with_is_error(mut self, is_error: bool) -> Self {
        self.is_error = is_error;
        self
    }
}

/// Builds a JSON array of strings for tool metadata.
pub(crate) fn string_list(items: impl IntoIterator<Item = String>) -> Value {
    Value::Array(items.into_iter().map(Value::String).collect())
}

/// The ambient environment passed to every tool invocation.
///
/// Cloning is cheap: callbacks and the cancellation token are reference
/// counted.
#[derive(Clone, Default)]
pub struct ToolContext {
    /// Workspace root used to resolve relative paths.
    pub work_dir: PathBuf,
    /// Token that aborts long-running tools.
    pub cancellation: CancellationToken,
    /// Per-result character budget; zero means [`DEFAULT_OUTPUT_CAP`].
    pub output_cap: usize,
    /// Shell override used by [`BashTool`] (for example `"bash"` or `"zsh -e"`).
    pub shell: Option<String>,
    /// Extra environment variables for spawned shell commands. They win over
    /// inherited values.
    pub env: Vec<(String, String)>,
    /// Streaming output observer.
    pub on_output: Option<StreamCallback>,
    /// Pre-edit checkpoint recorder.
    pub checkpoint: Option<CheckpointCallback>,
    /// Interactive question handler; absent in non-interactive sessions.
    pub ask_user: Option<Arc<dyn AskUser>>,
    /// Todo list observer.
    pub on_todo_update: Option<TodoUpdateCallback>,
    /// OS-level sandbox applied to shell commands.
    pub sandbox: SandboxPolicy,
    /// Language-server manager used for diagnostics and code navigation.
    pub lsp: Option<Arc<LspManager>>,
}

impl fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolContext")
            .field("work_dir", &self.work_dir)
            .field("output_cap", &self.output_cap)
            .field("shell", &self.shell)
            .field("env", &self.env)
            .field("cancelled", &self.cancellation.is_cancelled())
            .field("streaming", &self.on_output.is_some())
            .field("checkpoint", &self.checkpoint.is_some())
            .field("ask_user", &self.ask_user.is_some())
            .field("todo_updates", &self.on_todo_update.is_some())
            .field("sandbox", &self.sandbox)
            .field("lsp", &self.lsp.is_some())
            .finish()
    }
}

impl ToolContext {
    /// Builds a context for `work_dir` with default limits and no callbacks.
    pub fn new(work_dir: impl Into<PathBuf>) -> Self {
        Self {
            work_dir: work_dir.into(),
            ..Self::default()
        }
    }

    /// Sets the cancellation token.
    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Sets the per-result character budget.
    pub fn with_output_cap(mut self, output_cap: usize) -> Self {
        self.output_cap = output_cap;
        self
    }

    /// Sets the shell override.
    pub fn with_shell(mut self, shell: impl Into<String>) -> Self {
        self.shell = Some(shell.into());
        self
    }

    /// Installs a streaming output observer.
    pub fn with_stream_callback(mut self, callback: StreamCallback) -> Self {
        self.on_output = Some(callback);
        self
    }

    /// Installs a pre-edit checkpoint recorder.
    pub fn with_checkpoint(mut self, callback: CheckpointCallback) -> Self {
        self.checkpoint = Some(callback);
        self
    }

    /// Installs an interactive question handler.
    pub fn with_ask_user(mut self, ask_user: Arc<dyn AskUser>) -> Self {
        self.ask_user = Some(ask_user);
        self
    }

    /// Installs a todo list observer.
    pub fn with_todo_update(mut self, callback: TodoUpdateCallback) -> Self {
        self.on_todo_update = Some(callback);
        self
    }

    /// Sets the OS-level sandbox applied to shell commands.
    pub fn with_sandbox(mut self, sandbox: SandboxPolicy) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// Installs a language-server manager for diagnostics and code navigation.
    pub fn with_lsp(mut self, lsp: Arc<LspManager>) -> Self {
        self.lsp = Some(lsp);
        self
    }

    /// Returns the workspace root, defaulting to the current directory.
    pub fn working_dir(&self) -> PathBuf {
        if self.work_dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            self.work_dir.clone()
        }
    }

    /// Returns the effective result character budget.
    pub fn output_limit(&self) -> usize {
        if self.output_cap == 0 {
            DEFAULT_OUTPUT_CAP
        } else {
            self.output_cap
        }
    }

    /// Truncates `text` to the context's output budget.
    pub fn truncate(&self, text: &str) -> String {
        truncate_once(text, self.output_limit())
    }

    /// Returns [`ToolError::Cancelled`] once the token has been cancelled.
    pub fn check_cancelled(&self, tool: &str) -> Result<(), ToolError> {
        if self.cancellation.is_cancelled() {
            Err(ToolError::cancelled(tool))
        } else {
            Ok(())
        }
    }

    /// Reports whether the invocation has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// Emits a streaming chunk to the observer, if any.
    pub fn emit_output(&self, stream: OutputStream, text: &str) {
        if let Some(callback) = &self.on_output {
            callback(stream, text);
        }
    }

    /// Runs the checkpoint recorder for `path`, if one is installed.
    pub fn record_checkpoint(&self, tool: &str, path: &Path) -> Result<(), ToolError> {
        match &self.checkpoint {
            Some(callback) => callback(path).map_err(|message| {
                ToolError::new(tool, format!("edit rejected by checkpoint hook: {message}"))
            }),
            None => Ok(()),
        }
    }

    /// Notifies the todo observer about a changed list.
    pub fn notify_todo_update(&self, items: &[TodoItem]) {
        if let Some(callback) = &self.on_todo_update {
            callback(items);
        }
    }
}

/// A callable function exposed to the model.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Stable tool identifier used in tool calls.
    fn name(&self) -> &'static str;

    /// Human-readable purpose shown to the model.
    fn description(&self) -> &'static str;

    /// Strict JSON Schema object describing the arguments.
    fn parameters_schema(&self) -> Value;

    /// Reports whether the tool never mutates the workspace.
    fn is_read_only(&self) -> bool {
        false
    }

    /// Reports whether the tool reaches the public network.
    fn is_web(&self) -> bool {
        false
    }

    /// Reports whether the tool may run concurrently with other parallel-safe
    /// tools.
    fn is_parallel_safe(&self) -> bool {
        false
    }

    /// Runs the tool with decoded JSON arguments.
    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError>;

    /// Releases resources owned by the tool (background jobs). The default is
    /// a no-op and must be idempotent.
    async fn shutdown(&self) -> Result<(), ToolError> {
        Ok(())
    }
}

/// Truncates `text` to at most `max_chars` characters and appends a marker
/// describing the truncation. Content that already fits is returned unchanged,
/// and a `max_chars` of zero leaves the text untouched.
///
/// The marker is `\n[... truncated: showing X of Y chars ...]`.
pub fn truncate_once(text: &str, max_chars: usize) -> String {
    if max_chars == 0 || text.len() <= max_chars {
        return text.to_string();
    }
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let shown: String = text.chars().take(max_chars).collect();
    format!("{shown}\n[... truncated: showing {max_chars} of {total} chars ...]")
}

type ToolMap = BTreeMap<&'static str, Arc<dyn Tool>>;

/// A set of tools keyed by name. It is safe for concurrent use and cheap to
/// clone (tools are reference counted).
///
/// [`Registry::default`] (and [`Registry::empty`]) start with no tools, while
/// [`Registry::new`] registers every built-in tool. The registry also owns the
/// [`JobManager`] shared by its bash tool, so callers can inspect and kill
/// live background jobs through [`Registry::job_manager`].
#[derive(Clone, Default)]
pub struct Registry {
    tools: Arc<RwLock<ToolMap>>,
    jobs: Arc<JobManager>,
    lsp: Arc<RwLock<Option<Arc<LspManager>>>>,
}

impl Registry {
    /// Returns a registry containing no tools.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Returns a registry containing every built-in tool.
    ///
    /// The registry owns background-job bookkeeping for the bash tool; call
    /// [`Registry::close`] when it is no longer needed to terminate running
    /// jobs.
    pub fn new() -> Self {
        let registry = Self::empty();
        let jobs = Arc::clone(&registry.jobs);
        registry.register(Arc::new(ReadTool::new()));
        registry.register(Arc::new(WriteTool::new()));
        registry.register(Arc::new(EditTool::new()));
        registry.register(Arc::new(MultiEditTool::new()));
        registry.register(Arc::new(LSTool::new()));
        registry.register(Arc::new(GlobTool::new()));
        registry.register(Arc::new(GrepTool::new()));
        registry.register(Arc::new(BashTool::with_jobs(jobs)));
        registry.register(Arc::new(TodoTool::new()));
        registry.register(Arc::new(AskUserTool::new()));
        registry
    }

    /// Returns a registry containing every built-in tool plus the [`LspTool`]
    /// backed by `lsp`.
    ///
    /// The LSP tool is not part of the default set so that the built-in tool
    /// count stays stable for callers that opt out of language servers.
    pub fn with_lsp(lsp: Arc<LspManager>) -> Self {
        let registry = Self::new();
        registry.set_lsp(Arc::clone(&lsp));
        registry.register(Arc::new(LspTool::new(lsp)));
        registry
    }

    /// Returns the job manager shared by the registry's bash tool.
    pub fn job_manager(&self) -> Arc<JobManager> {
        Arc::clone(&self.jobs)
    }

    /// Returns the language-server manager, when one is installed.
    pub fn lsp(&self) -> Option<Arc<LspManager>> {
        self.lsp.read().ok().and_then(|lsp| lsp.clone())
    }

    /// Installs `lsp` as the registry's language-server manager.
    pub fn set_lsp(&self, lsp: Arc<LspManager>) {
        if let Ok(mut slot) = self.lsp.write() {
            *slot = Some(lsp);
        }
    }

    /// Adds or replaces a tool.
    ///
    /// # Panics
    ///
    /// Panics when the tool name is empty, which is a programming error.
    pub fn register(&self, tool: Arc<dyn Tool>) {
        let name = tool.name();
        assert!(
            !name.is_empty(),
            "tools: cannot register a tool with an empty name"
        );
        if let Ok(mut tools) = self.tools.write() {
            tools.insert(name, tool);
        }
    }

    /// Convenience wrapper around [`Registry::register`] for owned tools.
    pub fn register_tool<T: Tool + 'static>(&self, tool: T) {
        self.register(Arc::new(tool));
    }

    /// Returns the named tool.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.read().ok()?.get(name).cloned()
    }

    /// Reports whether a tool with this name is registered.
    pub fn contains(&self, name: &str) -> bool {
        self.tools
            .read()
            .map(|tools| tools.contains_key(name))
            .unwrap_or(false)
    }

    /// Returns the registered tool names sorted lexicographically.
    pub fn names(&self) -> Vec<String> {
        match self.tools.read() {
            Ok(tools) => tools.keys().map(|name| (*name).to_string()).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Returns the registered tools sorted by name.
    pub fn list(&self) -> Vec<Arc<dyn Tool>> {
        match self.tools.read() {
            Ok(tools) => tools.values().cloned().collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Returns provider tool definitions sorted deterministically by name.
    ///
    /// Stable ordering matters for prompt-prefix caching.
    pub fn definitions(&self) -> Vec<ToolDef> {
        self.list()
            .into_iter()
            .map(|tool| ToolDef::new(tool.name(), tool.description(), tool.parameters_schema()))
            .collect()
    }

    /// Returns a new registry containing only the named tools. Unknown names
    /// are ignored.
    pub fn subset(&self, names: &[&str]) -> Self {
        let out = Self::empty();
        for name in names {
            if let Some(tool) = self.get(name) {
                out.register(tool);
            }
        }
        out
    }

    /// Returns a new registry excluding the named tools.
    pub fn without(&self, names: &[&str]) -> Self {
        let out = Self::empty();
        for tool in self.list() {
            if !names.contains(&tool.name()) {
                out.register(tool);
            }
        }
        out
    }

    /// Releases resources owned by registered tools, in name order.
    pub async fn close(&self) -> Result<(), ToolError> {
        let mut errors = Vec::new();
        for tool in self.list() {
            if let Err(err) = tool.shutdown().await {
                errors.push(format!("{}: {err}", tool.name()));
            }
        }
        // Closing the shared manager is idempotent; it also covers registries
        // that never registered the bash tool.
        if let Err(err) = self.jobs.close().await {
            errors.push(format!("jobs: {err}"));
        }
        if let Some(lsp) = self.lsp() {
            lsp.shutdown_all();
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ToolError::new("tools", errors.join("; ")))
        }
    }
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry")
            .field("tools", &self.names())
            .finish()
    }
}

/// Returns a fresh instance of every built-in tool.
pub fn builtin_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ReadTool::new()),
        Arc::new(WriteTool::new()),
        Arc::new(EditTool::new()),
        Arc::new(MultiEditTool::new()),
        Arc::new(LSTool::new()),
        Arc::new(GlobTool::new()),
        Arc::new(GrepTool::new()),
        Arc::new(BashTool::new()),
        Arc::new(TodoTool::new()),
        Arc::new(AskUserTool::new()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn truncate_once_cases() {
        assert_eq!(truncate_once("hello", 10), "hello");
        assert_eq!(truncate_once("12345", 5), "12345");
        assert_eq!(truncate_once("hello", 0), "hello");
        assert_eq!(
            truncate_once("abcdefghij", 4),
            "abcd\n[... truncated: showing 4 of 10 chars ...]"
        );
        let multi = truncate_once("héllo wörld", 5);
        assert!(multi.starts_with("héllo"), "{multi}");
        assert!(
            multi.contains("[... truncated: showing 5 of 11 chars ...]"),
            "{multi}"
        );
        // A short multi-byte string is never split.
        assert_eq!(truncate_once("héllo", 50), "héllo");
    }

    #[test]
    fn definitions_are_sorted_and_strict() {
        let registry = Registry::empty();
        registry.register_tool(WriteTool::new());
        registry.register_tool(GlobTool::new());
        registry.register_tool(ReadTool::new());
        registry.register_tool(LSTool::new());

        let defs = registry.definitions();
        let names: Vec<&str> = defs.iter().map(|def| def.name.as_str()).collect();
        assert_eq!(names, vec![TOOL_GLOB, TOOL_LS, TOOL_READ, TOOL_WRITE]);

        // Repeated calls must be stable.
        let again = registry.definitions();
        assert_eq!(
            defs.iter().map(|d| &d.name).collect::<Vec<_>>(),
            again.iter().map(|d| &d.name).collect::<Vec<_>>()
        );

        for def in &defs {
            let params: Map<String, Value> = def
                .parameters
                .as_object()
                .unwrap_or_else(|| panic!("{}: schema is not an object", def.name))
                .clone();
            assert_eq!(params["type"], json!("object"));
            assert_eq!(params["additionalProperties"], json!(false));
            assert!(params["properties"].is_object());
            assert!(!def.description.is_empty());
        }
    }

    #[test]
    fn subset_without_and_get() {
        let registry = Registry::empty();
        registry.register_tool(ReadTool::new());
        registry.register_tool(WriteTool::new());
        registry.register_tool(LSTool::new());

        assert!(registry.get(TOOL_READ).is_some());
        assert!(registry.get("nope").is_none());

        let subset = registry.subset(&[TOOL_READ, "nope", TOOL_LS]);
        assert_eq!(
            subset.names(),
            vec![TOOL_LS.to_string(), TOOL_READ.to_string()]
        );
        assert!(subset.get(TOOL_WRITE).is_none());

        let without = registry.without(&[TOOL_READ]);
        assert!(without.get(TOOL_READ).is_none());
        assert!(without.get(TOOL_WRITE).is_some());
    }

    #[tokio::test]
    async fn new_registry_closes_cleanly() {
        let registry = Registry::new();
        assert_eq!(registry.names().len(), builtin_tools().len());
        registry.close().await.unwrap();
        registry.close().await.unwrap();
    }

    #[tokio::test]
    async fn registry_exposes_shared_job_manager() {
        use crate::test_support::{run_tool, workspace};
        use serde_json::json;

        let dir = workspace();
        let registry = Registry::new();
        let jobs = registry.job_manager();
        let bash = registry.get(TOOL_BASH).expect("bash tool");
        let ctx = ToolContext::new(dir.path()).with_output_cap(1 << 20);
        let res = run_tool(
            bash.as_ref(),
            &ctx,
            json!({"command": "exec sleep 30", "background": true}),
        )
        .await
        .unwrap();
        let job_id = res.metadata["job_id"].as_str().expect("job id").to_string();
        assert!(jobs.snapshot(&job_id).is_some(), "{}", res.output);
        assert!(registry.job_manager().kill_job(&job_id));
        registry.close().await.unwrap();
    }

    #[tokio::test]
    async fn with_lsp_registers_the_lsp_tool() {
        use crate::lsp::LspManager;
        use crate::test_support::workspace;

        let dir = workspace();
        let lsp = Arc::new(LspManager::new(dir.path()));
        let registry = Registry::with_lsp(Arc::clone(&lsp));
        assert_eq!(registry.names().len(), builtin_tools().len() + 1);
        assert!(registry.contains(TOOL_LSP));
        assert!(registry.lsp().is_some());
        let tool = registry.get(TOOL_LSP).expect("lsp tool");
        assert!(tool.is_read_only());
        assert_eq!(tool.name(), TOOL_LSP);
        registry.close().await.unwrap();
    }

    #[test]
    fn context_carries_sandbox_and_lsp_settings() {
        use crate::lsp::LspManager;
        use crate::sandbox::SandboxPolicy;

        let ctx = ToolContext::new(".");
        assert_eq!(ctx.sandbox, SandboxPolicy::default());
        assert!(ctx.lsp.is_none());

        let lsp = Arc::new(LspManager::new("/tmp/ws"));
        let ctx = ctx
            .with_sandbox(SandboxPolicy::enabled(false))
            .with_lsp(Arc::clone(&lsp));
        assert!(ctx.sandbox.enabled);
        assert!(!ctx.sandbox.allow_network);
        assert!(matches!(&ctx.lsp, Some(installed) if Arc::ptr_eq(installed, &lsp)));
    }

    #[test]
    fn context_defaults_and_helpers() {
        let ctx = ToolContext::new(".");
        assert_eq!(ctx.output_limit(), DEFAULT_OUTPUT_CAP);
        assert_eq!(ctx.working_dir(), PathBuf::from("."));
        assert_eq!(ctx.truncate("abc"), "abc");
        assert!(!ctx.is_cancelled());
        ctx.check_cancelled(TOOL_READ).unwrap();

        let token = CancellationToken::new();
        token.cancel();
        let ctx = ToolContext::new(".")
            .with_cancellation(token)
            .with_output_cap(2);
        assert!(ctx.is_cancelled());
        assert!(ctx.check_cancelled(TOOL_READ).unwrap_err().is_cancelled());
        assert_eq!(
            ctx.truncate("abcdef"),
            "ab\n[... truncated: showing 2 of 6 chars ...]"
        );
    }

    #[test]
    fn checkpoint_and_stream_callbacks_fire() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let ctx = ToolContext::new(".").with_checkpoint(Arc::new(move |path: &Path| {
            sink.lock().unwrap().push(path.display().to_string());
            Ok(())
        }));

        ctx.record_checkpoint(TOOL_WRITE, Path::new("/tmp/x"))
            .unwrap();
        assert_eq!(seen.lock().unwrap().as_slice(), ["/tmp/x"]);

        let rejecting =
            ToolContext::new(".").with_checkpoint(Arc::new(|_: &Path| Err("nope".into())));
        let err = rejecting
            .record_checkpoint(TOOL_WRITE, Path::new("/tmp/x"))
            .unwrap_err();
        assert!(err.to_string().contains("rejected"), "{err}");

        let chunks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&chunks);
        let ctx =
            ToolContext::new(".").with_stream_callback(Arc::new(move |stream, text: &str| {
                sink.lock().unwrap().push(format!("{stream}:{text}"));
            }));
        ctx.emit_output(OutputStream::Stdout, "out");
        ctx.emit_output(OutputStream::Stderr, "err");
        assert_eq!(
            chunks.lock().unwrap().as_slice(),
            ["stdout:out", "stderr:err"]
        );
    }
}
