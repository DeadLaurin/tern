//! Descriptive aliases and small conveniences.
//!
//! Ported from `internal/subagent/aliases.go`. The aliases keep the API
//! approachable without changing behaviour: they are the same types, constants
//! and functions under the names the rest of Tern (and the Go original) uses.
//!
//! This module also owns model resolution for a sub-agent definition, because
//! the effective model is the only "alias" a definition can carry: a task
//! override, then the definition's own model, then the manager default, then
//! [`DEFAULT_AGENT_MODEL`].

use std::path::Path;

use crate::loader::LoaderError;
use crate::locks::{Workcopy, WorkcopyError};
use crate::manager::Manager;
use crate::render::{AgentView, StepView};
use crate::types::{
    AGENT_GENERAL, AgentReport, AgentStatus, DEFAULT_AGENT_MODEL, Definition,
    EVENT_SUBAGENT_APPROVAL, EVENT_SUBAGENT_DELTA, EVENT_SUBAGENT_END, EVENT_SUBAGENT_START,
    EVENT_SUBAGENT_STEP, Event, STATUS_CANCELLED, STATUS_DONE, STATUS_FAILED, STATUS_LIMIT_REACHED,
    STATUS_QUEUED, STATUS_RUNNING, STATUS_WAITING_APPROVAL, Task, builtin_definitions,
};

/// An alias for [`Definition`].
pub type AgentDefinition = Definition;
/// An alias for [`crate::manager::Config`].
pub type ManagerConfig = crate::manager::Config;
/// An alias for [`Event`].
pub type SubagentEvent = Event;
/// An alias for [`Task`].
pub type SubagentTask = Task;
/// An alias for [`AgentReport`].
pub type Report = AgentReport;
/// An alias for [`StepView`].
pub type Step = StepView;
/// An alias for [`AgentView`].
pub type View = AgentView;

/// Alias for [`EVENT_SUBAGENT_START`].
pub const EVENT_START: &str = EVENT_SUBAGENT_START;
/// Alias for [`EVENT_SUBAGENT_STEP`].
pub const EVENT_STEP: &str = EVENT_SUBAGENT_STEP;
/// Alias for [`EVENT_SUBAGENT_DELTA`].
pub const EVENT_DELTA: &str = EVENT_SUBAGENT_DELTA;
/// Alias for [`EVENT_SUBAGENT_END`].
pub const EVENT_END: &str = EVENT_SUBAGENT_END;
/// Alias for [`EVENT_SUBAGENT_APPROVAL`].
pub const EVENT_APPROVAL: &str = EVENT_SUBAGENT_APPROVAL;

/// Alias for [`STATUS_QUEUED`].
pub const STATUS_QUEUED_ALIAS: &str = STATUS_QUEUED;
/// Alias for [`STATUS_RUNNING`].
pub const STATUS_RUNNING_ALIAS: &str = STATUS_RUNNING;
/// Alias for [`STATUS_WAITING_APPROVAL`].
pub const STATUS_WAITING_APPROVAL_ALIAS: &str = STATUS_WAITING_APPROVAL;
/// Alias for [`STATUS_DONE`].
pub const STATUS_DONE_ALIAS: &str = STATUS_DONE;
/// Alias for [`STATUS_FAILED`].
pub const STATUS_FAILED_ALIAS: &str = STATUS_FAILED;
/// Alias for [`STATUS_CANCELLED`].
pub const STATUS_CANCELLED_ALIAS: &str = STATUS_CANCELLED;
/// Alias for [`STATUS_LIMIT_REACHED`].
pub const STATUS_LIMIT_REACHED_ALIAS: &str = STATUS_LIMIT_REACHED;

/// Returns the built-in agent definitions sorted by name.
pub fn builtin_agents() -> Vec<Definition> {
    builtin_definitions()
}

/// Loads built-in plus global and project agent definitions.
pub fn load_agents(
    global_config_dir: impl AsRef<Path>,
    work_dir: impl AsRef<Path>,
) -> Result<Vec<Definition>, LoaderError> {
    crate::loader::load_definitions(
        global_config_dir.as_ref().to_path_buf(),
        work_dir.as_ref().to_path_buf(),
    )
}

/// Returns one loaded definition by name.
pub fn load_agent(
    global_config_dir: impl AsRef<Path>,
    work_dir: impl AsRef<Path>,
    name: &str,
) -> Result<Option<Definition>, LoaderError> {
    crate::loader::Loader::new(
        global_config_dir.as_ref().to_path_buf(),
        work_dir.as_ref().to_path_buf(),
    )
    .get(name)
}

/// Renders one block; alias for [`crate::render::render_agent`].
pub fn render_block(view: &AgentView, expanded: bool) -> String {
    crate::render::render_agent(view, expanded)
}

/// Renders one block; alias for [`crate::render::render_agent`].
pub fn render_agent_block(view: &AgentView, expanded: bool) -> String {
    crate::render::render_agent(view, expanded)
}

/// Renders a stack of blocks; alias for [`crate::render::render_group`].
pub fn render_agent_group(views: &[AgentView], expanded: bool) -> String {
    crate::render::render_group(views, expanded)
}

/// Prepares a disposable copy of `work_dir`.
pub fn isolate_workspace(work_dir: impl AsRef<Path>) -> Result<Workcopy, WorkcopyError> {
    Workcopy::prepare(work_dir)
}

/// Resolves the model a sub-agent definition should use.
///
/// Precedence, first non-empty value wins:
///
/// 1. the task's explicit model override;
/// 2. the definition's model;
/// 3. the manager's default model;
/// 4. [`DEFAULT_AGENT_MODEL`].
///
/// Values are trimmed, so a whitespace-only override is ignored rather than
/// sent to the provider.
pub fn resolve_agent_model(
    task_model: &str,
    definition_model: &str,
    default_model: &str,
) -> String {
    for candidate in [task_model, definition_model, default_model] {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    DEFAULT_AGENT_MODEL.to_string()
}

/// Reports whether an agent type name refers to the general agent.
pub fn is_general_agent(name: &str) -> bool {
    name.trim() == AGENT_GENERAL
}

impl Manager {
    /// Alias for [`Manager::cancel_one`].
    pub fn cancel(&self, id: &str) -> bool {
        self.cancel_one(id)
    }

    /// Alias for [`Manager::list`].
    pub fn active(&self) -> Vec<AgentStatus> {
        self.list()
    }

    /// Cancels all agents and waits for them to finish.
    pub async fn close(&self) {
        self.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_agents_are_sorted() {
        let names: Vec<String> = builtin_agents()
            .into_iter()
            .map(|definition| definition.name)
            .collect();
        assert_eq!(names, vec!["explore", "general", "research", "review"]);
    }

    #[test]
    fn model_resolution_prefers_the_most_specific_value() {
        assert_eq!(
            resolve_agent_model(" task-model ", "definition-model", "default"),
            "task-model"
        );
        assert_eq!(
            resolve_agent_model("  ", "definition-model", "default"),
            "definition-model"
        );
        assert_eq!(resolve_agent_model("", "", "default"), "default");
        assert_eq!(resolve_agent_model("", "", ""), DEFAULT_AGENT_MODEL);
    }

    #[test]
    fn general_agent_alias() {
        assert!(is_general_agent(" general "));
        assert!(!is_general_agent("explore"));
    }
}
