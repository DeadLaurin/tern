//! The permission engine: modes, decisions, policies and session grants.
//!
//! Ported from `internal/permission/permission.go`. The engine answers a single
//! question: may the agent run a particular tool call? It combines a coarse
//! permission [`Mode`] (ask, auto-edit, yolo, plan) with an explicit rule set
//! (per-tool, per-path and per-bash-command globs), a separate web policy, and a
//! set of built-in deny rules that are always active unless explicitly
//! disabled.
//!
//! Evaluation order is deliberately deny-first so that a broad allow rule can
//! never override a deny rule or a built-in safety guard. Sub-agents receive a
//! derived engine via [`Engine::derive_child`] which inherits the parent's mode
//! and rules but can never escalate privileges.

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::bash::is_read_only_bash_command;
use crate::rules::{
    DEFAULT_DENY_WRITE_PATHS, default_bash_deny_reason, is_inside_workspace, match_allow_bash,
    match_any_bash, match_any_glob, match_any_path,
};
use crate::shellparse::analyze_shell;

/// Errors produced when parsing configured permission values.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    /// An unknown permission mode was configured.
    #[error("permission: unknown mode {0:?} (want ask, auto-edit, yolo or plan)")]
    UnknownMode(String),
    /// An unknown web policy was configured.
    #[error("permission: unknown web policy {0:?} (want ask, allow or deny)")]
    UnknownWebPolicy(String),
}

/// The coarse permission mode of a session.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Prompts the user before any mutating tool call. Read-only tools are
    /// allowed. This is the default.
    #[default]
    Ask,
    /// Allows file writes/edits inside the workspace without prompting; bash and
    /// out-of-workspace mutations still ask.
    AutoEdit,
    /// Allows everything except explicit deny rules.
    Yolo,
    /// Strictly read-only: every write/edit or mutating bash command is denied.
    Plan,
}

impl Mode {
    /// The mode used when no mode is configured.
    pub const DEFAULT: Mode = Mode::Ask;

    /// Canonical mode name.
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Ask => "ask",
            Mode::AutoEdit => "auto-edit",
            Mode::Yolo => "yolo",
            Mode::Plan => "plan",
        }
    }

    /// Permissiveness of the mode, from most restrictive (`plan` = 0) to most
    /// permissive (`yolo` = 3).
    pub fn rank(self) -> u8 {
        match self {
            Mode::Plan => 0,
            Mode::Ask => 1,
            Mode::AutoEdit => 2,
            Mode::Yolo => 3,
        }
    }

    /// Parses a configured mode. An empty string yields the default mode;
    /// unknown values are an error.
    pub fn parse(value: &str) -> Result<Mode, ConfigError> {
        let value = value.trim().to_lowercase();
        if value.is_empty() {
            return Ok(Mode::DEFAULT);
        }
        match value.as_str() {
            "ask" => Ok(Mode::Ask),
            "auto-edit" => Ok(Mode::AutoEdit),
            "yolo" => Ok(Mode::Yolo),
            "plan" => Ok(Mode::Plan),
            _ => Err(ConfigError::UnknownMode(value)),
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Mode {
    type Err = ConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Mode::parse(value)
    }
}

/// Controls network tools (`web_fetch`, `web_search`).
///
/// This is kept separate from [`Mode`] because network access is a distinct risk
/// category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebPolicy {
    /// Ask before every web tool call. This is the default.
    #[default]
    Ask,
    /// Allow web tool calls without prompting.
    Allow,
    /// Deny web tool calls.
    Deny,
}

impl WebPolicy {
    /// The policy used when no web policy is configured.
    pub const DEFAULT: WebPolicy = WebPolicy::Ask;

    /// Canonical policy name.
    pub fn as_str(self) -> &'static str {
        match self {
            WebPolicy::Ask => "ask",
            WebPolicy::Allow => "allow",
            WebPolicy::Deny => "deny",
        }
    }

    /// Parses a configured web policy. An empty string yields the default
    /// policy; unknown values are an error.
    pub fn parse(value: &str) -> Result<WebPolicy, ConfigError> {
        let value = value.trim().to_lowercase();
        if value.is_empty() {
            return Ok(WebPolicy::DEFAULT);
        }
        match value.as_str() {
            "ask" => Ok(WebPolicy::Ask),
            "allow" => Ok(WebPolicy::Allow),
            "deny" => Ok(WebPolicy::Deny),
            _ => Err(ConfigError::UnknownWebPolicy(value)),
        }
    }
}

impl fmt::Display for WebPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WebPolicy {
    type Err = ConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        WebPolicy::parse(value)
    }
}

/// The outcome of a permission check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecisionKind {
    /// Let the tool call proceed without user interaction.
    Allow,
    /// Block the tool call outright.
    Deny,
    /// Require explicit user confirmation.
    Ask,
}

impl DecisionKind {
    /// Canonical decision name.
    pub fn as_str(self) -> &'static str {
        match self {
            DecisionKind::Allow => "allow",
            DecisionKind::Deny => "deny",
            DecisionKind::Ask => "ask",
        }
    }
}

impl fmt::Display for DecisionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A permission outcome plus a human-readable explanation that can be shown to
/// the user or logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    kind: DecisionKind,
    reason: String,
}

impl Decision {
    /// Builds a decision of the given kind.
    pub fn new(kind: DecisionKind, reason: impl Into<String>) -> Self {
        Self {
            kind,
            reason: reason.into(),
        }
    }

    /// Builds an allow decision.
    pub fn allow(reason: impl Into<String>) -> Self {
        Self::new(DecisionKind::Allow, reason)
    }

    /// Builds a deny decision.
    pub fn deny(reason: impl Into<String>) -> Self {
        Self::new(DecisionKind::Deny, reason)
    }

    /// Builds an ask decision.
    pub fn ask(reason: impl Into<String>) -> Self {
        Self::new(DecisionKind::Ask, reason)
    }

    /// The decision's kind.
    pub fn kind(&self) -> DecisionKind {
        self.kind
    }

    /// The human-readable explanation.
    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// Splits the decision into its kind and reason.
    pub fn into_parts(self) -> (DecisionKind, String) {
        (self.kind, self.reason)
    }

    /// Reports whether the decision allows the call.
    pub fn is_allow(&self) -> bool {
        self.kind == DecisionKind::Allow
    }

    /// Reports whether the decision denies the call.
    pub fn is_deny(&self) -> bool {
        self.kind == DecisionKind::Deny
    }

    /// Reports whether the decision requires confirmation.
    pub fn is_ask(&self) -> bool {
        self.kind == DecisionKind::Ask
    }
}

impl fmt::Display for Decision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.reason.is_empty() {
            write!(f, "{}", self.kind)
        } else {
            write!(f, "{}: {}", self.kind, self.reason)
        }
    }
}

/// Describes one tool call to evaluate.
///
/// Only the fields relevant to the tool need to be set: `path` for file tools,
/// `command` for bash, `is_web` for `web_fetch`/`web_search`. `is_read_only`
/// should be true for tools that cannot mutate local state (read, grep, glob,
/// web, ...).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckRequest {
    /// Name of the tool being called (`bash`, `write`, `read`, ...).
    pub tool_name: String,
    /// Whether the tool cannot mutate local state.
    pub is_read_only: bool,
    /// Whether the tool performs network access.
    pub is_web: bool,
    /// Target path for file tools.
    pub path: Option<String>,
    /// Shell command for the bash tool.
    pub command: Option<String>,
    /// Workspace root for this call; falls back to the policy's workspace.
    pub work_dir: Option<PathBuf>,
    /// Sub-agent that issued the call, if any.
    pub agent_name: Option<String>,
}

impl CheckRequest {
    /// Starts a request for the named tool.
    pub fn new(tool_name: impl Into<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            ..Self::default()
        }
    }

    /// Marks the request as read-only.
    pub fn read_only(mut self) -> Self {
        self.is_read_only = true;
        self
    }

    /// Marks the request as a web tool call.
    pub fn web(mut self) -> Self {
        self.is_web = true;
        self
    }

    /// Sets the target path.
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Sets the shell command.
    pub fn with_command(mut self, command: impl Into<String>) -> Self {
        self.command = Some(command.into());
        self
    }

    /// Sets the workspace root.
    pub fn in_work_dir(mut self, work_dir: impl Into<PathBuf>) -> Self {
        self.work_dir = Some(work_dir.into());
        self
    }

    /// Sets the issuing sub-agent's name.
    pub fn by_agent(mut self, agent_name: impl Into<String>) -> Self {
        self.agent_name = Some(agent_name.into());
        self
    }

    fn path_text(&self) -> &str {
        self.path.as_deref().unwrap_or("").trim()
    }

    fn command_text(&self) -> &str {
        self.command.as_deref().unwrap_or("").trim()
    }
}

/// The declarative rule set for permission evaluation.
///
/// Tool entries support shell-style wildcards (for example `mcp_*`). Path
/// entries support `~` expansion, `*` (does not cross a path separator) and `**`
/// (crosses separators). Bash entries match whole command segments, with `*`
/// matching any characters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Policy {
    /// Coarse permission mode.
    pub mode: Mode,
    /// Policy for web tools.
    pub web: WebPolicy,
    /// Tool name globs that are always allowed.
    pub allow_tools: Vec<String>,
    /// Tool name globs that are always denied.
    pub deny_tools: Vec<String>,
    /// Path globs that are always allowed.
    pub allow_paths: Vec<String>,
    /// Path globs that are always denied.
    pub deny_paths: Vec<String>,
    /// Command globs that are always allowed (every segment must match).
    pub allow_bash: Vec<String>,
    /// Command globs that are always denied (any segment may match).
    pub deny_bash: Vec<String>,
    /// Workspace root used to resolve relative paths and to decide whether an
    /// auto-edit write stays inside the workspace.
    pub work_dir: Option<PathBuf>,
    /// Turns off the built-in deny rules.
    ///
    /// This exists for tests and for embedding the policy in a sandbox that
    /// enforces its own guards; it should not be enabled for normal sessions.
    pub disable_default_deny: bool,
    /// Hidden "super yolo" escalation.
    ///
    /// Only effective in [`Mode::Yolo`]. It bypasses the built-in deny rules
    /// (destructive bash commands and sensitive write paths) and treats
    /// [`WebPolicy::Ask`] as [`WebPolicy::Allow`]. Explicit user-configured
    /// deny rules still win.
    #[serde(default)]
    pub super_yolo: bool,
}

/// Identifies one session-level "always allow" grant.
///
/// A grant is keyed on the exact (tool, path, command) triple that was approved,
/// so approving one command never widens access to another.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GrantKey {
    /// Tool name the grant applies to.
    pub tool: String,
    /// Target path the grant applies to (empty when not a path tool).
    pub path: String,
    /// Shell command the grant applies to (empty when not a bash call).
    pub command: String,
}

impl GrantKey {
    /// Derives the grant key for a request.
    pub fn from_request(request: &CheckRequest) -> Self {
        Self {
            tool: request.tool_name.trim().to_string(),
            path: request.path_text().to_string(),
            command: request.command_text().to_string(),
        }
    }
}

impl fmt::Display for GrantKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.command.is_empty() {
            write!(f, "{}: {}", self.tool, self.command)
        } else if !self.path.is_empty() {
            write!(f, "{}: {}", self.tool, self.path)
        } else {
            f.write_str(&self.tool)
        }
    }
}

/// The user's answer to an interactive approval prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Approval {
    /// Approve this call only.
    Once,
    /// Approve this call and remember it for the rest of the session.
    Always,
    /// Reject the call.
    Deny,
}

/// Something that can answer an [`DecisionKind::Ask`] decision.
///
/// Implementations are usually a TUI prompt; [`Engine::resolve`] falls back to a
/// [`Decision::deny`] only when the approver says so, never implicitly.
pub trait Approver: Send + Sync {
    /// Answers an approval request. `reason` is the engine's ask explanation.
    fn approve(&self, request: &CheckRequest, reason: &str) -> Approval;
}

impl<F> Approver for F
where
    F: Fn(&CheckRequest, &str) -> Approval + Send + Sync,
{
    fn approve(&self, request: &CheckRequest, reason: &str) -> Approval {
        self(request, reason)
    }
}

/// Evaluates tool calls against a [`Policy`] and a set of session grants.
///
/// The engine is safe for concurrent use: the policy and session grants are
/// guarded by locks.
#[derive(Debug)]
pub struct Engine {
    policy: RwLock<Policy>,
    grants: RwLock<BTreeSet<GrantKey>>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new(Policy::default())
    }
}

impl Clone for Engine {
    fn clone(&self) -> Self {
        let engine = Self::new(self.policy());
        if let (Ok(grants), Ok(mut cloned)) = (self.grants.read(), engine.grants.write()) {
            cloned.extend(grants.iter().cloned());
        }
        engine
    }
}

impl Engine {
    /// Creates an engine from a policy.
    pub fn new(policy: Policy) -> Self {
        Self {
            policy: RwLock::new(policy),
            grants: RwLock::new(BTreeSet::new()),
        }
    }

    /// A snapshot of the engine's policy.
    ///
    /// The snapshot is owned so that the engine can update its policy through
    /// [`Engine::set_mode`] and [`Engine::set_super_yolo`].
    pub fn policy(&self) -> Policy {
        match self.policy.read() {
            Ok(policy) => policy.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// The engine's effective mode.
    pub fn mode(&self) -> Mode {
        self.policy().mode
    }

    /// The engine's effective web policy.
    pub fn web_policy(&self) -> WebPolicy {
        self.policy().web
    }

    /// Switches the engine to `mode`.
    ///
    /// Any hidden super-yolo escalation is dropped when the new mode is not
    /// [`Mode::Yolo`], so a later switch back to YOLO never silently inherits
    /// the escalation.
    pub fn set_mode(&self, mode: Mode) {
        let mut policy = self.write_policy();
        policy.mode = mode;
        if mode != Mode::Yolo {
            policy.super_yolo = false;
        }
    }

    /// Enables or disables the hidden super-yolo escalation.
    ///
    /// Enabling it also switches the engine to [`Mode::Yolo`]; disabling it
    /// only clears the escalation flag.
    pub fn set_super_yolo(&self, enabled: bool) {
        let mut policy = self.write_policy();
        policy.super_yolo = enabled;
        if enabled {
            policy.mode = Mode::Yolo;
        }
    }

    /// Whether super-yolo is enabled in the current YOLO mode.
    pub fn is_super_yolo(&self) -> bool {
        let policy = self.policy();
        policy.super_yolo && policy.mode == Mode::Yolo
    }

    fn write_policy(&self) -> std::sync::RwLockWriteGuard<'_, Policy> {
        match self.policy.write() {
            Ok(policy) => policy,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Returns a copy of the engine with a different mode.
    ///
    /// The new mode is clamped to be no more permissive than the receiver's so
    /// that this helper cannot be used to escalate.
    pub fn with_mode(mut self, mode: Mode) -> Self {
        let mut policy = match self.policy.get_mut() {
            Ok(policy) => policy.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        if mode.rank() < policy.mode.rank() {
            policy.mode = mode;
            if mode != Mode::Yolo {
                policy.super_yolo = false;
            }
        }
        self.policy = RwLock::new(policy);
        self
    }

    /// Returns a copy of the engine with a different workspace root.
    pub fn with_work_dir(self, work_dir: impl Into<PathBuf>) -> Self {
        self.write_policy().work_dir = Some(work_dir.into());
        self
    }

    /// Evaluates a tool call and returns a [`Decision`].
    ///
    /// The first matching rule wins, in this order: explicit denies, the
    /// auto-allowed `task` tool, built-in denies, the web policy, plan
    /// restrictions, session grants and explicit allows, read-only shortcuts,
    /// and finally the mode's default behaviour.
    pub fn check(&self, request: &CheckRequest) -> Decision {
        let decision = self.evaluate(request);
        match request
            .agent_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            Some(agent) => Decision::new(
                decision.kind(),
                format!("agent {agent:?}: {}", decision.reason()),
            ),
            None => decision,
        }
    }

    /// Evaluates a tool call and asks `approver` when confirmation is required.
    ///
    /// [`Approval::Always`] records a session grant for the exact request, so
    /// identical calls are allowed without prompting for the rest of the
    /// session. Deny rules and plan-mode restrictions are evaluated before
    /// session grants, so a grant can never widen them.
    pub fn resolve(&self, request: &CheckRequest, approver: &dyn Approver) -> Decision {
        let decision = self.check(request);
        if !decision.is_ask() {
            return decision;
        }
        match approver.approve(request, decision.reason()) {
            Approval::Deny => Decision::deny(format!("approver denied: {}", decision.reason())),
            Approval::Once => Decision::allow(format!("approved: {}", decision.reason())),
            Approval::Always => {
                self.allow_for_session(request);
                Decision::allow(format!("approved for this session: {}", decision.reason()))
            }
        }
    }

    /// Records a session grant for the exact request.
    pub fn allow_for_session(&self, request: &CheckRequest) {
        self.allow_key_for_session(GrantKey::from_request(request));
    }

    /// Records an explicit session grant.
    pub fn allow_key_for_session(&self, key: GrantKey) {
        if let Ok(mut grants) = self.grants.write() {
            grants.insert(key);
        }
    }

    /// Removes a session grant, returning whether it was present.
    pub fn forget_session_grant(&self, request: &CheckRequest) -> bool {
        match self.grants.write() {
            Ok(mut grants) => grants.remove(&GrantKey::from_request(request)),
            Err(_) => false,
        }
    }

    /// Removes every session grant.
    pub fn clear_session_grants(&self) {
        if let Ok(mut grants) = self.grants.write() {
            grants.clear();
        }
    }

    /// Lists the current session grants in a stable order.
    pub fn session_grants(&self) -> Vec<GrantKey> {
        match self.grants.read() {
            Ok(grants) => grants.iter().cloned().collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Builds the engine for a sub-agent.
    ///
    /// The child inherits the parent's mode, web policy, allow/deny rules,
    /// workspace, default-denial setting and session grants, and can never
    /// escalate:
    ///
    /// ```text
    /// plan < ask < auto-edit < yolo
    /// ```
    ///
    /// `override_mode` may only restrict the parent's mode; `None` means
    /// "inherit" and an unknown override is ignored. `force_read_only` always
    /// yields plan mode, which is itself read-only.
    pub fn derive_child(&self, override_mode: Option<&str>, force_read_only: bool) -> Engine {
        let mut policy = self.policy();
        // If the parent is in YOLO mode and web access is "ask" (not explicitly
        // denied), read-only sub-agents with web tools (like `research`) must
        // not re-prompt for web access when their mode is narrowed to Plan.
        if policy.mode == Mode::Yolo && policy.web == WebPolicy::Ask {
            policy.web = WebPolicy::Allow;
        }
        if let Some(override_mode) = override_mode.map(str::trim).filter(|m| !m.is_empty())
            && let Ok(mode) = Mode::parse(override_mode)
            && mode.rank() < policy.mode.rank()
        {
            policy.mode = mode;
        }
        if force_read_only {
            policy.mode = Mode::Plan;
        }
        if policy.mode != Mode::Yolo {
            policy.super_yolo = false;
        }
        let child = Engine::new(policy);
        if let Ok(grants) = self.grants.read()
            && let Ok(mut child_grants) = child.grants.write()
        {
            child_grants.extend(grants.iter().cloned());
        }
        child
    }

    fn evaluate(&self, request: &CheckRequest) -> Decision {
        let policy = self.policy();
        let policy = &policy;
        let mode = policy.mode;
        let super_yolo = policy.super_yolo && mode == Mode::Yolo;
        let work_dir = self.effective_work_dir(request);

        let tool = request.tool_name.trim();
        let path = request.path_text();
        let command = request.command_text();

        // 1. Explicit denies always win.
        if !tool.is_empty()
            && let Some(pattern) = match_any_glob(&policy.deny_tools, tool)
        {
            return Decision::deny(format!("tool {tool:?} is denied by rule {pattern:?}"));
        }
        if !path.is_empty()
            && let Some(pattern) = match_any_path(&policy.deny_paths, path, &work_dir)
        {
            return Decision::deny(format!("path {path:?} is denied by rule {pattern:?}"));
        }
        if !command.is_empty()
            && let Some(pattern) = match_any_bash(&policy.deny_bash, command)
        {
            return Decision::deny(format!("command {command:?} is denied by rule {pattern:?}"));
        }

        // 2. The task tool only orchestrates sub-agents. Every tool those agents
        // run is checked separately by derive_child, and plan mode forces them
        // read-only, so delegating never needs a prompt of its own. This sits
        // after the explicit deny checks so denying "task" still wins.
        if tool == "task" {
            return Decision::allow(
                "sub-agent tool calls are checked by the child permission evaluator",
            );
        }

        // 3. Built-in safety rules (destructive bash, sensitive write paths).
        if !policy.disable_default_deny && !super_yolo {
            if !command.is_empty()
                && let Some(reason) = default_bash_deny_reason(command)
            {
                return Decision::deny(reason);
            }
            if !path.is_empty()
                && !request.is_read_only
                && let Some(pattern) = match_any_path(DEFAULT_DENY_WRITE_PATHS, path, &work_dir)
            {
                return Decision::deny(format!(
                    "refusing to modify sensitive path {path:?} (rule {pattern:?})"
                ));
            }
            if !command.is_empty() {
                for target in bash_redirect_targets(command) {
                    if let Some(pattern) =
                        match_any_path(DEFAULT_DENY_WRITE_PATHS, &target, &work_dir)
                    {
                        return Decision::deny(format!(
                            "refusing bash redirection to sensitive path {target:?} (rule {pattern:?})"
                        ));
                    }
                }
            }
        }

        // 4. Web tools follow the dedicated web policy.
        if request.is_web {
            return match policy.web {
                WebPolicy::Allow => {
                    Decision::allow(format!("web access allowed by policy for {tool:?}"))
                }
                WebPolicy::Deny => {
                    Decision::deny(format!("web access denied by policy for {tool:?}"))
                }
                WebPolicy::Ask => {
                    if mode == Mode::Yolo || super_yolo {
                        Decision::allow(format!("yolo mode allows web access for {tool:?}"))
                    } else {
                        Decision::ask(format!("web access for {tool:?} requires confirmation"))
                    }
                }
            };
        }

        // 5. Plan mode is strictly read-only.
        if mode == Mode::Plan {
            if !command.is_empty() {
                if !is_read_only_bash_command(command) {
                    return Decision::deny(format!(
                        "plan mode is read-only; command {command:?} may mutate state"
                    ));
                }
            } else if !request.is_read_only {
                return Decision::deny(format!(
                    "plan mode is read-only; tool {tool:?} may mutate state"
                ));
            }
        }

        // 6. Session grants, then explicit allows.
        let key = GrantKey::from_request(request);
        if self.has_grant(&key) {
            return Decision::allow(format!(
                "{} is allowed for this session",
                describe_request(request)
            ));
        }
        if !tool.is_empty()
            && let Some(pattern) = match_any_glob(&policy.allow_tools, tool)
        {
            return Decision::allow(format!("tool {tool:?} is allowed by rule {pattern:?}"));
        }
        if !command.is_empty()
            && let Some(pattern) = match_allow_bash(&policy.allow_bash, command)
        {
            return Decision::allow(format!(
                "command {command:?} is allowed by rule {pattern:?}"
            ));
        }
        if !path.is_empty()
            && let Some(pattern) = match_any_path(&policy.allow_paths, path, &work_dir)
        {
            return Decision::allow(format!("path {path:?} is allowed by rule {pattern:?}"));
        }

        // 7. Read-only operations never prompt outside plan-denied territory.
        if request.is_read_only {
            return Decision::allow(format!("read-only tool {tool:?}"));
        }
        if !command.is_empty() && is_read_only_bash_command(command) {
            return Decision::allow(format!("read-only command {command:?}"));
        }

        // 8. Mode defaults.
        match mode {
            Mode::Yolo => Decision::allow("yolo mode allows all non-denied tool calls"),
            Mode::AutoEdit => {
                if !path.is_empty() && command.is_empty() && is_inside_workspace(path, &work_dir) {
                    Decision::allow(format!(
                        "{path:?} is inside the workspace and auto-edit mode allows edits there"
                    ))
                } else if !command.is_empty() {
                    Decision::ask(format!(
                        "auto-edit mode still asks before running {command:?}"
                    ))
                } else {
                    Decision::ask(format!(
                        "auto-edit mode asks before mutating {:?}",
                        first_non_empty(&[path, tool])
                    ))
                }
            }
            Mode::Ask | Mode::Plan => {
                if !command.is_empty() {
                    Decision::ask(format!(
                        "ask mode requires confirmation before running {command:?}"
                    ))
                } else {
                    Decision::ask(format!(
                        "ask mode requires confirmation before {:?}",
                        first_non_empty(&[tool, "this action"])
                    ))
                }
            }
        }
    }

    fn has_grant(&self, key: &GrantKey) -> bool {
        match self.grants.read() {
            Ok(grants) => grants.contains(key),
            Err(_) => false,
        }
    }

    fn effective_work_dir(&self, request: &CheckRequest) -> String {
        let policy = self.policy();
        request
            .work_dir
            .as_ref()
            .or(policy.work_dir.as_ref())
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|dir| dir.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
    }
}

/// Returns the output-redirection targets of a bash command, so they can be
/// checked against the built-in sensitive write paths. `$HOME`/`${HOME}` are
/// expanded because the path rules only know the literal home directory.
fn bash_redirect_targets(command: &str) -> Vec<String> {
    let Ok(analysis) = analyze_shell(command) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for redirect in &analysis.redirects {
        let Some((operator, target)) = redirect.split_once(' ') else {
            continue;
        };
        // Only output redirections write to a path. `>` also aliases `>>`,
        // `>|`, `&>` and `&>>` in the analysis output.
        if !matches!(operator, ">" | ">>" | ">|" | "<>" | "&>" | "&>>") {
            continue;
        }
        let target = target.trim();
        if target.is_empty() {
            continue;
        }
        let target = expand_home_var(target);
        if !out.contains(&target) {
            out.push(target);
        }
    }
    out
}

fn expand_home_var(target: &str) -> String {
    let Some(home) = std::env::var("HOME").ok().filter(|home| !home.is_empty()) else {
        return target.to_string();
    };
    if let Some(rest) = target.strip_prefix("${HOME}") {
        return format!("{home}{rest}");
    }
    if let Some(rest) = target.strip_prefix("$HOME") {
        return format!("{home}{rest}");
    }
    target.to_string()
}

fn describe_request(request: &CheckRequest) -> String {
    let tool = request.tool_name.trim();
    let path = request.path_text();
    let command = request.command_text();
    if !command.is_empty() {
        format!("command {command:?}")
    } else if !path.is_empty() {
        format!("{tool} of {path:?}")
    } else {
        format!("tool {tool:?}")
    }
}

/// Returns the first non-empty, trimmed value.
fn first_non_empty<'a>(values: &[&'a str]) -> &'a str {
    for value in values {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    ""
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK_DIR: &str = "/work/project";

    fn engine(mode: Mode) -> Engine {
        Engine::new(Policy {
            mode,
            work_dir: Some(PathBuf::from(WORK_DIR)),
            ..Policy::default()
        })
    }

    #[test]
    fn parse_modes() {
        let cases: &[(&str, Mode, bool)] = &[
            ("", Mode::Ask, false),
            ("ask", Mode::Ask, false),
            ("auto-edit", Mode::AutoEdit, false),
            (" AUTO-EDIT ", Mode::AutoEdit, false),
            ("yolo", Mode::Yolo, false),
            ("plan", Mode::Plan, false),
            ("always", Mode::Ask, true),
            ("readonly", Mode::Ask, true),
        ];
        for (input, want, want_err) in cases {
            match Mode::parse(input) {
                Ok(mode) => {
                    assert!(!want_err, "Mode::parse({input:?}) should fail");
                    assert_eq!(mode, *want, "Mode::parse({input:?})");
                }
                Err(_) => assert!(want_err, "Mode::parse({input:?}) should succeed"),
            }
        }
    }

    #[test]
    fn parse_web_policies() {
        assert_eq!(WebPolicy::parse(""), Ok(WebPolicy::Ask));
        assert_eq!(WebPolicy::parse("ask"), Ok(WebPolicy::Ask));
        assert_eq!(WebPolicy::parse("allow"), Ok(WebPolicy::Allow));
        assert_eq!(WebPolicy::parse(" Deny "), Ok(WebPolicy::Deny));
        assert!(WebPolicy::parse("sometimes").is_err());
    }

    #[test]
    fn mode_rank_ordering() {
        let order = [Mode::Plan, Mode::Ask, Mode::AutoEdit, Mode::Yolo];
        for pair in order.windows(2) {
            assert!(pair[0].rank() < pair[1].rank());
        }
    }

    #[test]
    fn check_modes() {
        struct Case {
            name: &'static str,
            mode: Mode,
            request: CheckRequest,
            want: DecisionKind,
        }
        let cases = vec![
            Case {
                name: "ask read tool",
                mode: Mode::Ask,
                request: CheckRequest::new("read")
                    .read_only()
                    .with_path("main.go")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "ask write in workspace",
                mode: Mode::Ask,
                request: CheckRequest::new("write")
                    .with_path("main.go")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Ask,
            },
            Case {
                name: "ask write outside",
                mode: Mode::Ask,
                request: CheckRequest::new("edit")
                    .with_path("/tmp/main.go")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Ask,
            },
            Case {
                name: "ask benign bash",
                mode: Mode::Ask,
                request: CheckRequest::new("bash")
                    .with_command("npm install")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Ask,
            },
            Case {
                name: "ask read-only bash",
                mode: Mode::Ask,
                request: CheckRequest::new("bash")
                    .with_command("git status")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "ask web",
                mode: Mode::Ask,
                request: CheckRequest::new("web_fetch")
                    .read_only()
                    .web()
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Ask,
            },
            Case {
                name: "auto-edit write in workspace",
                mode: Mode::AutoEdit,
                request: CheckRequest::new("write")
                    .with_path("src/main.go")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "auto-edit edit absolute in workspace",
                mode: Mode::AutoEdit,
                request: CheckRequest::new("edit")
                    .with_path(format!("{WORK_DIR}/pkg/x.go"))
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "auto-edit multi_edit in workspace",
                mode: Mode::AutoEdit,
                request: CheckRequest::new("multi_edit")
                    .with_path("a.go")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "auto-edit write outside workspace",
                mode: Mode::AutoEdit,
                request: CheckRequest::new("write")
                    .with_path("/tmp/x.go")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Ask,
            },
            Case {
                name: "auto-edit bash",
                mode: Mode::AutoEdit,
                request: CheckRequest::new("bash")
                    .with_command("npm install")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Ask,
            },
            Case {
                name: "auto-edit read-only bash",
                mode: Mode::AutoEdit,
                request: CheckRequest::new("bash")
                    .with_command("go list ./...")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "auto-edit read tool",
                mode: Mode::AutoEdit,
                request: CheckRequest::new("read")
                    .read_only()
                    .with_path("/etc/hosts")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "yolo write outside",
                mode: Mode::Yolo,
                request: CheckRequest::new("write")
                    .with_path("/tmp/x.go")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "yolo bash",
                mode: Mode::Yolo,
                request: CheckRequest::new("bash")
                    .with_command("npm install")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "yolo web",
                mode: Mode::Yolo,
                request: CheckRequest::new("web_search").web().in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "yolo destructive bash",
                mode: Mode::Yolo,
                request: CheckRequest::new("bash")
                    .with_command("rm -rf /")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Deny,
            },
            Case {
                name: "yolo sensitive write",
                mode: Mode::Yolo,
                request: CheckRequest::new("write")
                    .with_path("/etc/passwd")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Deny,
            },
            Case {
                name: "yolo denied tool",
                mode: Mode::Yolo,
                request: CheckRequest::new("bash").in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "plan read",
                mode: Mode::Plan,
                request: CheckRequest::new("read")
                    .read_only()
                    .with_path("main.go")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "plan write",
                mode: Mode::Plan,
                request: CheckRequest::new("write")
                    .with_path("main.go")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Deny,
            },
            Case {
                name: "plan bash read-only",
                mode: Mode::Plan,
                request: CheckRequest::new("bash")
                    .with_command("git log --oneline")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "plan bash mutating",
                mode: Mode::Plan,
                request: CheckRequest::new("bash")
                    .with_command("touch new.txt")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Deny,
            },
            Case {
                name: "plan bash destructive",
                mode: Mode::Plan,
                request: CheckRequest::new("bash")
                    .with_command("rm -rf /")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Deny,
            },
            Case {
                name: "plan web ask",
                mode: Mode::Plan,
                request: CheckRequest::new("web_fetch").web().in_work_dir(WORK_DIR),
                want: DecisionKind::Ask,
            },
        ];

        for case in cases {
            let decision = engine(case.mode).check(&case.request);
            assert_eq!(decision.kind(), case.want, "{}: got {decision}", case.name);
            assert!(!decision.reason().is_empty(), "{}: empty reason", case.name);
        }
    }

    #[test]
    fn task_is_always_allowed_without_prompting() {
        for mode in [Mode::Ask, Mode::AutoEdit, Mode::Yolo, Mode::Plan] {
            let decision = engine(mode).check(&CheckRequest::new("task").in_work_dir(WORK_DIR));
            assert!(
                decision.is_allow(),
                "{mode} mode: expected allow, got {decision}"
            );
            assert!(!decision.reason().is_empty());
        }
    }

    #[test]
    fn explicit_task_deny_still_wins() {
        for mode in [Mode::Ask, Mode::AutoEdit, Mode::Yolo, Mode::Plan] {
            for deny in ["task", "ta*"] {
                let evaluator = Engine::new(Policy {
                    mode,
                    work_dir: Some(PathBuf::from(WORK_DIR)),
                    deny_tools: vec![deny.to_string()],
                    ..Policy::default()
                });
                let decision = evaluator.check(&CheckRequest::new("task").in_work_dir(WORK_DIR));
                assert!(decision.is_deny(), "{mode}/{deny}: got {decision}");
            }
        }
    }

    #[test]
    fn deny_rules_beat_modes() {
        for mode in [Mode::Ask, Mode::AutoEdit, Mode::Yolo] {
            let evaluator = Engine::new(Policy {
                mode,
                work_dir: Some(PathBuf::from(WORK_DIR)),
                deny_tools: vec!["rm_*".into()],
                deny_paths: vec!["secrets/**".into()],
                deny_bash: vec!["curl *".into()],
                allow_tools: vec!["rm_*".into()],
                allow_paths: vec!["secrets/**".into()],
                allow_bash: vec!["curl *".into()],
                ..Policy::default()
            });
            assert!(
                evaluator
                    .check(&CheckRequest::new("rm_file").in_work_dir(WORK_DIR))
                    .is_deny()
            );
            assert!(
                evaluator
                    .check(
                        &CheckRequest::new("write")
                            .with_path("secrets/api.key")
                            .in_work_dir(WORK_DIR)
                    )
                    .is_deny()
            );
            assert!(
                evaluator
                    .check(
                        &CheckRequest::new("bash")
                            .with_command("curl https://x.test")
                            .in_work_dir(WORK_DIR)
                    )
                    .is_deny()
            );
        }
    }

    #[test]
    fn allow_rules() {
        let tools = Engine::new(Policy {
            mode: Mode::Ask,
            allow_tools: vec!["mcp_*".into()],
            ..Policy::default()
        });
        assert!(tools.check(&CheckRequest::new("mcp_github")).is_allow());
        assert!(!tools.check(&CheckRequest::new("mcp")).is_allow());

        let bash = Engine::new(Policy {
            mode: Mode::Ask,
            allow_bash: vec!["go test*".into()],
            ..Policy::default()
        });
        assert!(
            bash.check(&CheckRequest::new("bash").with_command("go test ./internal/..."))
                .is_allow()
        );
        assert!(
            bash.check(&CheckRequest::new("bash").with_command("go build ./..."))
                .is_ask()
        );

        let both = Engine::new(Policy {
            mode: Mode::Ask,
            allow_bash: vec!["echo *".into()],
            deny_bash: vec!["rm -rf *".into()],
            ..Policy::default()
        });
        assert!(
            both.check(&CheckRequest::new("bash").with_command("echo ok && rm -rf /tmp/x"))
                .is_deny()
        );
    }

    #[test]
    fn disabling_default_deny() {
        let evaluator = Engine::new(Policy {
            mode: Mode::Yolo,
            disable_default_deny: true,
            work_dir: Some(PathBuf::from("/work")),
            ..Policy::default()
        });
        assert!(
            evaluator
                .check(&CheckRequest::new("bash").with_command("rm -rf /"))
                .is_allow()
        );
        assert!(
            evaluator
                .check(&CheckRequest::new("write").with_path("/etc/passwd"))
                .is_allow()
        );
    }

    #[test]
    fn sensitive_write_paths() {
        let evaluator = engine(Mode::Yolo);
        for path in [
            "~/.ssh/id_rsa",
            "~/.gnupg/private.key",
            "~/.aws/credentials",
            "/etc/passwd",
            "/etc/shadow",
            "~/.config/tern/credentials.toml",
            "/etc/sudoers",
        ] {
            let write = evaluator.check(&CheckRequest::new("write").with_path(path));
            assert!(write.is_deny(), "write to {path:?}: {write}");
            let read = evaluator.check(&CheckRequest::new("read").read_only().with_path(path));
            assert!(read.is_allow(), "read of {path:?}: {read}");
        }
        for path in [
            "~/.ssh-not-really/id_rsa",
            "/etc/hosts",
            "/tmp/passwd",
            "/work/project/internal/x.go",
        ] {
            let write = evaluator.check(&CheckRequest::new("write").with_path(path));
            assert!(write.is_allow(), "write to {path:?}: {write}");
        }

        // The absolute form of a home-relative sensitive path must be denied
        // too, so a resolved path cannot slip past the `~` rule.
        let home = crate::rules::expand_home("~");
        for path in [
            format!("{home}/.ssh/config"),
            format!("{home}/.aws/credentials"),
        ] {
            let write = evaluator.check(&CheckRequest::new("write").with_path(&path));
            assert!(write.is_deny(), "write to {path:?}: {write}");
        }
    }

    #[test]
    fn additional_sensitive_write_paths() {
        let evaluator = engine(Mode::Yolo);
        let home = crate::rules::expand_home("~");
        for path in [
            "~/.config/tern/accounts.toml".to_string(),
            format!("{home}/.config/tern/accounts.toml"),
            ".git/hooks/pre-commit".to_string(),
            format!("{WORK_DIR}/.git/hooks/pre-commit"),
            ".git/config".to_string(),
            format!("{WORK_DIR}/.git/config"),
        ] {
            let write = evaluator.check(&CheckRequest::new("write").with_path(&path));
            assert!(write.is_deny(), "write to {path:?}: {write}");
            let read = evaluator.check(&CheckRequest::new("read").read_only().with_path(&path));
            assert!(read.is_allow(), "read of {path:?}: {read}");
        }
    }

    #[test]
    fn git_grep_pager_flags_are_not_read_only() {
        for command in [
            "git grep -O'sh -c id' foo",
            "git grep -O id foo",
            "git grep -Osh -c id foo",
            "git grep --open-files-in-pager=sh foo",
            "git grep --open-files-in-pager sh foo",
        ] {
            let plan = engine(Mode::Plan).check(&CheckRequest::new("bash").with_command(command));
            assert!(plan.is_deny(), "plan mode {command:?}: {plan}");
            let ask = engine(Mode::Ask).check(&CheckRequest::new("bash").with_command(command));
            assert!(ask.is_ask(), "ask mode {command:?}: {ask}");
        }
    }

    #[test]
    fn bash_redirections_to_sensitive_paths_are_denied() {
        let evaluator = engine(Mode::Yolo);
        for command in [
            "echo x > ~/.ssh/authorized_keys",
            "echo x >> ~/.ssh/authorized_keys",
            "echo x >> ~/.config/tern/credentials.toml",
            "echo x > ~/.config/tern/accounts.toml",
            "echo x >> ~/.config/tern/accounts.toml",
            "echo x > .git/hooks/pre-commit",
            "echo x > .git/config",
            "cat file > /etc/passwd",
        ] {
            let decision = evaluator.check(&CheckRequest::new("bash").with_command(command));
            assert!(decision.is_deny(), "command {command:?}: {decision}");
        }
        // Ordinary workspace writes must stay allowed in yolo mode.
        for command in [
            "echo x > notes.txt",
            "echo x >> build/output.log",
            "cat file > /tmp/scratch.txt",
        ] {
            let decision = evaluator.check(&CheckRequest::new("bash").with_command(command));
            assert!(decision.is_allow(), "command {command:?}: {decision}");
        }
    }

    #[test]
    fn path_globs() {
        let evaluator = Engine::new(Policy {
            mode: Mode::Ask,
            work_dir: Some(PathBuf::from(WORK_DIR)),
            allow_paths: vec!["~/scratch/**".into(), "docs/*.md".into()],
            deny_paths: vec!["vendor/**".into(), "**/*.pem".into()],
            ..Policy::default()
        });

        let cases: &[(&str, CheckRequest, DecisionKind)] = &[
            (
                "allowed home scratch",
                CheckRequest::new("write").with_path("~/scratch/a/b.txt"),
                DecisionKind::Allow,
            ),
            (
                "allowed workspace docs",
                CheckRequest::new("write").with_path("docs/readme.md"),
                DecisionKind::Allow,
            ),
            (
                "docs md nested not matched",
                CheckRequest::new("write").with_path("docs/sub/readme.md"),
                DecisionKind::Ask,
            ),
            (
                "denied vendor relative",
                CheckRequest::new("write").with_path("vendor/lib/x.go"),
                DecisionKind::Deny,
            ),
            (
                "denied vendor absolute",
                CheckRequest::new("write").with_path(format!("{WORK_DIR}/vendor/lib/x.go")),
                DecisionKind::Deny,
            ),
            (
                "denied pem in subdir",
                CheckRequest::new("write").with_path("certs/server.pem"),
                DecisionKind::Deny,
            ),
            (
                "unmatched write asks",
                CheckRequest::new("write").with_path("src/main.go"),
                DecisionKind::Ask,
            ),
        ];
        for (name, request, want) in cases {
            let decision = evaluator.check(&request.clone().in_work_dir(WORK_DIR));
            assert_eq!(decision.kind(), *want, "{name}: {decision}");
        }
    }

    #[test]
    fn web_policy_matrix() {
        let cases: &[(Mode, WebPolicy, DecisionKind)] = &[
            (Mode::Ask, WebPolicy::Ask, DecisionKind::Ask),
            (Mode::Ask, WebPolicy::Allow, DecisionKind::Allow),
            (Mode::Ask, WebPolicy::Deny, DecisionKind::Deny),
            (Mode::AutoEdit, WebPolicy::Ask, DecisionKind::Ask),
            (Mode::AutoEdit, WebPolicy::Deny, DecisionKind::Deny),
            (Mode::AutoEdit, WebPolicy::Allow, DecisionKind::Allow),
            (Mode::Yolo, WebPolicy::Ask, DecisionKind::Allow),
            (Mode::Yolo, WebPolicy::Deny, DecisionKind::Deny),
            (Mode::Plan, WebPolicy::Allow, DecisionKind::Allow),
            (Mode::Plan, WebPolicy::Deny, DecisionKind::Deny),
            (Mode::Plan, WebPolicy::Ask, DecisionKind::Ask),
        ];
        for (mode, web, want) in cases {
            let evaluator = Engine::new(Policy {
                mode: *mode,
                web: *web,
                ..Policy::default()
            });
            let decision = evaluator.check(&CheckRequest::new("web_fetch").web().read_only());
            assert_eq!(decision.kind(), *want, "{mode}/{web}: {decision}");
        }
    }

    #[test]
    fn derive_child_cannot_escalate() {
        let cases: &[(Mode, Option<&str>, bool, Mode)] = &[
            (Mode::Yolo, None, false, Mode::Yolo),
            (Mode::Yolo, Some("ask"), false, Mode::Ask),
            (Mode::Yolo, Some("auto-edit"), false, Mode::AutoEdit),
            (Mode::Yolo, Some("plan"), false, Mode::Plan),
            (Mode::Yolo, Some("yolo"), false, Mode::Yolo),
            (Mode::AutoEdit, Some("yolo"), false, Mode::AutoEdit),
            (Mode::Ask, Some("yolo"), false, Mode::Ask),
            (Mode::Plan, Some("yolo"), false, Mode::Plan),
            (Mode::Plan, None, false, Mode::Plan),
            (Mode::Yolo, Some("bogus"), false, Mode::Yolo),
            (Mode::Yolo, None, true, Mode::Plan),
            (Mode::Ask, Some("auto-edit"), true, Mode::Plan),
        ];
        for (parent_mode, override_mode, force_read_only, want) in cases {
            let parent = Engine::new(Policy {
                mode: *parent_mode,
                work_dir: Some(PathBuf::from("/work")),
                ..Policy::default()
            });
            let child = parent.derive_child(*override_mode, *force_read_only);
            assert_eq!(
                child.mode(),
                *want,
                "{parent_mode}/{override_mode:?}/{force_read_only}"
            );
        }
    }

    #[test]
    fn derive_child_behaviour() {
        let parent = Engine::new(Policy {
            mode: Mode::Yolo,
            web: WebPolicy::Deny,
            work_dir: Some(PathBuf::from(WORK_DIR)),
            deny_tools: vec!["danger_*".into()],
            deny_bash: vec!["curl *".into()],
            ..Policy::default()
        });

        let child = parent.derive_child(Some("auto-edit"), false);
        assert_eq!(child.mode(), Mode::AutoEdit);
        assert!(
            child
                .check(&CheckRequest::new("danger_delete").in_work_dir(WORK_DIR))
                .is_deny()
        );
        assert!(
            child
                .check(
                    &CheckRequest::new("bash")
                        .with_command("curl x")
                        .in_work_dir(WORK_DIR)
                )
                .is_deny()
        );
        assert!(
            child
                .check(&CheckRequest::new("web_fetch").web().in_work_dir(WORK_DIR))
                .is_deny()
        );
        assert!(
            child
                .check(
                    &CheckRequest::new("bash")
                        .with_command("npm install")
                        .in_work_dir(WORK_DIR)
                )
                .is_ask()
        );

        let ask_parent = Engine::new(Policy {
            mode: Mode::Ask,
            work_dir: Some(PathBuf::from(WORK_DIR)),
            ..Policy::default()
        });
        let escalated = ask_parent.derive_child(Some("yolo"), false);
        assert!(
            escalated
                .check(
                    &CheckRequest::new("write")
                        .with_path("/tmp/x")
                        .in_work_dir(WORK_DIR)
                )
                .is_ask()
        );

        let read_only = parent.derive_child(None, true);
        assert!(
            read_only
                .check(
                    &CheckRequest::new("write")
                        .with_path(format!("{WORK_DIR}/main.go"))
                        .in_work_dir(WORK_DIR)
                )
                .is_deny()
        );
        assert!(
            read_only
                .check(
                    &CheckRequest::new("bash")
                        .with_command("touch x")
                        .in_work_dir(WORK_DIR)
                )
                .is_deny()
        );
        assert!(
            read_only
                .check(
                    &CheckRequest::new("bash")
                        .with_command("ls")
                        .in_work_dir(WORK_DIR)
                )
                .is_allow()
        );

        // Deriving never mutates the parent.
        assert_eq!(parent.mode(), Mode::Yolo);
    }

    #[test]
    fn derive_child_from_default_engine() {
        let parent = Engine::default();
        assert_eq!(parent.derive_child(None, false).mode(), Mode::Ask);
        assert_eq!(parent.derive_child(None, true).mode(), Mode::Plan);
    }

    #[test]
    fn with_mode_only_restricts() {
        let engine = engine(Mode::AutoEdit);
        assert_eq!(engine.clone().with_mode(Mode::Plan).mode(), Mode::Plan);
        assert_eq!(engine.with_mode(Mode::Yolo).mode(), Mode::AutoEdit);
    }

    #[test]
    fn session_grants_allow_repeated_commands() {
        let evaluator = engine(Mode::Ask);
        let request = CheckRequest::new("bash")
            .with_command("npm install")
            .in_work_dir(WORK_DIR);

        assert!(evaluator.check(&request).is_ask());
        assert!(evaluator.session_grants().is_empty());

        let always = |_: &CheckRequest, _: &str| Approval::Always;
        let decision = evaluator.resolve(&request, &always);
        assert!(decision.is_allow(), "{decision}");
        assert_eq!(evaluator.session_grants().len(), 1);

        // The identical call no longer prompts, a different one still does.
        assert!(evaluator.check(&request).is_allow());
        assert!(
            evaluator
                .check(
                    &CheckRequest::new("bash")
                        .with_command("npm publish")
                        .in_work_dir(WORK_DIR)
                )
                .is_ask()
        );

        assert!(evaluator.forget_session_grant(&request));
        assert!(evaluator.check(&request).is_ask());
        evaluator.allow_for_session(&request);
        assert_eq!(evaluator.session_grants().len(), 1);
        evaluator.clear_session_grants();
        assert!(evaluator.session_grants().is_empty());
    }

    #[test]
    fn session_grants_never_bypass_deny_rules() {
        let evaluator = Engine::new(Policy {
            mode: Mode::Yolo,
            work_dir: Some(PathBuf::from(WORK_DIR)),
            deny_tools: vec!["danger_*".into()],
            ..Policy::default()
        });
        let request = CheckRequest::new("danger_delete").in_work_dir(WORK_DIR);
        evaluator.allow_for_session(&request);
        assert!(evaluator.check(&request).is_deny());

        // Plan mode still denies mutating commands that were approved earlier.
        let plan = evaluator.derive_child(Some("plan"), false);
        let bash = CheckRequest::new("bash")
            .with_command("touch x")
            .in_work_dir(WORK_DIR);
        evaluator.allow_for_session(&bash);
        assert!(evaluator.check(&bash).is_allow());
        assert!(plan.check(&bash).is_deny());
    }

    #[test]
    fn resolve_respects_the_approver() {
        let evaluator = engine(Mode::Ask);
        let request = CheckRequest::new("bash")
            .with_command("npm install")
            .in_work_dir(WORK_DIR);

        let deny = |_: &CheckRequest, _: &str| Approval::Deny;
        assert!(evaluator.resolve(&request, &deny).is_deny());
        assert!(evaluator.session_grants().is_empty());

        let once = |_: &CheckRequest, _: &str| Approval::Once;
        assert!(evaluator.resolve(&request, &once).is_allow());
        assert!(evaluator.session_grants().is_empty());

        // Already-decided calls never reach the approver.
        let read = CheckRequest::new("read").read_only();
        let explode = |_: &CheckRequest, _: &str| panic!("approver must not be called");
        assert!(evaluator.resolve(&read, &explode).is_allow());
    }

    #[test]
    fn agent_name_is_recorded_in_the_reason() {
        let evaluator = engine(Mode::Ask);
        let decision = evaluator.check(
            &CheckRequest::new("write")
                .with_path("a.go")
                .in_work_dir(WORK_DIR)
                .by_agent("explore"),
        );
        assert!(decision.reason().starts_with("agent \"explore\": "));
    }

    #[test]
    fn policy_serialises_round_trip() {
        let policy = Policy {
            mode: Mode::AutoEdit,
            web: WebPolicy::Deny,
            allow_tools: vec!["mcp_*".into()],
            deny_paths: vec!["vendor/**".into()],
            work_dir: Some(PathBuf::from(WORK_DIR)),
            ..Policy::default()
        };
        let json = serde_json::to_string(&policy).unwrap();
        assert!(json.contains("\"auto-edit\""));
        let parsed: Policy = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, policy);

        let default: Policy = serde_json::from_str("{}").unwrap();
        assert_eq!(default, Policy::default());
        assert_eq!(default.mode, Mode::Ask);
        assert_eq!(default.web, WebPolicy::Ask);
    }

    #[test]
    fn sub_agent_permission_is_still_enforced() {
        struct Case {
            name: &'static str,
            parent: Mode,
            override_mode: Option<&'static str>,
            force_read_only: bool,
            deny_tools: &'static [&'static str],
            request: CheckRequest,
            want: DecisionKind,
        }
        let cases = vec![
            Case {
                name: "ask child cannot escalate writes",
                parent: Mode::Ask,
                override_mode: Some("yolo"),
                force_read_only: false,
                deny_tools: &[],
                request: CheckRequest::new("write")
                    .with_path(format!("{WORK_DIR}/main.go"))
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Ask,
            },
            Case {
                name: "ask child cannot escalate bash",
                parent: Mode::Ask,
                override_mode: Some("yolo"),
                force_read_only: false,
                deny_tools: &[],
                request: CheckRequest::new("bash")
                    .with_command("npm install")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Ask,
            },
            Case {
                name: "auto-edit child still asks for bash",
                parent: Mode::Yolo,
                override_mode: Some("auto-edit"),
                force_read_only: false,
                deny_tools: &[],
                request: CheckRequest::new("bash")
                    .with_command("npm install")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Ask,
            },
            Case {
                name: "auto-edit child allows workspace write",
                parent: Mode::Yolo,
                override_mode: Some("auto-edit"),
                force_read_only: false,
                deny_tools: &[],
                request: CheckRequest::new("write")
                    .with_path(format!("{WORK_DIR}/main.go"))
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "read-only child denies write",
                parent: Mode::Yolo,
                override_mode: None,
                force_read_only: true,
                deny_tools: &[],
                request: CheckRequest::new("write")
                    .with_path(format!("{WORK_DIR}/main.go"))
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Deny,
            },
            Case {
                name: "read-only child denies mutating bash",
                parent: Mode::Yolo,
                override_mode: None,
                force_read_only: true,
                deny_tools: &[],
                request: CheckRequest::new("bash")
                    .with_command("touch x")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Deny,
            },
            Case {
                name: "read-only child allows read-only bash",
                parent: Mode::Yolo,
                override_mode: None,
                force_read_only: true,
                deny_tools: &[],
                request: CheckRequest::new("bash")
                    .with_command("git status")
                    .in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
            Case {
                name: "child inherits task deny",
                parent: Mode::Yolo,
                override_mode: None,
                force_read_only: false,
                deny_tools: &["task"],
                request: CheckRequest::new("task").in_work_dir(WORK_DIR),
                want: DecisionKind::Deny,
            },
            Case {
                name: "yolo read-only child allows web when web policy is ask",
                parent: Mode::Yolo,
                override_mode: Some("plan"),
                force_read_only: true,
                deny_tools: &[],
                request: CheckRequest::new("web_search").web().in_work_dir(WORK_DIR),
                want: DecisionKind::Allow,
            },
        ];

        for case in cases {
            let parent = Engine::new(Policy {
                mode: case.parent,
                work_dir: Some(PathBuf::from(WORK_DIR)),
                deny_tools: case
                    .deny_tools
                    .iter()
                    .map(|name| name.to_string())
                    .collect(),
                ..Policy::default()
            });
            let child = parent.derive_child(case.override_mode, case.force_read_only);
            let decision = child.check(&case.request);
            assert_eq!(decision.kind(), case.want, "{}: {decision}", case.name);
        }
    }

    #[test]
    fn engine_is_concurrent() {
        let evaluator = std::sync::Arc::new(engine(Mode::Yolo));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let evaluator = std::sync::Arc::clone(&evaluator);
            handles.push(std::thread::spawn(move || {
                for _ in 0..100 {
                    let _ = evaluator.check(&CheckRequest::new("write").with_path("a.go"));
                    evaluator.allow_for_session(&CheckRequest::new("bash").with_command("ls"));
                    let _ = evaluator.session_grants();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn super_yolo_escalates_to_yolo_and_bypasses_built_in_denies() {
        let evaluator = engine(Mode::Ask);
        assert!(!evaluator.is_super_yolo());

        evaluator.set_super_yolo(true);
        assert!(evaluator.is_super_yolo());
        assert_eq!(evaluator.mode(), Mode::Yolo);
        assert!(evaluator.policy().super_yolo);
        assert_eq!(evaluator.policy().mode, Mode::Yolo);

        // Commands and paths normally blocked by the built-in deny rules are
        // allowed, and web access no longer prompts.
        assert!(
            evaluator
                .check(&CheckRequest::new("bash").with_command("rm -rf /"))
                .is_allow()
        );
        assert!(
            evaluator
                .check(&CheckRequest::new("write").with_path("/etc/passwd"))
                .is_allow()
        );
        assert!(
            evaluator
                .check(&CheckRequest::new("web_fetch").web().read_only())
                .is_allow()
        );
    }

    #[test]
    fn super_yolo_still_respects_explicit_deny_rules() {
        let evaluator = Engine::new(Policy {
            mode: Mode::Ask,
            work_dir: Some(PathBuf::from(WORK_DIR)),
            deny_bash: vec!["curl *".into()],
            ..Policy::default()
        });
        evaluator.set_super_yolo(true);
        assert!(
            evaluator
                .check(&CheckRequest::new("bash").with_command("curl https://x.test"))
                .is_deny()
        );
    }

    #[test]
    fn switching_to_a_non_yolo_mode_clears_super_yolo() {
        for mode in [Mode::Ask, Mode::AutoEdit, Mode::Plan] {
            let evaluator = engine(Mode::Ask);
            evaluator.set_super_yolo(true);
            evaluator.set_mode(mode);
            assert_eq!(evaluator.mode(), mode);
            assert!(!evaluator.is_super_yolo(), "{mode}");
            assert!(!evaluator.policy().super_yolo, "{mode}");
            assert!(
                evaluator
                    .check(&CheckRequest::new("bash").with_command("rm -rf /"))
                    .is_deny(),
                "{mode}"
            );
        }
    }

    #[test]
    fn disabling_super_yolo_keeps_the_current_mode() {
        let evaluator = engine(Mode::Ask);
        evaluator.set_super_yolo(true);
        evaluator.set_super_yolo(false);
        assert!(!evaluator.is_super_yolo());
        assert_eq!(evaluator.mode(), Mode::Yolo);
        assert!(
            evaluator
                .check(&CheckRequest::new("bash").with_command("rm -rf /"))
                .is_deny()
        );
    }

    #[test]
    fn derived_children_do_not_keep_super_yolo_when_restricted() {
        let parent = engine(Mode::Ask);
        parent.set_super_yolo(true);
        let child = parent.derive_child(Some("plan"), false);
        assert_eq!(child.mode(), Mode::Plan);
        assert!(!child.is_super_yolo());
        assert!(!child.policy().super_yolo);
    }
}
