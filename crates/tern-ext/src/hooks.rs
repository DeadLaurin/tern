//! Lifecycle hooks.
//!
//! A hook is a user script or binary that tern runs at a lifecycle point
//! (`before_tool`, `after_tool`, `session_start`, ...). The event is written to
//! the hook's stdin as JSON and the hook's stdout/stderr are captured. A
//! non-zero exit from a `before_tool` hook blocks the tool call.
//!
//! Hooks are configured in `hooks.toml` or in a plugin manifest; see
//! [`load_hook_configs`] and [`crate::extensions`]. Project-local hooks are
//! executable code and are only loaded for explicitly trusted workspaces.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::duration::{de_opt_duration, format_duration, ser_duration_millis, ser_opt_duration};
use crate::process;

/// Timeout applied to hooks that do not configure one.
pub const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(10);

/// Every supported hook event, in execution order groups.
pub const KNOWN_HOOK_EVENTS: [HookEvent; 8] = [
    HookEvent::SessionStart,
    HookEvent::BeforeTool,
    HookEvent::AfterTool,
    HookEvent::SubagentStart,
    HookEvent::SubagentEnd,
    HookEvent::OnCompact,
    HookEvent::SessionEnd,
    HookEvent::UserPromptSubmit,
];

/// Identifies a lifecycle point at which hooks may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    /// Runs before a tool call. A non-zero exit code blocks the call.
    #[serde(alias = "pre_tool_use", alias = "preToolUse")]
    BeforeTool,
    /// Runs after a tool call and can observe the result.
    #[serde(alias = "post_tool_use", alias = "postToolUse")]
    AfterTool,
    /// Runs when a session starts.
    #[serde(alias = "sessionStart")]
    SessionStart,
    /// Runs when a session ends.
    #[serde(alias = "stop", alias = "sessionEnd")]
    SessionEnd,
    /// Runs when the conversation is compacted.
    #[serde(alias = "onCompact")]
    OnCompact,
    /// Runs when a subagent starts.
    #[serde(alias = "subagentStart")]
    SubagentStart,
    /// Runs when a subagent finishes.
    #[serde(alias = "subagentEnd")]
    SubagentEnd,
    /// Runs when the user submits a prompt.
    #[serde(alias = "prompt_submit", alias = "userPromptSubmit")]
    UserPromptSubmit,
}

impl HookEvent {
    /// Canonical configuration name for the event.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BeforeTool => "before_tool",
            Self::AfterTool => "after_tool",
            Self::SessionStart => "session_start",
            Self::SessionEnd => "session_end",
            Self::OnCompact => "on_compact",
            Self::SubagentStart => "subagent_start",
            Self::SubagentEnd => "subagent_end",
            Self::UserPromptSubmit => "user_prompt_submit",
        }
    }
}

impl fmt::Display for HookEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HookEvent {
    type Err = HookError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let normalized = value.trim();
        let event = match normalized {
            "before_tool" | "pre_tool_use" | "preToolUse" => Self::BeforeTool,
            "after_tool" | "post_tool_use" | "postToolUse" => Self::AfterTool,
            "session_start" | "sessionStart" => Self::SessionStart,
            "session_end" | "stop" | "sessionEnd" => Self::SessionEnd,
            "on_compact" | "onCompact" => Self::OnCompact,
            "subagent_start" | "subagentStart" => Self::SubagentStart,
            "subagent_end" | "subagentEnd" => Self::SubagentEnd,
            "user_prompt_submit" | "prompt_submit" | "userPromptSubmit" => Self::UserPromptSubmit,
            other => return Err(HookError::UnknownEvent(other.to_string())),
        };
        Ok(event)
    }
}

/// Describes a single user hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookConfig {
    /// Lifecycle event that triggers the hook.
    pub event: HookEvent,
    /// Executable to run. Relative paths are resolved by the loader.
    pub command: String,
    /// Arguments passed to [`command`](Self::command).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Optional glob matched against the tool or agent name. Empty matches all.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub matcher: String,
    /// Bounds the hook's runtime. `None` means [`DEFAULT_HOOK_TIMEOUT`].
    #[serde(
        default,
        alias = "timeout_seconds",
        deserialize_with = "de_opt_duration",
        serialize_with = "ser_opt_duration",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout: Option<Duration>,
}

impl HookConfig {
    /// Creates a hook config for `event` running `command`.
    pub fn new(event: HookEvent, command: impl Into<String>) -> Self {
        Self {
            event,
            command: command.into(),
            args: Vec::new(),
            matcher: String::new(),
            timeout: None,
        }
    }

    /// Sets the argument list.
    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the glob matcher.
    pub fn with_matcher(mut self, matcher: impl Into<String>) -> Self {
        self.matcher = matcher.into();
        self
    }

    /// Sets an explicit timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Returns the effective timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
            .filter(|timeout| !timeout.is_zero())
            .unwrap_or(DEFAULT_HOOK_TIMEOUT)
    }

    /// Returns a copy with the default timeout applied.
    pub fn with_defaults(mut self) -> Self {
        self.timeout = Some(self.timeout());
        self
    }

    /// Reports whether the hook config can be executed.
    pub fn validate(&self) -> Result<(), HookError> {
        if self.command.trim().is_empty() {
            return Err(HookError::MissingCommand(self.event));
        }
        if !self.matcher.is_empty() && glob_match(&self.matcher, "x").is_none() {
            return Err(HookError::InvalidMatcher(self.matcher.clone()));
        }
        Ok(())
    }
}

/// Serialized to JSON and written to the hook script's stdin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookInput {
    /// Lifecycle event being delivered.
    pub event: HookEvent,
    /// Tool name for tool events.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool: String,
    /// Agent name for subagent events.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent: String,
    /// Session identifier, when known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    /// Working directory of the session.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    /// Tool arguments for tool events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
    /// Event-specific data such as tool output or compaction summaries.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

impl HookInput {
    /// Creates an input for `event` with no payload.
    pub fn new(event: HookEvent) -> Self {
        Self {
            event,
            tool: String::new(),
            agent: String::new(),
            session_id: String::new(),
            cwd: String::new(),
            args: None,
            extra: BTreeMap::new(),
        }
    }

    /// Sets the tool name.
    pub fn with_tool(mut self, tool: impl Into<String>) -> Self {
        self.tool = tool.into();
        self
    }

    /// Sets the agent name.
    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = agent.into();
        self
    }

    /// Sets the session id.
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = session_id.into();
        self
    }

    /// Sets the working directory.
    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = cwd.into();
        self
    }

    /// Sets the tool arguments.
    pub fn with_args(mut self, args: Value) -> Self {
        self.args = Some(args);
        self
    }

    /// Inserts one extra field.
    pub fn with_extra(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra.insert(key.into(), value);
        self
    }

    /// Name the hook matcher is applied to: the tool name for tool events, the
    /// agent name for subagent events, and `""` otherwise.
    pub fn target(&self) -> &str {
        match self.event {
            HookEvent::BeforeTool | HookEvent::AfterTool => &self.tool,
            HookEvent::SubagentStart | HookEvent::SubagentEnd => &self.agent,
            _ => "",
        }
    }
}

/// The outcome of executing a single hook.
#[derive(Debug, Clone, Serialize)]
pub struct HookResult {
    /// The config that produced this result.
    #[serde(skip)]
    pub hook: Option<HookConfig>,
    /// Lifecycle event the hook ran for.
    pub event: HookEvent,
    /// Whether the hook permitted the action. `false` when the hook exited
    /// non-zero or timed out.
    pub allow: bool,
    /// Hook stdout (falling back to stderr) trimmed of surrounding whitespace.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// Process exit code, or `-1` when the hook could not run or was killed.
    pub exit_code: i32,
    /// Captured stdout.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    /// Captured stderr.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    /// Wall-clock runtime of the hook, in milliseconds.
    #[serde(serialize_with = "ser_duration_millis")]
    pub duration: Duration,
    /// Whether the hook exceeded its timeout.
    #[serde(default, skip_serializing_if = "is_false")]
    pub timed_out: bool,
}

impl HookResult {
    fn new(event: HookEvent, hook: Option<HookConfig>) -> Self {
        Self {
            hook,
            event,
            allow: true,
            message: String::new(),
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            duration: Duration::ZERO,
            timed_out: false,
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Reports whether any result denies the action.
pub fn blocked(results: &[HookResult]) -> bool {
    results.iter().any(|result| !result.allow)
}

/// Errors returned while validating or running hooks.
#[derive(Debug, Error)]
pub enum HookError {
    /// The config has no event.
    #[error("ext: hook event is required")]
    MissingEvent,
    /// The configured event name is not supported.
    #[error("ext: unknown hook event {0:?}")]
    UnknownEvent(String),
    /// The config has no command.
    #[error("ext: hook command is required for event {0}")]
    MissingCommand(HookEvent),
    /// The matcher glob is malformed.
    #[error("ext: invalid hook matcher {0:?}")]
    InvalidMatcher(String),
    /// The hook input could not be encoded as JSON.
    #[error("ext: encode hook input for {event}: {source}")]
    Encode {
        /// Event the input was encoded for.
        event: HookEvent,
        /// Underlying serialization error.
        #[source]
        source: serde_json::Error,
    },
    /// The hook timed out and was killed.
    #[error("ext: hook {command:?} for {event} timed out after {timeout}")]
    Timeout {
        /// Configured command.
        command: String,
        /// Event being run.
        event: HookEvent,
        /// Effective timeout, formatted.
        timeout: String,
    },
    /// The hook could not be started.
    #[error("ext: run hook {command:?} for {event}: {source}")]
    Spawn {
        /// Configured command.
        command: String,
        /// Event being run.
        event: HookEvent,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The hook process could not be reaped.
    #[error("ext: hook {command:?} for {event} did not exit cleanly")]
    Unreaped {
        /// Configured command.
        command: String,
        /// Event being run.
        event: HookEvent,
    },
}

/// The results of running every matching hook for one event.
#[derive(Debug, Default)]
pub struct HookRun {
    /// One result per hook that ran, in configuration order.
    pub results: Vec<HookResult>,
    /// Errors from hooks that could not start, timed out or were cancelled.
    /// Non-zero exits are policy results, not errors.
    pub errors: Vec<HookError>,
}

impl HookRun {
    /// Reports whether any hook denied the action.
    pub fn blocked(&self) -> bool {
        blocked(&self.results)
    }

    /// Reports whether no hook produced an error.
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Executes a set of hooks. Safe to reuse across events and sessions.
#[derive(Debug, Clone, Default)]
pub struct Runner {
    /// Hooks are evaluated in slice order for every event.
    pub hooks: Vec<HookConfig>,
    /// Working directory for hook processes. `None` inherits the process
    /// directory.
    pub dir: Option<std::path::PathBuf>,
    /// Additional `KEY=VALUE` entries appended to the inherited environment.
    pub env: Vec<String>,
}

impl Runner {
    /// Creates a runner for the given hook configs.
    pub fn new(hooks: impl IntoIterator<Item = HookConfig>) -> Self {
        Self {
            hooks: hooks.into_iter().collect(),
            dir: None,
            env: Vec::new(),
        }
    }

    /// Appends hooks to the runner.
    pub fn add(&mut self, hooks: impl IntoIterator<Item = HookConfig>) {
        self.hooks.extend(hooks);
    }

    /// Returns the hooks that would run for `event` and `target`.
    pub fn matching(&self, event: HookEvent, target: &str) -> Vec<&HookConfig> {
        self.hooks
            .iter()
            .filter(|config| config.event == event && match_hook(&config.matcher, target))
            .collect()
    }

    /// Executes all hooks matching `input.event` in configuration order,
    /// stopping early when a `before_tool` hook denies the call.
    pub async fn run(&self, input: &HookInput) -> HookRun {
        let target = input.target();
        let mut run = HookRun::default();
        for config in self.matching(input.event, target) {
            let (result, error) = self.run_hook(config, input).await;
            let denied = !result.allow;
            run.results.push(result);
            if let Some(error) = error {
                run.errors.push(error);
            }
            if input.event == HookEvent::BeforeTool && denied {
                // The call is denied: remaining hooks must not run.
                break;
            }
        }
        run
    }

    /// Runs the `before_tool` hooks for a tool call and merges their results
    /// into a single decision.
    pub async fn run_before_tool(&self, tool: &str, args: Option<Value>) -> (HookResult, HookRun) {
        let mut input = HookInput::new(HookEvent::BeforeTool).with_tool(tool);
        input.args = args;
        let run = self.run(&input).await;
        let mut merged = HookResult::new(HookEvent::BeforeTool, None);
        let mut messages = Vec::new();
        for result in &run.results {
            if !result.message.is_empty() {
                messages.push(result.message.clone());
            }
            if !result.allow {
                merged.allow = false;
                merged.exit_code = result.exit_code;
                merged.timed_out |= result.timed_out;
            }
        }
        merged.message = messages.join("\n");
        (merged, run)
    }

    async fn run_hook(
        &self,
        config: &HookConfig,
        input: &HookInput,
    ) -> (HookResult, Option<HookError>) {
        let config = config.clone().with_defaults();
        let mut result = HookResult::new(input.event, Some(config.clone()));

        if let Err(error) = config.validate() {
            result.allow = false;
            result.exit_code = -1;
            return (result, Some(error));
        }

        let payload = match serde_json::to_vec(input) {
            Ok(payload) => payload,
            Err(source) => {
                result.allow = false;
                result.exit_code = -1;
                return (
                    result,
                    Some(HookError::Encode {
                        event: input.event,
                        source,
                    }),
                );
            }
        };

        let mut command = tokio::process::Command::new(&config.command);
        command.args(&config.args);
        if let Some(dir) = &self.dir {
            command.current_dir(dir);
        }
        for entry in &self.env {
            if let Some((key, value)) = entry.split_once('=') {
                command.env(key, value);
            }
        }

        let started = Instant::now();
        let captured = match process::run_captured(command, &payload, config.timeout()).await {
            Ok(captured) => captured,
            Err(source) => {
                result.allow = false;
                result.exit_code = -1;
                result.duration = started.elapsed();
                return (
                    result,
                    Some(HookError::Spawn {
                        command: config.command,
                        event: input.event,
                        source,
                    }),
                );
            }
        };

        result.duration = started.elapsed();
        result.stdout = captured.stdout;
        result.stderr = captured.stderr;
        result.message = first_non_empty(&[&result.stdout, &result.stderr])
            .unwrap_or_default()
            .to_string();
        result.timed_out = captured.timed_out;

        if captured.timed_out {
            let timeout = config.timeout();
            let mut message = format!("hook timed out after {}", format_duration(timeout));
            if !result.stderr.is_empty() {
                message.push_str(": ");
                message.push_str(&result.stderr);
            }
            result.message = message;
            result.allow = false;
            result.exit_code = -1;
            return (
                result,
                Some(HookError::Timeout {
                    command: config.command,
                    event: input.event,
                    timeout: format_duration(timeout),
                }),
            );
        }

        match captured.status {
            Some(status) if status.success() => {
                result.exit_code = 0;
            }
            Some(status) => {
                let mut code = status.code().unwrap_or(-1);
                if code == 0 {
                    // The process was signaled, e.g. killed externally.
                    code = -1;
                }
                result.exit_code = code;
                // A non-zero exit denies before_tool calls but is otherwise a
                // recorded policy result, not an error.
                result.allow = code == 0;
                if !result.allow && result.message.is_empty() {
                    result.message = format!("hook {:?} exited with code {}", config.command, code);
                }
            }
            None => {
                result.allow = false;
                result.exit_code = -1;
                return (
                    result,
                    Some(HookError::Unreaped {
                        command: config.command,
                        event: input.event,
                    }),
                );
            }
        }

        (result, None)
    }
}

/// Reports whether `target` matches the glob `matcher`.
///
/// An empty matcher (or `*`) matches everything. Invalid patterns behave like
/// an exact comparison, mirroring the Go implementation.
pub fn match_hook(matcher: &str, target: &str) -> bool {
    if matcher.is_empty() || matcher == "*" {
        return true;
    }
    match glob_match(matcher, target) {
        Some(matched) => matched,
        None => matcher == target,
    }
}

/// Glob matcher supporting `*`, `?`, character classes and `\` escapes.
/// Returns `None` when the pattern is malformed.
fn glob_match(pattern: &str, text: &str) -> Option<bool> {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut pi = 0;
    let mut ti = 0;
    let mut star: Option<(usize, usize)> = None;

    while ti < text.len() {
        if pi < pattern.len() {
            match pattern[pi] {
                '?' => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                '*' => {
                    star = Some((pi + 1, ti));
                    pi += 1;
                    continue;
                }
                '[' => {
                    let (matched, next) = match_char_class(&pattern, pi, text[ti])?;
                    if matched {
                        pi = next;
                        ti += 1;
                        continue;
                    }
                }
                '\\' => {
                    if pi + 1 >= pattern.len() {
                        return None;
                    }
                    if pattern[pi + 1] == text[ti] {
                        pi += 2;
                        ti += 1;
                        continue;
                    }
                }
                literal => {
                    if literal == text[ti] {
                        pi += 1;
                        ti += 1;
                        continue;
                    }
                }
            }
        }
        match star {
            Some((star_pattern, star_text)) => {
                star = Some((star_pattern, star_text + 1));
                pi = star_pattern;
                ti = star_text + 1;
            }
            None => return Some(false),
        }
    }

    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    Some(pi == pattern.len())
}

/// Matches one character class starting at `start` (which points at `[`).
/// Returns `(matched, index after "]")` or `None` for a malformed class.
fn match_char_class(pattern: &[char], start: usize, ch: char) -> Option<(bool, usize)> {
    let mut index = start + 1;
    let mut negated = false;
    if index < pattern.len() && (pattern[index] == '!' || pattern[index] == '^') {
        negated = true;
        index += 1;
    }
    let mut matched = false;
    let mut first = true;
    while index < pattern.len() {
        if pattern[index] == ']' && !first {
            return Some((matched != negated, index + 1));
        }
        first = false;
        let (low, next) = read_class_char(pattern, index)?;
        index = next;
        if index + 1 < pattern.len() && pattern[index] == '-' && pattern[index + 1] != ']' {
            let (high, next) = read_class_char(pattern, index + 1)?;
            index = next;
            if low <= ch && ch <= high {
                matched = true;
            }
        } else if low == ch {
            matched = true;
        }
    }
    None
}

fn read_class_char(pattern: &[char], index: usize) -> Option<(char, usize)> {
    let ch = *pattern.get(index)?;
    if ch == '\\' {
        let escaped = *pattern.get(index + 1)?;
        Some((escaped, index + 2))
    } else {
        Some((ch, index + 1))
    }
}

fn first_non_empty<'a>(values: &[&'a String]) -> Option<&'a str> {
    values
        .iter()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
}

// ---------------------------------------------------------------------------
// Configuration loading
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct HooksFile {
    #[serde(default)]
    hooks: Vec<RawHookConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct RawHookConfig {
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    matcher: String,
    #[serde(
        default,
        alias = "timeout_seconds",
        deserialize_with = "de_opt_duration"
    )]
    timeout: Option<Duration>,
}

impl RawHookConfig {
    fn into_config(self) -> Result<HookConfig, HookError> {
        let event = match self.event.as_deref().map(str::trim) {
            Some(event) if !event.is_empty() => event.parse()?,
            _ => return Err(HookError::MissingEvent),
        };
        Ok(HookConfig {
            event,
            command: self.command,
            args: self.args,
            matcher: self.matcher,
            timeout: self.timeout,
        })
    }
}

/// Loads hooks from the global `hooks.toml` followed by the project-local
/// `.tern/hooks.toml`.
///
/// Project-local hooks are executable code, so they are only read when
/// `trusted` is true. Broken entries are reported as warnings rather than
/// preventing the session from starting.
pub fn load_hook_configs(
    config_dir: &Path,
    work_dir: Option<&Path>,
    trusted: bool,
) -> (Vec<HookConfig>, Vec<String>) {
    let mut hooks = Vec::new();
    let mut warnings = Vec::new();
    for path in crate::config_file_paths(config_dir, work_dir, trusted, "hooks.toml") {
        let (loaded, warns) = load_hook_file(&path);
        hooks.extend(loaded);
        warnings.extend(warns);
    }
    (hooks, warnings)
}

/// Loads hooks from one `hooks.toml` file. A missing file yields no hooks and
/// no warnings.
pub fn load_hook_file(path: &Path) -> (Vec<HookConfig>, Vec<String>) {
    let data = match std::fs::read_to_string(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (Vec::new(), Vec::new());
        }
        Err(error) => return (Vec::new(), vec![format!("hooks: {error}")]),
    };
    let file: HooksFile = match toml::from_str(&data) {
        Ok(file) => file,
        Err(error) => {
            return (
                Vec::new(),
                vec![format!("hooks: decode {}: {error}", path.display())],
            );
        }
    };

    let mut hooks = Vec::new();
    let mut warnings = Vec::new();
    for (index, raw) in file.hooks.into_iter().enumerate() {
        match raw.into_config() {
            Ok(config) => match config.validate() {
                Ok(()) => hooks.push(config.with_defaults()),
                Err(error) => warnings.push(format!("hooks: entry {}: {error}", index + 1)),
            },
            Err(error) => warnings.push(format!("hooks: entry {}: {error}", index + 1)),
        }
    }
    (hooks, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::write_script;
    use serde_json::json;

    #[test]
    fn matches_globs_like_go() {
        let cases = [
            ("", "shell", true),
            ("*", "shell", true),
            ("shell", "shell", true),
            ("shell", "shells", false),
            ("sh*", "shell", true),
            ("*_exec", "shell_exec", true),
            ("*_exec", "shell_read", false),
            ("?", "a", true),
            ("[ab]", "b", true),
            ("[!ab]", "b", false),
            ("[a-c]x", "bx", true),
            ("[", "[", true), // invalid pattern falls back to exact comparison
            ("[", "b", false),
        ];
        for (matcher, target, want) in cases {
            assert_eq!(
                match_hook(matcher, target),
                want,
                "match_hook({matcher:?}, {target:?})"
            );
        }
    }

    #[test]
    fn validates_hook_configs() {
        assert!(
            HookConfig::new(HookEvent::BeforeTool, "true")
                .validate()
                .is_ok()
        );
        assert!(matches!(
            HookConfig::new(HookEvent::BeforeTool, " ").validate(),
            Err(HookError::MissingCommand(_))
        ));
        assert!(matches!(
            HookConfig::new(HookEvent::BeforeTool, "true")
                .with_matcher("[")
                .validate(),
            Err(HookError::InvalidMatcher(_))
        ));
        assert_eq!(
            HookConfig::new(HookEvent::SessionStart, "true").timeout(),
            DEFAULT_HOOK_TIMEOUT
        );
        assert_eq!(
            HookConfig::new(HookEvent::SessionStart, "true")
                .with_timeout(Duration::from_secs(2))
                .with_defaults()
                .timeout,
            Some(Duration::from_secs(2))
        );
    }

    #[test]
    fn event_names_round_trip_with_aliases() {
        for event in KNOWN_HOOK_EVENTS {
            assert_eq!(event.as_str().parse::<HookEvent>().ok(), Some(event));
        }
        assert_eq!(
            "pre_tool_use".parse::<HookEvent>().ok(),
            Some(HookEvent::BeforeTool)
        );
        assert_eq!(
            "after_tool".parse::<HookEvent>().ok(),
            Some(HookEvent::AfterTool)
        );
        assert_eq!(
            "stop".parse::<HookEvent>().ok(),
            Some(HookEvent::SessionEnd)
        );
        assert!("nope".parse::<HookEvent>().is_err());
    }

    #[test]
    fn deserializes_hook_durations() {
        let config: HookConfig =
            toml::from_str("event = \"before_tool\"\ncommand = \"true\"\ntimeout = \"3s\"\n")
                .expect("toml");
        assert_eq!(config.timeout, Some(Duration::from_secs(3)));

        let config: HookConfig =
            toml::from_str("event = \"before_tool\"\ncommand = \"true\"\ntimeout_seconds = 4\n")
                .expect("toml");
        assert_eq!(config.timeout, Some(Duration::from_secs(4)));
    }

    #[cfg(unix)]
    fn echo_hook(dir: &Path) -> HookConfig {
        let script = write_script(dir, "echo.sh", "#!/bin/sh\ncat\n");
        HookConfig::new(HookEvent::BeforeTool, script.to_string_lossy())
            .with_timeout(Duration::from_secs(5))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn passes_json_and_filters_by_matcher() {
        let dir = tempfile::tempdir().expect("tempdir");
        let matching = echo_hook(dir.path()).with_matcher("shell*");
        let other = echo_hook(dir.path()).with_matcher("other*");
        let after = HookConfig::new(HookEvent::AfterTool, matching.command.clone());
        let runner = Runner::new([matching, other, after]);

        let input = HookInput::new(HookEvent::BeforeTool)
            .with_tool("shell_exec")
            .with_session_id("sess-1")
            .with_cwd("/tmp")
            .with_args(json!({"cmd": "ls -la"}))
            .with_extra("risk", json!("low"));

        let run = runner.run(&input).await;
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        assert_eq!(run.results.len(), 1, "only the matching hook runs");
        let result = &run.results[0];
        assert!(result.allow);
        assert_eq!(result.exit_code, 0);

        let received: HookInput =
            serde_json::from_str(&result.stdout).expect("hook stdout is the JSON payload");
        assert_eq!(received.event, input.event);
        assert_eq!(received.tool, input.tool);
        assert_eq!(received.session_id, input.session_id);
        assert_eq!(received.cwd, input.cwd);
        assert_eq!(received.args, input.args);
        assert_eq!(received.extra.get("risk"), Some(&json!("low")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn blocks_on_nonzero_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let block = write_script(
            dir.path(),
            "block.sh",
            "#!/bin/sh\necho \"blocked by policy: $1\"\necho \"hook policy denied\" >&2\nexit 2\n",
        );
        let blocker = HookConfig::new(HookEvent::BeforeTool, block.to_string_lossy())
            .with_args(["shell_exec"])
            .with_matcher("*");
        let runner = Runner::new([blocker, echo_hook(dir.path())]);

        let run = runner
            .run(
                &HookInput::new(HookEvent::BeforeTool)
                    .with_tool("shell_exec")
                    .with_args(json!({"cmd": "rm -rf /"})),
            )
            .await;
        assert!(run.errors.is_empty(), "non-zero exits are policy results");
        assert_eq!(run.results.len(), 1, "stop after a blocking hook");
        let result = &run.results[0];
        assert!(!result.allow);
        assert_eq!(result.exit_code, 2);
        assert!(result.message.contains("blocked by policy"));
        assert!(result.stderr.contains("hook policy denied"));
        assert!(blocked(&run.results));

        let (merged, run) = runner.run_before_tool("shell_exec", Some(json!({}))).await;
        assert!(!run.is_ok() || run.results.len() == 1);
        assert!(!merged.allow);
        assert!(merged.message.contains("blocked by policy"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn allows_on_zero_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hook = echo_hook(dir.path()).with_matcher("read_*");
        let runner = Runner::new([hook]);
        let (merged, run) = runner
            .run_before_tool("read_file", Some(json!({"path": "x"})))
            .await;
        assert!(run.errors.is_empty());
        assert!(merged.allow, "{merged:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn times_out_and_kills_the_hook() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sleep = write_script(dir.path(), "sleep.sh", "#!/bin/sh\nexec sleep 30\n");
        let runner = Runner::new([
            HookConfig::new(HookEvent::BeforeTool, sleep.to_string_lossy())
                .with_timeout(Duration::from_millis(200)),
        ]);

        let started = Instant::now();
        let run = runner
            .run(&HookInput::new(HookEvent::BeforeTool).with_tool("shell"))
            .await;
        assert_eq!(run.errors.len(), 1);
        assert!(matches!(run.errors[0], HookError::Timeout { .. }));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(run.results.len(), 1);
        assert!(run.results[0].timed_out);
        assert!(!run.results[0].allow);
        assert_eq!(run.results[0].exit_code, -1);
    }

    #[tokio::test]
    async fn reports_start_failure() {
        let runner =
            Runner::new([
                HookConfig::new(HookEvent::BeforeTool, "/nonexistent/tern-hook-binary")
                    .with_timeout(Duration::from_secs(1)),
            ]);
        let run = runner
            .run(&HookInput::new(HookEvent::BeforeTool).with_tool("shell"))
            .await;
        assert_eq!(run.errors.len(), 1);
        assert!(matches!(run.errors[0], HookError::Spawn { .. }));
        assert_eq!(run.results.len(), 1);
        assert!(!run.results[0].allow);
        assert_eq!(run.results[0].exit_code, -1);
    }

    #[tokio::test]
    async fn ignores_unmatched_hooks() {
        let runner =
            Runner::new([HookConfig::new(HookEvent::BeforeTool, "true").with_matcher("never")]);
        let run = runner
            .run(&HookInput::new(HookEvent::BeforeTool).with_tool("shell"))
            .await;
        assert!(run.results.is_empty());
        assert_eq!(runner.matching(HookEvent::BeforeTool, "never").len(), 1);
    }

    #[test]
    fn loads_hooks_with_trust_gating() {
        let global = tempfile::tempdir().expect("global");
        let work = tempfile::tempdir().expect("work");
        std::fs::write(
            global.path().join("hooks.toml"),
            "[[hooks]]\nevent = \"session_start\"\ncommand = \"true\"\ntimeout = \"2s\"\n",
        )
        .expect("write");
        std::fs::create_dir_all(work.path().join(".tern")).expect("mkdir");
        std::fs::write(
            work.path().join(".tern/hooks.toml"),
            "[[hooks]]\nevent = \"before_tool\"\ncommand = \"./hook.sh\"\nmatcher = \"shell*\"\n",
        )
        .expect("write");

        let (hooks, warnings) = load_hook_configs(global.path(), Some(work.path()), false);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].event, HookEvent::SessionStart);
        assert_eq!(hooks[0].timeout, Some(Duration::from_secs(2)));

        let (hooks, warnings) = load_hook_configs(global.path(), Some(work.path()), true);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(hooks.len(), 2);
        assert_eq!(hooks[1].event, HookEvent::BeforeTool);
        assert_eq!(hooks[1].matcher, "shell*");
    }

    #[test]
    fn broken_hook_entries_become_warnings() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("hooks.toml");
        std::fs::write(
            &path,
            "[[hooks]]\nevent = \"nope\"\ncommand = \"true\"\n\n[[hooks]]\nevent = \"before_tool\"\n\n[[hooks]]\nevent = \"after_tool\"\ncommand = \"true\"\n",
        )
        .expect("write");

        let (hooks, warnings) = load_hook_file(&path);
        assert_eq!(hooks.len(), 1);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
    }
}
