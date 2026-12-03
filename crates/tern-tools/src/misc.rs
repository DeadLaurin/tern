//! Task-list and user-interaction tools.
//!
//! Ported from `internal/tools/misc.go`.

use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::error::ToolError;
use crate::registry::{TOOL_ASK_USER, TOOL_TODO, Tool, ToolContext, ToolResult};

/// A todo item has not been started.
pub const TODO_PENDING: &str = "pending";
/// A todo item is currently being worked on.
pub const TODO_IN_PROGRESS: &str = "in_progress";
/// A todo item is finished.
pub const TODO_COMPLETED: &str = "completed";
/// A todo item was abandoned.
pub const TODO_CANCELLED: &str = "cancelled";

/// Reports whether `status` is a supported todo state.
pub fn valid_todo_status(status: &str) -> bool {
    matches!(
        status,
        TODO_PENDING | TODO_IN_PROGRESS | TODO_COMPLETED | TODO_CANCELLED
    )
}

/// One entry in the agent's structured task list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoItem {
    /// Stable item identifier.
    pub id: String,
    /// What needs to be done.
    pub content: String,
    /// One of the `TODO_*` statuses.
    pub status: String,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Holds the current task list. It is safe for concurrent use.
#[derive(Debug, Default)]
pub struct TodoStore {
    items: Mutex<Vec<TodoItem>>,
}

impl TodoStore {
    /// Returns an empty todo store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a copy of the current list.
    pub fn items(&self) -> Vec<TodoItem> {
        lock(&self.items).clone()
    }

    /// Validates and replaces the whole list, reporting whether it changed.
    pub fn replace(&self, items: Vec<TodoItem>) -> Result<bool, ToolError> {
        let mut next = Vec::with_capacity(items.len());
        let mut seen = std::collections::BTreeSet::new();
        for (index, item) in items.into_iter().enumerate() {
            let item = TodoItem {
                id: item.id.trim().to_string(),
                content: item.content.trim().to_string(),
                status: item.status.trim().to_string(),
            };
            if item.id.is_empty() {
                return Err(ToolError::new(
                    TOOL_TODO,
                    format!("item {} is missing an id", index + 1),
                ));
            }
            if item.content.is_empty() {
                return Err(ToolError::new(
                    TOOL_TODO,
                    format!("item {:?} is missing content", item.id),
                ));
            }
            if !valid_todo_status(&item.status) {
                return Err(ToolError::new(
                    TOOL_TODO,
                    format!(
                        "item {:?} has invalid status {:?} (want pending, in_progress, completed, or cancelled)",
                        item.id, item.status
                    ),
                ));
            }
            if !seen.insert(item.id.clone()) {
                return Err(ToolError::new(
                    TOOL_TODO,
                    format!("duplicate item id {:?}", item.id),
                ));
            }
            next.push(item);
        }

        let mut current = lock(&self.items);
        if *current == next {
            return Ok(false);
        }
        *current = next;
        Ok(true)
    }
}

/// Maintains the agent's structured task list.
#[derive(Debug, Clone)]
pub struct TodoTool {
    store: std::sync::Arc<TodoStore>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TodoArgs {
    #[serde(default)]
    todos: Vec<TodoItem>,
}

impl Default for TodoTool {
    fn default() -> Self {
        Self::new()
    }
}

impl TodoTool {
    /// Returns a todo tool with its own store.
    pub fn new() -> Self {
        Self {
            store: std::sync::Arc::new(TodoStore::new()),
        }
    }

    /// Returns a todo tool backed by `store`.
    pub fn with_store(store: std::sync::Arc<TodoStore>) -> Self {
        Self { store }
    }

    /// Returns the tool's todo store.
    pub fn store(&self) -> &std::sync::Arc<TodoStore> {
        &self.store
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "The complete task list, replacing the previous list.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "string", "description": "Stable item identifier."},
                            "content": {"type": "string", "description": "What needs to be done."},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "cancelled"]}
                        },
                        "required": ["id", "content", "status"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["todos"],
            "additionalProperties": false
        })
    }
}

#[async_trait]
impl Tool for TodoTool {
    fn name(&self) -> &'static str {
        TOOL_TODO
    }

    fn description(&self) -> &'static str {
        "Maintain a structured task list. Send the complete list of todos; each item has an id, content, and status (pending, in_progress, completed, cancelled)."
    }

    fn parameters_schema(&self) -> Value {
        Self::schema()
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: TodoArgs = crate::files::parse_args(TOOL_TODO, &args)?;
        let changed = self.store.replace(args.todos)?;
        let items = self.store.items();
        if changed {
            ctx.notify_todo_update(&items);
        }

        let metadata = Map::from_iter([
            ("todo_count".to_string(), json!(items.len())),
            ("changed".to_string(), json!(changed)),
        ]);
        if items.is_empty() {
            return Ok(ToolResult {
                output: "todo list cleared".to_string(),
                metadata,
                ..ToolResult::default()
            });
        }

        let mut out = String::new();
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                out.push('\n');
            }
            out.push_str(&format!(
                "{}. [{}] {} (id: {})",
                index + 1,
                item.status,
                item.content,
                item.id
            ));
        }
        Ok(ToolResult {
            output: ctx.truncate(&out),
            metadata,
            ..ToolResult::default()
        })
    }
}

/// Asks the user a question.
#[derive(Debug, Default, Clone, Copy)]
pub struct AskUserTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AskUserArgs {
    question: String,
    #[serde(default)]
    options: Vec<String>,
}

impl AskUserTool {
    /// Returns the ask_user tool.
    pub fn new() -> Self {
        Self
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "question": {"type": "string", "description": "The question to ask."},
                "options": {
                    "type": "array",
                    "description": "Optional list of suggested answers.",
                    "items": {"type": "string"}
                }
            },
            "required": ["question"],
            "additionalProperties": false
        })
    }
}

#[async_trait]
impl Tool for AskUserTool {
    fn name(&self) -> &'static str {
        TOOL_ASK_USER
    }

    fn description(&self) -> &'static str {
        "Ask the user a question, optionally with a list of suggested options, and return their answer."
    }

    fn parameters_schema(&self) -> Value {
        Self::schema()
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args: AskUserArgs = crate::files::parse_args(TOOL_ASK_USER, &args)?;
        let question = args.question.trim().to_string();
        if question.is_empty() {
            return Err(ToolError::new(
                TOOL_ASK_USER,
                "missing required argument \"question\"",
            ));
        }
        let Some(ask_user) = &ctx.ask_user else {
            return Err(ToolError::new(
                TOOL_ASK_USER,
                "unavailable in this non-interactive session",
            ));
        };
        let answer = ask_user.ask(question.clone(), args.options.clone()).await?;
        Ok(ToolResult::new(answer)
            .with_metadata("question", json!(question))
            .with_metadata(
                "options",
                Value::Array(args.options.into_iter().map(Value::String).collect()),
            ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::registry::AskUser;
    use crate::test_support::{ctx_for, run_tool, workspace};

    struct RecordingAskUser {
        question: Mutex<String>,
        options: Mutex<Vec<String>>,
        answer: String,
    }

    #[async_trait]
    impl AskUser for RecordingAskUser {
        async fn ask(&self, question: String, options: Vec<String>) -> Result<String, ToolError> {
            *self.question.lock().unwrap() = question;
            *self.options.lock().unwrap() = options;
            Ok(self.answer.clone())
        }
    }

    #[tokio::test]
    async fn todo_validates_updates_and_clears() {
        let dir = workspace();
        let updates: Arc<Mutex<Vec<Vec<TodoItem>>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&updates);
        let ctx = ctx_for(dir.path()).with_todo_update(Arc::new(move |items: &[TodoItem]| {
            sink.lock().unwrap().push(items.to_vec());
        }));
        let store = Arc::new(TodoStore::new());
        let tool = TodoTool::with_store(Arc::clone(&store));

        let res = run_tool(
            &tool,
            &ctx,
            json!({"todos": [
                {"id": "1", "content": "write code", "status": "in_progress"},
                {"id": "2", "content": "run tests", "status": "pending"}
            ]}),
        )
        .await
        .unwrap();
        assert!(
            res.output.contains("[in_progress] write code (id: 1)"),
            "{}",
            res.output
        );
        assert!(
            res.output.contains("[pending] run tests (id: 2)"),
            "{}",
            res.output
        );
        assert_eq!(updates.lock().unwrap().len(), 1);
        assert_eq!(updates.lock().unwrap()[0].len(), 2);
        assert_eq!(store.items()[0].status, TODO_IN_PROGRESS);
        assert_eq!(res.metadata["changed"], json!(true));

        // Re-sending the same list does not fire a second callback.
        run_tool(
            &tool,
            &ctx,
            json!({"todos": [
                {"id": "1", "content": "write code", "status": "in_progress"},
                {"id": "2", "content": "run tests", "status": "pending"}
            ]}),
        )
        .await
        .unwrap();
        assert_eq!(updates.lock().unwrap().len(), 1);

        // Completing the list fires an update.
        run_tool(
            &tool,
            &ctx,
            json!({"todos": [{"id": "1", "content": "write code", "status": "completed"}]}),
        )
        .await
        .unwrap();
        {
            let updates = updates.lock().unwrap();
            assert_eq!(updates.len(), 2);
            assert_eq!(updates[1][0].status, TODO_COMPLETED);
        }

        let err = run_tool(
            &tool,
            &ctx,
            json!({"todos": [{"id": "1", "content": "x", "status": "bogus"}]}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("invalid status"), "{err}");
        // The `status` enum is part of the schema but the runtime still
        // validates unknown values.
        assert!(valid_todo_status("pending"));
        assert!(!valid_todo_status("bogus"));

        let err = run_tool(
            &tool,
            &ctx,
            json!({"todos": [
                {"id": "1", "content": "x", "status": "pending"},
                {"id": "1", "content": "y", "status": "pending"}
            ]}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("duplicate"), "{err}");

        let res = run_tool(&tool, &ctx, json!({"todos": []})).await.unwrap();
        assert!(res.output.contains("cleared"), "{}", res.output);
    }

    #[tokio::test]
    async fn todo_store_rejects_missing_fields() {
        let store = TodoStore::new();
        let err = store
            .replace(vec![TodoItem {
                id: " ".into(),
                content: "x".into(),
                status: TODO_PENDING.into(),
            }])
            .unwrap_err();
        assert!(err.to_string().contains("missing an id"), "{err}");

        let err = store
            .replace(vec![TodoItem {
                id: "1".into(),
                content: " ".into(),
                status: TODO_PENDING.into(),
            }])
            .unwrap_err();
        assert!(err.to_string().contains("missing content"), "{err}");

        assert!(
            store
                .replace(vec![TodoItem {
                    id: "1".into(),
                    content: "x".into(),
                    status: TODO_COMPLETED.into(),
                }])
                .unwrap()
        );
        assert!(store.replace(Vec::new()).unwrap());
        assert!(!store.replace(Vec::new()).unwrap());
    }

    #[tokio::test]
    async fn ask_user_answers_and_requires_interactive_session() {
        let dir = workspace();
        let ask = Arc::new(RecordingAskUser {
            question: Mutex::new(String::new()),
            options: Mutex::new(Vec::new()),
            answer: "yes".to_string(),
        });
        let ctx = ctx_for(dir.path()).with_ask_user(ask.clone());
        let res = run_tool(
            &AskUserTool::new(),
            &ctx,
            json!({"question": "Proceed?", "options": ["yes", "no"]}),
        )
        .await
        .unwrap();
        assert_eq!(res.output, "yes");
        assert_eq!(*ask.question.lock().unwrap(), "Proceed?");
        assert_eq!(ask.options.lock().unwrap().as_slice(), ["yes", "no"]);
        assert_eq!(res.metadata["question"], json!("Proceed?"));

        let err = run_tool(&AskUserTool::new(), &ctx, json!({"question": "  "}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("question"), "{err}");

        let non_interactive = ctx_for(dir.path());
        let err = run_tool(
            &AskUserTool::new(),
            &non_interactive,
            json!({"question": "hi"}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("non-interactive"), "{err}");
    }
}
