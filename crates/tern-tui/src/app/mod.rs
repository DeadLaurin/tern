//! The `tern` interactive terminal UI.
//!
//! [`App`] is a pure state machine: terminal events and backend messages go in,
//! [`ratatui::Frame`] rendering comes out. [`run`](crate::run) wires it to
//! `crossterm`'s [`EventStream`](crossterm::event::EventStream), the agent loop,
//! sessions, checkpoints and the theme system.
//!
//! Layout (single column, mirrored in the two-pane workspace):
//!
//! ```text
//! ┌ header ──────────────────────────────────────────────┐
//! │ transcript (streaming markdown, tool cards, thinking)│
//! │ queued prompts banner                                │
//! │ slash-command completion                             │
//! │ ┌ editor ──────────────────────────────────────────┐ │
//! │ └──────────────────────────────────────────────────┘ │
//! └ status bar ──────────────────────────────────────────┘
//! ```
//!
//! Ported from Go's `internal/tui/model.go`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use tern_checkpoint::{RestoreResult, Store as CheckpointStore, TurnInfo};
use tern_config::Config;
use tern_context::SlashCommand;
use tern_integrations::cloudflare::CloudflareStatus;
use tern_integrations::github::GitHubStatus;
use tern_provider::{BalanceInfo, Usage};
use tern_session::Store as SessionStore;
use tern_theme::LoadedTheme;
use tern_tools::{
    JobManager, LspManager, TODO_CANCELLED, TODO_COMPLETED, TODO_IN_PROGRESS, TodoItem, TodoStore,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::approvals::{ApprovalCard, ApprovalDecision, AskCard, AskResolution};
use crate::clipboard;
use crate::commands::{self, Command, Parsed};
use crate::editor::Editor;
use crate::markdown::{self, MarkdownOptions};
use crate::modals::{Modal, ModalAction, draw_panel_in, modal_inner_rows, modal_inner_width};
use crate::panels::{
    AccountRow, AccountsAction, AccountsModal, JobsModal, McpModal, McpServerRow, MemoryModal,
    ModelChoice, RewindModal, RewindTurn, SessionRow, SessionsModal, SkillRow, SkillsModal,
    StatsData, StatsModal, StatsSession, TextModal,
};
use crate::setup_modal::{SetupModal, SetupResult, provider_options};
use crate::sidebar::{self, AgentRow, GitSummary, SidebarState, SidebarTarget};
use crate::styles::{Styles, ThemeBase};
use crate::util::{
    ascii_only, clamp, collapse_whitespace, compact_duration_secs, compact_tokens, display_width,
    format_duration, format_tokens_per_sec, spinner, truncate, window_range,
};

mod commands_exec;
mod render;
mod subagents;

/// Controls how reasoning entries are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThinkingMode {
    /// One collapsed header row per reasoning block.
    #[default]
    Collapsed,
    /// Full reasoning transcript behind a rail.
    Expanded,
    /// No reasoning at all.
    Hidden,
}

impl ThinkingMode {
    /// Cycles collapsed → expanded → hidden.
    pub fn next(self) -> Self {
        match self {
            Self::Collapsed => Self::Expanded,
            Self::Expanded => Self::Hidden,
            Self::Hidden => Self::Collapsed,
        }
    }

    /// The status label for this mode.
    pub fn label(self) -> &'static str {
        match self {
            Self::Collapsed => "collapsed",
            Self::Expanded => "expanded",
            Self::Hidden => "hidden",
        }
    }
}

/// Controls how tool cards are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolsMode {
    /// One summary line per tool call.
    #[default]
    Compact,
    /// Summary plus arguments and output.
    Expanded,
    /// No tool cards.
    Hidden,
}

impl ToolsMode {
    /// Cycles compact → expanded → hidden.
    pub fn next(self) -> Self {
        match self {
            Self::Compact => Self::Expanded,
            Self::Expanded => Self::Hidden,
            Self::Hidden => Self::Compact,
        }
    }

    /// The status label for this mode.
    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Expanded => "expanded",
            Self::Hidden => "hidden",
        }
    }
}

/// Kind of one transcript entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EntryKind {
    /// Informational notice.
    #[default]
    Info,
    /// A submitted user prompt.
    User,
    /// Streamed assistant markdown.
    Assistant,
    /// Streamed reasoning.
    Reasoning,
    /// A tool call card.
    Tool,
    /// An error notice.
    Error,
}

/// One transcript entry.
#[derive(Debug, Clone, Default)]
pub struct Entry {
    /// Entry kind.
    pub kind: EntryKind,
    /// Text body (markdown for assistants, plain for the rest).
    pub text: String,
    /// Tool name, for tool cards.
    pub tool_name: String,
    /// Tool call id.
    pub tool_id: String,
    /// Decoded tool arguments as JSON.
    pub args: String,
    /// Tool output.
    pub output: String,
    /// Whether the tool reported a failure.
    pub is_error: bool,
    /// Whether the tool call completed.
    pub finished: bool,
    /// When the tool call started.
    pub started: Option<Instant>,
    /// Tool duration once finished.
    pub elapsed: Option<Duration>,
}

/// A prompt waiting behind the active turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedMessage {
    /// Prompt text.
    pub text: String,
}

impl QueuedMessage {
    /// Builds a queued prompt.
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }
}

/// A summarized turn result (mirrors [`tern_agent::TurnResult`] without
/// exposing its private timing fields).
#[derive(Debug, Clone, Default)]
pub struct TurnReport {
    /// Assistant answer text.
    pub text: String,
    /// Assistant reasoning text.
    pub reasoning: String,
    /// Number of model steps.
    pub steps: usize,
    /// Number of tool calls.
    pub tool_calls: usize,
    /// Token usage for the turn.
    pub usage: Usage,
    /// Turn cost in USD.
    pub cost_usd: f64,
    /// Cumulative session usage.
    pub total_usage: Usage,
    /// Cumulative session cost.
    pub total_cost_usd: f64,
    /// Cumulative cache hit rate.
    pub cache_hit_rate: f64,
    /// Current context size in tokens.
    pub context_tokens: usize,
    /// Whether the turn compacted context.
    pub compacted: bool,
    /// Stop reason.
    pub stop_reason: String,
    /// Stream duration in milliseconds.
    pub duration_ms: i64,
    /// Generation speed in tokens per second.
    pub tokens_per_sec: f64,
}

impl From<tern_agent::TurnResult> for TurnReport {
    fn from(result: tern_agent::TurnResult) -> Self {
        Self {
            text: result.text,
            reasoning: result.reasoning,
            steps: result.steps,
            tool_calls: result.tool_calls,
            usage: result.usage,
            cost_usd: result.cost_usd,
            total_usage: result.total_usage,
            total_cost_usd: result.total_cost_usd,
            cache_hit_rate: result.cache_hit_rate,
            context_tokens: result.context_tokens,
            compacted: result.compacted,
            stop_reason: result.stop_reason.as_str().to_string(),
            duration_ms: result.duration_ms,
            tokens_per_sec: result.tokens_per_sec,
        }
    }
}

/// One requested turn, handed to a [`TurnSpawner`].
#[derive(Clone)]
pub struct TurnRequest {
    /// Prompt text.
    pub text: String,
    /// Turn number.
    pub turn: u64,
    /// Whole-turn cancellation token.
    pub cancel: CancellationToken,
    /// Channel the spawned turn reports back on.
    pub sender: mpsc::UnboundedSender<AppMsg>,
    /// Image attachments as `data:` URLs.
    pub images: Vec<String>,
}

impl std::fmt::Debug for TurnRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnRequest")
            .field("text", &truncate(&collapse_whitespace(&self.text), 40))
            .field("turn", &self.turn)
            .finish()
    }
}

/// Callback that runs one turn in the background.
pub type TurnSpawner = Arc<dyn Fn(TurnRequest) + Send + Sync>;
/// Callback that steers the active turn.
pub type SteerHandler = Arc<dyn Fn(&str) -> bool + Send + Sync>;
/// Callback notified when a setting changes.
pub type ValueHook = Arc<dyn Fn(&str) + Send + Sync>;
/// Callback that persists a completed provider setup.
pub type SetupCallback = Arc<dyn Fn(SetupResult) -> Result<(), String> + Send + Sync>;
/// Async callback that fetches the provider's remaining credit balance.
pub type BalanceFetcher =
    Arc<dyn Fn() -> futures::future::BoxFuture<'static, Result<BalanceInfo, String>> + Send + Sync>;
/// Injectable clipboard transport. The returned label is shown in the status
/// line (for example `pbcopy` or `OSC 52`); errors become `Copy failed: …`.
pub type ClipboardWriter = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;
/// Callback that cancels one sub-agent (`Some(id)`) or all sub-agents (`None`).
pub type SubagentCanceller = Arc<dyn Fn(Option<&str>) + Send + Sync>;
/// Callback that steers one running sub-agent with a message.
pub type SubagentSteerer = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;
/// Callback notified when the hidden super-yolo mode is toggled.
pub type BoolHook = Arc<dyn Fn(bool) + Send + Sync>;
/// Async callback that performs a background update check.
pub type UpdateChecker = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>
        + Send
        + Sync,
>;

/// One rendered message loaded from a sub-agent's child session transcript.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubagentMessage {
    /// Message role (`user`, `assistant`, `tool`, `system`).
    pub role: String,
    /// Visible message content.
    pub content: String,
    /// Reasoning / thought process text, when present.
    pub reasoning: String,
    /// Tool calls invoked by this message (`(name, arguments)`).
    pub tool_calls: Vec<(String, String)>,
}

/// Clickable action inside the main-pane view tab bar or sub-agent window header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabAction {
    /// Switch back to the original Main chat.
    Main,
    /// Focus a sub-agent window tab.
    Agent(String),
    /// Close a sub-agent window tab.
    CloseAgent(String),
    /// Toggle showing reasoning inside the sub-agent window.
    ToggleReasoning,
    /// Cancel a running sub-agent from its window header.
    CancelAgent(String),
}

/// One clickable segment in the view tab bar or sub-agent window header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabHit {
    /// Absolute screen row.
    pub row: u16,
    /// Absolute start column.
    pub start: u16,
    /// Absolute end column (exclusive).
    pub end: u16,
    /// Click action.
    pub action: TabAction,
}

/// A tool approval waiting for the user.
pub struct PendingApproval {
    /// Rendered card.
    pub card: ApprovalCard,
    /// Responder used by the agent callback.
    pub responder: Option<tokio::sync::oneshot::Sender<ApprovalDecision>>,
}

impl std::fmt::Debug for PendingApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingApproval")
            .field("tool", &self.card.tool_name)
            .finish()
    }
}

impl PendingApproval {
    /// Builds a pending approval without a responder (tests, embedded use).
    pub fn new(card: ApprovalCard) -> Self {
        Self {
            card,
            responder: None,
        }
    }
}

/// An `ask_user` prompt waiting for the user.
pub struct PendingAsk {
    /// Rendered card.
    pub card: AskCard,
    /// Responder used by the tool callback.
    pub responder: Option<tokio::sync::oneshot::Sender<String>>,
}

impl std::fmt::Debug for PendingAsk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingAsk")
            .field("question", &truncate(&self.card.question, 40))
            .finish()
    }
}

impl PendingAsk {
    /// Builds a pending question without a responder.
    pub fn new(card: AskCard) -> Self {
        Self {
            card,
            responder: None,
        }
    }
}

/// Messages delivered to the UI from backends and the event loop.
#[derive(Debug)]
pub enum AppMsg {
    /// One agent event.
    Agent(tern_agent::Event),
    /// One sub-agent event.
    Subagent(tern_subagent::Event),
    /// A turn finished.
    TurnDone {
        /// Turn number.
        turn: u64,
        /// Summarized result.
        report: Box<TurnReport>,
    },
    /// A turn failed.
    TurnFailed {
        /// Turn number.
        turn: u64,
        /// Error text.
        message: String,
        /// Whether the turn was cancelled.
        cancelled: bool,
    },
    /// A tool call needs approval.
    Approval {
        /// The request.
        request: tern_agent::ApprovalRequest,
        /// Responder.
        responder: Option<tokio::sync::oneshot::Sender<ApprovalDecision>>,
    },
    /// The model asked the user a question.
    AskUser {
        /// Question text.
        question: String,
        /// Suggested answers.
        options: Vec<String>,
        /// Responder.
        responder: Option<tokio::sync::oneshot::Sender<String>>,
    },
    /// A refreshed git snapshot.
    GitStatus(GitSummary),
    /// A loaded diff.
    GitDiff {
        /// Path.
        path: String,
        /// Diff lines.
        lines: Vec<String>,
        /// Error text.
        error: Option<String>,
    },
    /// Git feedback.
    GitFeedback {
        /// Message.
        message: String,
        /// Whether it is an error.
        is_error: bool,
    },
    /// Session list refresh.
    Sessions(Vec<SessionRow>),
    /// Model list refresh.
    Models(Vec<ModelChoice>),
    /// Provider-scoped model list refresh (ignores stale responses if the user switched providers).
    ProviderModels {
        /// Provider the list was fetched for.
        provider: String,
        /// Available models.
        models: Vec<ModelChoice>,
    },
    /// Skill list refresh.
    Skills(Vec<SkillRow>),
    /// MCP server list refresh.
    Mcp(Vec<McpServerRow>),
    /// A clipboard result.
    Copied {
        /// Number of characters copied.
        chars: usize,
        /// Method label.
        method: String,
    },
    /// A provider balance snapshot (or the error from fetching it).
    Balance {
        /// Balance, when the fetch succeeded.
        info: Option<BalanceInfo>,
        /// Error text, when the fetch failed.
        error: Option<String>,
        /// Whether to print a detailed readout in the transcript.
        announce: bool,
    },
    /// A refreshed GitHub PR/CI snapshot.
    GitHub(Box<GitHubStatus>),
    /// A refreshed Cloudflare Pages/Workers snapshot.
    Cloudflare(Box<CloudflareStatus>),
    /// Concise workspace index summary shown under the welcome logo.
    RepoSummary(String),
    /// Repo-relative workspace files used by `@file` completion.
    WorkspaceFiles(Vec<String>),
    /// A newer tern release was found by the background update check.
    UpdateAvailable(String),
    /// A scrollable diff view for `/diff`.
    DiffView {
        /// Modal title.
        title: String,
        /// Diff text.
        text: String,
    },
    /// Output from a `/gh` action, optionally carrying a fresh snapshot.
    GitHubReport {
        /// Snapshot to apply to the sidebar, when the action produced one.
        status: Option<Box<GitHubStatus>>,
        /// Report text.
        text: String,
        /// Whether the report is an error.
        is_error: bool,
        /// Whether to refresh the git snapshot afterwards.
        refresh_git: bool,
    },
    /// Output from a `/cf` action, optionally carrying a fresh snapshot.
    CloudflareReport {
        /// Snapshot to apply to the sidebar, when the action produced one.
        status: Option<Box<CloudflareStatus>>,
        /// Report text.
        text: String,
        /// Whether the report is an error.
        is_error: bool,
        /// Whether to refresh the git snapshot afterwards.
        refresh_git: bool,
    },
    /// Context compaction finished.
    Compacted {
        /// Messages before.
        before: usize,
        /// Messages after.
        after: usize,
        /// Messages summarized.
        summarized: usize,
        /// Messages kept verbatim.
        kept: usize,
    },
    /// The workspace was rewound.
    Rewound(Box<RestoreResult>),
    /// Refreshed child transcript messages for one sub-agent window.
    SubagentTranscript {
        /// Sub-agent identifier.
        id: String,
        /// Loaded child session messages.
        messages: Vec<SubagentMessage>,
    },
    /// Informational message.
    Info(String),
    /// Error message.
    Error(String),
    /// One UI tick.
    Tick,
}

/// Options for [`App`] / [`crate::run`].
#[derive(Clone)]
pub struct TuiOptions {
    /// Effective configuration.
    pub config: Config,
    /// Workspace root.
    pub work_dir: PathBuf,
    /// Global config directory. `None` keeps the app in-memory (tests).
    pub config_dir: Option<PathBuf>,
    /// Active session id.
    pub session_id: String,
    /// Build version.
    pub version: String,
    /// Base theme.
    pub theme_base: ThemeBase,
    /// Loaded `theme.css`.
    pub theme: Option<LoadedTheme>,
    /// Disable all styling (`NO_COLOR`).
    pub no_color: bool,
    /// Whether tern needs provider setup.
    pub needs_setup: bool,
    /// Model choices for the picker.
    pub models: Vec<ModelChoice>,
    /// Custom slash commands.
    pub commands: Vec<SlashCommand>,
    /// Known skills.
    pub skills: Vec<SkillRow>,
    /// Known MCP servers.
    pub mcp_servers: Vec<McpServerRow>,
    /// Initial todo list.
    pub todos: Vec<TodoItem>,
    /// Initial git snapshot.
    pub git: Option<GitSummary>,
    /// Context window for the active model.
    pub context_window: usize,
    /// Whether to load the persisted prompt history.
    pub load_history: bool,
    /// Provider setup callback used by `/setup`.
    pub on_setup: Option<SetupCallback>,
    /// Background update checker, run once on startup.
    pub update_checker: Option<UpdateChecker>,
}

impl std::fmt::Debug for TuiOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TuiOptions")
            .field("model", &self.config.model)
            .field("work_dir", &self.work_dir)
            .field("config_dir", &self.config_dir)
            .field("session_id", &self.session_id)
            .field("version", &self.version)
            .field("theme", &self.theme_base)
            .field("no_color", &self.no_color)
            .field("needs_setup", &self.needs_setup)
            .field("models", &self.models.len())
            .field("commands", &self.commands.len())
            .finish()
    }
}

impl Default for TuiOptions {
    fn default() -> Self {
        Self {
            config: Config::default(),
            work_dir: PathBuf::from("."),
            config_dir: None,
            session_id: String::new(),
            version: "dev".to_string(),
            theme_base: ThemeBase::Dark,
            theme: None,
            no_color: std::env::var_os("NO_COLOR").is_some(),
            needs_setup: false,
            models: Vec::new(),
            commands: Vec::new(),
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            todos: Vec::new(),
            git: None,
            context_window: 1_000_000,
            load_history: false,
            on_setup: None,
            update_checker: None,
        }
    }
}

impl TuiOptions {
    /// Sets the effective configuration.
    pub fn with_config(mut self, config: Config) -> Self {
        self.config = config;
        self
    }

    /// Sets the workspace root.
    pub fn with_work_dir(mut self, work_dir: impl Into<PathBuf>) -> Self {
        self.work_dir = work_dir.into();
        self
    }

    /// Sets the global config directory.
    pub fn with_config_dir(mut self, config_dir: impl Into<PathBuf>) -> Self {
        self.config_dir = Some(config_dir.into());
        self
    }

    /// Sets the build version.
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    /// Sets the base theme and loaded theme.
    pub fn with_theme(mut self, base: ThemeBase, theme: Option<LoadedTheme>) -> Self {
        self.theme_base = base;
        self.theme = theme;
        self
    }

    /// Disables styling.
    pub fn with_no_color(mut self, no_color: bool) -> Self {
        self.no_color = no_color;
        self
    }

    /// Marks the session as needing provider setup.
    pub fn with_needs_setup(mut self, needs_setup: bool) -> Self {
        self.needs_setup = needs_setup;
        self
    }

    /// Sets the model picker entries.
    pub fn with_models(mut self, models: Vec<ModelChoice>) -> Self {
        self.models = models;
        self
    }

    /// Sets the custom slash commands.
    pub fn with_commands(mut self, commands: Vec<SlashCommand>) -> Self {
        self.commands = commands;
        self
    }

    /// Sets the todo list.
    pub fn with_todos(mut self, todos: Vec<TodoItem>) -> Self {
        self.todos = todos;
        self
    }

    /// Sets the git snapshot.
    pub fn with_git(mut self, git: GitSummary) -> Self {
        self.git = Some(git);
        self
    }

    /// Sets the context window.
    pub fn with_context_window(mut self, window: usize) -> Self {
        self.context_window = window;
        self
    }

    /// Enables persisted prompt history.
    pub fn with_history(mut self, load: bool) -> Self {
        self.load_history = load;
        self
    }

    /// Sets the provider-setup callback.
    pub fn with_on_setup(mut self, callback: SetupCallback) -> Self {
        self.on_setup = Some(callback);
        self
    }

    /// Sets the background update checker.
    pub fn with_update_checker(mut self, checker: UpdateChecker) -> Self {
        self.update_checker = Some(checker);
        self
    }
}

/// A mouse hit target in the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusAction {
    /// Open the model picker.
    Model,
    /// Toggle YOLO.
    Yolo,
    /// Toggle the sidebar.
    Panel,
    /// Jump to the transcript tail.
    Bottom,
    /// Inspect the queue.
    Queue,
}

/// One clickable status-bar segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusHit {
    /// Absolute start column.
    pub start: u16,
    /// Absolute end column (exclusive).
    pub end: u16,
    /// Click action.
    pub action: StatusAction,
}

/// One clickable sidebar row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarHit {
    /// Row inside the sidebar.
    pub row: usize,
    /// Click target.
    pub target: SidebarTarget,
    /// Absolute start column.
    pub start: u16,
    /// Absolute end column.
    pub end: u16,
}

/// Computed frame geometry, also used for mouse hit-testing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Layout {
    /// Whole terminal area.
    pub full: Rect,
    /// Legacy top header row (always empty to match Go's headerless layout).
    pub header: Rect,
    /// View tab bar (`Main` + open sub-agent windows), empty when no tabs are open.
    pub tabs: Rect,
    /// Transcript viewport.
    pub transcript: Rect,
    /// Calm one-line activity/status notice above the editor.
    pub notice: Rect,
    /// Queued-prompt banner.
    pub queue: Rect,
    /// Slash-command completion popup.
    pub slash: Rect,
    /// Editor box (including its border).
    pub editor: Rect,
    /// Editor body (inside the border and horizontal padding).
    pub editor_inner: Rect,
    /// Status bar.
    pub status: Rect,
    /// Sidebar, when the two-pane layout applies.
    pub sidebar: Option<Rect>,
    /// Divider, when the two-pane layout applies.
    pub divider: Option<Rect>,
}

impl Layout {
    fn is_empty(rect: Rect) -> bool {
        rect.width == 0 || rect.height == 0
    }
}

/// Cache key for one rendered transcript entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryKey {
    width: usize,
    plain: bool,
    theme_base: ThemeBase,
    thinking: ThinkingMode,
    tools: ToolsMode,
    kind: EntryKind,
    content_hash: u64,
    text_len: usize,
    output_len: usize,
    args_len: usize,
    finished: bool,
    is_error: bool,
}

impl EntryKey {
    fn for_entry(
        entry: &Entry,
        width: usize,
        plain: bool,
        theme_base: ThemeBase,
        thinking: ThinkingMode,
        tools: ToolsMode,
    ) -> Self {
        let mut hasher = DefaultHasher::new();
        entry.tool_name.hash(&mut hasher);
        entry.text.hash(&mut hasher);
        entry.args.hash(&mut hasher);
        entry.output.hash(&mut hasher);
        Self {
            width,
            plain,
            theme_base,
            thinking,
            tools,
            kind: entry.kind,
            content_hash: hasher.finish(),
            text_len: entry.text.len(),
            output_len: entry.output.len(),
            args_len: entry.args.len(),
            finished: entry.finished,
            is_error: entry.is_error,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedEntry {
    key: EntryKey,
    lines: Vec<Line<'static>>,
}

/// Per-entry cache of rendered transcript lines.
#[derive(Debug, Default)]
pub struct TranscriptCache {
    entries: Vec<Option<CachedEntry>>,
}

impl TranscriptCache {
    /// Drops every cached entry.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    fn resize(&mut self, len: usize) {
        self.entries.resize_with(len, || None);
    }
}

/// The interactive terminal application.
pub struct App {
    /// Effective options.
    pub opts: TuiOptions,
    /// Resolved styles.
    pub styles: Styles,
    /// Base theme.
    pub theme_base: ThemeBase,
    /// Effective configuration.
    pub config: Config,
    /// Prompt editor.
    pub editor: Editor,
    /// Transcript entries.
    pub entries: Vec<Entry>,
    /// First visible transcript line (manual scroll).
    pub transcript_scroll: usize,
    /// Whether the viewport follows the tail.
    pub follow_tail: bool,
    /// Inspector state.
    pub sidebar: SidebarState,
    /// Quiet one-line repository index summary shown under the welcome logo.
    pub repo_summary: String,
    /// Repo-relative workspace files used by `@file` completion.
    pub workspace_files: Vec<String>,
    /// Whether the active completion popup offers `@file` paths instead of
    /// slash commands.
    pub file_completion: bool,
    /// Pending image attachments as `(display_name, data_url)`.
    pub attachments: Vec<(String, String)>,
    /// Newer tern release reported by the background update check.
    pub update_available: String,
    /// Whether the hidden super-yolo mode is enabled.
    pub super_yolo: bool,
    /// Background shell job manager shared with the agent.
    pub job_manager: Option<Arc<JobManager>>,
    /// Language server manager used by `/plugins`.
    pub lsp: Option<Arc<LspManager>>,
    /// Fraction of the configured cost budget already spent.
    pub budget_ratio: f64,
    /// Effective cost budget in USD (`0` when unlimited).
    pub budget_limit_usd: f64,
    /// Whether the budget warning was already announced this session.
    pub budget_warned: bool,
    /// Whether the inspector is collapsed.
    pub sidebar_hidden: bool,
    /// Whether a turn is running.
    pub running: bool,
    /// Current turn number.
    pub turn: u64,
    /// Turn start time.
    pub turn_started: Option<Instant>,
    /// Cancellation token for the active turn.
    pub cancel: Option<CancellationToken>,
    /// Prompts waiting behind the active turn.
    pub queued: VecDeque<QueuedMessage>,
    /// Whether queue auto-dispatch is suppressed after a cancel.
    pub hold_queue: bool,
    /// Locally echoed steering messages.
    pub pending_steers: Vec<String>,
    /// Active overlay.
    pub modal: Option<Modal>,
    /// Pending approval.
    pub approval: Option<PendingApproval>,
    /// Approvals waiting behind the visible one.
    pub approval_queue: VecDeque<PendingApproval>,
    /// Whether every remaining approval in this turn is allowed.
    pub turn_auto_approve: bool,
    /// Pending `ask_user` prompt.
    pub ask: Option<PendingAsk>,
    /// Selected slash-completion row.
    pub slash_index: usize,
    /// Editor value that dismissed the slash menu.
    pub slash_dismissed: String,
    /// Reasoning visibility.
    pub thinking: ThinkingMode,
    /// Tool card visibility.
    pub tools: ToolsMode,
    /// Permission mode remembered before YOLO.
    pub previous_mode: Option<String>,
    /// Whether mouse capture was disabled via `/mouse`.
    pub mouse_disabled: bool,
    /// Set when the UI should exit.
    pub should_quit: bool,
    /// Set after the first Ctrl+C.
    pub quit_armed: bool,
    /// When the first Ctrl+C happened.
    pub quit_at: Option<Instant>,
    /// Status-line message.
    pub status: String,
    /// Spinner frame.
    pub spinner: usize,
    /// Tick counter.
    pub tick: u64,
    /// Session store, when configured.
    pub session_store: Option<Arc<SessionStore>>,
    /// Provider name that `opts.models` was populated for.
    pub(crate) models_provider: String,
    /// Providers explicitly logged out during this session.
    pub(crate) logged_out_providers: std::collections::BTreeSet<String>,
    /// Checkpoint store, when configured.
    pub checkpoints: Option<Arc<CheckpointStore>>,
    /// User prompts keyed by the checkpoint count observed when they started.
    ///
    /// Checkpoint turn ids are only allocated for turns that mutate files, so
    /// they do not necessarily line up with the transcript's user entries.
    /// Recording the checkpoint count before each prompt lets Edit & Fork find
    /// the prompt that actually produced a checkpoint.
    checkpoint_prompts: Vec<(usize, String)>,
    /// Shared todo store.
    pub todos: Option<Arc<TodoStore>>,
    /// Attached agent (used by the default spawner).
    pub agent: Option<tern_agent::Agent>,
    /// Tokio handle for background work.
    pub runtime: Option<tokio::runtime::Handle>,
    /// Turn spawner.
    pub spawner: Option<TurnSpawner>,
    /// Steering callback.
    pub steerer: Option<SteerHandler>,
    /// Model-change callback.
    pub on_model: Option<ValueHook>,
    /// Effort-change callback.
    pub on_effort: Option<ValueHook>,
    /// Permission-mode callback.
    pub on_permission: Option<ValueHook>,
    /// Backend message sender.
    sender: mpsc::UnboundedSender<AppMsg>,
    /// Backend message receiver, taken by the run loop.
    inbox: Option<mpsc::UnboundedReceiver<AppMsg>>,
    /// Tool-call id → transcript index.
    tool_index: HashMap<String, usize>,
    /// Sub-agent snapshots.
    pub agents: Vec<AgentRow>,
    /// Selected sub-agent row.
    pub agent_focus: usize,
    /// Sub-agent IDs currently open as dedicated tabs in the main pane.
    pub open_agent_tabs: Vec<String>,
    /// Active view tab: `None` = original Main chat, `Some(id)` = sub-agent window.
    pub active_agent_tab: Option<String>,
    /// First visible line inside the active sub-agent window.
    pub subagent_scroll: usize,
    /// Whether the sub-agent window auto-follows new output.
    pub subagent_follow_tail: bool,
    /// Whether thought process blocks are expanded in the sub-agent window.
    pub subagent_show_reasoning: bool,
    /// Cached child-session messages per sub-agent id.
    pub subagent_messages: HashMap<String, Vec<SubagentMessage>>,
    /// Clickable targets inside the view tab bar and sub-agent window header.
    pub tab_hits: Vec<TabHit>,
    /// Sub-agent cancellation callback wired to `tern_subagent::Manager`.
    subagent_canceller: Option<SubagentCanceller>,
    /// Sub-agent steering callback wired to `tern_subagent::Manager`.
    subagent_steerer: Option<SubagentSteerer>,
    /// Per-entry rendered-line cache for the transcript.
    transcript_cache: RefCell<TranscriptCache>,
    /// Number of transcript entries served from the cache.
    pub cache_hits: Cell<u64>,
    /// Number of transcript entries rendered from scratch.
    pub cache_misses: Cell<u64>,
    /// Callback notified when super-yolo is toggled.
    on_super_yolo: Option<BoolHook>,
    /// Last rendered geometry.
    pub layout: Layout,
    /// Status-bar click targets.
    pub status_hits: Vec<StatusHit>,
    /// Sidebar click targets.
    pub sidebar_hits: Vec<SidebarHit>,
    /// Whether the last copy succeeded.
    pub last_copy: Option<String>,
    /// Injectable clipboard transport (tests never touch the real clipboard).
    pub clipboard_writer: Option<ClipboardWriter>,
    /// Async provider balance fetcher.
    pub balance_fetcher: Option<BalanceFetcher>,
    /// When the balance was last requested.
    pub last_balance_fetch: Option<Instant>,
    /// Number of balance fetches requested (diagnostics and tests).
    pub balance_refreshes: u64,
    /// Number of GitHub status fetches requested.
    pub gh_refreshes: u64,
    /// Number of Cloudflare status fetches requested.
    pub cf_refreshes: u64,
    /// Editor anchor for click-drag selection.
    drag_anchor: Option<usize>,
    /// Whether provider setup is required.
    pub needs_setup: bool,
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("model", &self.config.model)
            .field("running", &self.running)
            .field("turn", &self.turn)
            .field("entries", &self.entries.len())
            .field("queued", &self.queued.len())
            .field("modal", &self.modal.as_ref().map(Modal::title))
            .field("sidebar_hidden", &self.sidebar_hidden)
            .finish()
    }
}

impl App {
    /// Constructs the app from options. Performs no I/O unless
    /// [`TuiOptions::load_history`] is set.
    pub fn new(opts: TuiOptions) -> Self {
        let styles = Styles::new(opts.theme_base, opts.theme.as_ref(), opts.no_color);
        let config = opts.config.clone();
        let needs_setup = opts.needs_setup;
        let mode = config.permission_mode.clone();
        let sidebar = SidebarState {
            model: config.model.clone(),
            provider: config.provider.clone(),
            effort: config.reasoning_effort.clone(),
            version: opts.version.clone(),
            branch: opts
                .git
                .as_ref()
                .map(|git| git.branch.clone())
                .unwrap_or_default(),
            context_window: if opts.context_window == 0 {
                1_000_000
            } else {
                opts.context_window
            },
            git: opts.git.clone(),
            todos: opts.todos.clone(),
            mode,
            ..SidebarState::default()
        };
        let models_provider = if opts.models.is_empty() {
            String::new()
        } else {
            config.provider.clone()
        };
        let (sender, inbox) = mpsc::unbounded_channel();
        let mut app = Self {
            styles,
            theme_base: opts.theme_base,
            config,
            editor: Editor::new(),
            entries: Vec::new(),
            transcript_scroll: 0,
            follow_tail: true,
            sidebar,
            repo_summary: String::new(),
            workspace_files: Vec::new(),
            file_completion: false,
            attachments: Vec::new(),
            update_available: String::new(),
            super_yolo: false,
            job_manager: None,
            lsp: None,
            budget_ratio: 0.0,
            budget_limit_usd: 0.0,
            budget_warned: false,
            sidebar_hidden: false,
            running: false,
            turn: 0,
            turn_started: None,
            cancel: None,
            queued: VecDeque::new(),
            hold_queue: false,
            pending_steers: Vec::new(),
            modal: None,
            approval: None,
            approval_queue: VecDeque::new(),
            turn_auto_approve: false,
            ask: None,
            slash_index: 0,
            slash_dismissed: String::new(),
            thinking: ThinkingMode::default(),
            tools: ToolsMode::default(),
            previous_mode: None,
            mouse_disabled: false,
            should_quit: false,
            quit_armed: false,
            quit_at: None,
            status: "Ready".to_string(),
            spinner: 0,
            tick: 0,
            session_store: None,
            models_provider,
            logged_out_providers: std::collections::BTreeSet::new(),
            checkpoints: None,
            checkpoint_prompts: Vec::new(),
            todos: None,
            agent: None,
            runtime: None,
            spawner: None,
            steerer: None,
            on_model: None,
            on_effort: None,
            on_permission: None,
            sender,
            inbox: Some(inbox),
            tool_index: HashMap::new(),
            agents: Vec::new(),
            agent_focus: 0,
            open_agent_tabs: Vec::new(),
            active_agent_tab: None,
            subagent_scroll: 0,
            subagent_follow_tail: true,
            subagent_show_reasoning: false,
            subagent_messages: HashMap::new(),
            tab_hits: Vec::new(),
            subagent_canceller: None,
            subagent_steerer: None,
            transcript_cache: RefCell::new(TranscriptCache::default()),
            cache_hits: Cell::new(0),
            cache_misses: Cell::new(0),
            on_super_yolo: None,
            layout: Layout::default(),
            status_hits: Vec::new(),
            sidebar_hits: Vec::new(),
            last_copy: None,
            clipboard_writer: None,
            balance_fetcher: None,
            last_balance_fetch: None,
            balance_refreshes: 0,
            gh_refreshes: 0,
            cf_refreshes: 0,
            drag_anchor: None,
            needs_setup,
            opts,
        };
        if app.opts.load_history {
            app.load_history_file();
        }
        if needs_setup {
            app.open_setup(true);
        } else {
            app.maybe_show_upgrade_changelog();
        }
        app
    }

    fn open_changelog(&mut self) {
        let title = if self.opts.version.trim().is_empty() {
            "What's New".to_string()
        } else {
            format!("What's New · tern {}", self.opts.version.trim())
        };
        let md = changelog_markdown(EMBEDDED_CHANGELOG);
        let modal = TextModal::from_markdown(title, md, "↑↓ scroll · PgUp/PgDn page · esc close");
        self.modal = Some(Modal::Changelog(modal));
    }

    fn maybe_show_upgrade_changelog(&mut self) {
        let Some(cfg_dir) = self.opts.config_dir.as_ref() else {
            return;
        };
        let pending_path = cfg_dir.join("pending_changelog");
        let last_seen_path = cfg_dir.join("last_seen_version");
        let current = self.opts.version.trim();
        let has_pending = pending_path.is_file();
        let mut should_show = has_pending;

        if has_pending {
            let _ = std::fs::remove_file(&pending_path);
        }

        let is_real_version = !current.is_empty()
            && !current.eq_ignore_ascii_case("dev")
            && !current.eq_ignore_ascii_case("test");
        if is_real_version {
            if let Ok(prev) = std::fs::read_to_string(&last_seen_path) {
                let prev = prev.trim();
                if !prev.is_empty() && prev != current {
                    should_show = true;
                }
            }
            if let Some(parent) = last_seen_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&last_seen_path, format!("{current}\n"));
        }

        if should_show {
            self.open_changelog();
        }
    }

    // ------------------------------------------------------------------
    // Wiring
    // ------------------------------------------------------------------

    /// Takes the backend receiver for the run loop.
    pub fn take_inbox(&mut self) -> Option<mpsc::UnboundedReceiver<AppMsg>> {
        self.inbox.take()
    }

    /// A cloneable sender for backend messages.
    pub fn sender(&self) -> mpsc::UnboundedSender<AppMsg> {
        self.sender.clone()
    }

    /// Replaces the backend channel with one owned by the run loop.
    pub fn attach_channel(&mut self, sender: mpsc::UnboundedSender<AppMsg>) {
        self.sender = sender;
        self.inbox = None;
    }

    /// Attaches the live agent and runtime used by commands such as
    /// `/compact` and `/rewind`.
    pub fn set_agent(&mut self, agent: tern_agent::Agent, runtime: tokio::runtime::Handle) {
        self.agent = Some(agent);
        self.runtime = Some(runtime);
    }

    /// Sets the turn spawner.
    pub fn set_spawner(&mut self, spawner: TurnSpawner) {
        self.spawner = Some(spawner);
    }

    /// Sets the steering callback.
    pub fn set_steerer(&mut self, steerer: SteerHandler) {
        self.steerer = Some(steerer);
    }

    /// Sets the model-change callback.
    pub fn set_model_hook(&mut self, hook: ValueHook) {
        self.on_model = Some(hook);
    }

    /// Sets the effort-change callback.
    pub fn set_effort_hook(&mut self, hook: ValueHook) {
        self.on_effort = Some(hook);
    }

    /// Sets the permission-mode callback.
    pub fn set_permission_hook(&mut self, hook: ValueHook) {
        self.on_permission = Some(hook);
    }

    /// Sets the sub-agent cancellation callback (`Some(id)` cancels one, `None` cancels all).
    pub fn set_subagent_canceller(&mut self, canceller: SubagentCanceller) {
        self.subagent_canceller = Some(canceller);
    }

    /// Installs the sub-agent steering callback used by sub-agent tabs.
    pub fn set_subagent_steerer(&mut self, steerer: SubagentSteerer) {
        self.subagent_steerer = Some(steerer);
    }

    /// Sets the callback notified when super-yolo is toggled.
    pub fn set_super_yolo_hook(&mut self, hook: BoolHook) {
        self.on_super_yolo = Some(hook);
    }

    /// Attaches the shared background shell job manager.
    pub fn set_job_manager(&mut self, manager: Arc<JobManager>) {
        self.job_manager = Some(manager);
    }

    /// Attaches the language server manager shown by `/plugins`.
    pub fn set_lsp(&mut self, lsp: Arc<LspManager>) {
        self.lsp = Some(lsp);
    }

    /// Installs the background update checker used at startup.
    pub fn set_update_checker(&mut self, checker: UpdateChecker) {
        self.opts.update_checker = Some(checker);
    }

    /// Sets an injectable clipboard transport.
    pub fn set_clipboard_writer(&mut self, writer: ClipboardWriter) {
        self.clipboard_writer = Some(writer);
    }

    /// Sets the async provider balance fetcher.
    pub fn set_balance_fetcher(&mut self, fetcher: BalanceFetcher) {
        self.balance_fetcher = Some(fetcher);
    }

    /// Sets the runtime used for background git/GitHub/Cloudflare/balance work.
    pub fn set_runtime(&mut self, runtime: tokio::runtime::Handle) {
        self.runtime = Some(runtime);
    }

    /// Attaches the session store.
    pub fn set_session_store(&mut self, store: Arc<SessionStore>) {
        self.session_store = Some(store);
    }

    /// Attaches the checkpoint store.
    pub fn set_checkpoints(&mut self, store: Arc<CheckpointStore>) {
        self.checkpoints = Some(store);
        self.checkpoint_prompts.clear();
    }

    /// Attaches the shared todo store.
    pub fn set_todos(&mut self, store: Arc<TodoStore>) {
        self.sidebar.todos = store.items();
        self.todos = Some(store);
    }

    // ------------------------------------------------------------------
    // Background shell jobs
    // ------------------------------------------------------------------

    /// Attaches an image file as a `data:` URL after base64-encoding it.
    pub fn attach_image(&mut self, path: &str) -> bool {
        let trimmed = path.trim().trim_matches(['"', '\'']);
        if trimmed.is_empty() {
            self.error("Usage: /attach <path> or /attach clear");
            return false;
        }
        let candidate = PathBuf::from(trimmed);
        let resolved = if candidate.is_absolute() {
            candidate
        } else {
            self.opts.work_dir.join(candidate)
        };
        let Some(mime) = image_mime(&resolved) else {
            self.error(format!(
                "attach: unsupported image type for {} (png, jpg, jpeg, gif, webp)",
                resolved.display()
            ));
            return false;
        };
        let bytes = match std::fs::read(&resolved) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.error(format!("attach: {error}"));
                return false;
            }
        };
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let name = resolved
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| resolved.display().to_string());
        self.attachments
            .push((name, format!("data:{mime};base64,{encoded}")));
        self.status = format!("{} image(s) attached", self.attachments.len());
        true
    }

    /// Removes every pending image attachment.
    pub fn clear_attachments(&mut self) {
        self.attachments.clear();
        self.status = "Attachments cleared".to_string();
    }

    // ------------------------------------------------------------------
    // Budget alerts
    // ------------------------------------------------------------------

    fn check_budget(&mut self) {
        if self.config.max_cost_usd <= 0.0 {
            return;
        }
        if self.budget_limit_usd <= 0.0 {
            self.budget_limit_usd = self.config.max_cost_usd;
        }
        if self.budget_warned || self.budget_ratio < self.config.budget_warn_ratio {
            return;
        }
        self.budget_warned = true;
        let percent = (self.budget_ratio * 100.0).round() as i64;
        self.info(format!(
            "⚠ Budget warning: {percent}% of ${:.2} spent (${:.4}).",
            self.budget_limit_usd, self.sidebar.cost_usd
        ));
    }

    // ------------------------------------------------------------------
    // Background refreshes (git, GitHub, Cloudflare, balance)
    // ------------------------------------------------------------------

    /// Spawns `future` on the attached runtime and forwards its [`AppMsg`].
    fn spawn_task<F>(&self, future: F)
    where
        F: std::future::Future<Output = AppMsg> + Send + 'static,
    {
        let Some(runtime) = self.runtime.clone() else {
            return;
        };
        let sender = self.sender.clone();
        runtime.spawn(async move {
            let message = future.await;
            let _ = sender.send(message);
        });
    }

    /// Re-reads the git snapshot in the background.
    pub fn refresh_git(&self) {
        let work_dir = self.opts.work_dir.clone();
        if work_dir.as_os_str().is_empty() {
            return;
        }
        self.spawn_task(async move {
            let status = tern_integrations::git::status(&work_dir).await;
            AppMsg::GitStatus(git_summary(status))
        });
    }

    /// The `owner/repo` slug of the current workspace, when known.
    pub fn repo_slug(&self) -> String {
        if !self.sidebar.gh.repo.is_empty() {
            return self.sidebar.gh.repo.clone();
        }
        self.sidebar
            .git
            .as_ref()
            .map(|git| git.repo.clone())
            .unwrap_or_default()
    }

    /// Re-reads GitHub PR/CI status in the background.
    pub fn refresh_github(&mut self) {
        let work_dir = self.opts.work_dir.clone();
        let slug = self.repo_slug();
        if work_dir.as_os_str().is_empty() || slug.is_empty() {
            return;
        }
        self.gh_refreshes = self.gh_refreshes.wrapping_add(1);
        self.spawn_task(async move {
            let status = tern_integrations::github::get_github_status(&work_dir, &slug).await;
            AppMsg::GitHub(Box::new(status))
        });
    }

    /// Re-detects Cloudflare Pages/Workers configuration and deploy status.
    pub fn refresh_cloudflare(&mut self) {
        let work_dir = self.opts.work_dir.clone();
        if work_dir.as_os_str().is_empty() {
            return;
        }
        self.cf_refreshes = self.cf_refreshes.wrapping_add(1);
        self.spawn_task(async move {
            let status = tern_integrations::cloudflare::detect_cloudflare(&work_dir).await;
            AppMsg::Cloudflare(Box::new(status))
        });
    }

    /// Requests a provider balance snapshot.
    ///
    /// `announce` prints the detailed multi-currency readout and errors in the
    /// transcript (used by `/balance`); automatic refreshes stay quiet.
    pub fn refresh_balance(&mut self, announce: bool) {
        let Some(fetcher) = self.balance_fetcher.clone() else {
            if announce {
                self.info("Balance checking is not supported for the active provider.");
            }
            return;
        };
        if self.needs_setup {
            if announce {
                self.info("Configure a provider first (run /setup) to check the balance.");
            }
            return;
        }
        self.last_balance_fetch = Some(Instant::now());
        self.balance_refreshes = self.balance_refreshes.wrapping_add(1);
        let Some(runtime) = self.runtime.clone() else {
            return;
        };
        let sender = self.sender.clone();
        runtime.spawn(async move {
            let message = match fetcher().await {
                Ok(info) => AppMsg::Balance {
                    info: Some(info),
                    error: None,
                    announce,
                },
                Err(error) => AppMsg::Balance {
                    info: None,
                    error: Some(error),
                    announce,
                },
            };
            let _ = sender.send(message);
        });
    }

    /// Replaces the resolved styles and base theme.
    pub fn set_theme(&mut self, base: ThemeBase, theme: Option<&LoadedTheme>) {
        self.theme_base = base;
        self.styles = Styles::new(base, theme, self.opts.no_color);
        self.opts.theme_base = base;
        self.transcript_cache.borrow_mut().clear();
    }

    /// Whether the UI should exit.
    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// Requests exit.
    pub fn quit(&mut self) {
        self.should_quit = true;
    }

    // ------------------------------------------------------------------
    // Transcript helpers
    // ------------------------------------------------------------------

    /// Appends a transcript entry.
    pub fn push_entry(&mut self, entry: Entry) {
        self.entries.push(entry);
        if self.follow_tail {
            self.transcript_scroll = usize::MAX;
        }
    }

    /// Appends an informational notice.
    pub fn info(&mut self, text: impl Into<String>) {
        self.push_entry(Entry {
            kind: EntryKind::Info,
            text: text.into(),
            ..Entry::default()
        });
    }

    /// Appends an error notice.
    pub fn error(&mut self, text: impl Into<String>) {
        self.push_entry(Entry {
            kind: EntryKind::Error,
            text: text.into(),
            ..Entry::default()
        });
    }

    fn user_entry(&mut self, text: impl Into<String>) {
        self.push_entry(Entry {
            kind: EntryKind::User,
            text: text.into(),
            ..Entry::default()
        });
    }

    fn ensure_assistant(&mut self) -> usize {
        if self
            .entries
            .last()
            .map(|entry| entry.kind == EntryKind::Assistant)
            .unwrap_or(false)
        {
            return self.entries.len() - 1;
        }
        self.push_entry(Entry {
            kind: EntryKind::Assistant,
            ..Entry::default()
        });
        self.entries.len() - 1
    }

    fn ensure_reasoning(&mut self) -> usize {
        if self
            .entries
            .last()
            .map(|entry| entry.kind == EntryKind::Reasoning)
            .unwrap_or(false)
        {
            return self.entries.len() - 1;
        }
        self.push_entry(Entry {
            kind: EntryKind::Reasoning,
            ..Entry::default()
        });
        self.entries.len() - 1
    }

    /// The last non-empty assistant response.
    pub fn last_assistant_text(&self) -> Option<String> {
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.kind == EntryKind::Assistant && !entry.text.trim().is_empty())
            .map(|entry| entry.text.clone())
    }

    // ------------------------------------------------------------------
    // Messages
    // ------------------------------------------------------------------

    /// Applies one backend message.
    pub fn handle_msg(&mut self, msg: AppMsg) {
        match msg {
            AppMsg::Tick => {
                self.tick = self.tick.wrapping_add(1);
                self.spinner = self.spinner.wrapping_add(1);
                self.expire_quit_arm();
                if self.running {
                    self.status = self.running_status();
                }
                if self.tick.is_multiple_of(10) {
                    self.refresh_jobs();
                }
                if let Some(active_id) = self.active_agent_tab.clone()
                    && self.tick.is_multiple_of(10)
                    && self
                        .agents
                        .iter()
                        .any(|agent| agent.id == active_id && agent.is_active())
                {
                    self.refresh_subagent_transcript(&active_id);
                }
                // Every two idle minutes the sidebar balance is refreshed,
                // matching Go's `model.go` ticker.
                if !self.running
                    && !self.needs_setup
                    && self
                        .last_balance_fetch
                        .map(|last| last.elapsed() >= Duration::from_secs(120))
                        .unwrap_or(false)
                {
                    self.refresh_balance(false);
                }
            }
            AppMsg::Agent(event) => self.handle_agent_event(event),
            AppMsg::Subagent(event) => self.handle_subagent_event(event),
            AppMsg::SubagentTranscript { id, messages } => {
                self.subagent_messages.insert(id.clone(), messages);
                if self.active_agent_tab.as_deref() == Some(id.as_str())
                    && self.subagent_follow_tail
                {
                    self.subagent_scroll = usize::MAX;
                }
            }
            AppMsg::TurnDone { turn, report } => {
                if turn != 0 && turn != self.turn {
                    return;
                }
                self.finish_turn(*report);
            }
            AppMsg::TurnFailed {
                turn,
                message,
                cancelled,
            } => {
                if turn != 0 && turn != self.turn {
                    return;
                }
                self.running = false;
                self.cancel = None;
                if !cancelled {
                    self.error(message);
                }
                self.status = if cancelled {
                    "Cancelled".to_string()
                } else {
                    "Ready".to_string()
                };
                self.advance_queue();
            }
            AppMsg::Approval { request, responder } => {
                self.enqueue_approval(PendingApproval {
                    card: ApprovalCard::from_request(&request),
                    responder,
                });
            }
            AppMsg::AskUser {
                question,
                options,
                responder,
            } => {
                self.ask = Some(PendingAsk {
                    card: AskCard::new(question, options),
                    responder,
                });
                self.status = "Waiting for input".to_string();
            }
            AppMsg::GitStatus(status) => {
                self.sidebar.branch = status.branch.clone();
                // Seed the GitHub repository slug from git so the sidebar shows
                // `GH owner/repo` even before the first `gh` fetch lands.
                if !status.repo.is_empty() {
                    self.sidebar.gh.repo = status.repo.clone();
                }
                if !status.is_repo {
                    self.sidebar.git = None;
                } else {
                    self.sidebar.git = Some(status.clone());
                }
                if let Some(Modal::Git(modal)) = &mut self.modal {
                    modal.set_status(status);
                }
            }
            AppMsg::GitDiff { path, lines, error } => {
                if let Some(Modal::Git(modal)) = &mut self.modal {
                    modal.set_diff(&path, lines);
                    if let Some(error) = error {
                        modal.set_feedback(error, true);
                    }
                }
            }
            AppMsg::GitFeedback { message, is_error } => {
                if let Some(Modal::Git(modal)) = &mut self.modal {
                    modal.busy = false;
                    modal.set_feedback(message.clone(), is_error);
                }
                if !is_error
                    && let (Some(runtime), work_dir) =
                        (self.runtime.clone(), self.opts.work_dir.clone())
                    && !work_dir.as_os_str().is_empty()
                {
                    let sender = self.sender.clone();
                    runtime.spawn(async move {
                        let status = tern_integrations::git::status(&work_dir).await;
                        let _ = sender.send(AppMsg::GitStatus(git_summary(status)));
                    });
                    // Go refreshes GitHub and Cloudflare after every git action.
                    self.refresh_github();
                    self.refresh_cloudflare();
                }
                if is_error {
                    self.error(message);
                } else {
                    self.info(message);
                }
            }
            AppMsg::Sessions(sessions) => {
                if let Some(Modal::Sessions(modal)) = &mut self.modal {
                    modal.set_sessions(sessions);
                }
            }
            AppMsg::Models(models) => {
                self.opts.models = models.clone();
                self.models_provider = self.effective_provider();
                if let Some(Modal::Model(modal)) = &mut self.modal {
                    modal.set_models(models, Some(modal.current.clone()));
                }
            }
            AppMsg::ProviderModels { provider, models } => {
                if provider.eq_ignore_ascii_case(&self.effective_provider()) && !models.is_empty() {
                    self.opts.models = models.clone();
                    self.models_provider = provider;
                    if let Some(Modal::Model(modal)) = &mut self.modal {
                        modal.set_models(models, Some(modal.current.clone()));
                    }
                }
            }
            AppMsg::Skills(skills) => {
                self.opts.skills = skills.clone();
                if let Some(Modal::Skills(modal)) = &mut self.modal {
                    modal.skills = skills;
                    modal.index = 0;
                }
            }
            AppMsg::Mcp(servers) => {
                self.opts.mcp_servers = servers.clone();
                if let Some(Modal::Mcp(modal)) = &mut self.modal {
                    modal.servers = servers;
                }
            }
            AppMsg::Copied { chars, method } => {
                self.last_copy = Some(method.clone());
                self.status = format!("Copied ({chars} chars · {method})");
            }
            AppMsg::Balance {
                info,
                error,
                announce,
            } => {
                if let Some(error) = error {
                    if announce {
                        if error.contains("not supported") {
                            self.info("Balance checking is not supported for this provider.");
                        } else {
                            self.error(format!("Balance check failed: {error}"));
                        }
                    }
                } else if let Some(info) = info {
                    if announce {
                        self.info(balance_summary(&info));
                    }
                    self.sidebar.balance = Some(info);
                }
            }
            AppMsg::GitHub(status) => {
                self.sidebar.gh = *status;
            }
            AppMsg::Cloudflare(status) => {
                self.sidebar.cloudflare = *status;
            }
            AppMsg::RepoSummary(summary) => {
                self.repo_summary = summary;
            }
            AppMsg::WorkspaceFiles(files) => {
                self.workspace_files = files;
            }
            AppMsg::UpdateAvailable(version) => {
                if !version.trim().is_empty() {
                    self.update_available = version.trim().to_string();
                    self.sidebar.update_available = Some(version.trim().to_string());
                }
            }
            AppMsg::DiffView { title, text } => {
                self.modal = Some(Modal::Diff(TextModal::from_diff(
                    title,
                    text,
                    "↑↓ scroll · PgUp/PgDn page · esc close",
                )));
            }
            AppMsg::GitHubReport {
                status,
                text,
                is_error,
                refresh_git,
            } => {
                if let Some(status) = status {
                    self.sidebar.gh = *status;
                }
                if is_error {
                    self.error(text);
                } else if !text.trim().is_empty() {
                    self.info(text);
                }
                if refresh_git {
                    self.refresh_git();
                    self.refresh_github();
                }
            }
            AppMsg::CloudflareReport {
                status,
                text,
                is_error,
                refresh_git,
            } => {
                if let Some(status) = status {
                    self.sidebar.cloudflare = *status;
                }
                if is_error {
                    self.error(text);
                } else if !text.trim().is_empty() {
                    self.info(text);
                }
                if refresh_git {
                    self.refresh_git();
                    self.refresh_cloudflare();
                }
            }
            AppMsg::Compacted {
                before,
                after,
                summarized,
                kept,
            } => {
                self.info(format!(
                    "Context compacted: {before} → {after} messages ({summarized} summarized, {kept} kept)."
                ));
            }
            AppMsg::Rewound(result) => {
                self.info(format!(
                    "Restored {} file(s), deleted {} (turn(s) {:?}).",
                    result.restored.len(),
                    result.deleted.len(),
                    result.turn_ids
                ));
            }
            AppMsg::Info(text) => self.info(text),
            AppMsg::Error(text) => self.error(text),
        }
    }

    fn handle_agent_event(&mut self, event: tern_agent::Event) {
        use tern_agent::EventType;
        match event.event_type {
            EventType::TurnStart => {
                self.running = true;
                if event.turn > 0 {
                    self.turn = event.turn as u64;
                }
                self.turn_started = Some(Instant::now());
                self.status = self.running_status();
            }
            EventType::TextDelta => {
                if event.text.is_empty() {
                    return;
                }
                let index = self.ensure_assistant();
                self.entries[index].text.push_str(&event.text);
            }
            EventType::ReasoningDelta => {
                if event.text.is_empty() {
                    return;
                }
                let index = self.ensure_reasoning();
                self.entries[index].text.push_str(&event.text);
            }
            EventType::ToolStart | EventType::ToolCallStart => {
                let entry = Entry {
                    kind: EntryKind::Tool,
                    tool_name: event.tool_name.clone(),
                    tool_id: event.tool_call_id.clone(),
                    args: event
                        .args
                        .as_ref()
                        .map(|args| serde_json::to_string(args).unwrap_or_default())
                        .unwrap_or_default(),
                    started: Some(Instant::now()),
                    ..Entry::default()
                };
                self.push_entry(entry);
                let index = self.entries.len() - 1;
                self.tool_index.insert(event.tool_call_id.clone(), index);
                self.sidebar.using_tools = true;
                self.sidebar.active_tool = Some(event.tool_name.clone());
                self.status = format!("Running {}…", event.tool_name);
            }
            EventType::ToolEnd | EventType::ToolCallEnd | EventType::ToolCallOutput => {
                let index = self.tool_index.get(&event.tool_call_id).copied();
                let index = match index {
                    Some(index) => index,
                    None => {
                        self.push_entry(Entry {
                            kind: EntryKind::Tool,
                            tool_name: event.tool_name.clone(),
                            tool_id: event.tool_call_id.clone(),
                            ..Entry::default()
                        });
                        self.entries.len() - 1
                    }
                };
                let entry = &mut self.entries[index];
                if !event.output.is_empty() {
                    entry.output = event.output.clone();
                }
                entry.is_error = event.is_error;
                if event.event_type != EventType::ToolCallOutput {
                    entry.finished = true;
                    entry.elapsed = entry.started.map(|started| started.elapsed());
                }
                self.sidebar.using_tools = false;
                self.sidebar.active_tool = None;
            }
            EventType::Usage => {
                if let Some(usage) = &event.usage {
                    self.sidebar.usage = add_usage(&self.sidebar.usage, usage);
                }
                if event.total_cost_usd > 0.0 {
                    self.sidebar.cost_usd = event.total_cost_usd;
                }
                if event.cache_hit_rate > 0.0 {
                    self.sidebar.cache_hit_rate = event.cache_hit_rate;
                }
                if event.context_tokens > 0 {
                    self.sidebar.context_tokens = event.context_tokens;
                }
                if event.tokens_per_sec > 0.0 {
                    self.sidebar.tokens_per_sec = event.tokens_per_sec;
                }
                if event.budget_limit_usd > 0.0 {
                    self.budget_limit_usd = event.budget_limit_usd;
                    self.budget_ratio = event.budget_ratio;
                } else if self.config.max_cost_usd > 0.0 {
                    self.budget_limit_usd = self.config.max_cost_usd;
                    self.budget_ratio = self.sidebar.cost_usd / self.config.max_cost_usd;
                }
                self.check_budget();
            }
            EventType::Compact | EventType::CompactEnd => {
                if let Some(compact) = &event.compact {
                    self.info(format!(
                        "Context compacted: {} → {} messages ({} summarized, {} kept).",
                        compact.messages_before,
                        compact.messages_after,
                        compact.messages_summarized,
                        compact.kept_tail
                    ));
                } else if !event.message.is_empty() {
                    self.info(event.message.clone());
                }
            }
            EventType::CompactStart => {
                self.status = "Compacting context…".to_string();
            }
            EventType::Steer | EventType::SteerInjected => {
                let text = if event.text.trim().is_empty() {
                    "Steering the active turn…".to_string()
                } else {
                    format!("Steered: {}", collapse_whitespace(&event.text))
                };
                self.pending_steers.retain(|steer| steer != &event.text);
                self.info(text);
            }
            EventType::Warning => {
                if !event.message.is_empty() {
                    self.info(format!("⚠ {}", event.message));
                }
            }
            EventType::Error => {
                let message = if event.message.is_empty() {
                    "agent error".to_string()
                } else {
                    event.message.clone()
                };
                self.error(message);
                self.running = false;
                self.cancel = None;
            }
            EventType::TurnEnd => {
                if let Some(usage) = &event.usage {
                    self.sidebar.usage = add_usage(&self.sidebar.usage, usage);
                }
                if event.total_cost_usd > 0.0 {
                    self.sidebar.cost_usd = event.total_cost_usd;
                }
                if event.cache_hit_rate > 0.0 {
                    self.sidebar.cache_hit_rate = event.cache_hit_rate;
                }
                if event.context_tokens > 0 {
                    self.sidebar.context_tokens = event.context_tokens;
                }
                if event.tokens_per_sec > 0.0 {
                    self.sidebar.tokens_per_sec = event.tokens_per_sec;
                }
                self.sidebar.using_tools = false;
                self.sidebar.active_tool = None;
                self.sidebar.running = false;
            }
            EventType::ApprovalRequest => {
                if !event.message.is_empty() {
                    self.status = event.message.clone();
                }
            }
            EventType::CacheDebug => {}
        }
    }

    fn finish_turn(&mut self, report: TurnReport) {
        self.running = false;
        self.cancel = None;
        self.turn_auto_approve = false;
        self.sidebar.running = false;
        self.sidebar.using_tools = false;
        self.sidebar.active_tool = None;
        if !report.text.trim().is_empty() {
            let has_text = self
                .entries
                .iter()
                .rev()
                .take_while(|entry| entry.kind != EntryKind::User)
                .any(|entry| entry.kind == EntryKind::Assistant && !entry.text.trim().is_empty());
            if !has_text {
                self.push_entry(Entry {
                    kind: EntryKind::Assistant,
                    text: report.text.clone(),
                    ..Entry::default()
                });
            }
        }
        if report.usage.total_tokens > 0 {
            self.sidebar.usage = report.total_usage.clone();
        }
        if report.total_cost_usd > 0.0 {
            self.sidebar.cost_usd = report.total_cost_usd;
        }
        if report.cache_hit_rate > 0.0 {
            self.sidebar.cache_hit_rate = report.cache_hit_rate;
        }
        if report.context_tokens > 0 {
            self.sidebar.context_tokens = report.context_tokens;
        }
        if report.tokens_per_sec > 0.0 {
            self.sidebar.tokens_per_sec = report.tokens_per_sec;
        }
        for entry in &mut self.entries {
            if entry.kind == EntryKind::Tool && !entry.finished {
                entry.finished = true;
                entry.elapsed = entry.started.map(|started| started.elapsed());
            }
        }
        self.status = match report.stop_reason.as_str() {
            "cancelled" => "Cancelled".to_string(),
            "error" => "Failed".to_string(),
            "max_steps" => "Stopped: max steps".to_string(),
            "budget" => "Stopped: budget".to_string(),
            _ => "Ready".to_string(),
        };
        self.advance_queue();
        // A completed turn always resolves the balance, like Go's turnDoneMsg.
        if !self.running && !self.needs_setup {
            self.refresh_balance(false);
        }
    }

    fn advance_queue(&mut self) {
        if self.running || self.hold_queue || self.ask.is_some() || self.approval.is_some() {
            return;
        }
        if let Some(next) = self.queued.pop_front() {
            self.start_turn(next.text);
        }
    }

    fn enqueue_approval(&mut self, pending: PendingApproval) {
        if self.config.permission_mode == "yolo" {
            self.deliver_approval(pending, ApprovalDecision::Allow);
            self.status = "Auto-approved (YOLO)".to_string();
            return;
        }
        if self.turn_auto_approve {
            self.deliver_approval(pending, ApprovalDecision::Allow);
            self.status = "Auto-approved for this turn".to_string();
            return;
        }
        if self.approval.is_some() || self.ask.is_some() {
            self.approval_queue.push_back(pending);
            self.status = format!(
                "Waiting for approval ({} queued)",
                self.approval_queue.len()
            );
            return;
        }
        self.show_approval(pending);
    }

    fn approve_all_pending(&mut self, decision: ApprovalDecision, status: &str) {
        let mut resolved_any = false;
        if let Some(pending) = self.approval.take() {
            self.deliver_approval(pending, decision);
            resolved_any = true;
        }
        while let Some(pending) = self.approval_queue.pop_front() {
            self.deliver_approval(pending, ApprovalDecision::Allow);
            resolved_any = true;
        }
        if resolved_any {
            self.status = status.to_string();
        }
    }

    fn show_approval(&mut self, pending: PendingApproval) {
        self.status = "Waiting for approval".to_string();
        self.approval = Some(pending);
    }

    fn deliver_approval(&mut self, pending: PendingApproval, decision: ApprovalDecision) {
        if let Some(responder) = pending.responder {
            let _ = responder.send(decision);
        }
    }

    fn resolve_approval(&mut self, decision: ApprovalDecision) {
        if let Some(pending) = self.approval.take() {
            if decision == ApprovalDecision::AllowAlways {
                self.turn_auto_approve = true;
            }
            self.deliver_approval(pending, decision);
            self.status = match decision {
                ApprovalDecision::Deny => "Denied".to_string(),
                ApprovalDecision::AllowAlways => "Allowed for this turn".to_string(),
                ApprovalDecision::Allow => "Allowed".to_string(),
            };
            match decision {
                ApprovalDecision::Deny => {
                    while let Some(pending) = self.approval_queue.pop_front() {
                        self.deliver_approval(pending, ApprovalDecision::Deny);
                    }
                    self.status = "Denied".to_string();
                }
                ApprovalDecision::AllowAlways => {
                    while let Some(pending) = self.approval_queue.pop_front() {
                        self.deliver_approval(pending, ApprovalDecision::Allow);
                    }
                }
                ApprovalDecision::Allow => {
                    if let Some(next) = self.approval_queue.pop_front() {
                        self.show_approval(next);
                    }
                }
            }
        }
    }

    fn resolve_ask(&mut self, resolution: AskResolution) {
        if let Some(pending) = self.ask.take() {
            let answer = match resolution {
                AskResolution::Answer(answer) => answer,
                AskResolution::Cancel => String::new(),
            };
            if let Some(responder) = pending.responder {
                let _ = responder.send(answer);
            }
            self.status = "Ready".to_string();
            if let Some(next) = self.approval_queue.pop_front() {
                self.show_approval(next);
            }
        }
    }

    // ------------------------------------------------------------------
    // Terminal events
    // ------------------------------------------------------------------

    /// Handles one `crossterm` event.
    pub fn handle_event(&mut self, event: crossterm::event::Event) {
        match event {
            crossterm::event::Event::Key(key) => self.handle_key(key),
            crossterm::event::Event::Mouse(mouse) => self.handle_mouse(mouse),
            crossterm::event::Event::Paste(text) => self.handle_paste(&text),
            crossterm::event::Event::Resize(_, _)
            | crossterm::event::Event::FocusGained
            | crossterm::event::Event::FocusLost => {}
        }
    }

    /// Handles one key event.
    pub fn handle_key(&mut self, key: KeyEvent) {
        let Some(key) = normalize_key_event(key) else {
            return;
        };
        self.expire_quit_arm();
        let ctrl_c =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        if self.quit_armed && !ctrl_c {
            self.disarm_quit();
        }

        if self.approval.is_some() {
            if key.code == KeyCode::Char('y')
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::SHIFT)
            {
                self.toggle_yolo();
                return;
            }
            self.handle_approval_key(key);
            return;
        }
        if self.ask.is_some() {
            self.handle_ask_key(key);
            return;
        }

        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if (key.code == KeyCode::Char('s') && key.modifiers.contains(KeyModifiers::CONTROL))
            || (alt && key.code == KeyCode::Char('s'))
        {
            self.handle_steer_key();
            return;
        }
        if alt && key.code == KeyCode::Char('q') && self.modal.is_none() {
            self.submit_queued();
            return;
        }

        if key.code == KeyCode::Char('b') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.sidebar_hidden = !self.sidebar_hidden;
            self.status = if self.sidebar_hidden {
                "Sidebar hidden · Ctrl+B to show".to_string()
            } else {
                "Sidebar shown · Ctrl+B to hide".to_string()
            };
            return;
        }

        if self.modal.is_some() {
            if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                self.modal = None;
                self.status = "Ready".to_string();
                return;
            }
            self.handle_modal_key(key);
            return;
        }

        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            // Ctrl+C copies an active editor selection without touching the
            // draft, cancelling a turn, or arming quit.
            if self.editor.selection().is_some() {
                let selected = self.editor.selected_text();
                if !selected.trim().is_empty() {
                    self.copy_text(&selected);
                }
                self.editor.clear_selection();
                return;
            }
            self.handle_ctrl_c();
            return;
        }
        if key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if self.active_agent_tab.is_some() {
                self.subagent_show_reasoning = !self.subagent_show_reasoning;
                self.status = if self.subagent_show_reasoning {
                    "Sub-agent thought expanded".to_string()
                } else {
                    "Sub-agent thought collapsed".to_string()
                };
            } else {
                self.thinking = self.thinking.next();
                self.status = format!("Thinking {}", self.thinking.label());
            }
            return;
        }
        if key.code == KeyCode::Char('y')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::SHIFT)
        {
            self.toggle_yolo();
            return;
        }
        if key.code == KeyCode::Char('o') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_agents();
            return;
        }
        if key.code == KeyCode::BackTab {
            self.cycle_effort(1);
            return;
        }
        if key.code == KeyCode::Char('p') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.open_model_picker();
            return;
        }
        if key.code == KeyCode::Esc && !self.editor.suggestions().is_empty() {
            self.slash_dismissed = self.editor.value();
            self.clear_slash_menu();
            return;
        }
        if key.code == KeyCode::Esc && self.active_agent_tab.is_some() && self.editor.is_empty() {
            self.switch_to_main_tab();
            return;
        }
        if alt
            && key.code == KeyCode::Left
            && self.active_agent_tab.is_some()
            && self.editor.is_empty()
        {
            self.switch_to_main_tab();
            return;
        }
        if alt && let KeyCode::Char(digit @ '1'..='9') = key.code {
            let index = (digit as u8 - b'1') as usize;
            if index == 0 {
                self.switch_to_main_tab();
                return;
            }
            if let Some(id) = self.open_agent_tabs.get(index - 1).cloned() {
                self.open_agent_tab(&id);
                return;
            }
        }
        if key.code == KeyCode::Char('w')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && self.editor.is_empty()
            && let Some(active_id) = self.active_agent_tab.clone()
        {
            self.close_agent_tab(&active_id);
            return;
        }

        match key.code {
            KeyCode::PageUp => {
                self.scroll_active_view(-(self.layout.transcript.height as isize).max(2));
                return;
            }
            KeyCode::PageDown => {
                self.scroll_active_view(self.layout.transcript.height as isize);
                return;
            }
            KeyCode::Up if alt => {
                self.scroll_active_view(-3);
                return;
            }
            KeyCode::Down if alt => {
                self.scroll_active_view(3);
                return;
            }
            _ => {}
        }

        self.handle_editor_key(key);
    }

    /// Records the checkpoint count before a prompt starts so its checkpoint
    /// turns can be mapped back to the prompt even when intervening read-only
    /// turns created no checkpoint.
    fn note_prompt_for_checkpoints(&mut self, prompt: &str) {
        let count = self
            .checkpoints
            .as_ref()
            .map(|store| store.list().len())
            .unwrap_or(0);
        self.checkpoint_prompts.push((count, prompt.to_string()));
    }

    /// Best-effort prompt lookup for a checkpoint turn.
    fn prompt_for_checkpoint(&self, turn: i64) -> Option<String> {
        let user_prompts: Vec<&str> = self
            .entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::User && !entry.text.trim().is_empty())
            .map(|entry| entry.text.as_str())
            .collect();
        let Some(checkpoints) = &self.checkpoints else {
            let index = usize::try_from(turn).unwrap_or(1).saturating_sub(1);
            return user_prompts.get(index).map(|prompt| (*prompt).to_string());
        };
        let turns = checkpoints.list();
        let Some(checkpoint) = turns.iter().find(|checkpoint| checkpoint.turn_id == turn) else {
            let index = usize::try_from(turn).unwrap_or(1).saturating_sub(1);
            return user_prompts.get(index).map(|prompt| (*prompt).to_string());
        };
        // Older checkpoint stores recorded the originating prompt as the turn
        // summary. Prefer an exact transcript match when one exists.
        let summary = checkpoint.summary.trim();
        if !summary.is_empty()
            && let Some(prompt) = user_prompts.iter().find(|prompt| prompt.trim() == summary)
        {
            return Some((*prompt).to_string());
        }
        // Live sessions record the checkpoint count observed before each
        // prompt. The most recent prompt that started before this checkpoint
        // is the one that produced it.
        let turn_index = usize::try_from(turn).ok()?;
        if let Some((_, prompt)) = self
            .checkpoint_prompts
            .iter()
            .rev()
            .find(|(baseline, _)| *baseline < turn_index)
        {
            return Some(prompt.clone());
        }
        // Resumed sessions have no baseline map. Align checkpoint turns from
        // the end of the transcript: read-only prompts before the first
        // checkpoint do not consume a checkpoint id.
        let checkpoint_index = turns
            .iter()
            .position(|checkpoint| checkpoint.turn_id == turn)?;
        let offset = user_prompts.len().saturating_sub(turns.len());
        user_prompts
            .get(offset + checkpoint_index)
            .map(|prompt| (*prompt).to_string())
    }

    fn expire_quit_arm(&mut self) {
        if self
            .quit_at
            .is_some_and(|at| at.elapsed() > Duration::from_secs(2))
        {
            self.disarm_quit();
        }
    }

    fn disarm_quit(&mut self) {
        self.quit_armed = false;
        self.quit_at = None;
        if self.status.contains("again to quit") {
            self.status = "Ready".to_string();
        }
    }

    fn handle_ctrl_c(&mut self) {
        if self.running {
            if let Some(cancel) = self.cancel.take() {
                cancel.cancel();
            }
            self.running = false;
            self.turn = self.turn.wrapping_add(1);
            self.turn_auto_approve = false;
            self.sidebar.running = false;
            self.sidebar.using_tools = false;
            for entry in &mut self.entries {
                if entry.kind == EntryKind::Tool && !entry.finished {
                    entry.finished = true;
                    entry.elapsed = entry.started.map(|started| started.elapsed());
                }
            }
            if self.queued.is_empty() {
                self.info("Turn cancelled.");
                self.status = "Cancelled".to_string();
            } else {
                self.hold_queue = true;
                self.info(format!(
                    "Turn cancelled ({} queued · /queue run or /queue clear)",
                    self.queued.len()
                ));
                self.status = format!("Cancelled · {} queued", self.queued.len());
            }
            self.disarm_quit();
            return;
        }
        if self.quit_armed {
            self.should_quit = true;
            return;
        }
        self.quit_armed = true;
        self.quit_at = Some(Instant::now());
        self.status = "Press Ctrl+C again to quit".to_string();
        self.info("Press Ctrl+C again to quit.");
    }

    fn handle_approval_key(&mut self, key: KeyEvent) {
        let Some(pending) = self.approval.as_mut() else {
            return;
        };
        if let Some(decision) = pending.card.handle_key(key) {
            self.resolve_approval(decision);
        } else if key.code == KeyCode::Char('d') || key.code == KeyCode::Char('D') {
            self.status = if self
                .approval
                .as_ref()
                .map(|pending| pending.card.expanded)
                .unwrap_or(false)
            {
                "Full diff".to_string()
            } else {
                "Compact diff".to_string()
            };
        }
    }

    fn handle_ask_key(&mut self, key: KeyEvent) {
        let Some(pending) = self.ask.as_mut() else {
            return;
        };
        if let Some(resolution) = pending.card.handle_key(key) {
            self.resolve_ask(resolution);
        }
    }

    fn handle_modal_key(&mut self, key: KeyEvent) {
        let action = match self.modal.as_mut() {
            Some(modal) => modal.handle_key(key),
            None => return,
        };
        match action {
            ModalAction::None => {}
            ModalAction::Close => {
                self.modal = None;
                self.status = "Ready".to_string();
            }
            ModalAction::Back => {
                if matches!(self.modal, Some(Modal::Peek(_))) {
                    let agents = self.agents.clone();
                    self.modal = Some(Modal::Agents(crate::agents_panel::AgentsModal::new(agents)));
                }
            }
            ModalAction::ApplyModel { model, effort } => {
                if let Some(model) = model {
                    self.apply_model(&model);
                }
                self.apply_effort(&effort);
                self.modal = None;
                self.info(format!("Model set to {} ({effort}).", self.config.model));
            }
            ModalAction::OpenProvider => {
                self.open_setup(false);
            }
            ModalAction::LogoutProvider(provider) => {
                self.logout_provider(&provider);
            }
            ModalAction::OpenAccounts(provider) => {
                self.open_accounts_for(provider.as_deref(), None);
            }
            ModalAction::Account(action) => {
                self.handle_accounts_action(action);
            }
            ModalAction::RefreshModels => {
                self.refresh_models_for_provider();
                if let Some(Modal::Model(modal)) = &mut self.modal {
                    modal.set_models(self.opts.models.clone(), Some(modal.current.clone()));
                    modal.notice = Some("Refreshing models…".to_string());
                }
                self.info("Refreshing models…");
            }
            ModalAction::OpenSession(id) => {
                self.open_session(&id);
            }
            ModalAction::ForkSession(id) => {
                self.fork_session(&id, "");
            }
            ModalAction::DeleteSession(id) => {
                self.delete_session(&id);
            }
            ModalAction::DeleteAllSessions => {
                self.delete_all_sessions();
            }
            ModalAction::CreateSession => {
                self.modal = None;
                self.info("Use /sessions after starting a new tern session to create one.");
            }
            ModalAction::RenameSession(id, name) => {
                self.rename_session(&id, &name);
            }
            ModalAction::Rewind(turn) => {
                self.perform_rewind(turn);
                self.modal = None;
            }
            ModalAction::EditAndFork(turn) => {
                // Read the checkpoint metadata before rewinding, which removes
                // the restored turn from the store.
                let prompt = self.prompt_for_checkpoint(turn);
                self.perform_rewind(turn);
                self.modal = None;
                match prompt {
                    Some(prompt) => {
                        self.editor.set_value(&prompt);
                        self.status = "Edit & re-run from this checkpoint".to_string();
                    }
                    None => self.info("Checkpoint restored. No prompt recorded for that turn."),
                }
            }
            ModalAction::KillJob(id) => {
                if let Some(manager) = self.job_manager.clone() {
                    if manager.kill_job(&id) {
                        self.info(format!("Killed background job {id}."));
                    } else {
                        self.error(format!("No running background job {id}."));
                    }
                }
                self.refresh_jobs_modal();
            }
            ModalAction::RefreshJobs => {
                self.refresh_jobs_modal();
            }
            ModalAction::DeleteMemory { name, scope } => {
                let work_dir = self.opts.work_dir.clone();
                let config_dir = self.opts.config_dir.clone();
                match tern_context::delete_memory(&work_dir, config_dir.as_deref(), scope, &name) {
                    Ok(true) => self.info(format!("Deleted memory {name}.")),
                    Ok(false) => self.info(format!("No memory named {name}.")),
                    Err(error) => self.error(format!("memory: {error}")),
                }
                self.open_memory_modal();
            }
            ModalAction::SaveMemory { name, content } => {
                let work_dir = self.opts.work_dir.clone();
                let config_dir = self.opts.config_dir.clone();
                match tern_context::save_memory(
                    &work_dir,
                    config_dir.as_deref(),
                    tern_context::Scope::Project,
                    &name,
                    &content,
                ) {
                    Ok(entry) => {
                        self.info(format!("Saved memory {} ({}).", entry.name, entry.scope))
                    }
                    Err(error) => self.error(format!("memory: {error}")),
                }
                self.open_memory_modal();
            }
            ModalAction::Git(action) => self.perform_git(action),
            ModalAction::Peek(id) => {
                self.open_agent_tab(&id);
            }
            ModalAction::CancelAgent(id) => {
                self.cancel_subagent(&id);
            }
            ModalAction::CancelAllAgents => {
                self.cancel_all_subagents();
            }
            ModalAction::LoadSkill(name) => {
                self.load_skill(&name);
            }
            ModalAction::Prefill(text) => {
                self.modal = None;
                self.editor.set_value(&text);
                self.status = "Ready".to_string();
            }
            ModalAction::CommitSetup(result) => self.apply_setup(result),
        }
    }

    fn handle_editor_key(&mut self, key: KeyEvent) {
        if self.editor.search_active() {
            match key.code {
                KeyCode::Esc => self.editor.cancel_search(),
                KeyCode::Enter => self.editor.accept_search(),
                KeyCode::Backspace => self.editor.search_backspace(),
                KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.editor.next_search()
                }
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.editor.update_search(&ch.to_string())
                }
                _ => {}
            }
            return;
        }

        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);
        match key.code {
            KeyCode::Enter => {
                if alt || shift {
                    self.editor.insert_newline();
                    self.sync_slash_menu();
                    return;
                }
                if self.accept_file_completion() {
                    return;
                }
                if !self.editor.suggestions().is_empty() {
                    let selected = self
                        .editor
                        .suggestions()
                        .get(self.editor.suggestion_index())
                        .cloned()
                        .unwrap_or_default();
                    if !selected.is_empty() {
                        self.editor.set_value(&format!("/{selected}"));
                    }
                    self.clear_slash_menu();
                }
                if control || super_key {
                    self.submit_queued();
                } else {
                    self.submit();
                }
            }
            KeyCode::Tab => {
                if self.accept_file_completion() {
                    return;
                }
                if !self.editor.suggestions().is_empty() {
                    let selected = self
                        .editor
                        .suggestions()
                        .get(self.editor.suggestion_index())
                        .cloned()
                        .unwrap_or_default();
                    self.editor.set_value(&format!("/{selected} "));
                    self.clear_slash_menu();
                }
            }
            KeyCode::Backspace => {
                self.editor.backspace();
                self.sync_slash_menu();
            }
            KeyCode::Delete => {
                self.editor.delete_forward();
                self.sync_slash_menu();
            }
            KeyCode::Left => {
                if alt || control {
                    self.editor.move_word_left();
                } else {
                    self.editor.move_left();
                }
            }
            KeyCode::Right => {
                if self.accept_file_completion() {
                    return;
                }
                if !self.editor.suggestions().is_empty()
                    && self.editor.cursor() == self.editor.len()
                    && !self.editor.ghost().is_empty()
                {
                    let selected = self
                        .editor
                        .suggestions()
                        .get(self.editor.suggestion_index())
                        .cloned()
                        .unwrap_or_default();
                    self.editor.set_value(&format!("/{selected}"));
                    self.sync_slash_menu();
                    return;
                }
                if alt || control {
                    self.editor.move_word_right();
                } else {
                    self.editor.move_right();
                }
            }
            KeyCode::Up => {
                if !self.editor.suggestions().is_empty() {
                    let count = self.editor.suggestions().len();
                    let next = (self.editor.suggestion_index() + count - 1) % count;
                    self.editor.set_suggestion_index(next);
                    self.update_slash_ghost();
                    return;
                }
                self.editor.move_up();
            }
            KeyCode::Down => {
                if !self.editor.suggestions().is_empty() {
                    let count = self.editor.suggestions().len();
                    let next = (self.editor.suggestion_index() + 1) % count;
                    self.editor.set_suggestion_index(next);
                    self.update_slash_ghost();
                    return;
                }
                self.editor.move_down();
            }
            KeyCode::Home => {
                if self.editor.is_empty() {
                    if self.active_agent_tab.is_some() {
                        self.subagent_scroll = 0;
                        self.subagent_follow_tail = false;
                    } else {
                        self.transcript_scroll = 0;
                        self.follow_tail = false;
                    }
                } else {
                    self.editor.move_line_start();
                }
            }
            KeyCode::End => {
                if self.editor.is_empty() {
                    if self.active_agent_tab.is_some() {
                        self.subagent_follow_tail = true;
                    } else {
                        self.follow_tail = true;
                    }
                } else {
                    self.editor.move_line_end();
                }
            }
            KeyCode::Esc => {
                self.editor.clear_selection();
            }
            KeyCode::Char(ch) if control => match ch {
                'a' => self.editor.move_line_start(),
                'e' => self.editor.move_line_end(),
                'w' => {
                    self.editor.delete_word_backward();
                    self.sync_slash_menu();
                }
                'k' => {
                    self.editor.delete_to_line_end();
                    self.sync_slash_menu();
                }
                'u' => {
                    self.editor.delete_to_line_start();
                    self.sync_slash_menu();
                }
                'r' => self.editor.start_search(),
                'j' => {
                    self.editor.insert_newline();
                    self.sync_slash_menu();
                }
                'y' if shift => self.editor.yank(),
                _ => {}
            },
            KeyCode::Char(ch) if alt => match ch {
                'y' | 'Y' => self.editor.yank(),
                'c' | 'C' => self.copy_editor_or_last(),
                'j' => self.editor.insert_newline(),
                _ => {}
            },
            KeyCode::Char(ch) => {
                self.editor.insert_str(&ch.to_string());
                self.sync_slash_menu();
            }
            _ => {}
        }
    }

    /// Handles a bracketed paste.
    pub fn handle_paste(&mut self, text: &str) {
        // A pasted image path becomes an attachment instead of editor text.
        let trimmed = text.trim();
        if !trimmed.is_empty()
            && !trimmed.contains('\n')
            && image_mime(Path::new(trimmed)).is_some()
        {
            let candidate = PathBuf::from(trimmed);
            let resolved = if candidate.is_absolute() {
                candidate
            } else {
                self.opts.work_dir.join(candidate)
            };
            if resolved.is_file() {
                self.attach_image(&resolved.to_string_lossy());
                return;
            }
        }
        self.editor.insert_str(text);
        self.sync_slash_menu();
    }

    /// Handles one mouse event.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => match self.modal.as_mut() {
                None => self.scroll_active_view(-3),
                Some(Modal::Changelog(modal) | Modal::Diff(modal)) => modal.scroll_by(-3),
                Some(Modal::Stats(modal)) => modal.scroll_by(-3),
                Some(_) => {}
            },
            MouseEventKind::ScrollDown => match self.modal.as_mut() {
                None => self.scroll_active_view(3),
                Some(Modal::Changelog(modal) | Modal::Diff(modal)) => modal.scroll_by(3),
                Some(Modal::Stats(modal)) => modal.scroll_by(3),
                Some(_) => {}
            },
            MouseEventKind::Down(MouseButton::Left) => {
                self.handle_left_click(mouse.column, mouse.row);
            }
            MouseEventKind::Down(MouseButton::Right) => {
                self.handle_right_click(mouse.column, mouse.row);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(anchor) = self.drag_anchor {
                    // Dragging may leave the editor; the offset clamps to the
                    // last wrapped row so a fast drag still selects to the end.
                    let offset = self.editor_offset_clamped(mouse.column, mouse.row);
                    self.editor.set_selection(anchor, offset);
                    self.editor.set_cursor(offset);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.finish_editor_drag();
            }
            _ => {}
        }
    }

    fn in_editor(&self, column: u16, row: u16) -> bool {
        let inner = self.layout.editor_inner;
        !Layout::is_empty(inner)
            && column >= inner.x
            && column < inner.x + inner.width
            && row >= inner.y
            && row < inner.y + inner.height
    }

    fn editor_offset(&self, column: u16, row: u16) -> usize {
        let inner = self.layout.editor_inner;
        let local_row = row.saturating_sub(inner.y) as usize;
        let local_column = column.saturating_sub(inner.x) as usize;
        self.editor.offset_at(local_row, local_column)
    }

    /// Like [`Self::editor_offset`], but clamps coordinates into the editor so
    /// a drag that leaves the box still extends the selection.
    fn editor_offset_clamped(&self, column: u16, row: u16) -> usize {
        let inner = self.layout.editor_inner;
        if Layout::is_empty(inner) {
            return self.editor.cursor();
        }
        // Only clamp the top/left edges: rows below the box must stay beyond
        // the last rendered row so `offset_at` clamps to the buffer end.
        let x = column.max(inner.x);
        let y = row.max(inner.y);
        self.editor_offset(x, y)
    }

    fn handle_left_click(&mut self, column: u16, row: u16) {
        if self.in_editor(column, row) {
            let offset = self.editor_offset(column, row);
            self.editor.set_cursor(offset);
            self.editor.set_selection(offset, offset);
            self.drag_anchor = Some(offset);
            return;
        }
        self.drag_anchor = None;
        if let Some(hit) = self
            .tab_hits
            .iter()
            .find(|hit| hit.row == row && column >= hit.start && column < hit.end)
            .cloned()
        {
            match hit.action {
                TabAction::Main => self.switch_to_main_tab(),
                TabAction::Agent(id) => self.open_agent_tab(&id),
                TabAction::CloseAgent(id) => self.close_agent_tab(&id),
                TabAction::ToggleReasoning => {
                    self.subagent_show_reasoning = !self.subagent_show_reasoning;
                    self.status = if self.subagent_show_reasoning {
                        "Sub-agent thought expanded".to_string()
                    } else {
                        "Sub-agent thought collapsed".to_string()
                    };
                }
                TabAction::CancelAgent(id) => self.cancel_subagent(&id),
            }
            return;
        }
        if let Some(sidebar_rect) = self.layout.sidebar
            && column >= sidebar_rect.x
            && column < sidebar_rect.x + sidebar_rect.width
            && row >= sidebar_rect.y
            && row < sidebar_rect.y + sidebar_rect.height
        {
            let local = (row - sidebar_rect.y) as usize;
            if let Some(hit) = self
                .sidebar_hits
                .iter()
                .find(|hit| hit.row == local)
                .cloned()
            {
                match hit.target {
                    SidebarTarget::Git(path) => {
                        self.open_git_picker(Some(path));
                    }
                    SidebarTarget::GitOpen => self.open_git_picker(None),
                    SidebarTarget::Agent(id) => {
                        self.open_agent_tab(&id);
                    }
                    SidebarTarget::Job(id) => {
                        self.open_job_modal(&id);
                    }
                }
            }
            return;
        }
        if let Some(hit) = self
            .status_hits
            .iter()
            .find(|hit| column >= hit.start && column < hit.end)
            .copied()
        {
            match hit.action {
                StatusAction::Model => self.open_model_picker(),
                StatusAction::Yolo => self.toggle_yolo(),
                StatusAction::Panel => self.sidebar_hidden = !self.sidebar_hidden,
                StatusAction::Bottom => {
                    if self.active_agent_tab.is_some() {
                        self.subagent_follow_tail = true;
                    } else {
                        self.follow_tail = true;
                    }
                }
                StatusAction::Queue => self.show_queue(),
            }
        }
    }

    fn scroll_active_view(&mut self, delta: isize) {
        if self.active_agent_tab.is_some() {
            self.scroll_subagent(delta);
        } else {
            self.scroll_transcript(delta);
        }
    }

    fn scroll_transcript(&mut self, delta: isize) {
        let height = self.layout.transcript.height as usize;
        let total = self
            .transcript_lines(self.layout.transcript.width as usize)
            .len();
        let max_scroll = total.saturating_sub(height);
        let current = if self.follow_tail {
            max_scroll
        } else {
            self.transcript_scroll.min(max_scroll)
        };
        let next = if delta < 0 {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            (current + delta as usize).min(max_scroll)
        };
        self.transcript_scroll = next;
        self.follow_tail = next >= max_scroll;
    }

    // ------------------------------------------------------------------
    // Prompt submission, queueing and steering
    // ------------------------------------------------------------------

    /// Submits the editor contents. While a turn is running, plain Enter
    /// steers immediately by default; use [`Self::submit_queued`]
    /// (`Ctrl+Enter` / `Alt+Q`) to queue behind the active turn instead.
    pub fn submit(&mut self) {
        self.submit_with_mode(false);
    }

    /// Submits the editor contents into the queue when a turn is running (or
    /// starts a new turn immediately when idle).
    pub fn submit_queued(&mut self) {
        self.submit_with_mode(true);
    }

    fn submit_with_mode(&mut self, queue_while_running: bool) {
        let text = self.editor.value().trim().to_string();
        if text.is_empty() {
            return;
        }
        self.record_history(&text);
        self.editor.reset();
        self.clear_slash_menu();
        if text.starts_with('/') && !text.contains('\n') {
            self.handle_slash(&text);
            return;
        }
        if self.needs_setup {
            self.editor.set_value(&text);
            self.open_setup(true);
            return;
        }
        if let Some(id) = self.active_agent_tab.clone() {
            let active = self
                .agents
                .iter()
                .any(|agent| agent.id == id && agent.is_active());
            if active
                && let Some(steerer) = &self.subagent_steerer
                && steerer(&id, &text)
            {
                self.info(format!(
                    "Steered sub-agent {}: {}",
                    id,
                    truncate(&collapse_whitespace(&text), 80)
                ));
                self.status = "Steered sub-agent…".to_string();
                return;
            }
            self.switch_to_main_tab();
        }
        if self.running {
            if queue_while_running {
                self.queued.push_back(QueuedMessage::new(text));
                self.info(format!(
                    "Queued message ({}). Press ^S to steer now.",
                    self.queued.len()
                ));
                self.status = format!("{} queued", self.queued.len());
            } else {
                self.steer_text(&text);
            }
            return;
        }
        self.start_turn(text);
    }

    /// Starts a turn immediately.
    pub fn start_turn(&mut self, text: String) {
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.turn = self.turn.wrapping_add(1);
        let cancel = CancellationToken::new();
        self.cancel = Some(cancel.clone());
        self.running = true;
        self.turn_started = Some(Instant::now());
        self.sidebar.running = true;
        self.sidebar.active_secs = 0;
        self.turn_auto_approve = false;
        self.note_prompt_for_checkpoints(&text);
        self.user_entry(text.clone());
        self.status = self.running_status();
        let images: Vec<String> = self
            .attachments
            .iter()
            .map(|(_, url)| url.clone())
            .collect();
        self.attachments.clear();
        let request = TurnRequest {
            text,
            turn: self.turn,
            cancel,
            sender: self.sender.clone(),
            images,
        };
        if let Some(spawner) = self.spawner.clone() {
            spawner(request);
            return;
        }
        if let (Some(agent), Some(runtime)) = (self.agent.clone(), self.runtime.clone()) {
            runtime.spawn(async move {
                let attachments: Vec<tern_provider::ContentPart> = request
                    .images
                    .iter()
                    .map(tern_provider::ContentPart::image_url)
                    .collect();
                match agent
                    .run_turn(request.text, attachments, request.cancel)
                    .await
                {
                    Ok(result) => {
                        let _ = request.sender.send(AppMsg::TurnDone {
                            turn: request.turn,
                            report: Box::new(TurnReport::from(result)),
                        });
                    }
                    Err(error) => {
                        let cancelled = error.is_cancelled();
                        let _ = request.sender.send(AppMsg::TurnFailed {
                            turn: request.turn,
                            message: error.to_string(),
                            cancelled,
                        });
                    }
                }
            });
            return;
        }
        self.running = false;
        self.cancel = None;
        self.sidebar.running = false;
        self.info("No provider configured. Run /setup to choose one.");
        self.status = "Ready".to_string();
    }

    /// Records a prompt in the editor history and the persisted history file.
    pub fn record_history(&mut self, text: &str) {
        if !self.editor.add_history(text) {
            return;
        }
        let Some(dir) = &self.opts.config_dir else {
            return;
        };
        if dir.as_os_str().is_empty() {
            return;
        }
        let path = dir.join("history.jsonl");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(line) = serde_json::to_string(text)
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        {
            use std::io::Write as _;
            let _ = writeln!(file, "{line}");
        }
    }

    fn load_history_file(&mut self) {
        let Some(dir) = &self.opts.config_dir else {
            return;
        };
        let path = dir.join("history.jsonl");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        let items = text
            .lines()
            .filter_map(|line| serde_json::from_str::<String>(line).ok())
            .collect();
        self.editor.set_history(items);
    }

    fn handle_steer_key(&mut self) {
        let text = self.editor.value().trim().to_string();
        if text.is_empty() {
            if let Some(next) = self.queued.pop_front() {
                if self.running {
                    self.steer_text(&next.text);
                } else {
                    self.hold_queue = false;
                    self.start_turn(next.text);
                }
                return;
            }
            if self.running {
                self.info("Nothing to steer. Type an instruction and press Enter, or queue one with Ctrl+Enter.");
            }
            return;
        }
        self.editor.reset();
        self.clear_slash_menu();
        if !self.running {
            self.submit_text(text);
            return;
        }
        self.steer_text(&text);
    }

    fn steer_text(&mut self, text: &str) {
        if let Some(steerer) = &self.steerer {
            let _ = steerer(text);
        }
        self.pending_steers.push(text.to_string());
        self.info(format!(
            "Steering: {}",
            truncate(&collapse_whitespace(text), 80)
        ));
        self.status = "Steering…".to_string();
    }

    fn submit_text(&mut self, text: String) {
        self.editor.set_value(&text);
        self.submit();
    }

    fn show_queue(&mut self) {
        if self.queued.is_empty() {
            self.info("Queue is empty.");
            return;
        }
        let mut text = format!("Queued ({}):", self.queued.len());
        for (index, item) in self.queued.iter().enumerate() {
            text.push_str(&format!(
                "\n  {}. {}",
                index + 1,
                truncate(&collapse_whitespace(&item.text), 80)
            ));
        }
        text.push_str("\n\n^S steer · /queue run · /queue clear");
        self.info(text);
    }

    // ------------------------------------------------------------------
    // Slash commands
    // ------------------------------------------------------------------

    fn copy_last_response(&mut self) {
        match self.last_assistant_text() {
            Some(text) => self.copy_text(&text),
            None => self.info("No assistant message to copy yet."),
        }
    }

    fn copy_editor_or_last(&mut self) {
        let selected = self.editor.selected_text();
        let text = if !selected.trim().is_empty() {
            selected
        } else {
            self.editor.value()
        };
        if !text.trim().is_empty() {
            self.editor.clear_selection();
            self.copy_text(&text);
        } else {
            self.copy_last_response();
        }
    }

    /// Right-click: copy the editor selection, the whole unsent draft, or the
    /// transcript entry under the pointer.
    fn handle_right_click(&mut self, column: u16, row: u16) {
        if self.in_editor(column, row) {
            let selected = self.editor.selected_text();
            let text = if !selected.trim().is_empty() {
                selected
            } else {
                self.editor.value()
            };
            if text.trim().is_empty() {
                self.status = "Draft prompt is empty".to_string();
                return;
            }
            self.copy_text(&text);
            return;
        }
        let transcript = self.layout.transcript;
        if Layout::is_empty(transcript)
            || column < transcript.x
            || column >= transcript.x + transcript.width
            || row < transcript.y
            || row >= transcript.y + transcript.height
        {
            return;
        }
        if let Some(active_id) = self.active_agent_tab.clone() {
            match self.subagent_copy_text(&active_id) {
                Some(text) => self.copy_text(&text),
                None => self.status = "Nothing to copy yet".to_string(),
            }
            return;
        }
        let doc_line = (row - transcript.y) as usize + self.transcript_scroll;
        let text = self
            .transcript_copy_text(doc_line, transcript.width as usize)
            .or_else(|| self.last_assistant_text());
        match text {
            Some(text) => self.copy_text(&text),
            None => self.status = "Nothing to copy yet".to_string(),
        }
    }

    /// The copy payload of the transcript entry covering `doc_line`.
    fn transcript_copy_text(&self, doc_line: usize, width: usize) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let width = width.max(20);
        let mut offset = 0usize;
        for (index, entry) in self.entries.iter().enumerate() {
            if index > 0 {
                offset += 1;
            }
            let count = self.entry_lines(entry, width).len();
            if doc_line >= offset && doc_line < offset + count {
                return entry_copy_text(entry);
            }
            offset += count;
        }
        None
    }

    /// Finishes a left-drag in the editor, copying any live selection.
    fn finish_editor_drag(&mut self) {
        if self.drag_anchor.take().is_none() {
            return;
        }
        let selected = self.editor.selected_text();
        if !selected.trim().is_empty() {
            self.copy_text(&selected);
        }
    }

    /// Copies text to the clipboard, falling back to OSC 52.
    pub fn copy_text(&mut self, text: &str) {
        let result = match &self.clipboard_writer {
            Some(writer) => writer(text),
            None => clipboard::copy(text)
                .map(|method| method.label().to_string())
                .map_err(|error| error.to_string()),
        };
        match result {
            Ok(method) => {
                self.last_copy = Some(method.clone());
                self.status = format!("Copied ({} chars · {method})", text.chars().count());
            }
            Err(error) => {
                self.status = format!("Copy failed: {error}");
            }
        }
    }

    /// A cost summary.
    pub fn cost_text(&self) -> String {
        let cache = (self.sidebar.cache_hit_rate * 100.0).round() as i64;
        let mut out = format!(
            "Cost: ${:.4}\nTokens: {} prompt, {} completion, {} total\nCache: {} hit / {} miss ({}%)",
            self.sidebar.cost_usd,
            self.sidebar.usage.prompt_tokens,
            self.sidebar.usage.completion_tokens,
            self.sidebar.usage.total_tokens,
            self.sidebar.usage.prompt_cache_hit_tokens,
            self.sidebar.usage.prompt_cache_miss_tokens,
            cache
        );
        if self.config.max_cost_usd > 0.0 {
            out.push_str(&format!(
                "\nBudget: ${:.4} of ${:.4}",
                self.sidebar.cost_usd, self.config.max_cost_usd
            ));
        }
        out
    }

    /// A context-usage summary.
    pub fn context_text(&self) -> String {
        let window = self.sidebar.context_window.max(1);
        let percent = self.sidebar.context_tokens as f64 / window as f64 * 100.0;
        format!(
            "Context: ~{} / {} tokens ({percent:.1}%) · {} active messages",
            self.sidebar.context_tokens,
            window,
            self.entries.len()
        )
    }

    fn config_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "provider = {:?}\napi_key = {}\nmodel = {:?}\nbase_url = {:?}\n",
            self.config.provider,
            if self.config.api_key.trim().is_empty() {
                "\"[not set]\""
            } else {
                "\"[set]\""
            },
            self.config.model,
            self.config.base_url
        ));
        out.push_str(&format!(
            "reasoning_effort = {:?}\npermission_mode = {:?}\nweb_permission = {:?}\nmax_steps = {}\nmax_cost_usd = {}\nauto_compact_threshold = {}\nshell = {:?}\nsearch_backend = {:?}\npricing_models = {}",
            self.config.reasoning_effort,
            self.config.permission_mode,
            self.config.web_permission,
            self.config.max_steps,
            self.config.max_cost_usd,
            self.config.auto_compact_threshold,
            self.config.shell,
            self.config.search_backend,
            self.config.pricing.len()
        ));
        out
    }

    /// Builds the interactive `/stats` dashboard data.
    pub(crate) fn stats_data(&self) -> StatsData {
        let mut session = StatsSession {
            provider: self.config.provider.clone(),
            model: self.config.model.clone(),
            usage: self.sidebar.usage.clone(),
            cost_usd: self.sidebar.cost_usd,
            cache_hit_rate: self.sidebar.cache_hit_rate,
            tokens_per_sec: self.sidebar.tokens_per_sec,
            turns: usize::try_from(self.turn).unwrap_or(usize::MAX),
            messages: self.entries.len(),
            context_tokens: self.sidebar.context_tokens,
            context_window: self.sidebar.context_window,
            session_secs: self.sidebar.session_secs,
            subagent_running: self.sidebar.active_agents(),
            tools: Vec::new(),
            subagents: Vec::new(),
        };
        if let (Some(store), false) = (self.session_store.as_ref(), self.opts.session_id.is_empty())
            && let Ok(open) = store.open(&self.opts.session_id)
        {
            let breakdown = tern_session::session_breakdown(&open);
            session.turns = session.turns.max(breakdown.turns);
            session.tools = breakdown.tools;
            session.subagents = breakdown.subagents;
        }
        let environment = self
            .session_store
            .as_ref()
            .and_then(|store| store.stats().ok());
        StatsData {
            session,
            environment,
            accounts: self.account_rows_for_stats(),
        }
    }

    /// Configured accounts for the `/stats` provider tab, best effort.
    fn account_rows_for_stats(&self) -> Vec<AccountRow> {
        let Some(dir) = self.opts.config_dir.as_deref() else {
            return Vec::new();
        };
        let Ok(store) = tern_config::load_account_store(dir) else {
            return Vec::new();
        };
        commands_exec::account_rows(&store)
    }

    fn running_status(&self) -> String {
        let elapsed = self
            .turn_started
            .map(|started| started.elapsed())
            .unwrap_or_default();
        if self.sidebar.using_tools {
            format!(
                "{} Running {}… {}",
                spinner(self.spinner),
                self.sidebar.active_tool.as_deref().unwrap_or("tool"),
                format_duration(elapsed)
            )
        } else if self.sidebar.tokens_per_sec > 0.0 {
            format!(
                "{} Streaming… {}",
                spinner(self.spinner),
                format_tokens_per_sec(self.sidebar.tokens_per_sec)
            )
        } else {
            format!(
                "{} Thinking… {}",
                spinner(self.spinner),
                format_duration(elapsed)
            )
        }
    }

    // ------------------------------------------------------------------
    // Slash completion
    // ------------------------------------------------------------------

    fn sync_slash_menu(&mut self) {
        if self.sync_file_menu() {
            self.file_completion = true;
            return;
        }
        self.file_completion = false;
        let value = self.editor.value();
        if !value.starts_with('/') || value.contains('\n') || value.chars().any(char::is_whitespace)
        {
            self.clear_slash_menu();
            return;
        }
        if !self.slash_dismissed.is_empty() && value == self.slash_dismissed {
            self.clear_slash_menu();
            return;
        }
        self.slash_dismissed.clear();
        let token = value.split_whitespace().next().unwrap_or("").to_string();
        let mut items: Vec<(String, String)> = commands::complete(&token)
            .into_iter()
            .map(|spec| (spec.name.to_string(), spec.description.to_string()))
            .collect();
        let prefix = token.trim_start_matches('/').to_ascii_lowercase();
        for command in &self.opts.commands {
            if command.name.to_ascii_lowercase().starts_with(&prefix) {
                items.push((command.name.clone(), command.description.clone()));
            }
        }
        if items.is_empty() {
            self.clear_slash_menu();
            return;
        }
        self.slash_index = self.slash_index.min(items.len() - 1);
        let names: Vec<String> = items.iter().map(|(name, _)| name.clone()).collect();
        let descs: Vec<String> = items.iter().map(|(_, desc)| desc.clone()).collect();
        self.editor
            .set_suggestions(&token, names.clone(), self.slash_index);
        self.editor.set_suggestion_descriptions(descs);
        self.update_slash_ghost();
    }

    fn update_slash_ghost(&mut self) {
        let value = self.editor.value();
        let token = value.split_whitespace().next().unwrap_or("").to_string();
        let prefix = token.trim_start_matches('/');
        if let Some(name) = self
            .editor
            .suggestions()
            .get(self.editor.suggestion_index())
            && value == token
            && name.starts_with(prefix)
        {
            let ghost = name[prefix.len().min(name.len())..].to_string();
            self.editor.set_ghost(&ghost);
            return;
        }
        self.editor.set_ghost("");
    }

    fn clear_slash_menu(&mut self) {
        self.editor.clear_suggestions();
        self.editor.set_ghost("");
        self.slash_index = 0;
        self.file_completion = false;
    }

    /// Populates `@file` completion when the token at the cursor starts with
    /// `@`. Returns whether file suggestions are now active.
    fn sync_file_menu(&mut self) -> bool {
        if self.workspace_files.is_empty() {
            return false;
        }
        let (_, _, token) = self.editor.token_at_cursor();
        let Some(query) = token.strip_prefix('@') else {
            return false;
        };
        let mut scored: Vec<(i64, &String)> = self
            .workspace_files
            .iter()
            .filter_map(|path| file_match_score(path, query).map(|score| (score, path)))
            .collect();
        scored.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(right.1)));
        let items: Vec<String> = scored
            .into_iter()
            .take(20)
            .map(|(_, path)| path.clone())
            .collect();
        if items.is_empty() {
            return false;
        }
        self.slash_index = self.slash_index.min(items.len() - 1);
        self.editor.set_suggestions(&token, items, self.slash_index);
        self.editor.set_ghost("");
        true
    }

    /// Accepts the highlighted `@file` suggestion, replacing the `@token`.
    fn accept_file_completion(&mut self) -> bool {
        if !self.file_completion || self.editor.suggestions().is_empty() {
            return false;
        }
        let selected = self
            .editor
            .suggestions()
            .get(self.editor.suggestion_index())
            .cloned()
            .unwrap_or_default();
        if selected.is_empty() {
            return false;
        }
        let (start, end, _) = self.editor.token_at_cursor();
        self.editor
            .replace_range(start, end, &format!("@{selected} "));
        self.clear_slash_menu();
        true
    }

    /// The names currently offered by slash completion.
    pub fn slash_completions(&self) -> Vec<String> {
        self.editor.suggestions().to_vec()
    }

    // ------------------------------------------------------------------
    // Transcript rendering
    // ------------------------------------------------------------------
}

fn tool_summary(args: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(args) else {
        return String::new();
    };
    let Some(object) = value.as_object() else {
        return String::new();
    };
    for key in [
        "command",
        "path",
        "file_path",
        "pattern",
        "query",
        "url",
        "description",
        "prompt",
    ] {
        if let Some(text) = object.get(key).and_then(|value| value.as_str()) {
            let text = collapse_whitespace(text);
            if !text.is_empty() {
                return truncate(&text, 60);
            }
        }
    }
    String::new()
}

fn add_usage(total: &Usage, delta: &Usage) -> Usage {
    Usage {
        prompt_tokens: total.prompt_tokens.saturating_add(delta.prompt_tokens),
        completion_tokens: total
            .completion_tokens
            .saturating_add(delta.completion_tokens),
        total_tokens: total.total_tokens.saturating_add(delta.total_tokens),
        prompt_cache_hit_tokens: total
            .prompt_cache_hit_tokens
            .saturating_add(delta.prompt_cache_hit_tokens),
        prompt_cache_miss_tokens: total
            .prompt_cache_miss_tokens
            .saturating_add(delta.prompt_cache_miss_tokens),
        reasoning_tokens: total
            .reasoning_tokens
            .saturating_add(delta.reasoning_tokens),
    }
}

fn turn_row(turn: TurnInfo) -> RewindTurn {
    RewindTurn {
        turn_id: turn.turn_id,
        timestamp: turn.timestamp.format("%Y-%m-%d %H:%M").to_string(),
        file_count: turn.file_count,
        summary: turn.summary,
    }
}

/// The MIME type for a supported image path.
fn image_mime(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())?
        .to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    })
}

/// The trailing `max` bytes of `output`, cut on a character boundary.
fn output_tail(output: &str, max: usize) -> String {
    if output.len() <= max {
        return output.to_string();
    }
    let mut start = output.len() - max;
    while start < output.len() && !output.is_char_boundary(start) {
        start += 1;
    }
    output[start..].to_string()
}

/// Fuzzy scores a workspace path against an `@file` query.
///
/// A case-insensitive substring match outranks a subsequence match, and a
/// match inside the file name outranks one in a parent directory. Returns
/// `None` when the query is not a subsequence of the path.
fn file_match_score(path: &str, query: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let path_lower = path.to_ascii_lowercase();
    let query_lower = query.to_ascii_lowercase();
    if let Some(position) = path_lower.find(&query_lower) {
        let basename_bonus = if path_lower
            .rsplit('/')
            .next()
            .map(|name| name.contains(&query_lower))
            .unwrap_or(false)
        {
            1_000
        } else {
            0
        };
        return Some(2_000 + basename_bonus - position as i64 - path.len() as i64);
    }
    let mut pending = query_lower.chars().peekable();
    let mut gaps = 0i64;
    let mut last = 0i64;
    for (index, ch) in path_lower.chars().enumerate() {
        let Some(&wanted) = pending.peek() else {
            break;
        };
        if ch == wanted {
            pending.next();
            gaps += index as i64 - last;
            last = index as i64;
        }
    }
    if pending.peek().is_none() {
        Some(1_000 - gaps - path.len() as i64)
    } else {
        None
    }
}

/// The payload a right-click places on the clipboard for one entry.
///
/// Tool entries prefer their output, then their arguments; every other entry
/// copies its text. Mirrors Go's `entryCopyText` in `mouse.go`.
fn entry_copy_text(entry: &Entry) -> Option<String> {
    if entry.kind == EntryKind::Tool {
        if !entry.output.trim().is_empty() {
            return Some(entry.output.clone());
        }
        let args = entry.args.trim();
        if !args.is_empty() && args != "{}" && args != "null" {
            return Some(entry.args.clone());
        }
        return None;
    }
    if entry.text.trim().is_empty() {
        None
    } else {
        Some(entry.text.clone())
    }
}

/// The detailed `/balance` readout, including multi-currency totals.
fn balance_summary(info: &BalanceInfo) -> String {
    let mut detail = format!("Balance ({}): {}", info.provider, info.format_compact());
    if info.total > 0.0 {
        detail.push_str(&format!(
            " (used {:.2} / {:.2} {})",
            info.used, info.total, info.currency
        ));
    } else if info.granted > 0.0 || info.topped_up > 0.0 {
        detail.push_str(&format!(
            " (granted {:.2} · topped up {:.2} {})",
            info.granted, info.topped_up, info.currency
        ));
    }
    if !info.note.is_empty() {
        detail.push_str(" · ");
        detail.push_str(&info.note);
    }
    detail
}

pub fn git_summary(status: tern_integrations::git::GitStatus) -> GitSummary {
    GitSummary {
        is_repo: status.is_repo,
        branch: status.branch,
        ahead: status.ahead,
        behind: status.behind,
        total_added: status.total_added,
        total_removed: status.total_removed,
        files: status
            .files
            .into_iter()
            .map(|file| crate::sidebar::GitFile {
                path: file.path,
                status: file.status,
                staged: file.staged,
                added: file.added,
                removed: file.removed,
            })
            .collect(),
        repo: status.repo_slug,
    }
}

const EMBEDDED_CHANGELOG: &str =
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../CHANGELOG.md"));

fn changelog_markdown(raw: &str) -> String {
    let mut out = Vec::new();
    let mut started = false;
    for line in raw.replace("\r\n", "\n").lines() {
        let trimmed = line.trim();
        if !started {
            if trimmed.starts_with("## [") || trimmed.starts_with("## ") {
                started = true;
            } else {
                continue;
            }
        }
        if let Some(rest) = trimmed.strip_prefix("## [")
            && let Some((tag, tail)) = rest.split_once(']')
        {
            out.push(format!("## {tag}{tail}"));
        } else {
            out.push(line.to_string());
        }
    }
    if out.is_empty() {
        "No changelog entries found.".to_string()
    } else {
        out.join("\n")
    }
}

const BLOCK_EMBLEM: [&str; 10] = [
    "▄▄▄▄                                 ▄",
    " ▀████▄                           ▄███",
    "   ▀██████▄                    ▄█████ ",
    "     ▀▀██████▄▄▄            ▄▄█████▀  ",
    "       ▀▀████████▄      ▄▄███████▀    ",
    "          ▀████████▄ ▄▄██████▀▀       ",
    "            ███████████████▀          ",
    "             ▀███████████████▄▄       ",
    "      ██████████████████████▀▀▀█▄▄    ",
    "       ██████▀▀▀▀████▀▀▀▀▀            ",
];

const PLAIN_EMBLEM: [&str; 7] = [
    " \\`.                  .'/",
    "  \\ `-.            .-' /",
    "   \\   `-.      .-'   /",
    "    `-.   `.  .'   .-'",
    "       `-.  \\/  .-'",
    "   _..---'`----'`---.._",
    "  `---..__      __..---'>",
];

/// Formats a todo list for plain-text output.
pub fn format_todos(items: &[TodoItem]) -> String {
    items
        .iter()
        .map(|item| {
            let marker = match item.status.as_str() {
                TODO_IN_PROGRESS => "[~]",
                TODO_COMPLETED => "[x]",
                TODO_CANCELLED => "[-]",
                _ => "[ ]",
            };
            format!("{marker} {}", item.content)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// ASCII-only rendering used for plain sessions.
pub fn finish_plain(text: &str) -> String {
    ascii_only(text)
}

/// Applies a `NO_COLOR` policy to a base theme. Kept public for callers that
/// build their own [`Styles`].
pub fn resolve_styles(base: ThemeBase, theme: Option<&LoadedTheme>, no_color: bool) -> Styles {
    Styles::new(base, theme, no_color)
}

/// Clamps a scroll offset for a viewport of `rows` rows over `total` lines.
pub fn clamp_scroll(scroll: usize, total: usize, rows: usize) -> usize {
    clamp(scroll, 0, total.saturating_sub(rows))
}

/// The visible window of a transcript viewport.
pub fn transcript_window(total: usize, rows: usize, scroll: usize, follow: bool) -> (usize, usize) {
    let max_scroll = total.saturating_sub(rows);
    let start = if follow {
        max_scroll
    } else {
        scroll.min(max_scroll)
    };
    (start, start + rows)
}

/// Returns the row window used by a modal list.
pub fn modal_rows(total: usize, selected: usize, limit: usize) -> (usize, usize) {
    window_range(total, selected, limit)
}

/// The spinner glyph for `frame`.
pub fn spinner_frame(frame: usize) -> &'static str {
    spinner(frame)
}

/// Compact duration formatting for a token-per-second label.
pub fn compact_elapsed(secs: u64) -> String {
    compact_duration_secs(secs)
}

/// Reads a path's file name for display.
pub fn display_path(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Normalizes a `crossterm` [`KeyEvent`] across platforms and keyboard layouts.
///
/// * Drops [`KeyEventKind::Release`] events. Windows console terminals (and
///   terminals speaking the Kitty keyboard protocol) emit a release event for
///   every keypress; acting on releases causes doubled characters (`/` → `//`),
///   arrow keys skipping items, and `Ctrl+*` toggles immediately undoing
///   themselves.
/// * Strips `CONTROL | ALT` from printable characters so Windows `AltGr`
///   combinations (e.g. `@`, `\`, `{`, `}`, `[`, `]`, `|`, `~`, `€` on
///   German/European layouts) type normally instead of being swallowed as
///   control shortcuts.
/// * Lowercases ASCII letters when `CONTROL` or `ALT` is held so shortcuts like
///   `Ctrl+P` and `Ctrl+Shift+Y` work regardless of Caps Lock or shift casing.
fn normalize_key_event(mut key: KeyEvent) -> Option<KeyEvent> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    if key
        .modifiers
        .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char(ch) if !ch.is_control())
    {
        key.modifiers
            .remove(KeyModifiers::CONTROL | KeyModifiers::ALT);
    } else if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && let KeyCode::Char(ch) = key.code
        && ch.is_ascii_uppercase()
    {
        key.code = KeyCode::Char(ch.to_ascii_lowercase());
    }
    Some(key)
}

#[cfg(test)]
mod tests;
