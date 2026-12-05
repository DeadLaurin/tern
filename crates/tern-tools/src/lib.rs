//! `tern-tools` — experimental Rust port of tern's `internal/tools` package.
//!
//! The crate provides the built-in tools an agent can call, each publishing a
//! strict JSON schema for its arguments:
//!
//! * [`files`]: `read`, `write`, `edit`, `multi_edit`, `ls`, `glob`, and
//!   `grep`. Every path is resolved through [`tern_safepath`], so traversal
//!   outside the workspace, symlinked escapes, FIFOs, and oversized files are
//!   rejected before a tool opens anything.
//! * [`bash`]: foreground and background shell execution with configurable
//!   shells, timeouts, cancellation, bounded output capture, and process-group
//!   cleanup so child trees never leak. [`sandbox`] can wrap those commands in
//!   an OS-level sandbox.
//! * [`misc`]: the structured `todo` list and the interactive `ask_user` tool.
//! * [`lsp`]: optional language-server diagnostics and code navigation.
//!
//! Tools are described by the [`Tool`] trait and collected in a [`Registry`],
//! which produces deterministic [`tern_provider::ToolDef`]s for the model
//! request. [`ToolContext`] carries the workspace root, a cancellation token,
//! the output budget, streaming and checkpoint callbacks, and shell settings.
//!
//! ```no_run
//! # async fn run() -> Result<(), tern_tools::ToolError> {
//! use serde_json::json;
//! use tern_tools::{Registry, ToolContext};
//!
//! let registry = Registry::new();
//! let ctx = ToolContext::new(".");
//! let read = registry.get("read").expect("read tool");
//! let result = read.execute(&ctx, json!({"path": "README.md"})).await?;
//! println!("{}", result.output);
//! # Ok(())
//! # }
//! ```

pub mod bash;
pub mod error;
pub mod files;
pub mod lsp;
pub mod misc;
pub mod registry;
pub mod sandbox;

#[cfg(test)]
mod test_support;

pub use bash::{
    BashTool, BoundedBuffer, DEFAULT_BASH_TIMEOUT_SECS, JobManager, JobSnapshot, JobStatus,
    MAX_BASH_TIMEOUT_SECS, NON_INTERACTIVE_DEFAULTS, non_interactive_env, shell_spec,
};
pub use error::ToolError;
pub use files::{
    EditTool, GlobTool, GrepTool, LSTool, MAX_DIFF_BYTES, MAX_EDIT_FILE_BYTES, MAX_GREP_FILE_BYTES,
    MAX_READ_FILE_BYTES, MultiEditTool, ReadTool, WriteTool,
};
pub use lsp::{LspDiagnostic, LspManager, LspServerStatus, LspTool};
pub use misc::{
    AskUserTool, TODO_CANCELLED, TODO_COMPLETED, TODO_IN_PROGRESS, TODO_PENDING, TodoItem,
    TodoStore, TodoTool, valid_todo_status,
};
pub use registry::{
    AskUser, CheckpointCallback, DEFAULT_GREP_MAX_RESULTS, DEFAULT_OUTPUT_CAP, DEFAULT_READ_LIMIT,
    MAX_GLOB_MATCHES, OutputStream, Registry, StreamCallback, TOOL_ASK_USER, TOOL_BASH, TOOL_EDIT,
    TOOL_GLOB, TOOL_GREP, TOOL_LS, TOOL_LSP, TOOL_MULTI_EDIT, TOOL_READ, TOOL_TODO, TOOL_WRITE,
    TodoUpdateCallback, Tool, ToolContext, ToolResult, builtin_tools, truncate_once,
};
pub use sandbox::{SandboxPolicy, sandbox_backend, wrap_command};
