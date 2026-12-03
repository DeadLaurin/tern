//! Shared helpers for the crate's unit tests.

use std::fs;
use std::path::Path;

use serde_json::Value;
use tempfile::TempDir;

use crate::error::ToolError;
use crate::registry::{Tool, ToolContext, ToolResult};

/// Creates a temporary workspace directory.
pub fn workspace() -> TempDir {
    TempDir::new().expect("create temporary workspace")
}

/// Writes `content` to `path`, creating parent directories as needed.
pub fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent directory");
    }
    fs::write(path, content).expect("write test file");
}

/// Builds a context rooted at `dir` with a generous output budget.
pub fn ctx_for(dir: &Path) -> ToolContext {
    ToolContext::new(dir).with_output_cap(1 << 20)
}

/// Runs a tool with JSON arguments.
pub async fn run_tool(
    tool: &dyn Tool,
    ctx: &ToolContext,
    args: Value,
) -> Result<ToolResult, ToolError> {
    tool.execute(ctx, args).await
}
