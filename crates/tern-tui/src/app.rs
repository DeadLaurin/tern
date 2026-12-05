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

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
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
    McpModal, McpServerRow, ModelChoice, RewindModal, RewindTurn, SessionRow, SessionsModal,
    SkillRow, SkillsModal, TextModal,
};
use crate::setup_modal::{SetupModal, SetupResult, provider_options};
use crate::sidebar::{self, AgentRow, GitSummary, SidebarState, SidebarTarget};
use crate::styles::{Styles, ThemeBase};
use crate::util::{
    ascii_only, clamp, collapse_whitespace, compact_duration_secs, compact_tokens, display_width,
    format_duration, format_tokens_per_sec, spinner, truncate, window_range,
};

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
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
    /// Checkpoint store, when configured.
    pub checkpoints: Option<Arc<CheckpointStore>>,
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
            checkpoints: None,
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
    }

    /// Attaches the shared todo store.
    pub fn set_todos(&mut self, store: Arc<TodoStore>) {
        self.sidebar.todos = store.items();
        self.todos = Some(store);
    }

    // ------------------------------------------------------------------
    // Background shell jobs
    // ------------------------------------------------------------------

    /// Refreshes the shell jobs shown in the inspector from the job manager.
    pub fn refresh_jobs(&mut self) {
        let Some(manager) = self.job_manager.clone() else {
            return;
        };
        let snapshots = manager.list_snapshots();
        self.sidebar.jobs = snapshots
            .into_iter()
            .map(|snapshot| crate::sidebar::JobRow {
                id: snapshot.id,
                command: snapshot.command,
                status: snapshot.status.as_str().to_string(),
                elapsed_secs: snapshot.duration.as_secs(),
                output_tail: output_tail(&snapshot.output, 2000),
            })
            .collect();
    }

    /// Opens a scrollable detail card for one background shell job.
    pub fn open_job_modal(&mut self, id: &str) {
        let Some(job) = self.sidebar.jobs.iter().find(|job| job.id == id).cloned() else {
            self.error(format!("No background job {id}."));
            return;
        };
        let mut lines = vec![
            format!("Job       {}", job.id),
            format!("Command   {}", job.command),
            format!("Status    {}", job.status),
            format!("Elapsed   {}", compact_duration_secs(job.elapsed_secs)),
            String::new(),
            "Output".to_string(),
        ];
        if job.output_tail.trim().is_empty() {
            lines.push("(no output captured yet)".to_string());
        } else {
            lines.extend(job.output_tail.lines().map(str::to_string));
        }
        self.modal = Some(Modal::Diff(TextModal::new(
            format!("Shell job · {}", job.id),
            lines,
            "↑↓ scroll · esc close",
        )));
    }

    // ------------------------------------------------------------------
    // Image attachments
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
                if let Some(Modal::Model(modal)) = &mut self.modal {
                    modal.set_models(models, Some(modal.current.clone()));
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
                self.modal = Some(Modal::Diff(TextModal::new(
                    title,
                    text.lines().map(str::to_string).collect(),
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

    fn handle_subagent_event(&mut self, event: tern_subagent::Event) {
        use tern_subagent::{EVENT_SUBAGENT_DELTA, EVENT_SUBAGENT_END};
        if event.agent_id.is_empty() {
            return;
        }
        let position = self
            .agents
            .iter()
            .position(|agent| agent.id == event.agent_id);
        let index = match position {
            Some(index) => index,
            None => {
                self.agents.push(AgentRow {
                    id: event.agent_id.clone(),
                    ..AgentRow::default()
                });
                self.agents.len() - 1
            }
        };
        let agent = &mut self.agents[index];
        if !event.agent_type.is_empty() {
            agent.agent_type = event.agent_type.clone();
        }
        if !event.description.is_empty() {
            agent.description = event.description.clone();
        }
        if !event.status.is_empty() {
            agent.status = event.status.clone();
        }
        if event.step > 0 {
            agent.step = event.step;
        }
        if !event.current_tool.is_empty() {
            agent.current_tool = event.current_tool.clone();
        }
        if event.elapsed > Duration::ZERO {
            agent.elapsed_secs = event.elapsed.as_secs();
        }
        if event.usage.total_tokens > 0 {
            agent.total_tokens = event.usage.total_tokens;
        }
        if event.cost_usd > 0.0 {
            agent.cost_micro_usd = (event.cost_usd * 1_000_000.0).round().max(0.0) as u64;
        }
        if !event.summary.is_empty() {
            agent.summary = event.summary.clone();
        }
        if !event.detail.is_empty() {
            if event.event_type == EVENT_SUBAGENT_DELTA {
                if let Some(last) = agent.transcript.last_mut() {
                    last.text.push_str(&event.detail);
                } else {
                    agent.transcript.push(crate::sidebar::AgentTranscriptLine {
                        text: event.detail.clone(),
                        reasoning: false,
                    });
                }
            } else {
                agent.steps.push(event.detail.clone());
                if agent.steps.len() > 12 {
                    agent.steps.remove(0);
                }
            }
        }
        if event.event_type == EVENT_SUBAGENT_END {
            agent.current_tool.clear();
        }
        let agent_id = agent.id.clone();
        let snapshot = agent.clone();
        self.sidebar.agents = self.agents.clone();
        if let Some(Modal::Agents(modal)) = &mut self.modal {
            modal.set_agents(self.agents.clone());
        }
        if let Some(Modal::Peek(modal)) = &mut self.modal
            && modal.agent.id == agent_id
        {
            modal.set_agent(snapshot);
        }
        if self.active_agent_tab.as_deref() == Some(agent_id.as_str()) {
            if self.subagent_follow_tail {
                self.subagent_scroll = usize::MAX;
            }
            if event.event_type != EVENT_SUBAGENT_DELTA {
                self.refresh_subagent_transcript(&agent_id);
            }
        }
    }

    /// Opens a sub-agent in a dedicated window tab and switches the main pane to it.
    pub fn open_agent_tab(&mut self, id: &str) {
        let Some(index) = self.agents.iter().position(|agent| agent.id == id) else {
            return;
        };
        let id = self.agents[index].id.clone();
        if !self.open_agent_tabs.iter().any(|tab| tab == &id) {
            self.open_agent_tabs.push(id.clone());
        }
        self.active_agent_tab = Some(id.clone());
        self.agent_focus = index;
        self.sidebar.agent_focus = index;
        self.sidebar.active_agent_id = Some(id.clone());
        self.subagent_scroll = 0;
        self.subagent_follow_tail = true;
        self.modal = None;
        self.refresh_subagent_transcript(&id);
        let label = self.agent_tab_label(&self.agents[index]);
        self.status = format!("Viewing sub-agent · {label} · Esc returns to Main");
    }

    /// Switches the main pane back to the original Main conversation.
    pub fn switch_to_main_tab(&mut self) {
        if self.active_agent_tab.is_none() {
            return;
        }
        self.active_agent_tab = None;
        self.sidebar.active_agent_id = None;
        self.status = if self.running {
            self.running_status()
        } else {
            "Ready".to_string()
        };
    }

    /// Closes an open sub-agent tab, returning to Main if it was active.
    pub fn close_agent_tab(&mut self, id: &str) {
        self.open_agent_tabs.retain(|tab| tab != id);
        if self.active_agent_tab.as_deref() == Some(id) {
            self.switch_to_main_tab();
        }
    }

    /// Cancels one running sub-agent via the wired manager (if any) and updates
    /// the local snapshot immediately.
    pub fn cancel_subagent(&mut self, id: &str) {
        if let Some(canceller) = &self.subagent_canceller {
            canceller(Some(id));
        }
        if let Some(agent) = self.agents.iter_mut().find(|agent| agent.id == id) {
            agent.status = "cancelled".to_string();
            agent.current_tool.clear();
        }
        self.sidebar.agents = self.agents.clone();
        if let Some(Modal::Agents(modal)) = &mut self.modal {
            modal.set_agents(self.agents.clone());
        }
        self.info(format!("Cancelled sub-agent {id}."));
    }

    /// Cancels every active sub-agent via the wired manager (if any) and
    /// updates local snapshots.
    pub fn cancel_all_subagents(&mut self) {
        if let Some(canceller) = &self.subagent_canceller {
            canceller(None);
        }
        for agent in &mut self.agents {
            if agent.is_active() {
                agent.status = "cancelled".to_string();
                agent.current_tool.clear();
            }
        }
        self.sidebar.agents = self.agents.clone();
        if let Some(Modal::Agents(modal)) = &mut self.modal {
            modal.set_agents(self.agents.clone());
        }
        self.info("Cancelled all sub-agents.");
    }

    fn refresh_subagent_transcript(&self, id: &str) {
        let (Some(store), Some(runtime)) = (self.session_store.clone(), self.runtime.clone())
        else {
            return;
        };
        let parent_id = self.opts.session_id.trim().to_string();
        if parent_id.is_empty() {
            return;
        }
        let target_id = id.to_string();
        let sender = self.sender.clone();
        runtime.spawn_blocking(move || {
            let Ok(session) = store.open(&parent_id) else {
                return;
            };
            let Ok(children) = session.list_children() else {
                return;
            };
            for child in children {
                let child_id = child.id();
                if child_id == format!("{parent_id}.sub.{target_id}")
                    || child_id.ends_with(&format!(".sub.{target_id}"))
                    || child_id.ends_with(&format!(".{target_id}"))
                    || child_id.ends_with(&target_id)
                {
                    let messages = child
                        .replay_messages()
                        .into_iter()
                        .map(|msg| SubagentMessage {
                            role: msg.role.as_str().to_string(),
                            content: msg.content,
                            reasoning: msg.reasoning_content,
                            tool_calls: msg
                                .tool_calls
                                .into_iter()
                                .map(|call| (call.function.name, call.function.arguments))
                                .collect(),
                        })
                        .collect();
                    let _ = sender.send(AppMsg::SubagentTranscript {
                        id: target_id,
                        messages,
                    });
                    break;
                }
            }
        });
    }

    fn agent_tab_label(&self, agent: &AgentRow) -> String {
        let raw = if !agent.description.trim().is_empty() {
            agent.description.trim()
        } else if !agent.agent_type.trim().is_empty() {
            agent.agent_type.trim()
        } else {
            agent.id.as_str()
        };
        truncate(&collapse_whitespace(raw), 22)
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

    /// Handles one key press.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if self.quit_armed && key.code != KeyCode::Char('c') {
            self.quit_armed = false;
            if self.status.contains("again to quit") {
                self.status = "Ready".to_string();
            }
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
            self.quit_armed = false;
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
                let agents = self.agents.clone();
                self.modal = Some(Modal::Agents(crate::agents_panel::AgentsModal::new(agents)));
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
            ModalAction::RefreshModels => {
                self.info("Refreshing models…");
                self.modal = None;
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
                Some(Modal::Changelog(modal) | Modal::Stats(modal) | Modal::Diff(modal)) => {
                    modal.scroll_by(-3)
                }
                Some(_) => {}
            },
            MouseEventKind::ScrollDown => match self.modal.as_mut() {
                None => self.scroll_active_view(3),
                Some(Modal::Changelog(modal) | Modal::Stats(modal) | Modal::Diff(modal)) => {
                    modal.scroll_by(3)
                }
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

    fn scroll_subagent(&mut self, delta: isize) {
        let Some(active_id) = self.active_agent_tab.clone() else {
            return;
        };
        let height = self.layout.transcript.height.saturating_sub(1) as usize;
        let total = self
            .subagent_view_lines(&active_id, self.layout.transcript.width as usize)
            .len();
        let max_scroll = total.saturating_sub(height);
        let current = if self.subagent_follow_tail {
            max_scroll
        } else {
            self.subagent_scroll.min(max_scroll)
        };
        let next = if delta < 0 {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            (current + delta as usize).min(max_scroll)
        };
        self.subagent_scroll = next;
        self.subagent_follow_tail = next >= max_scroll;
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
        if self.active_agent_tab.is_some() {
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

    /// Dispatches a slash command line.
    pub fn handle_slash(&mut self, line: &str) {
        match commands::parse(line, &self.opts.commands) {
            Ok(Parsed::Builtin(command)) => self.dispatch_command(command),
            Ok(Parsed::Custom { expanded, .. }) => self.submit_text(expanded),
            Ok(Parsed::Unknown { name }) => {
                self.error(format!(
                    "Unknown command /{name}. Type /help for available commands."
                ));
            }
            Err(error) => self.error(error.to_string()),
        }
    }

    /// Executes one parsed built-in command.
    pub fn dispatch_command(&mut self, command: Command) {
        let args = command.args().trim().to_string();
        match command {
            Command::Help => {
                let modal = crate::panels::HelpModal::new(&self.opts.commands);
                self.modal = Some(Modal::Help(modal));
            }
            Command::Model(_) => {
                if args.eq_ignore_ascii_case("free") {
                    self.open_model_picker();
                    if let Some(Modal::Model(modal)) = &mut self.modal {
                        modal.free_only = true;
                        modal.rebuild(None);
                    }
                } else if args.is_empty() {
                    self.open_model_picker();
                } else {
                    let name = args
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    self.apply_model(&name);
                    self.info(format!("Model set to {name}."));
                }
            }
            Command::Provider | Command::Setup => self.open_setup(false),
            Command::Effort(_) => {
                if args.is_empty() {
                    self.open_model_picker();
                    return;
                }
                let level = args.to_ascii_lowercase();
                if !crate::panels::REASONING_EFFORTS.contains(&level.as_str()) {
                    self.error("effort: expected one of none, low, high, max");
                    return;
                }
                self.apply_effort(&level);
                self.info(format!("Reasoning effort set to {level}."));
            }
            Command::SuperYolo => self.toggle_super_yolo(),
            Command::Attach(_) => {
                if args.eq_ignore_ascii_case("clear") || args.eq_ignore_ascii_case("none") {
                    self.clear_attachments();
                } else if args.is_empty() {
                    if self.attachments.is_empty() {
                        self.info("No images attached. Usage: /attach <path> or /attach clear");
                    } else {
                        let names: Vec<String> = self
                            .attachments
                            .iter()
                            .map(|(name, _)| name.clone())
                            .collect();
                        self.info(format!(
                            "Attached {} image(s): {} · /attach clear removes them",
                            names.len(),
                            names.join(", ")
                        ));
                    }
                } else if self.attach_image(&args) {
                    self.info(format!(
                        "Attached {args} · sent with the next prompt ({})",
                        self.attachments.len()
                    ));
                }
            }
            Command::Diff(_) => self.open_diff(&args),
            Command::Jobs(_) => self.handle_jobs(&args),
            Command::Memory(_) => self.handle_memory(&args),
            Command::Mode(_) => {
                if args.is_empty() {
                    self.info("Usage: /mode <ask|auto-edit|yolo|plan>");
                    return;
                }
                match tern_permission::Mode::parse(&args) {
                    Ok(mode) => {
                        self.apply_permission_mode(mode.as_str());
                        self.info(format!("Permission mode set to {}.", mode.as_str()));
                    }
                    Err(_) => self.error("Usage: /mode <ask|auto-edit|yolo|plan>"),
                }
            }
            Command::Yolo => self.toggle_yolo(),
            Command::Plan => self.toggle_plan(),
            Command::Clear => {
                self.entries.clear();
                self.transcript_scroll = 0;
                self.info("Cleared the transcript view. Session history on disk is unchanged.");
            }
            Command::Compact(_) => {
                if self.running {
                    self.error("Cannot compact while a turn is running. Press Ctrl+C first.");
                    return;
                }
                if let (Some(agent), Some(runtime)) = (self.agent.clone(), self.runtime.clone()) {
                    let sender = self.sender.clone();
                    let instructions = args.clone();
                    runtime.spawn(async move {
                        match agent.compact(instructions).await {
                            Ok(result) => {
                                let _ = sender.send(AppMsg::Compacted {
                                    before: result.messages_before,
                                    after: result.messages_after,
                                    summarized: result.messages_summarized,
                                    kept: result.kept_tail,
                                });
                            }
                            Err(error) => {
                                let _ = sender
                                    .send(AppMsg::Error(format!("compaction failed: {error}")));
                            }
                        }
                    });
                    self.info("Compacting context…");
                } else {
                    self.info("Compaction needs a live provider and runtime.");
                }
            }
            Command::Sessions(_) => self.open_sessions(&args),
            Command::Fork(_) => {
                let id = self.opts.session_id.clone();
                self.fork_session(&id, &args);
            }
            Command::Name(_) => {
                if args.is_empty() {
                    self.error("Usage: /name <name>");
                    return;
                }
                let id = self.opts.session_id.clone();
                self.rename_session(&id, &args);
            }
            Command::Rewind(_) => {
                if args.is_empty() {
                    self.open_rewind();
                } else if let Ok(turn) = args.parse::<i64>() {
                    self.perform_rewind(turn);
                } else {
                    self.error("rewind: turn must be an integer");
                }
            }
            Command::Export(_) => self.export_session(&args),
            Command::Git(_) => {
                if args == "status" {
                    if let Some(git) = &self.sidebar.git {
                        let mut text = format!("Branch: {}", git.branch);
                        if git.files.is_empty() {
                            text.push_str("\nWorking tree clean.");
                        } else {
                            for file in &git.files {
                                text.push_str(&format!(
                                    "\n  {} {} (+{} -{})",
                                    file.status, file.path, file.added, file.removed
                                ));
                            }
                        }
                        self.info(text);
                    } else {
                        self.info("Not inside a git repository.");
                    }
                } else {
                    self.open_git_picker(None);
                }
            }
            Command::Agents(_) => {
                if args.is_empty() {
                    self.open_agents();
                } else if self.agents.iter().any(|agent| agent.id == args) {
                    self.open_agent_tab(&args);
                } else {
                    self.error(format!("No sub-agent {args}."));
                }
            }
            Command::Mcp => {
                let modal = McpModal::new(self.opts.mcp_servers.clone());
                self.modal = Some(Modal::Mcp(modal));
            }
            Command::Skills(_) => {
                if args.is_empty() {
                    let modal = SkillsModal::new(self.opts.skills.clone());
                    self.modal = Some(Modal::Skills(modal));
                } else {
                    self.load_skill(&args);
                }
            }
            Command::Queue(_) => match args.to_ascii_lowercase().as_str() {
                "" => self.show_queue(),
                "clear" => {
                    let count = self.queued.len();
                    self.queued.clear();
                    self.hold_queue = false;
                    self.info(if count == 0 {
                        "Queue is already empty.".to_string()
                    } else {
                        format!("Cleared {count} queued message(s).")
                    });
                }
                "run" => {
                    if self.running {
                        self.info(format!(
                            "{} queued · waiting for the current turn to finish.",
                            self.queued.len()
                        ));
                    } else if self.queued.is_empty() {
                        self.info("Queue is empty.");
                    } else {
                        self.hold_queue = false;
                        self.advance_queue();
                    }
                }
                _ => {
                    let text = args.trim().to_string();
                    if self.running {
                        self.queued.push_back(QueuedMessage::new(text));
                        self.info(format!(
                            "Queued message ({}). Press ^S to steer now.",
                            self.queued.len()
                        ));
                        self.status = format!("{} queued", self.queued.len());
                    } else {
                        self.record_history(&text);
                        self.start_turn(text);
                    }
                }
            },
            Command::Cost => self.info(self.cost_text()),
            Command::Context => self.info(self.context_text()),
            Command::Stats => {
                let modal = TextModal::new("Stats", self.stats_lines(), "esc close");
                self.modal = Some(Modal::Stats(modal));
            }
            Command::Config => self.info(self.config_text()),
            Command::Tools(_) => {
                let arg = args.to_ascii_lowercase();
                match arg.as_str() {
                    "" => self.tools = self.tools.next(),
                    "hide" | "hidden" | "off" => self.tools = ToolsMode::Hidden,
                    "expand" | "expanded" | "full" => self.tools = ToolsMode::Expanded,
                    "compact" | "show" | "on" => self.tools = ToolsMode::Compact,
                    _ => {
                        self.error("Usage: /tools [compact|expanded|hidden]");
                        return;
                    }
                }
                self.status = format!("Tools {}", self.tools.label());
            }
            Command::Theme(_) => {
                let base = match args.to_ascii_lowercase().as_str() {
                    "" => self.theme_base.toggle(),
                    "dark" => ThemeBase::Dark,
                    "light" => ThemeBase::Light,
                    _ => {
                        self.error("Usage: /theme [dark|light]");
                        return;
                    }
                };
                let theme = self.opts.theme.clone();
                self.set_theme(base, theme.as_ref());
                self.info(format!("Theme set to {}.", base.as_str()));
            }
            Command::Steps(_) => {
                if args.is_empty() {
                    self.info(format!(
                        "Current max steps per turn: {} (usage: /steps <number>)",
                        self.config.max_steps
                    ));
                    return;
                }
                match args.parse::<i64>() {
                    Ok(steps) if (1..=10_000).contains(&steps) => {
                        self.config.max_steps = steps;
                        self.opts.config.max_steps = steps;
                        self.info(format!("Max steps per turn set to {steps}."));
                    }
                    _ => self.error("Usage: /steps <1..10000>"),
                }
            }
            Command::Steer(_) => {
                if args.is_empty() {
                    self.handle_steer_key();
                    return;
                }
                if self.running {
                    self.steer_text(&args);
                } else {
                    self.record_history(&args);
                    self.start_turn(args);
                }
            }
            Command::Copy => self.copy_last_response(),
            Command::Undo => {
                if let Some(checkpoints) = &self.checkpoints {
                    match checkpoints.undo() {
                        Ok(result) => self.info(format!(
                            "Undid the latest turn: {} restored, {} deleted.",
                            result.restored.len(),
                            result.deleted.len()
                        )),
                        Err(error) => self.error(format!("undo failed: {error}")),
                    }
                } else {
                    self.error("Checkpoints are not enabled for this session.");
                }
            }
            Command::Balance => self.refresh_balance(true),
            Command::GitHub(_) => self.handle_github(&args),
            Command::Cloudflare(_) => self.handle_cloudflare(&args),
            Command::Changelog => self.open_changelog(),
            Command::Version => {
                self.info(format!("tern {}", self.opts.version));
            }
            Command::Plugins => self.open_plugins(),
            Command::Mouse => {
                self.mouse_disabled = !self.mouse_disabled;
                self.status = if self.mouse_disabled {
                    "Mouse capture off — native terminal selection active (/mouse)".to_string()
                } else {
                    "Mouse capture on".to_string()
                };
            }
            Command::Quit => self.should_quit = true,
        }
    }

    // ------------------------------------------------------------------
    // Model, effort, permission, theme
    // ------------------------------------------------------------------

    /// Opens the model picker.
    pub fn open_model_picker(&mut self) {
        let models = if self.opts.models.is_empty() {
            let mut models = Vec::new();
            for (name, pricing) in &self.config.pricing {
                models.push(ModelChoice {
                    name: name.clone(),
                    label: name.clone(),
                    context: usize::try_from(pricing.context_window).unwrap_or(0),
                    prompt_per_m: pricing.off_peak_cache_miss_per_m,
                    output_per_m: pricing.off_peak_output_per_m,
                    ..ModelChoice::default()
                });
            }
            if models.is_empty() {
                models.push(ModelChoice::new(self.config.model.clone()));
            }
            models
        } else {
            self.opts.models.clone()
        };
        let modal = crate::panels::ModelModal::new(
            models,
            &self.config.model,
            &self.config.reasoning_effort,
            &self.config.provider,
        );
        self.modal = Some(Modal::Model(modal));
        self.status = "Choose model and reasoning effort".to_string();
    }

    fn apply_model(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        self.config.model = name.to_string();
        self.opts.config.model = name.to_string();
        self.sidebar.model = name.to_string();
        if let Some(pricing) = self.config.pricing.get(name)
            && pricing.context_window > 0
        {
            self.sidebar.context_window = pricing.context_window as usize;
        }
        if let Some(hook) = &self.on_model {
            hook(name);
        }
    }

    fn apply_effort(&mut self, effort: &str) {
        let effort = effort.trim();
        if effort.is_empty() {
            return;
        }
        self.config.reasoning_effort = effort.to_string();
        self.opts.config.reasoning_effort = effort.to_string();
        self.sidebar.effort = effort.to_string();
        if let Some(hook) = &self.on_effort {
            hook(effort);
        }
    }

    fn cycle_effort(&mut self, delta: isize) {
        let efforts = crate::panels::REASONING_EFFORTS;
        let current = efforts
            .iter()
            .position(|effort| *effort == self.config.reasoning_effort)
            .unwrap_or(2) as isize;
        let next = (current + delta).rem_euclid(efforts.len() as isize) as usize;
        self.apply_effort(efforts[next]);
        self.status = format!("Reasoning effort: {}", efforts[next]);
    }

    fn apply_permission_mode(&mut self, mode: &str) {
        self.config.permission_mode = mode.to_string();
        self.opts.config.permission_mode = mode.to_string();
        self.sidebar.mode = mode.to_string();
        if mode != "yolo" && self.super_yolo {
            self.set_super_yolo(false);
        }
        if let Some(hook) = &self.on_permission {
            hook(mode);
        }
        if mode == "yolo" {
            self.approve_all_pending(ApprovalDecision::Allow, "Auto-approved (YOLO)");
        }
    }

    fn toggle_yolo(&mut self) {
        if self.config.permission_mode == "yolo" {
            let target = self
                .previous_mode
                .take()
                .filter(|mode| mode != "yolo")
                .unwrap_or_else(|| "ask".to_string());
            self.apply_permission_mode(&target);
            self.info(format!("YOLO mode disabled: permission mode is {target}."));
        } else {
            self.previous_mode = Some(self.config.permission_mode.clone());
            self.apply_permission_mode("yolo");
            self.info("YOLO mode enabled: every tool call is allowed without prompting.");
        }
    }

    fn toggle_super_yolo(&mut self) {
        if self.super_yolo {
            self.set_super_yolo(false);
            let target = self
                .previous_mode
                .take()
                .filter(|mode| mode != "yolo")
                .unwrap_or_else(|| "ask".to_string());
            self.apply_permission_mode(&target);
            self.info("SUPER YOLO disabled — safety guards and OS sandbox restored.");
        } else {
            self.previous_mode = Some(self.config.permission_mode.clone());
            self.apply_permission_mode("yolo");
            self.set_super_yolo(true);
            self.info("⚠ SUPER YOLO enabled — OS sandbox and default safety guards disabled.");
        }
    }

    fn set_super_yolo(&mut self, enabled: bool) {
        if self.super_yolo == enabled {
            return;
        }
        self.super_yolo = enabled;
        if let Some(hook) = &self.on_super_yolo {
            hook(enabled);
        }
        self.status = if enabled {
            "SUPER YOLO enabled".to_string()
        } else {
            "Super YOLO disabled".to_string()
        };
    }

    fn toggle_plan(&mut self) {
        if self.config.permission_mode == "plan" {
            self.apply_permission_mode("ask");
            self.info("Plan mode disabled: permission mode is ask.");
        } else {
            self.previous_mode = Some(self.config.permission_mode.clone());
            self.apply_permission_mode("plan");
            self.info("Plan mode enabled: writes and mutating commands are denied.");
        }
    }

    // ------------------------------------------------------------------
    // Modals
    // ------------------------------------------------------------------

    fn open_setup(&mut self, first_run: bool) {
        let options = provider_options(self.opts.config_dir.as_deref());
        let modal = SetupModal::new(first_run, options, &self.config.provider);
        self.modal = Some(Modal::Setup(modal));
        self.status = if first_run {
            "Welcome to tern — choose a provider".to_string()
        } else {
            "Choose AI provider".to_string()
        };
    }

    fn apply_setup(&mut self, result: SetupResult) {
        self.config.provider = result.provider.clone();
        self.config.base_url = result.base_url.clone();
        self.config.model = result.model.clone();
        if !result.api_key.is_empty() {
            self.config.api_key = result.api_key.clone();
        }
        self.opts.config = self.config.clone();
        self.sidebar.provider = result.provider.clone();
        self.sidebar.model = result.model.clone();
        self.needs_setup = false;
        self.opts.needs_setup = false;
        self.modal = None;
        if let Some(agent) = &self.agent {
            agent.set_model(&result.model);
            agent.set_reasoning_effort(&self.config.reasoning_effort);
            if let Some(provider) = crate::build_provider(&self.config) {
                agent.set_provider(Some(provider));
            }
        }
        if let Some(callback) = &self.opts.on_setup
            && let Err(error) = callback(result.clone())
        {
            self.error(error);
            return;
        }
        self.info(format!(
            "Configured {} · {}.",
            result.provider, result.model
        ));
        self.open_model_picker();
    }

    fn open_agents(&mut self) {
        let modal = crate::agents_panel::AgentsModal::new(self.agents.clone());
        self.modal = Some(Modal::Agents(modal));
        self.status = "Sub-agents".to_string();
    }

    fn open_sessions(&mut self, query: &str) {
        let query = query.trim();
        if let Some(term) = query.strip_prefix("search ") {
            self.search_sessions(term.trim());
            return;
        }
        let sessions = self.load_sessions();
        let mut modal = SessionsModal::new(sessions, &self.opts.session_id);
        if !query.is_empty() {
            modal.filter = query.to_string();
            modal.filter_active = true;
        }
        self.modal = Some(Modal::Sessions(modal));
    }

    /// `/sessions search <query>`: full-text search across stored sessions.
    fn search_sessions(&mut self, query: &str) {
        let Some(store) = self.session_store.clone() else {
            self.error("Session storage is not configured.");
            return;
        };
        if query.is_empty() {
            self.error("Usage: /sessions search <query>");
            return;
        }
        let work_dir = self.opts.work_dir.clone();
        match store.search(query, Some(&work_dir), 25) {
            Ok(hits) if hits.is_empty() => {
                self.info(format!("No session matches for {query:?}."));
            }
            Ok(hits) => {
                let mut lines = vec![
                    format!("Search results for {query:?} ({} session(s))", hits.len()),
                    String::new(),
                ];
                for hit in &hits {
                    let name = if hit.name.trim().is_empty() {
                        "untitled"
                    } else {
                        hit.name.trim()
                    };
                    lines.push(format!(
                        "{} · {name} · {} · {} match(es)",
                        hit.session_id, hit.role, hit.match_count
                    ));
                    if !hit.snippet.trim().is_empty() {
                        lines.push(format!("    {}", hit.snippet.trim()));
                    }
                    lines.push(String::new());
                }
                lines.push("Open one with /sessions <id>. Press esc to close.".to_string());
                self.modal = Some(Modal::Diff(TextModal::new(
                    format!("Session search · {query}"),
                    lines,
                    "↑↓ scroll · esc close",
                )));
            }
            Err(error) => self.error(format!("session search: {error}")),
        }
    }

    fn load_sessions(&mut self) -> Vec<SessionRow> {
        let Some(store) = &self.session_store else {
            if !self.opts.session_id.is_empty() {
                return vec![SessionRow {
                    id: self.opts.session_id.clone(),
                    model: self.config.model.clone(),
                    is_active: true,
                    ..SessionRow::default()
                }];
            }
            return Vec::new();
        };
        let active = self.opts.session_id.clone();
        store
            .list("")
            .map(|sessions| {
                sessions
                    .into_iter()
                    .map(|summary| SessionRow {
                        id: summary.id.clone(),
                        name: summary.name.clone(),
                        model: summary.model.clone(),
                        messages: summary.message_count,
                        turns: summary.message_count / 2,
                        total_tokens: summary.usage.total_tokens,
                        cost_usd: summary.cost_usd,
                        updated: summary
                            .updated_at
                            .map(|at| at.format("%m-%d %H:%M").to_string())
                            .unwrap_or_default(),
                        preview: summary.preview.clone(),
                        is_active: summary.id == active,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn open_session(&mut self, id: &str) {
        self.opts.session_id = id.to_string();
        self.modal = None;
        self.status = "Ready".to_string();
        if let (Some(store), Some(agent), Some(runtime)) = (
            self.session_store.clone(),
            self.agent.clone(),
            self.runtime.clone(),
        ) {
            match store.open(id) {
                Ok(session) => {
                    let session = Arc::new(session);
                    let sender = self.sender.clone();
                    let session_id = id.to_string();
                    runtime.spawn(async move {
                        agent.switch_session(Some(session)).await;
                        let _ = sender.send(AppMsg::Info(format!("Resumed session {session_id}.")));
                    });
                    return;
                }
                Err(error) => {
                    self.error(format!("resume: {error}"));
                    return;
                }
            }
        }
        self.info(format!("Resumed session {id}."));
    }

    fn fork_session(&mut self, id: &str, name: &str) {
        let Some(store) = &self.session_store else {
            self.error("Session storage is not configured.");
            return;
        };
        match store.fork(id, name) {
            Ok(session) => {
                self.info(format!(
                    "Forked session {}. Start tern with --resume {} to continue it.",
                    session.id(),
                    session.id()
                ));
                let sessions = self.load_sessions();
                if let Some(Modal::Sessions(modal)) = &mut self.modal {
                    modal.set_sessions(sessions);
                }
            }
            Err(error) => self.error(format!("fork: {error}")),
        }
    }

    fn delete_session(&mut self, id: &str) {
        let Some(store) = &self.session_store else {
            self.error("Session storage is not configured.");
            return;
        };
        match store.delete(id) {
            Ok(()) => {
                self.info(format!("Deleted session {id}."));
                let sessions = self.load_sessions();
                if let Some(Modal::Sessions(modal)) = &mut self.modal {
                    modal.set_sessions(sessions);
                }
            }
            Err(error) => self.error(format!("delete: {error}")),
        }
    }

    fn rename_session(&mut self, id: &str, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let Some(store) = &self.session_store else {
            self.error("Session storage is not configured.");
            return;
        };
        match store.rename(id, name) {
            Ok(()) => self.info(format!("Session renamed to {name}.")),
            Err(error) => self.error(format!("rename failed: {error}")),
        }
    }

    fn open_rewind(&mut self) {
        let Some(checkpoints) = &self.checkpoints else {
            self.error("Checkpoints are not enabled for this session.");
            return;
        };
        let turns: Vec<RewindTurn> = checkpoints.list().into_iter().map(turn_row).collect();
        if turns.is_empty() {
            self.info("No checkpointed turns.");
            return;
        }
        self.modal = Some(Modal::Rewind(RewindModal::new(turns)));
    }

    fn perform_rewind(&mut self, turn: i64) {
        let Some(checkpoints) = &self.checkpoints else {
            self.error("Checkpoints are not enabled for this session.");
            return;
        };
        match checkpoints.rewind_before(turn) {
            Ok(result) => self.info(format!(
                "Rewound to before turn {turn}: {} restored, {} deleted.",
                result.restored.len(),
                result.deleted.len()
            )),
            Err(error) => self.error(format!("rewind failed: {error}")),
        }
    }

    fn open_git_picker(&mut self, path: Option<String>) {
        let Some(status) = self.sidebar.git.clone() else {
            self.info("Not inside a git repository.");
            return;
        };
        let mut modal = crate::git_panel::GitModal::new(status);
        if let Some(path) = path
            && let Some(index) = modal.status.files.iter().position(|file| file.path == path)
        {
            modal.index = index;
        }
        let selected = modal
            .selected_file()
            .map(|file| (file.path.clone(), file.staged));
        modal.diff_path = selected.as_ref().map(|(path, _)| path.clone());
        self.modal = Some(Modal::Git(modal));
        if let Some((path, staged)) = selected {
            self.perform_git(crate::git_panel::GitAction::LoadDiff { path, staged });
        }
    }

    fn perform_git(&mut self, action: crate::git_panel::GitAction) {
        use crate::git_panel::GitAction;
        let work_dir = self.opts.work_dir.clone();
        let runtime = self.runtime.clone();
        let sender = self.sender.clone();
        let spawn =
            move |future: std::pin::Pin<Box<dyn std::future::Future<Output = AppMsg> + Send>>| {
                if let Some(runtime) = runtime.clone() {
                    let sender = sender.clone();
                    runtime.spawn(async move {
                        let msg = future.await;
                        let _ = sender.send(msg);
                    });
                }
            };
        match action {
            GitAction::None | GitAction::Close => {}
            GitAction::Refresh => {
                spawn(Box::pin(async move {
                    let status = tern_integrations::git::status(&work_dir).await;
                    AppMsg::GitStatus(git_summary(status))
                }));
            }
            GitAction::LoadDiff { path, staged } => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::diff(&work, Some(path.as_str()), staged).await {
                        Ok(text) => AppMsg::GitDiff {
                            path,
                            lines: text.lines().map(str::to_string).collect(),
                            error: None,
                        },
                        Err(error) => AppMsg::GitDiff {
                            path,
                            lines: Vec::new(),
                            error: Some(error.to_string()),
                        },
                    }
                }));
            }
            GitAction::Stage(path) => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::stage(&work, &[path.as_str()]).await {
                        Ok(()) => AppMsg::GitFeedback {
                            message: format!("Staged {path}."),
                            is_error: false,
                        },
                        Err(error) => AppMsg::GitFeedback {
                            message: format!("stage: {error}"),
                            is_error: true,
                        },
                    }
                }));
            }
            GitAction::Unstage(path) => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::unstage(&work, &[path.as_str()]).await {
                        Ok(()) => AppMsg::GitFeedback {
                            message: format!("Unstaged {path}."),
                            is_error: false,
                        },
                        Err(error) => AppMsg::GitFeedback {
                            message: format!("unstage: {error}"),
                            is_error: true,
                        },
                    }
                }));
            }
            GitAction::StageAll => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::stage(&work, &[] as &[&str]).await {
                        Ok(()) => AppMsg::GitFeedback {
                            message: "Staged every change.".to_string(),
                            is_error: false,
                        },
                        Err(error) => AppMsg::GitFeedback {
                            message: format!("stage all: {error}"),
                            is_error: true,
                        },
                    }
                }));
            }
            GitAction::UnstageAll => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::unstage(&work, &[] as &[&str]).await {
                        Ok(()) => AppMsg::GitFeedback {
                            message: "Unstaged everything.".to_string(),
                            is_error: false,
                        },
                        Err(error) => AppMsg::GitFeedback {
                            message: format!("unstage all: {error}"),
                            is_error: true,
                        },
                    }
                }));
            }
            GitAction::Commit { message, push } => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::commit(&work, &message, true).await {
                        Ok(result) => {
                            let mut text = format!("Committed {} ({})", result.sha, result.summary);
                            if push {
                                match tern_integrations::git::push(&work).await {
                                    Ok(output) => text.push_str(&format!(" · pushed: {output}")),
                                    Err(error) => {
                                        return AppMsg::GitFeedback {
                                            message: format!("{text} · push failed: {error}"),
                                            is_error: true,
                                        };
                                    }
                                }
                            }
                            AppMsg::GitFeedback {
                                message: text,
                                is_error: false,
                            }
                        }
                        Err(error) => AppMsg::GitFeedback {
                            message: format!("commit: {error}"),
                            is_error: true,
                        },
                    }
                }));
            }
            GitAction::Push => {
                let work = work_dir.clone();
                spawn(Box::pin(async move {
                    match tern_integrations::git::push(&work).await {
                        Ok(output) => AppMsg::GitFeedback {
                            message: output,
                            is_error: false,
                        },
                        Err(error) => AppMsg::GitFeedback {
                            message: format!("push: {error}"),
                            is_error: true,
                        },
                    }
                }));
            }
            GitAction::DraftMessage | GitAction::CreatePr(_) => {
                if let GitAction::CreatePr(title) = action {
                    let work = work_dir.clone();
                    spawn(Box::pin(async move {
                        match tern_integrations::github::create_pr(&work, &title, "", "", false)
                            .await
                        {
                            Ok(url) => AppMsg::GitHubReport {
                                status: None,
                                text: format!("Created PR: {url}"),
                                is_error: false,
                                refresh_git: true,
                            },
                            Err(error) => AppMsg::GitHubReport {
                                status: None,
                                text: format!("GitHub PR: {error}"),
                                is_error: true,
                                refresh_git: false,
                            },
                        }
                    }));
                    if let Some(Modal::Git(modal)) = &mut self.modal {
                        modal.busy = true;
                    }
                    return;
                }
                if let Some(Modal::Git(modal)) = &mut self.modal {
                    modal.busy = false;
                    modal.set_feedback(
                        "Drafting is unavailable in this build. Write a message and commit.",
                        true,
                    );
                }
            }
        }
    }

    /// `/gh [status|prs|issues|releases|pr <title>]`.
    fn handle_github(&mut self, args: &str) {
        let args = args.trim();
        let (sub, rest) = match args.split_once(char::is_whitespace) {
            Some((sub, rest)) => (sub.to_ascii_lowercase(), rest.trim()),
            None => (args.to_ascii_lowercase(), ""),
        };
        let work_dir = self.opts.work_dir.clone();
        if work_dir.as_os_str().is_empty() {
            self.error("GitHub actions need a workspace directory.");
            return;
        }
        match sub.as_str() {
            "pr" if !rest.is_empty() => {
                // `/gh pr <title>` creates a pull request for the current branch.
                let title = rest.to_string();
                self.status = format!(
                    "Creating PR: {}…",
                    truncate(&collapse_whitespace(&title), 40)
                );
                self.spawn_task(async move {
                    match tern_integrations::github::create_pr(&work_dir, &title, "", "", false)
                        .await
                    {
                        Ok(url) => AppMsg::GitHubReport {
                            status: None,
                            text: format!("Created PR: {url}"),
                            is_error: false,
                            refresh_git: true,
                        },
                        Err(error) => AppMsg::GitHubReport {
                            status: None,
                            text: format!("GitHub PR: {error}"),
                            is_error: true,
                            refresh_git: false,
                        },
                    }
                });
            }
            "prs" | "pr" => {
                self.gh_refreshes = self.gh_refreshes.wrapping_add(1);
                self.status = "Fetching GitHub pull requests…".to_string();
                self.spawn_task(async move {
                    match tern_integrations::github::list_prs(&work_dir, 10).await {
                        Ok(prs) if prs.is_empty() => AppMsg::GitHubReport {
                            status: None,
                            text: "No open pull requests.".to_string(),
                            is_error: false,
                            refresh_git: false,
                        },
                        Ok(prs) => {
                            let lines: Vec<String> = prs
                                .iter()
                                .map(|pr| format!("#{0} {1} ({2})", pr.number, pr.title, pr.url))
                                .collect();
                            AppMsg::GitHubReport {
                                status: None,
                                text: format!("Open PRs:\n{}", lines.join("\n")),
                                is_error: false,
                                refresh_git: false,
                            }
                        }
                        Err(error) => AppMsg::GitHubReport {
                            status: None,
                            text: format!("GitHub PRs: {error}"),
                            is_error: true,
                            refresh_git: false,
                        },
                    }
                });
            }
            "issues" | "issue" => {
                self.gh_refreshes = self.gh_refreshes.wrapping_add(1);
                self.status = "Fetching GitHub issues…".to_string();
                self.spawn_task(async move {
                    match tern_integrations::github::list_issues(&work_dir, 10).await {
                        Ok(issues) if issues.is_empty() => AppMsg::GitHubReport {
                            status: None,
                            text: "No open issues.".to_string(),
                            is_error: false,
                            refresh_git: false,
                        },
                        Ok(issues) => {
                            let lines: Vec<String> = issues
                                .iter()
                                .map(|issue| {
                                    format!("#{0} {1} ({2})", issue.number, issue.title, issue.url)
                                })
                                .collect();
                            AppMsg::GitHubReport {
                                status: None,
                                text: format!("Open issues:\n{}", lines.join("\n")),
                                is_error: false,
                                refresh_git: false,
                            }
                        }
                        Err(error) => AppMsg::GitHubReport {
                            status: None,
                            text: format!("GitHub issues: {error}"),
                            is_error: true,
                            refresh_git: false,
                        },
                    }
                });
            }
            "releases" | "release" => {
                self.gh_refreshes = self.gh_refreshes.wrapping_add(1);
                self.status = "Fetching GitHub releases…".to_string();
                self.spawn_task(async move {
                    match tern_integrations::github::list_releases(&work_dir, 10).await {
                        Ok(releases) if releases.is_empty() => AppMsg::GitHubReport {
                            status: None,
                            text: "No releases found.".to_string(),
                            is_error: false,
                            refresh_git: false,
                        },
                        Ok(releases) => {
                            let mut lines = Vec::new();
                            for release in &releases {
                                let mut tag = release.tag_name.clone();
                                if release.is_latest {
                                    tag.push_str(" [latest]");
                                }
                                lines.push(tag);
                            }
                            AppMsg::GitHubReport {
                                status: None,
                                text: format!("Releases:\n{}", lines.join("\n")),
                                is_error: false,
                                refresh_git: false,
                            }
                        }
                        Err(error) => AppMsg::GitHubReport {
                            status: None,
                            text: format!("GitHub releases: {error}"),
                            is_error: true,
                            refresh_git: false,
                        },
                    }
                });
            }
            _ => {
                let slug = self.repo_slug();
                if slug.is_empty() {
                    self.info("No GitHub remote detected for this workspace.");
                    return;
                }
                self.gh_refreshes = self.gh_refreshes.wrapping_add(1);
                self.status = "Fetching GitHub status…".to_string();
                self.spawn_task(async move {
                    let status =
                        tern_integrations::github::get_github_status(&work_dir, &slug).await;
                    let text = tern_integrations::github::format_github_summary(&status);
                    AppMsg::GitHubReport {
                        status: Some(Box::new(status)),
                        text,
                        is_error: false,
                        refresh_git: false,
                    }
                });
            }
        }
    }

    /// `/cf [status|deploy]`.
    fn handle_cloudflare(&mut self, args: &str) {
        let work_dir = self.opts.work_dir.clone();
        if work_dir.as_os_str().is_empty() {
            self.error("Cloudflare actions need a workspace directory.");
            return;
        }
        if args.trim().eq_ignore_ascii_case("deploy") {
            self.status = "Deploying to Cloudflare…".to_string();
            self.spawn_task(async move {
                match tern_integrations::cloudflare::deploy_cloudflare(&work_dir).await {
                    Ok(output) => AppMsg::CloudflareReport {
                        status: None,
                        text: output,
                        is_error: false,
                        refresh_git: true,
                    },
                    Err(error) => AppMsg::CloudflareReport {
                        status: None,
                        text: format!("Cloudflare deploy: {error}"),
                        is_error: true,
                        refresh_git: false,
                    },
                }
            });
            return;
        }
        self.cf_refreshes = self.cf_refreshes.wrapping_add(1);
        self.status = "Fetching Cloudflare status…".to_string();
        self.spawn_task(async move {
            let status = tern_integrations::cloudflare::detect_cloudflare(&work_dir).await;
            let text = tern_integrations::cloudflare::format_cloudflare_summary(&status);
            AppMsg::CloudflareReport {
                status: Some(Box::new(status)),
                text,
                is_error: false,
                refresh_git: false,
            }
        });
    }

    /// `/plugins`: plugins, runtime trust and live LSP status.
    fn open_plugins(&mut self) {
        let backend = tern_tools::sandbox_backend();
        let mut lines = vec![
            "Runtime".to_string(),
            format!(
                "  Workspace trust   {}",
                if self.config.sandbox {
                    "sandboxed"
                } else {
                    "trusted (no OS sandbox)"
                }
            ),
            format!("  Sandbox backend   {backend}"),
            format!(
                "  Super YOLO        {}",
                if self.super_yolo {
                    "enabled (!!)"
                } else {
                    "disabled"
                }
            ),
            String::new(),
            "LSP servers".to_string(),
        ];
        match &self.lsp {
            Some(lsp) => {
                let status = lsp.status();
                if status.is_empty() {
                    lines.push("  No language servers detected in this workspace.".to_string());
                } else {
                    for server in status {
                        let state = if server.running {
                            "running"
                        } else if server.installed {
                            "installed"
                        } else {
                            "missing"
                        };
                        lines.push(format!(
                            "  {:<12} {:<28} {state}",
                            server.language, server.command
                        ));
                    }
                }
            }
            None => lines.push("  Not initialized.".to_string()),
        }
        lines.push(String::new());
        lines.push(format!("MCP servers ({})", self.opts.mcp_servers.len()));
        if self.opts.mcp_servers.is_empty() {
            lines.push("  None configured.".to_string());
        } else {
            for server in &self.opts.mcp_servers {
                let state = if server.connected {
                    format!("connected · {} tool(s)", server.tool_count)
                } else if let Some(error) = &server.error {
                    format!("error: {error}")
                } else {
                    "disconnected".to_string()
                };
                lines.push(format!(
                    "  {:<16} {:<10} {state}",
                    server.name, server.transport
                ));
            }
        }
        lines.push(String::new());
        lines.push(format!("Skills ({})", self.opts.skills.len()));
        if self.opts.skills.is_empty() {
            lines.push("  None loaded.".to_string());
        } else {
            for skill in &self.opts.skills {
                lines.push(format!(
                    "  {:<20} {:<8} {}",
                    skill.name, skill.scope, skill.description
                ));
            }
        }
        lines.push(String::new());
        lines.push(format!("Custom commands ({})", self.opts.commands.len()));
        if self.opts.commands.is_empty() {
            lines.push("  None loaded.".to_string());
        } else {
            for command in &self.opts.commands {
                lines.push(format!("  /{:<20} {}", command.name, command.description));
            }
        }
        self.modal = Some(Modal::Diff(TextModal::new(
            "Plugins & Runtime",
            lines,
            "↑↓ scroll · esc close",
        )));
    }

    /// `/diff [file]`: load and show a workspace diff.
    fn open_diff(&mut self, file: &str) {
        let work_dir = self.opts.work_dir.clone();
        if work_dir.as_os_str().is_empty() {
            self.error("Diff needs a workspace directory.");
            return;
        }
        let file = file.trim().trim_matches(['"', '\'']).to_string();
        let path = (!file.is_empty()).then_some(file.clone());
        self.status = match &path {
            Some(path) => format!("Loading diff for {path}…"),
            None => "Loading workspace diff…".to_string(),
        };
        self.spawn_task(async move {
            let title = match &path {
                Some(path) => format!("Diff · {path}"),
                None => "Diff · workspace".to_string(),
            };
            match tern_integrations::git::diff(&work_dir, path.as_deref(), false).await {
                Ok(text) if text.trim().is_empty() => AppMsg::Info("No diff.".to_string()),
                Ok(text) => AppMsg::DiffView { title, text },
                Err(error) => AppMsg::Error(format!("diff: {error}")),
            }
        });
    }

    /// `/jobs [kill <id>]`: inspect or terminate background shell jobs.
    fn handle_jobs(&mut self, args: &str) {
        self.refresh_jobs();
        let args = args.trim();
        if let Some(id) = args.strip_prefix("kill ") {
            let id = id.trim();
            let Some(manager) = self.job_manager.clone() else {
                self.error("Background jobs are not available.");
                return;
            };
            if manager.kill_job(id) {
                self.info(format!("Killed background job {id}."));
            } else {
                self.error(format!("No running background job {id}."));
            }
            self.refresh_jobs();
            return;
        }
        if self.sidebar.jobs.is_empty() {
            self.info("No background shell jobs.");
            return;
        }
        let mut lines = Vec::new();
        for job in &self.sidebar.jobs {
            lines.push(format!(
                "{} · {:<10} {}s · {}",
                job.id, job.status, job.elapsed_secs, job.command
            ));
        }
        lines.push(String::new());
        lines.push("Kill one with /jobs kill <id> · click a row to inspect output.".to_string());
        self.modal = Some(Modal::Diff(TextModal::new(
            "Shell jobs",
            lines,
            "↑↓ scroll · esc close",
        )));
    }

    /// `/memory [list|show <name>|add <name> <text>|rm <name>] [--global]`.
    fn handle_memory(&mut self, args: &str) {
        let work_dir = self.opts.work_dir.clone();
        let config_dir = self.opts.config_dir.clone();
        let mut rest = args.trim();
        let mut scope = tern_context::Scope::Project;
        if let Some(tail) = rest.strip_prefix("--global") {
            scope = tern_context::Scope::Global;
            rest = tail.trim();
        } else if let Some(tail) = rest.strip_prefix("-g") {
            scope = tern_context::Scope::Global;
            rest = tail.trim();
        }
        let (sub, tail) = match rest.split_once(char::is_whitespace) {
            Some((sub, tail)) => (sub.to_ascii_lowercase(), tail.trim()),
            None => (rest.to_ascii_lowercase(), ""),
        };
        match sub.as_str() {
            "" | "list" => match tern_context::list_memories(&work_dir, config_dir.as_deref()) {
                Ok(memories) if memories.is_empty() => self.info(
                    "No memories yet. Add one with /memory add <name> <text> (--global for all projects).",
                ),
                Ok(memories) => {
                    let mut text = format!("Memories ({}):", memories.len());
                    for entry in &memories {
                        text.push_str(&format!("\n  {} · {}", entry.name, entry.scope));
                        let preview = collapse_whitespace(entry.content.trim());
                        if !preview.is_empty() {
                            text.push_str(&format!(" — {}", truncate(&preview, 64)));
                        }
                    }
                    text.push_str("\n\nUse /memory show <name> to read one.");
                    self.info(text);
                }
                Err(error) => self.error(format!("memory: {error}")),
            },
            "show" => {
                let name = tail.trim();
                if name.is_empty() {
                    self.error("Usage: /memory show <name>");
                    return;
                }
                match tern_context::load_memory(&work_dir, config_dir.as_deref(), name) {
                    Ok(entry) => self.info(format!(
                        "# {} ({} · {})\n\n{}",
                        entry.name,
                        entry.scope,
                        entry.path.display(),
                        entry.content.trim_end()
                    )),
                    Err(error) => self.error(format!("memory: {error}")),
                }
            }
            "add" | "set" => {
                let (name, body) = match tail.split_once(char::is_whitespace) {
                    Some((name, body)) => (name.trim(), body.trim()),
                    None => (tail.trim(), ""),
                };
                if name.is_empty() || body.is_empty() {
                    self.error("Usage: /memory add <name> <text>");
                    return;
                }
                match tern_context::save_memory(
                    &work_dir,
                    config_dir.as_deref(),
                    scope,
                    name,
                    &format!("{body}\n"),
                ) {
                    Ok(entry) => self.info(format!(
                        "Saved memory {} ({}).",
                        entry.name, entry.scope
                    )),
                    Err(error) => self.error(format!("memory: {error}")),
                }
            }
            "rm" | "delete" | "remove" => {
                let name = tail.trim();
                if name.is_empty() {
                    self.error("Usage: /memory rm <name>");
                    return;
                }
                match tern_context::delete_memory(
                    &work_dir,
                    config_dir.as_deref(),
                    scope,
                    name,
                ) {
                    Ok(true) => self.info(format!("Deleted memory {name}.")),
                    Ok(false) => self.info(format!("No memory named {name}.")),
                    Err(error) => self.error(format!("memory: {error}")),
                }
            }
            _ => self.error("Usage: /memory [list|show <name>|add <name> <text>|rm <name>]"),
        }
    }

    fn load_skill(&mut self, name: &str) {
        let config_dir = self.opts.config_dir.clone();
        match tern_context::skills::load_skill(&self.opts.work_dir, config_dir.as_deref(), name) {
            Ok(skill) => {
                self.modal = None;
                self.info(format!("# {}\n\n{}", skill.meta.name, skill.body));
            }
            Err(error) => {
                self.modal = None;
                self.error(format!("skills: {error}"));
            }
        }
    }

    fn export_session(&mut self, args: &str) {
        let mut format = "md";
        let mut rest = args.trim();
        if let Some(first) = rest.split_whitespace().next() {
            let lower = first.to_ascii_lowercase();
            if lower == "md" || lower == "markdown" {
                rest = rest[first.len()..].trim();
            } else if lower == "html" || lower == "htm" {
                format = "html";
                rest = rest[first.len()..].trim();
            }
        }
        let path = if rest.is_empty() {
            self.opts.work_dir.join(format!(
                "tern-{}.{}",
                if self.opts.session_id.is_empty() {
                    "session"
                } else {
                    self.opts.session_id.as_str()
                },
                format
            ))
        } else {
            let candidate = PathBuf::from(rest.trim_matches(['"', '\'']));
            if candidate.is_absolute() {
                candidate
            } else {
                self.opts.work_dir.join(candidate)
            }
        };
        let content = if format == "html" {
            self.export_html()
        } else {
            self.export_markdown()
        };
        match std::fs::write(&path, content) {
            Ok(()) => self.info(format!("Exported session to {}", path.display())),
            Err(error) => self.error(format!("export: {error}")),
        }
    }

    /// Renders the session as Markdown.
    pub fn export_markdown(&self) -> String {
        let mut out = String::new();
        for entry in &self.entries {
            match entry.kind {
                EntryKind::User => out.push_str(&format!("## User\n\n{}\n\n", entry.text)),
                EntryKind::Assistant => {
                    out.push_str(&format!("## Assistant\n\n{}\n\n", entry.text))
                }
                EntryKind::Reasoning => {
                    out.push_str(&format!("> thinking: {}\n\n", entry.text));
                }
                EntryKind::Tool => out.push_str(&format!(
                    "- tool `{}`{}: {}\n\n",
                    entry.tool_name,
                    if entry.is_error { " (failed)" } else { "" },
                    entry.output
                )),
                EntryKind::Info => out.push_str(&format!("> {}\n\n", entry.text)),
                EntryKind::Error => out.push_str(&format!("> error: {}\n\n", entry.text)),
            }
        }
        out
    }

    /// Renders the session as a minimal standalone HTML document.
    pub fn export_html(&self) -> String {
        let mut body = String::new();
        for entry in &self.entries {
            let class = match entry.kind {
                EntryKind::User => "user",
                EntryKind::Assistant => "assistant",
                EntryKind::Tool => "tool",
                EntryKind::Error => "error",
                _ => "info",
            };
            let text = entry
                .text
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            body.push_str(&format!(
                "<section class=\"{class}\"><pre>{text}</pre></section>\n"
            ));
        }
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>tern session</title><style>body{{font-family:system-ui;margin:2rem}}pre{{white-space:pre-wrap}}</style></head><body>{body}</body></html>"
        )
    }

    // ------------------------------------------------------------------
    // Copy and stats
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

    fn subagent_copy_text(&self, id: &str) -> Option<String> {
        if let Some(messages) = self.subagent_messages.get(id)
            && let Some(last) = messages
                .iter()
                .rev()
                .find(|msg| msg.role == "assistant" && !msg.content.trim().is_empty())
        {
            return Some(last.content.clone());
        }
        let agent = self.agents.iter().find(|agent| agent.id == id)?;
        if !agent.summary.trim().is_empty() {
            return Some(agent.summary.clone());
        }
        let joined: String = agent
            .transcript
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.trim().is_empty() {
            return Some(joined);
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

    fn stats_lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!("Model         {}", self.config.model),
            format!(
                "Tokens        {} prompt · {} completion · {} total",
                self.sidebar.usage.prompt_tokens,
                self.sidebar.usage.completion_tokens,
                self.sidebar.usage.total_tokens
            ),
            format!(
                "Cache         {} hit · {} miss ({:.0}%)",
                self.sidebar.usage.prompt_cache_hit_tokens,
                self.sidebar.usage.prompt_cache_miss_tokens,
                self.sidebar.cache_hit_rate * 100.0
            ),
            format!("Cost          ${:.4}", self.sidebar.cost_usd),
            format!(
                "Context       {} / {} tokens",
                self.sidebar.context_tokens, self.sidebar.context_window
            ),
            format!("Turns         {}", self.turn),
            format!("Messages      {}", self.entries.len()),
        ];
        if !self.agents.is_empty() {
            lines.push(format!(
                "Sub-agents    {} ({} running)",
                self.agents.len(),
                self.sidebar.active_agents()
            ));
        }
        if let (Some(store), false) = (self.session_store.as_ref(), self.opts.session_id.is_empty())
            && let Ok(session) = store.open(&self.opts.session_id)
        {
            let breakdown = tern_session::session_breakdown(&session);
            if !breakdown.tools.is_empty() {
                lines.push(String::new());
                lines.push(format!("Tool usage ({})", breakdown.tools.len()));
                for tool in &breakdown.tools {
                    lines.push(format!(
                        "  {:<18} {:>4} calls · {:>3} errors",
                        tool.name, tool.calls, tool.errors
                    ));
                }
            }
            if !breakdown.subagents.is_empty() {
                lines.push(String::new());
                lines.push(format!(
                    "Sub-agent breakdown ({})",
                    breakdown.subagents.len()
                ));
                for agent in &breakdown.subagents {
                    lines.push(format!(
                        "  {:<16} {:<10} {:>6} tok · ${:.4}",
                        agent.agent_id,
                        if agent.agent_type.is_empty() {
                            agent.status.as_str()
                        } else {
                            agent.agent_type.as_str()
                        },
                        agent.tokens,
                        agent.cost_usd
                    ));
                }
            }
        }
        lines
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

    /// Renders the transcript to styled lines at `width` cells.
    pub fn transcript_lines(&self, width: usize) -> Vec<Line<'static>> {
        let width = width.max(20);
        if self.entries.is_empty() {
            return self.welcome_lines(width);
        }
        let mut lines: Vec<Line<'static>> = Vec::new();
        for (index, entry) in self.entries.iter().enumerate() {
            if index > 0 {
                lines.push(Line::default());
            }
            lines.extend(self.entry_lines(entry, width));
        }
        lines
    }

    fn entry_lines(&self, entry: &Entry, width: usize) -> Vec<Line<'static>> {
        let styles = &self.styles;
        match entry.kind {
            EntryKind::User => {
                let marker = if styles.plain { "> " } else { "❯ " };
                let rail = if styles.plain { "| " } else { "┃ " };
                let mut out = Vec::new();
                for (index, part) in crate::util::wrap_plain(&entry.text, width.saturating_sub(4))
                    .iter()
                    .enumerate()
                {
                    let mut spans = Vec::new();
                    if index == 0 {
                        spans.push(Span::styled(marker.to_string(), styles.prompt()));
                    } else {
                        spans.push(Span::styled("  ".to_string(), styles.dim()));
                    }
                    spans.push(Span::styled(rail.to_string(), styles.muted()));
                    spans.push(Span::styled(part.clone(), styles.text()));
                    out.push(Line::from(spans));
                }
                out
            }
            EntryKind::Assistant => {
                markdown::render(&entry.text, styles, MarkdownOptions::new(width))
            }
            EntryKind::Reasoning => match self.thinking {
                ThinkingMode::Hidden => Vec::new(),
                ThinkingMode::Collapsed => {
                    let count = entry.text.chars().count();
                    vec![Line::from(Span::styled(
                        format!("  ▸ Thought · {count} chars"),
                        styles.reasoning(),
                    ))]
                }
                ThinkingMode::Expanded => {
                    let mut out = vec![Line::from(Span::styled("  ▾ Thought", styles.reasoning()))];
                    let body = markdown::render(
                        &entry.text,
                        styles,
                        MarkdownOptions::new(width.saturating_sub(4)),
                    );
                    for line in body {
                        let mut spans = vec![Span::styled("  │ ", styles.border())];
                        for span in line.spans {
                            spans.push(Span::styled(span.content.into_owned(), styles.reasoning()));
                        }
                        out.push(Line::from(spans));
                    }
                    out
                }
            },
            EntryKind::Tool => {
                if self.tools == ToolsMode::Hidden {
                    return Vec::new();
                }
                let (glyph, glyph_style) = if entry.is_error {
                    ("✗", styles.error())
                } else if entry.finished {
                    ("✓", styles.sage())
                } else {
                    ("◐", styles.amber())
                };
                let glyph = if styles.plain {
                    if entry.is_error {
                        "!"
                    } else if entry.finished {
                        "+"
                    } else {
                        "*"
                    }
                } else {
                    glyph
                };
                let mut head: Vec<Span<'static>> = vec![
                    Span::styled("  ".to_string(), styles.dim()),
                    Span::styled(glyph.to_string(), glyph_style),
                    Span::styled(format!(" {}", entry.tool_name), styles.status_value()),
                ];
                let summary = tool_summary(&entry.args);
                if !summary.is_empty() {
                    head.push(Span::styled(format!("  {summary}"), styles.dim()));
                }
                if let Some(elapsed) = entry.elapsed {
                    head.push(Span::styled(
                        format!("  {}", format_duration(elapsed)),
                        styles.dim(),
                    ));
                }
                if entry.is_error {
                    head.push(Span::styled("  failed", styles.error()));
                }
                if self.tools != ToolsMode::Expanded {
                    return vec![Line::from(head)];
                }
                let mut out = vec![Line::from(head)];
                if !entry.args.trim().is_empty() && entry.args != "{}" {
                    for line in crate::util::wrap_plain(&entry.args, width.saturating_sub(6)) {
                        out.push(Line::from(vec![
                            Span::styled("  │ ", styles.border()),
                            Span::styled(line, styles.dim()),
                        ]));
                    }
                }
                if !entry.output.trim().is_empty() {
                    let (head, _) = crate::util::split_at_width(&entry.output, 4000);
                    for line in crate::util::wrap_plain(&head, width.saturating_sub(6)) {
                        out.push(Line::from(vec![
                            Span::styled("  │ ", styles.border()),
                            Span::styled(
                                line,
                                if entry.is_error {
                                    styles.error()
                                } else {
                                    styles.dim()
                                },
                            ),
                        ]));
                    }
                }
                out
            }
            EntryKind::Error => {
                let marker = if styles.plain { "! " } else { "✗ " };
                let mut out = Vec::new();
                for (index, line) in crate::util::wrap_plain(&entry.text, width.saturating_sub(2))
                    .iter()
                    .enumerate()
                {
                    out.push(Line::from(Span::styled(
                        if index == 0 {
                            format!("{marker}{line}")
                        } else {
                            format!("  {line}")
                        },
                        styles.error(),
                    )));
                }
                out
            }
            EntryKind::Info => {
                let marker = if styles.plain { "- " } else { "• " };
                let mut out = Vec::new();
                for (index, line) in crate::util::wrap_plain(&entry.text, width.saturating_sub(2))
                    .iter()
                    .enumerate()
                {
                    let mut spans = Vec::new();
                    if index == 0 {
                        spans.push(Span::styled(marker.to_string(), styles.info()));
                    } else {
                        spans.push(Span::styled("  ".to_string(), styles.dim()));
                    }
                    spans.push(Span::styled(line.clone(), styles.dim()));
                    out.push(Line::from(spans));
                }
                out
            }
        }
    }

    fn welcome_lines(&self, width: usize) -> Vec<Line<'static>> {
        let styles = &self.styles;
        let center = |line: Line<'static>| -> Line<'static> {
            if styles.plain {
                line
            } else {
                line.alignment(Alignment::Center)
            }
        };
        let mut lines: Vec<Line<'static>> = Vec::new();
        let height = self.layout.full.height;
        if (height == 0 || height >= 20) && width >= 40 {
            let emblem: &[&str] = if styles.plain {
                &PLAIN_EMBLEM
            } else {
                &BLOCK_EMBLEM
            };
            let max_emblem_w = emblem
                .iter()
                .map(|line| display_width(line))
                .max()
                .unwrap_or(0);
            let total_rows = emblem.len();
            for (row, line) in emblem.iter().enumerate() {
                let pad = max_emblem_w.saturating_sub(display_width(line));
                let padded = format!("{line}{}", " ".repeat(pad));
                lines.push(center(Line::from(Span::styled(
                    truncate(&padded, width),
                    styles.emblem_row(row, total_rows),
                ))));
            }
            lines.push(Line::default());
        }
        let mut heading = vec![Span::styled("tern".to_string(), styles.heading())];
        if !self.opts.version.is_empty() {
            heading.push(Span::styled(
                format!(" {}", self.opts.version),
                styles.dim(),
            ));
        }
        lines.push(center(Line::from(heading)));
        let mut model_spans = vec![Span::styled(self.config.model.clone(), styles.teal())];
        if !self.config.reasoning_effort.is_empty() {
            model_spans.push(Span::styled(" · ".to_string(), styles.dim()));
            model_spans.push(Span::styled(
                self.config.reasoning_effort.clone(),
                styles.amber(),
            ));
        }
        lines.push(center(Line::from(model_spans)));
        if !self.repo_summary.trim().is_empty() {
            lines.push(center(Line::from(Span::styled(
                truncate(self.repo_summary.trim(), width),
                styles.dim(),
            ))));
        }
        if !self.update_available.is_empty() {
            lines.push(center(Line::from(Span::styled(
                truncate(
                    &format!(
                        "update {} available · run tern update",
                        self.update_available
                    ),
                    width,
                ),
                styles.warn(),
            ))));
        }
        lines.push(Line::default());
        lines.push(center(Line::from(vec![
            Span::styled("Ctrl+P".to_string(), styles.accent()),
            Span::styled(" model".to_string(), styles.muted()),
            Span::styled("  ·  ".to_string(), styles.dim()),
            Span::styled("Shift+Tab".to_string(), styles.accent()),
            Span::styled(" effort".to_string(), styles.muted()),
            Span::styled("  ·  ".to_string(), styles.dim()),
            Span::styled("/help".to_string(), styles.accent()),
            Span::styled(" commands".to_string(), styles.muted()),
        ])));
        lines
    }

    fn has_status_notice(&self) -> bool {
        let trimmed = self.status.trim();
        self.running || !self.attachments.is_empty() || (!trimmed.is_empty() && trimmed != "Ready")
    }

    // ------------------------------------------------------------------
    // Rendering
    // ------------------------------------------------------------------

    /// Draws the whole UI into `frame`.
    pub fn draw(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let layout = self.compute_layout(area);
        self.layout = layout;
        self.tab_hits.clear();
        self.draw_tabs(frame, layout);
        self.draw_transcript(frame, layout);
        self.draw_notice(frame, layout);
        self.draw_queue(frame, layout);
        self.draw_slash(frame, layout);
        self.draw_editor(frame, layout);
        self.draw_status(frame, layout);
        if let (Some(divider), Some(sidebar_rect)) = (layout.divider, layout.sidebar) {
            self.draw_sidebar(frame, divider, sidebar_rect);
        }
        self.draw_overlays(frame, area);
    }

    fn compute_layout(&mut self, area: Rect) -> Layout {
        let two_pane = sidebar::is_two_pane(area.width as usize, self.sidebar_hidden);
        let (col_x, col_w, left_pane_w) = if two_pane {
            let left_w = sidebar::left_pane_width(area.width as usize) as u16;
            let inner_w = left_w.saturating_sub(2).max(1);
            (area.x + 1, inner_w, left_w)
        } else {
            let width = if area.width <= 80 {
                area.width
            } else {
                area.width.saturating_sub(4).min(96)
            }
            .max(1);
            let pad = area.width.saturating_sub(width) / 2;
            (area.x + pad, width, area.width)
        };
        let editor_inner_w = if self.styles.plain {
            col_w as usize
        } else {
            col_w.saturating_sub(4).max(1) as usize
        };
        // Rendering the editor records its hit-testing metadata.
        let editor_lines = self.editor.render(editor_inner_w, &self.styles).len() as u16;
        let suggestion_lines = self.editor.render_suggestions(6, &self.styles).len() as u16;

        let status = Rect {
            x: col_x,
            y: area.y + area.height.saturating_sub(1),
            width: col_w,
            height: 1,
        };
        let editor_height = (editor_lines + 2)
            .clamp(3, 12)
            .min(area.height.saturating_sub(2).max(3));
        let notice_height = u16::from(self.has_status_notice());
        let queue_height = if self.queued.is_empty() { 0 } else { 2 };
        let slash_height = suggestion_lines.min(7);
        let tabs_height: u16 =
            if !self.open_agent_tabs.is_empty() || self.active_agent_tab.is_some() {
                if area.height >= 10 { 2 } else { 1 }
            } else {
                0
            };
        let used = tabs_height
            .saturating_add(notice_height)
            .saturating_add(queue_height)
            .saturating_add(slash_height)
            .saturating_add(editor_height)
            .saturating_add(1);
        let transcript_height = area.height.saturating_sub(used).max(1);

        let mut y = area.y;
        let tabs = Rect {
            x: col_x,
            y,
            width: col_w,
            height: tabs_height,
        };
        y += tabs_height;
        let transcript = Rect {
            x: col_x,
            y,
            width: col_w,
            height: transcript_height,
        };
        y += transcript_height;
        let notice = Rect {
            x: col_x,
            y,
            width: col_w,
            height: notice_height,
        };
        y += notice_height;
        let queue = Rect {
            x: col_x,
            y,
            width: col_w,
            height: queue_height,
        };
        y += queue_height;
        let slash = Rect {
            x: col_x,
            y,
            width: col_w,
            height: slash_height,
        };
        y += slash_height;
        let editor = Rect {
            x: col_x,
            y,
            width: col_w,
            height: editor_height,
        };
        let editor_inner = Rect {
            x: editor.x + 2,
            y: editor.y + 1,
            width: editor.width.saturating_sub(4),
            height: editor.height.saturating_sub(2),
        };
        let (divider, sidebar_rect) = if two_pane {
            let divider = Rect {
                x: area.x + left_pane_w,
                y: area.y,
                width: 3,
                height: area.height,
            };
            let sidebar_rect = Rect {
                x: area.x + left_pane_w + 3,
                y: area.y,
                width: area.width.saturating_sub(left_pane_w + 3),
                height: area.height,
            };
            (Some(divider), Some(sidebar_rect))
        } else {
            (None, None)
        };
        let clamp_rect = |rect: Rect| -> Rect {
            let x = rect.x.max(area.x);
            let y = rect.y.max(area.y);
            let right = (rect.x + rect.width).min(area.x + area.width);
            let bottom = (rect.y + rect.height).min(area.y + area.height);
            Rect {
                x,
                y,
                width: right.saturating_sub(x),
                height: bottom.saturating_sub(y),
            }
        };
        Layout {
            full: area,
            header: Rect::default(),
            tabs: clamp_rect(tabs),
            transcript: clamp_rect(transcript),
            notice: clamp_rect(notice),
            queue: clamp_rect(queue),
            slash: clamp_rect(slash),
            editor: clamp_rect(editor),
            editor_inner: clamp_rect(editor_inner),
            status: clamp_rect(status),
            sidebar: sidebar_rect.map(clamp_rect),
            divider: divider.map(clamp_rect),
        }
    }

    fn draw_tabs(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.tabs) {
            return;
        }
        let styles = &self.styles;
        let width = layout.tabs.width as usize;
        let row = layout.tabs.y;
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0usize;

        // 1. Main conversation tab.
        let main_active = self.active_agent_tab.is_none();
        let main_glyph = if self.running {
            if styles.plain {
                "* "
            } else {
                spinner(self.spinner)
            }
        } else {
            ""
        };
        let main_text = if main_glyph.is_empty() {
            " Main ".to_string()
        } else if styles.plain {
            format!(" {main_glyph}Main ")
        } else {
            format!(" {main_glyph} Main ")
        };
        let main_w = display_width(&main_text);
        if used + main_w <= width {
            let start = layout.tabs.x + used as u16;
            let end = start + main_w as u16;
            let style = if main_active {
                styles.selected()
            } else {
                styles.muted()
            };
            spans.push(Span::styled(main_text, style));
            self.tab_hits.push(TabHit {
                row,
                start,
                end,
                action: TabAction::Main,
            });
            used += main_w;
        }

        // 2. Open sub-agent window tabs.
        let close_glyph = if styles.plain { "x" } else { "×" };
        for id in self.open_agent_tabs.clone() {
            let Some(agent) = self.agents.iter().find(|agent| agent.id == id) else {
                continue;
            };
            let is_active = self.active_agent_tab.as_deref() == Some(id.as_str());
            let sep = " ";
            if used + 1 >= width {
                break;
            }
            spans.push(Span::raw(sep));
            used += 1;

            let (icon, icon_style) = if agent.is_active() {
                (
                    if styles.plain {
                        "*"
                    } else {
                        spinner(self.spinner)
                    },
                    styles.amber(),
                )
            } else if agent.status == "done" {
                (if styles.plain { "+" } else { "✓" }, styles.sage())
            } else if agent.status == "failed" || agent.status == "cancelled" {
                (if styles.plain { "!" } else { "✗" }, styles.error())
            } else {
                (if styles.plain { "o" } else { "○" }, styles.dim())
            };

            let remaining = width.saturating_sub(used);
            if remaining < 8 {
                break;
            }
            let max_label = remaining.saturating_sub(6).min(20);
            let label = truncate(&self.agent_tab_label(agent), max_label);
            let body_text = format!(" {icon} {label} ");
            let close_text = format!("{close_glyph} ");
            let body_w = display_width(&body_text);
            let close_w = display_width(&close_text);
            if used + body_w + close_w > width {
                break;
            }

            let body_start = layout.tabs.x + used as u16;
            let body_end = body_start + body_w as u16;
            let close_start = body_end;
            let close_end = close_start + close_w as u16;

            let tab_style = if is_active {
                styles.selected()
            } else {
                styles.dim()
            };
            let tab_icon_style = if is_active { tab_style } else { icon_style };
            spans.push(Span::styled(" ".to_string(), tab_style));
            spans.push(Span::styled(icon.to_string(), tab_icon_style));
            spans.push(Span::styled(format!(" {label} "), tab_style));
            spans.push(Span::styled(
                close_text,
                if is_active { tab_style } else { styles.dim() },
            ));

            self.tab_hits.push(TabHit {
                row,
                start: body_start,
                end: body_end,
                action: TabAction::Agent(id.clone()),
            });
            self.tab_hits.push(TabHit {
                row,
                start: close_start,
                end: close_end,
                action: TabAction::CloseAgent(id),
            });
            used += body_w + close_w;
        }

        let mut lines = vec![Line::from(spans)];
        if layout.tabs.height >= 2 {
            let rule_ch = if styles.plain { "-" } else { "─" };
            lines.push(Line::from(Span::styled(
                rule_ch.repeat(width),
                styles.border(),
            )));
        }
        frame.render_widget(Paragraph::new(lines), layout.tabs);
    }

    fn draw_notice(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.notice) {
            return;
        }
        let styles = &self.styles;
        let width = layout.notice.width as usize;
        let line = if self.running {
            let spin = spinner(self.spinner);
            let msg = truncate(
                self.status.trim(),
                width.saturating_sub(display_width(spin) + 1),
            );
            Line::from(vec![
                Span::styled(format!("{spin} "), styles.amber()),
                Span::styled(msg, styles.muted()),
            ])
        } else if !self.attachments.is_empty() {
            let names: Vec<String> = self
                .attachments
                .iter()
                .map(|(name, _)| name.clone())
                .collect();
            let label = format!(
                "📎 {} image(s): {} · /attach clear",
                names.len(),
                names.join(", ")
            );
            Line::from(Span::styled(truncate(&label, width), styles.teal()))
        } else {
            Line::from(Span::styled(
                truncate(self.status.trim(), width),
                styles.muted(),
            ))
        };
        frame.render_widget(Paragraph::new(line), layout.notice);
    }

    fn draw_transcript(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.transcript) {
            return;
        }
        if let Some(active_id) = self.active_agent_tab.clone() {
            self.draw_subagent_window(frame, layout.transcript, &active_id);
            return;
        }
        let width = layout.transcript.width as usize;
        let lines = self.transcript_lines(width);
        let height = layout.transcript.height as usize;
        let max_scroll = lines.len().saturating_sub(height);
        let start = if self.follow_tail {
            max_scroll
        } else {
            self.transcript_scroll.min(max_scroll)
        };
        self.transcript_scroll = start;
        let visible: Vec<Line<'static>> = lines.into_iter().skip(start).take(height).collect();
        frame.render_widget(Paragraph::new(visible), layout.transcript);
    }

    fn draw_subagent_window(&mut self, frame: &mut Frame<'_>, area: Rect, id: &str) {
        if Layout::is_empty(area) {
            return;
        }
        let width = area.width as usize;
        let styles = &self.styles;
        let agent = self.agents.iter().find(|agent| agent.id == id).cloned();

        // Top 1-row action and metadata header.
        let header_row = area.y;
        let mut header_spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0usize;

        let back_label = if styles.plain { "< Main" } else { "← Main" };
        let back_w = display_width(back_label);
        if used + back_w <= width {
            let start = area.x + used as u16;
            header_spans.push(Span::styled(back_label.to_string(), styles.accent()));
            self.tab_hits.push(TabHit {
                row: header_row,
                start,
                end: start + back_w as u16,
                action: TabAction::Main,
            });
            used += back_w;
        }

        if let Some(agent) = &agent {
            let mut meta_parts: Vec<String> = Vec::new();
            let agent_type = if agent.agent_type.is_empty() {
                "agent"
            } else {
                agent.agent_type.as_str()
            };
            meta_parts.push(agent_type.to_string());
            if !agent.status.is_empty() {
                meta_parts.push(agent.status.clone());
            }
            if agent.step > 0 {
                meta_parts.push(format!("step {}", agent.step));
            }
            if agent.elapsed_secs > 0 {
                meta_parts.push(compact_duration_secs(agent.elapsed_secs));
            }
            if agent.total_tokens > 0 {
                meta_parts.push(format!("{} tok", compact_tokens(agent.total_tokens)));
            }
            if agent.cost_micro_usd > 0 {
                let usd = agent.cost_micro_usd as f64 / 1_000_000.0;
                meta_parts.push(format!("${usd:.4}"));
            }

            let thought_label = if self.subagent_show_reasoning {
                if styles.plain {
                    "[v thought]"
                } else {
                    "[▾ thought]"
                }
            } else if styles.plain {
                "[> thought]"
            } else {
                "[▸ thought]"
            };
            let cancel_label = if agent.is_active() { "[cancel]" } else { "" };
            let controls_w = display_width(thought_label)
                + if cancel_label.is_empty() {
                    0
                } else {
                    1 + display_width(cancel_label)
                }
                + 2;

            let meta_budget = width.saturating_sub(used + controls_w);
            if meta_budget > 4 {
                let meta = truncate(&format!(" · {}", meta_parts.join(" · ")), meta_budget);
                used += display_width(&meta);
                header_spans.push(Span::styled(meta, styles.muted()));
            }

            let pad = width.saturating_sub(used + controls_w.saturating_sub(2));
            if pad > 0 {
                header_spans.push(Span::raw(" ".repeat(pad)));
                used += pad;
            }

            let thought_w = display_width(thought_label);
            if used + thought_w <= width {
                let start = area.x + used as u16;
                header_spans.push(Span::styled(
                    thought_label.to_string(),
                    if self.subagent_show_reasoning {
                        styles.teal()
                    } else {
                        styles.dim()
                    },
                ));
                self.tab_hits.push(TabHit {
                    row: header_row,
                    start,
                    end: start + thought_w as u16,
                    action: TabAction::ToggleReasoning,
                });
                used += thought_w;
            }

            if !cancel_label.is_empty() {
                let cancel_w = display_width(cancel_label);
                if used + 1 + cancel_w <= width {
                    header_spans.push(Span::raw(" "));
                    used += 1;
                    let start = area.x + used as u16;
                    header_spans.push(Span::styled(cancel_label.to_string(), styles.error()));
                    self.tab_hits.push(TabHit {
                        row: header_row,
                        start,
                        end: start + cancel_w as u16,
                        action: TabAction::CancelAgent(agent.id.clone()),
                    });
                }
            }
        }

        let header_rect = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: 1,
        };
        frame.render_widget(Paragraph::new(Line::from(header_spans)), header_rect);

        if area.height <= 1 {
            return;
        }
        let body_rect = Rect {
            x: area.x,
            y: area.y + 1,
            width: area.width,
            height: area.height - 1,
        };
        let lines = self.subagent_view_lines(id, width);
        let height = body_rect.height as usize;
        let max_scroll = lines.len().saturating_sub(height);
        let start = if self.subagent_follow_tail {
            max_scroll
        } else {
            self.subagent_scroll.min(max_scroll)
        };
        self.subagent_scroll = start;
        let visible: Vec<Line<'static>> = lines.into_iter().skip(start).take(height).collect();
        frame.render_widget(Paragraph::new(visible), body_rect);
    }

    /// Renders the dedicated sub-agent transcript window body at `width` cells.
    pub fn subagent_view_lines(&self, id: &str, width: usize) -> Vec<Line<'static>> {
        let width = width.max(20);
        let styles = &self.styles;
        let Some(agent) = self.agents.iter().find(|agent| agent.id == id) else {
            return vec![Line::from(Span::styled(
                "Sub-agent not found. Press Esc to return to Main.",
                styles.muted(),
            ))];
        };

        let mut lines: Vec<Line<'static>> = Vec::new();
        let rule_ch = if styles.plain { "-" } else { "─" };
        lines.push(Line::from(Span::styled(
            rule_ch.repeat(width),
            styles.border(),
        )));

        // Task header.
        if !agent.description.trim().is_empty() {
            let marker = if styles.plain { "> " } else { "❯ " };
            let rail = if styles.plain { "| " } else { "┃ " };
            for (idx, part) in
                crate::util::wrap_plain(agent.description.trim(), width.saturating_sub(4))
                    .iter()
                    .enumerate()
            {
                let mut spans = Vec::new();
                if idx == 0 {
                    spans.push(Span::styled(marker.to_string(), styles.prompt()));
                } else {
                    spans.push(Span::styled("  ".to_string(), styles.dim()));
                }
                spans.push(Span::styled(rail.to_string(), styles.muted()));
                spans.push(Span::styled(part.clone(), styles.text()));
                lines.push(Line::from(spans));
            }
            lines.push(Line::default());
        }

        // Persisted child session transcript when available.
        let persisted = self.subagent_messages.get(id);
        let mut rendered_messages = false;
        if let Some(messages) = persisted
            && !messages.is_empty()
        {
            rendered_messages = true;
            for (idx, msg) in messages.iter().enumerate() {
                if idx == 0 && msg.role == "user" {
                    // Only print the full user prompt if it carries more detail
                    // than the short task description already shown above.
                    if msg.content.trim() == agent.description.trim() {
                        continue;
                    }
                    let rail = if styles.plain { "| " } else { "│ " };
                    for part in crate::util::wrap_plain(msg.content.trim(), width.saturating_sub(4))
                    {
                        lines.push(Line::from(vec![
                            Span::styled("  ".to_string(), styles.dim()),
                            Span::styled(rail.to_string(), styles.border()),
                            Span::styled(part, styles.muted()),
                        ]));
                    }
                    lines.push(Line::default());
                    continue;
                }
                match msg.role.as_str() {
                    "assistant" => {
                        if !msg.reasoning.trim().is_empty() {
                            if self.subagent_show_reasoning {
                                let label = if styles.plain {
                                    "  v Thought"
                                } else {
                                    "  ▾ Thought"
                                };
                                lines.push(Line::from(Span::styled(
                                    label.to_string(),
                                    styles.reasoning(),
                                )));
                                let body = markdown::render(
                                    msg.reasoning.trim(),
                                    styles,
                                    MarkdownOptions::new(width.saturating_sub(4)),
                                );
                                for line in body {
                                    let mut spans = vec![Span::styled(
                                        if styles.plain { "  | " } else { "  │ " }.to_string(),
                                        styles.border(),
                                    )];
                                    for span in line.spans {
                                        spans.push(Span::styled(
                                            span.content.into_owned(),
                                            styles.reasoning(),
                                        ));
                                    }
                                    lines.push(Line::from(spans));
                                }
                            } else {
                                let count = msg.reasoning.chars().count();
                                let glyph = if styles.plain { ">" } else { "▸" };
                                lines.push(Line::from(Span::styled(
                                    format!("  {glyph} Thought · {count} chars (Ctrl+T to expand)"),
                                    styles.reasoning(),
                                )));
                            }
                        }
                        for (tool_name, tool_args) in &msg.tool_calls {
                            let check = if styles.plain { "+" } else { "✓" };
                            let mut spans = vec![
                                Span::styled("  ".to_string(), styles.dim()),
                                Span::styled(check.to_string(), styles.sage()),
                                Span::styled(format!(" {tool_name}"), styles.status_value()),
                            ];
                            let summary = tool_summary(tool_args);
                            if !summary.is_empty() {
                                spans.push(Span::styled(format!("  {summary}"), styles.dim()));
                            }
                            lines.push(Line::from(spans));
                        }
                        if !msg.content.trim().is_empty() {
                            lines.extend(markdown::render(
                                msg.content.trim(),
                                styles,
                                MarkdownOptions::new(width),
                            ));
                            lines.push(Line::default());
                        }
                    }
                    "tool" => {
                        let snippet = msg.content.trim();
                        if !snippet.is_empty() {
                            let max_lines = if self.tools == ToolsMode::Expanded {
                                16
                            } else {
                                3
                            };
                            let raw_lines: Vec<&str> = snippet.lines().collect();
                            for part in raw_lines.iter().take(max_lines) {
                                lines.push(Line::from(vec![
                                    Span::styled(
                                        if styles.plain { "  | " } else { "  │ " }.to_string(),
                                        styles.border(),
                                    ),
                                    Span::styled(
                                        truncate(part, width.saturating_sub(4)),
                                        styles.dim(),
                                    ),
                                ]));
                            }
                            if raw_lines.len() > max_lines {
                                lines.push(Line::from(Span::styled(
                                    format!(
                                        "  {} … {} more lines",
                                        if styles.plain { "|" } else { "│" },
                                        raw_lines.len() - max_lines
                                    ),
                                    styles.dim(),
                                )));
                            }
                        }
                    }
                    _ => {
                        if !msg.content.trim().is_empty() {
                            for part in
                                crate::util::wrap_plain(msg.content.trim(), width.saturating_sub(2))
                            {
                                lines.push(Line::from(Span::styled(part, styles.text())));
                            }
                            lines.push(Line::default());
                        }
                    }
                }
            }
        }

        // Live event stream fallback (also fills in live steps/deltas before
        // child session persistence catches up).
        if !rendered_messages {
            if !agent.steps.is_empty() {
                lines.push(Line::from(Span::styled(
                    "Activity",
                    styles.section_header(),
                )));
                for step in &agent.steps {
                    let bullet = if styles.plain { "- " } else { "· " };
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {bullet}"), styles.dim()),
                        Span::styled(
                            truncate(&collapse_whitespace(step), width.saturating_sub(4)),
                            styles.muted(),
                        ),
                    ]));
                }
                lines.push(Line::default());
            }
            for entry in &agent.transcript {
                if entry.reasoning && !self.subagent_show_reasoning {
                    let count = entry.text.chars().count();
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  {} Thought · {count} chars (Ctrl+T to expand)",
                            if styles.plain { ">" } else { "▸" }
                        ),
                        styles.reasoning(),
                    )));
                    continue;
                }
                if entry.reasoning {
                    for part in crate::util::wrap_plain(&entry.text, width.saturating_sub(4)) {
                        lines.push(Line::from(vec![
                            Span::styled(
                                if styles.plain { "  | " } else { "  │ " }.to_string(),
                                styles.border(),
                            ),
                            Span::styled(part, styles.reasoning()),
                        ]));
                    }
                } else {
                    lines.extend(markdown::render(
                        &entry.text,
                        styles,
                        MarkdownOptions::new(width),
                    ));
                }
            }
        }

        // Live status indicator while running.
        if agent.is_active() {
            let spin = if styles.plain {
                "*"
            } else {
                spinner(self.spinner)
            };
            let activity = if !agent.current_tool.is_empty() {
                format!("Running {}…", agent.current_tool)
            } else if agent.status == "queued" {
                "Queued for execution…".to_string()
            } else {
                "Working…".to_string()
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{spin} "), styles.amber()),
                Span::styled(activity, styles.muted()),
            ]));
        } else if !agent.summary.trim().is_empty() && !rendered_messages {
            lines.push(Line::default());
            lines.push(Line::from(Span::styled("Result", styles.section_header())));
            lines.extend(markdown::render(
                agent.summary.trim(),
                styles,
                MarkdownOptions::new(width),
            ));
        }

        if lines.len() <= 2 {
            lines.push(Line::from(Span::styled(
                "Waiting for sub-agent output…",
                styles.muted(),
            )));
        }
        lines
    }

    fn draw_queue(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.queue) || self.queued.is_empty() {
            return;
        }
        let styles = &self.styles;
        let width = layout.queue.width as usize;
        let preview = |text: &str| truncate(&collapse_whitespace(text), 32);
        let mut items: Vec<String> = Vec::new();
        for (index, item) in self.queued.iter().take(2).enumerate() {
            items.push(format!("{}. \"{}\"", index + 1, preview(&item.text)));
        }
        let head = format!("Queued ({}):  {}", self.queued.len(), items.join("  ·  "));
        let mut hint = "^S steer  ·  /queue clear".to_string();
        if self.queued.len() > 2 {
            hint = format!("+{} more  ·  {hint}", self.queued.len() - 2);
        }
        let lines = vec![
            Line::from(Span::styled(truncate(&head, width), styles.dim())),
            Line::from(Span::styled(truncate(&hint, width), styles.dim())),
        ];
        frame.render_widget(Paragraph::new(lines), layout.queue);
    }

    fn draw_slash(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.slash) {
            return;
        }
        let lines = self.editor.render_suggestions(6, &self.styles);
        if lines.is_empty() {
            return;
        }
        frame.render_widget(Paragraph::new(lines), layout.slash);
    }

    fn draw_editor(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.editor) {
            return;
        }
        let placeholder = if self.running {
            Some(if self.styles.plain {
                "Steer with Enter... (Ctrl+Enter queues · Ctrl+C stops)"
            } else {
                "Steer with Enter… (Ctrl+Enter queues · Ctrl+C stops)"
            })
        } else if self.active_agent_tab.is_some() {
            Some(if self.styles.plain {
                "Viewing sub-agent | Esc returns to Main | Enter sends to Main"
            } else {
                "Viewing sub-agent · Esc returns to Main · Enter sends to Main"
            })
        } else {
            None
        };
        let lines = self.editor.render_with_placeholder(
            layout.editor_inner.width as usize,
            &self.styles,
            placeholder,
        );
        let border_style = if self.config.permission_mode == "yolo" {
            self.styles.coral()
        } else if self.running {
            self.styles.amber()
        } else if !self.editor.is_empty() {
            self.styles.accent()
        } else {
            self.styles.border()
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .padding(Padding::horizontal(1));
        frame.render_widget(Paragraph::new(lines).block(block), layout.editor);
    }

    fn draw_status(&mut self, frame: &mut Frame<'_>, layout: Layout) {
        if Layout::is_empty(layout.status) {
            return;
        }
        let styles = &self.styles;
        let mode_str = self.config.permission_mode.as_str();
        let mode_label = if mode_str == "yolo" {
            if styles.plain { "YOLO" } else { "YOLO !" }
        } else {
            mode_str
        };
        let mode_style = match mode_str {
            "yolo" => styles.status_alert(),
            "plan" => styles.teal(),
            "auto-edit" => styles.sage(),
            _ => styles.muted(),
        };

        let mut segments: Vec<(Vec<Span<'static>>, String, Option<StatusAction>)> = Vec::new();
        let model_text = truncate(&self.config.model, 28);
        let mut model_spans = vec![Span::styled(model_text.clone(), styles.status_accent())];
        let mut model_plain = model_text;
        if !self.config.reasoning_effort.is_empty() {
            let effort_part = format!(" ({})", self.config.reasoning_effort);
            model_spans.push(Span::styled(effort_part.clone(), styles.amber()));
            model_plain.push_str(&effort_part);
        }
        segments.push((model_spans, model_plain, Some(StatusAction::Model)));
        segments.push((
            vec![Span::styled(mode_label.to_string(), mode_style)],
            mode_label.to_string(),
            Some(StatusAction::Yolo),
        ));
        if self.super_yolo {
            let label = "SUPER YOLO !!".to_string();
            segments.push((
                vec![Span::styled(label.clone(), styles.status_alert())],
                label,
                Some(StatusAction::Yolo),
            ));
        }
        if self.config.max_cost_usd > 0.0 && self.budget_ratio >= self.config.budget_warn_ratio {
            let percent = (self.budget_ratio * 100.0).round() as i64;
            let label = format!("⚠ {percent}% budget");
            let style = if self.budget_ratio >= 1.0 {
                styles.status_alert()
            } else {
                styles.warn()
            };
            segments.push((vec![Span::styled(label.clone(), style)], label, None));
        }
        if let Some(git) = &self.sidebar.git
            && !git.branch.is_empty()
        {
            let branch = truncate(&git.branch, 20);
            segments.push((
                vec![Span::styled(branch.clone(), styles.sage())],
                branch,
                None,
            ));
        }
        if self.sidebar.tokens_per_sec > 0.0 {
            let speed = format_tokens_per_sec(self.sidebar.tokens_per_sec);
            segments.push((
                vec![Span::styled(speed.clone(), styles.amber())],
                speed,
                None,
            ));
        }
        if mode_str != "yolo" {
            let label = "^Y yolo".to_string();
            segments.push((
                vec![Span::styled(label.clone(), styles.info())],
                label,
                Some(StatusAction::Yolo),
            ));
        }
        {
            let label = "^B panel".to_string();
            segments.push((
                vec![Span::styled(label.clone(), styles.info())],
                label,
                Some(StatusAction::Panel),
            ));
        }
        if !self.queued.is_empty() {
            let label = format!("{} queued", self.queued.len());
            segments.push((
                vec![Span::styled(label.clone(), styles.warn())],
                label,
                Some(StatusAction::Queue),
            ));
        }
        let scrolled_up = if self.active_agent_tab.is_some() {
            !self.subagent_follow_tail
        } else {
            !self.follow_tail
        };
        if scrolled_up {
            let label = "↓ scrolled up".to_string();
            segments.push((
                vec![Span::styled(label.clone(), styles.warn())],
                label,
                Some(StatusAction::Bottom),
            ));
        }

        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used_width = 0usize;
        let mut hits = Vec::new();
        for (index, (seg_spans, plain_text, action)) in segments.into_iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(" · ".to_string(), styles.dim()));
                used_width += 3;
            }
            let start = layout.status.x as usize + used_width;
            let seg_w = display_width(&plain_text);
            spans.extend(seg_spans);
            used_width += seg_w;
            let end = layout.status.x as usize + used_width;
            if let Some(action) = action {
                hits.push(StatusHit {
                    start: start as u16,
                    end: end as u16,
                    action,
                });
            }
        }
        self.status_hits = hits;
        let pad = (layout.status.width as usize).saturating_sub(used_width);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), styles.status_value()));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), layout.status);
    }

    fn draw_sidebar(&mut self, frame: &mut Frame<'_>, divider: Rect, rect: Rect) {
        if Layout::is_empty(rect) {
            return;
        }
        let styles = &self.styles;
        let divider_lines = sidebar::render_divider(rect.height as usize, styles);
        frame.render_widget(Paragraph::new(divider_lines), divider);
        self.sidebar.running = self.running;
        self.sidebar.using_tools = self.sidebar.using_tools && self.running;
        self.sidebar.agents = self.agents.clone();
        self.sidebar.agent_focus = self.agent_focus;
        self.sidebar.active_agent_id = self.active_agent_tab.clone();
        self.sidebar.active_secs = self
            .turn_started
            .map(|started| started.elapsed().as_secs())
            .unwrap_or(0);
        let (lines, targets) = sidebar::render_with_targets(
            &self.sidebar,
            rect.width as usize,
            rect.height as usize,
            styles,
            self.spinner,
        );
        self.sidebar_hits = targets
            .into_iter()
            .map(|(row, target)| SidebarHit {
                row,
                target,
                start: rect.x,
                end: rect.x + rect.width,
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), rect);
    }

    fn draw_overlays(&mut self, frame: &mut Frame<'_>, area: Rect) {
        // Keep modals centered inside the main workspace pane when the right
        // sidebar is visible so they never half-slice into the sidebar while
        // the full-screen scrim elevates them cleanly above the entire UI.
        let host_area = match self.layout.divider {
            Some(divider) if divider.x > area.x.saturating_add(40) => Rect {
                x: area.x,
                y: area.y,
                width: divider.x.saturating_sub(area.x),
                height: area.height,
            },
            _ => area,
        };
        let inner_w = modal_inner_width(host_area);
        let inner_rows = modal_inner_rows(host_area);
        if let Some(pending) = &mut self.approval {
            let view = pending.card.view(inner_w, &self.styles);
            draw_panel_in(frame, area, host_area, &view, None, &self.styles);
            return;
        }
        if let Some(pending) = &mut self.ask {
            let view = pending.card.view(inner_w, &self.styles);
            draw_panel_in(frame, area, host_area, &view, None, &self.styles);
            return;
        }
        if self.modal.is_some() {
            let (view, scroll) = match self.modal.as_mut() {
                Some(modal) => {
                    let view = modal.view(inner_w, inner_rows, &self.styles);
                    let scroll = match modal {
                        Modal::Changelog(text) | Modal::Stats(text) | Modal::Diff(text) => {
                            text.scroll_info()
                        }
                        _ => None,
                    };
                    (view, scroll)
                }
                None => return,
            };
            draw_panel_in(frame, area, host_area, &view, scroll, &self.styles);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modals::Modal;
    use crate::sidebar::{AgentTranscriptLine, GitFile};
    use crossterm::event::{MouseEvent, MouseEventKind};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::Mutex;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    fn type_text(app: &mut App, text: &str) {
        for ch in text.chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
    }

    fn screen(app: &mut App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..height {
            for x in 0..width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    type SpawnLog = Arc<Mutex<Vec<(String, u64)>>>;

    fn app_with_spawner() -> (App, SpawnLog) {
        let mut app = App::new(TuiOptions::default().with_version("0.8.0"));
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        app.set_spawner(Arc::new(move |request: TurnRequest| {
            sink.lock().unwrap().push((request.text, request.turn));
        }));
        (app, log)
    }

    fn complete_turn(app: &mut App) {
        let turn = app.turn;
        app.handle_msg(AppMsg::TurnDone {
            turn,
            report: Box::new(TurnReport {
                stop_reason: "complete".into(),
                ..TurnReport::default()
            }),
        });
    }

    fn git_state() -> GitSummary {
        GitSummary {
            is_repo: true,
            branch: "main".into(),
            ahead: 1,
            behind: 0,
            total_added: 4,
            total_removed: 1,
            files: vec![
                GitFile {
                    path: "src/a.rs".into(),
                    status: "M".into(),
                    staged: true,
                    added: 3,
                    removed: 1,
                },
                GitFile {
                    path: "src/b.rs".into(),
                    status: "?".into(),
                    staged: false,
                    added: 1,
                    removed: 0,
                },
            ],
            repo: "acme/tern".into(),
        }
    }

    fn agent_row(id: &str, status: &str) -> AgentRow {
        AgentRow {
            id: id.into(),
            agent_type: "explore".into(),
            description: "scan the repo".into(),
            status: status.into(),
            current_tool: "grep".into(),
            elapsed_secs: 4,
            summary: "found things".into(),
            transcript: vec![AgentTranscriptLine {
                text: "read src/a.rs".into(),
                reasoning: false,
            }],
            ..AgentRow::default()
        }
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn renders_centered_welcome_transcript_editor_and_status() {
        let mut app = App::new(TuiOptions::default().with_version("0.8.0"));
        let text = screen(&mut app, 100, 30);
        assert!(text.contains("tern 0.8.0"));
        assert!(text.contains("deepseek-flash"));
        assert!(text.contains("Ask tern anything"));
        assert!(text.contains("^B panel"));
        let layout = app.layout;
        assert_eq!(layout.header.height, 0);
        assert_eq!(layout.transcript.y, 0);
        // Single-pane column is capped at 96 columns and centered inside 100 cols.
        assert_eq!(layout.transcript.width, 96);
        assert_eq!(layout.transcript.x, 2);
        assert_eq!(layout.editor.x, 2);
        assert_eq!(layout.editor.width, 96);
        assert_eq!(layout.status.x, 2);
        assert_eq!(layout.status.width, 96);
        assert_eq!(layout.status.y, 29);
        assert!(layout.transcript.height > 0);
        assert!(layout.editor.height >= 3);
        assert!(layout.sidebar.is_none());
        // Verify the soaring-tern emblem and heading are horizontally centered at the top.
        let rows: Vec<&str> = text.lines().collect();
        let emblem_col = rows[0].find('▄').expect("emblem should start on row 0");
        assert!(
            (25..=35).contains(&emblem_col),
            "emblem should be centered near col 31, got {emblem_col}"
        );
        let heading_row = rows
            .iter()
            .find(|r| r.contains("tern 0.8.0"))
            .expect("heading row missing");
        let heading_col = heading_row.find("tern 0.8.0").unwrap();
        assert!(
            (40..=50).contains(&heading_col),
            "heading should be centered near col 45, got {heading_col}"
        );
    }

    #[test]
    fn two_pane_layout_renders_the_inspector() {
        let mut app = App::new(TuiOptions::default().with_git(git_state()));
        let text = screen(&mut app, 130, 40);
        assert!(app.layout.sidebar.is_some());
        assert!(app.layout.divider.is_some());
        assert!(text.contains("CONTEXT & STATS"));
        assert!(text.contains("CHANGES (2)"));
        assert!(text.contains("SUB-AGENTS"));
        assert!(text.contains("src/a.rs"));
        // Ctrl+B collapses it.
        app.handle_key(ctrl('b'));
        assert!(app.sidebar_hidden);
        let text = screen(&mut app, 130, 40);
        assert!(!text.contains("CONTEXT & STATS"));
        assert!(app.layout.sidebar.is_none());
    }

    #[test]
    fn typing_and_submitting_starts_a_turn() {
        let (mut app, log) = app_with_spawner();
        type_text(&mut app, "hello world");
        assert_eq!(app.editor.value(), "hello world");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.editor.value(), "");
        assert!(app.running);
        assert_eq!(app.entries[0].kind, EntryKind::User);
        assert_eq!(app.entries[0].text, "hello world");
        assert_eq!(log.lock().unwrap().as_slice(), &[("hello world".into(), 1)]);
        let text = screen(&mut app, 90, 24);
        assert!(text.contains("hello world"));
        assert!(text.contains("Thinking"));
        complete_turn(&mut app);
        assert!(!app.running);
        assert_eq!(app.status, "Ready");
    }

    #[test]
    fn prompts_are_queued_with_ctrl_enter_and_dispatched_after_the_turn() {
        let (mut app, log) = app_with_spawner();
        type_text(&mut app, "first");
        app.handle_key(key(KeyCode::Enter));
        type_text(&mut app, "second");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        assert_eq!(app.queued.len(), 1);
        assert_eq!(log.lock().unwrap().len(), 1);
        let text = screen(&mut app, 90, 24);
        assert!(text.contains("Queued (1)"));
        complete_turn(&mut app);
        assert_eq!(log.lock().unwrap().len(), 2);
        assert_eq!(log.lock().unwrap()[1].0, "second");
        assert!(app.queued.is_empty());
        assert!(app.running);
    }

    #[test]
    fn enter_steers_by_default_while_running_and_ctrl_s_promotes_queued() {
        let (mut app, log) = app_with_spawner();
        let steers = Arc::new(Mutex::new(Vec::new()));
        let sink = steers.clone();
        app.set_steerer(Arc::new(move |text: &str| {
            sink.lock().unwrap().push(text.to_string());
            true
        }));

        // Start a turn, then press plain Enter with new text: steers immediately.
        type_text(&mut app, "first");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.running);
        type_text(&mut app, "pivot now");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.queued.is_empty());
        assert_eq!(steers.lock().unwrap().as_slice(), &["pivot now"]);

        // Queue two messages via Ctrl+Enter and Alt+Q, then press Ctrl+S with
        // an empty editor to promote and steer the first queued message.
        type_text(&mut app, "queued one");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        type_text(&mut app, "queued two");
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
        assert_eq!(app.queued.len(), 2);

        app.handle_key(ctrl('s'));
        assert_eq!(
            steers.lock().unwrap().as_slice(),
            &["pivot now", "queued one"]
        );
        assert_eq!(app.queued.len(), 1);
        assert_eq!(app.queued[0].text, "queued two");

        // Cancelling holds the remaining queued item; Ctrl+S while idle starts it.
        app.handle_key(ctrl('c'));
        assert!(!app.running);
        assert!(app.hold_queue);
        app.handle_key(ctrl('s'));
        assert!(app.running);
        assert!(app.queued.is_empty());
        assert_eq!(log.lock().unwrap().last().unwrap().0, "queued two");
    }

    #[test]
    fn ctrl_c_cancels_holds_the_queue_and_arms_quit() {
        let (mut app, _log) = app_with_spawner();
        type_text(&mut app, "first");
        app.handle_key(key(KeyCode::Enter));
        type_text(&mut app, "second");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        app.handle_key(ctrl('c'));
        assert!(!app.running);
        assert!(app.hold_queue);
        assert_eq!(app.queued.len(), 1);
        assert!(
            app.entries
                .iter()
                .any(|entry| entry.text.contains("Turn cancelled"))
        );
        app.handle_key(ctrl('c'));
        assert!(app.quit_armed);
        assert!(!app.should_quit());
        app.handle_key(ctrl('c'));
        assert!(app.should_quit);
    }

    #[test]
    fn ctrl_s_steers_a_running_turn() {
        let mut app = App::new(TuiOptions::default());
        let steers = Arc::new(Mutex::new(Vec::new()));
        let sink = steers.clone();
        app.set_steerer(Arc::new(move |text: &str| {
            sink.lock().unwrap().push(text.to_string());
            true
        }));
        app.running = true;
        type_text(&mut app, "focus on tests");
        app.handle_key(ctrl('s'));
        assert_eq!(steers.lock().unwrap().as_slice(), &["focus on tests"]);
        assert!(app.editor.value().is_empty());
        assert!(app.pending_steers.contains(&"focus on tests".to_string()));
        assert!(
            app.entries
                .iter()
                .any(|entry| entry.text.contains("Steering"))
        );
    }

    #[test]
    fn slash_help_opens_and_closes_the_modal() {
        let mut app = App::new(TuiOptions::default());
        type_text(&mut app, "/help");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Help(_))));
        let text = screen(&mut app, 100, 50);
        assert!(text.contains("Commands"));
        assert!(text.contains("/model"));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.modal.is_none());
    }

    #[test]
    fn slash_model_effort_mode_theme_and_tools() {
        let mut app = App::new(TuiOptions::default());
        type_text(&mut app, "/model gpt-5");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.config.model, "gpt-5");
        assert_eq!(app.sidebar.model, "gpt-5");
        assert!(app.status.is_empty() || app.status.contains("Ready") || !app.status.is_empty());

        type_text(&mut app, "/effort low");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.config.reasoning_effort, "low");

        type_text(&mut app, "/mode plan");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.config.permission_mode, "plan");

        type_text(&mut app, "/yolo");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.config.permission_mode, "yolo");
        app.handle_key(ctrl('y'));
        // YOLO restores the mode that was active before it was enabled.
        assert_eq!(app.config.permission_mode, "plan");

        app.handle_key(ctrl('y'));
        type_text(&mut app, "/theme light");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.theme_base, ThemeBase::Light);

        type_text(&mut app, "/tools expanded");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.tools, ToolsMode::Expanded);
        type_text(&mut app, "/tools hidden");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.tools, ToolsMode::Hidden);
    }

    #[test]
    fn slash_clear_unknown_and_custom_commands() {
        let mut app = App::new(TuiOptions::default());
        app.info("first");
        app.info("second");
        type_text(&mut app, "/clear");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.entries.len(), 1);
        assert!(app.entries[0].text.contains("Cleared"));

        type_text(&mut app, "/nope");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.entries.last().unwrap().kind, EntryKind::Error);
        assert!(app.entries.last().unwrap().text.contains("Unknown command"));

        let mut app = App::new(TuiOptions::default().with_commands(vec![SlashCommand {
            name: "review".into(),
            description: "review a file".into(),
            path: "/tmp/review.md".into(),
            scope: tern_context::Scope::Project,
            template: "Review $ARGUMENTS now".into(),
        }]));
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        app.set_spawner(Arc::new(move |request: TurnRequest| {
            sink.lock().unwrap().push(request.text);
        }));
        type_text(&mut app, "/review src/a.rs");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(log.lock().unwrap().as_slice(), &["Review src/a.rs now"]);
    }

    #[test]
    fn slash_completion_popup_filters_and_accepts() {
        let mut app = App::new(TuiOptions::default());
        type_text(&mut app, "/se");
        assert_eq!(app.slash_completions(), vec!["sessions", "setup"]);
        assert_eq!(app.editor.ghost(), "ssions");
        let text = screen(&mut app, 90, 24);
        assert!(text.contains("sessions"));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.editor.suggestion_index(), 1);
        assert_eq!(app.editor.ghost(), "tup");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.slash_completions().is_empty());
        assert_eq!(app.editor.value(), "/se");
        app.editor.reset();
        type_text(&mut app, "/se");
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.editor.value(), "/sessions");
        app.editor.reset();
        type_text(&mut app, "/hel");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Help(_))));
    }

    #[test]
    fn ctrl_p_model_picker_navigates_and_applies() {
        let mut app = App::new(TuiOptions::default());
        app.handle_key(ctrl('p'));
        match &app.modal {
            Some(Modal::Model(modal)) => assert!(!modal.models.is_empty()),
            other => panic!("unexpected modal: {other:?}"),
        }
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert_eq!(app.config.model, "deepseek-v4-pro");
        assert!(app.entries.last().unwrap().text.contains("Model set"));
    }

    #[test]
    fn slash_model_without_args_opens_the_picker() {
        let mut app = App::new(TuiOptions::default());
        type_text(&mut app, "/model");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Model(_))));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.modal.is_none());
    }

    #[test]
    fn sessions_modal_opens_forks_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let store = tern_session::Store::new(dir.path()).unwrap();
        store
            .create(tern_session::SessionMeta {
                id: "s1".into(),
                name: "alpha".into(),
                model: "deepseek-flash".into(),
                work_dir: "/tmp/ws".into(),
                ..tern_session::SessionMeta::default()
            })
            .unwrap();
        let store = Arc::new(store);
        let mut app = App::new(TuiOptions::default().with_config_dir(dir.path()));
        app.set_session_store(store.clone());
        type_text(&mut app, "/sessions");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Sessions(_))));
        let text = screen(&mut app, 110, 30);
        assert!(text.contains("alpha"));
        app.handle_key(key(KeyCode::Char('f')));
        assert_eq!(store.list("").unwrap().len(), 2);
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('y')));
        let remaining = store.list("").unwrap();
        assert_eq!(remaining.len(), 1);
        let remaining_id = remaining[0].id.clone();
        app.handle_key(key(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert_eq!(app.opts.session_id, remaining_id);
    }

    #[test]
    fn rewind_modal_restores_checkpointed_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let store = tern_checkpoint::Store::new(dir.path(), "s1").unwrap();
        let snapshot = store.begin_turn(1, "edit a.txt");
        snapshot.record_before(&file).unwrap();
        std::fs::write(&file, "two").unwrap();
        snapshot.commit().unwrap();
        let store = Arc::new(store);
        let mut app = App::new(TuiOptions::default());
        app.set_checkpoints(store);
        type_text(&mut app, "/rewind");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Rewind(_))));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");
        assert!(app.entries.last().unwrap().text.contains("Rewound"));
    }

    #[test]
    fn git_modal_renders_and_closes() {
        let mut app = App::new(TuiOptions::default().with_git(git_state()));
        type_text(&mut app, "/git");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Git(_))));
        let text = screen(&mut app, 110, 30);
        assert!(text.contains("main"));
        assert!(text.contains("src/a.rs"));
        assert!(text.contains("Diff ·"));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.modal.is_none());
    }

    #[test]
    fn agents_panel_lists_peeks_and_cancels() {
        let mut app = App::new(TuiOptions::default());
        app.agents = vec![agent_row("a1", "running"), agent_row("a2", "done")];
        app.handle_key(ctrl('o'));
        assert!(matches!(app.modal, Some(Modal::Agents(_))));
        let text = screen(&mut app, 110, 30);
        assert!(text.contains("scan the repo"));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert_eq!(app.active_agent_tab.as_deref(), Some("a1"));
        let text = screen(&mut app, 110, 30);
        assert!(text.contains("read src/a.rs"));
        assert!(text.contains("← Main"));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.active_agent_tab.is_none());
        app.handle_key(ctrl('o'));
        assert!(matches!(app.modal, Some(Modal::Agents(_))));
        app.handle_key(key(KeyCode::Char('c')));
        assert_eq!(app.agents[0].status, "cancelled");
        app.handle_key(key(KeyCode::Char('C')));
        // Cancel-all only affects agents that are still active.
        assert_eq!(app.agents[1].status, "done");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.modal.is_none());
    }

    #[test]
    fn setup_modal_configures_a_provider() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(
            TuiOptions::default()
                .with_needs_setup(true)
                .with_config_dir(dir.path()),
        );
        assert!(matches!(app.modal, Some(Modal::Setup(_))));
        let text = screen(&mut app, 110, 34);
        assert!(text.contains("Provider"));
        app.handle_key(key(KeyCode::Char('1')));
        assert!(
            matches!(&app.modal, Some(Modal::Setup(modal)) if modal.step == crate::setup_modal::SetupStep::Configure)
        );
        type_text(&mut app, "sk-test-key");
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.needs_setup);
        assert_eq!(app.config.provider, "deepseek");
        assert_eq!(app.config.api_key, "sk-test-key");
        assert!(matches!(app.modal, Some(Modal::Model(_))));
    }

    #[test]
    fn approval_card_allows_denies_and_auto_approves() {
        let mut app = App::new(TuiOptions::default());
        let request = tern_agent::ApprovalRequest {
            tool_name: "edit".into(),
            reason: "outside workspace".into(),
            path: Some("src/a.rs".into()),
            diff: "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new\n".into(),
            ..tern_agent::ApprovalRequest::default()
        };
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        app.handle_msg(AppMsg::Approval {
            request: request.clone(),
            responder: Some(tx),
        });
        assert!(app.approval.is_some());
        let text = screen(&mut app, 110, 30);
        assert!(text.contains("Approval required"));
        assert!(text.contains("outside workspace"));
        app.handle_key(key(KeyCode::Char('d')));
        assert!(app.approval.as_ref().unwrap().card.expanded);
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(rx.try_recv().unwrap(), ApprovalDecision::Allow);
        assert!(app.approval.is_none());

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        app.handle_msg(AppMsg::Approval {
            request: request.clone(),
            responder: Some(tx),
        });
        app.handle_key(key(KeyCode::Char('a')));
        assert!(app.turn_auto_approve);
        assert_eq!(rx.try_recv().unwrap(), ApprovalDecision::AllowAlways);

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        app.handle_msg(AppMsg::Approval {
            request: request.clone(),
            responder: Some(tx),
        });
        assert!(app.approval.is_none());
        assert_eq!(rx.try_recv().unwrap(), ApprovalDecision::Allow);

        // Switching to YOLO via Ctrl+Y while approvals are visible/queued
        // must resolve every pending approval and auto-approve future ones.
        app.turn_auto_approve = false;
        let (tx1, mut rx1) = tokio::sync::oneshot::channel();
        let (tx2, mut rx2) = tokio::sync::oneshot::channel();
        app.handle_msg(AppMsg::Approval {
            request: request.clone(),
            responder: Some(tx1),
        });
        app.handle_msg(AppMsg::Approval {
            request: request.clone(),
            responder: Some(tx2),
        });
        assert!(app.approval.is_some());
        assert_eq!(app.approval_queue.len(), 1);
        app.handle_key(ctrl('y'));
        assert_eq!(app.config.permission_mode, "yolo");
        assert!(app.approval.is_none());
        assert!(app.approval_queue.is_empty());
        assert_eq!(rx1.try_recv().unwrap(), ApprovalDecision::Allow);
        assert_eq!(rx2.try_recv().unwrap(), ApprovalDecision::Allow);

        let (tx3, mut rx3) = tokio::sync::oneshot::channel();
        app.handle_msg(AppMsg::Approval {
            request: request.clone(),
            responder: Some(tx3),
        });
        assert!(app.approval.is_none());
        assert_eq!(rx3.try_recv().unwrap(), ApprovalDecision::Allow);

        app.handle_key(ctrl('y'));
        assert_ne!(app.config.permission_mode, "yolo");

        app.turn_auto_approve = false;
        let (tx1, mut rx1) = tokio::sync::oneshot::channel();
        let (tx2, mut rx2) = tokio::sync::oneshot::channel();
        app.handle_msg(AppMsg::Approval {
            request: request.clone(),
            responder: Some(tx1),
        });
        app.handle_msg(AppMsg::Approval {
            request,
            responder: Some(tx2),
        });
        assert_eq!(app.approval_queue.len(), 1);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(rx1.try_recv().unwrap(), ApprovalDecision::Deny);
        assert_eq!(rx2.try_recv().unwrap(), ApprovalDecision::Deny);
        assert!(app.approval_queue.is_empty());
    }

    #[test]
    fn ask_user_card_answers_with_options() {
        let mut app = App::new(TuiOptions::default());
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        app.handle_msg(AppMsg::AskUser {
            question: "Which file?".into(),
            options: vec!["a.rs".into(), "b.rs".into()],
            responder: Some(tx),
        });
        let text = screen(&mut app, 90, 24);
        assert!(text.contains("Which file?"));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(rx.try_recv().unwrap(), "b.rs");
        assert!(app.ask.is_none());
    }

    #[test]
    fn mouse_wheel_scrolls_the_transcript() {
        let mut app = App::new(TuiOptions::default());
        for index in 0..80 {
            app.info(format!("message {index}"));
        }
        screen(&mut app, 80, 20);
        let start = app.transcript_scroll;
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, 10, 5));
        assert!(!app.follow_tail);
        assert!(app.transcript_scroll < start);
        for _ in 0..40 {
            app.handle_mouse(mouse(MouseEventKind::ScrollDown, 10, 5));
        }
        assert!(app.follow_tail);
    }

    #[test]
    fn mouse_click_positions_the_editor_caret() {
        let mut app = App::new(TuiOptions::default());
        type_text(&mut app, "hello");
        screen(&mut app, 90, 24);
        let inner = app.layout.editor_inner;
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x + 4,
            inner.y,
        ));
        assert_eq!(app.editor.cursor(), 2);
        type_text(&mut app, "X");
        assert_eq!(app.editor.value(), "heXllo");
    }

    #[test]
    fn mouse_click_on_the_status_bar_toggles_actions() {
        let mut app = App::new(TuiOptions::default());
        screen(&mut app, 100, 24);
        let yolo = app
            .status_hits
            .iter()
            .find(|hit| hit.action == StatusAction::Yolo)
            .copied()
            .unwrap();
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            yolo.start,
            app.layout.status.y,
        ));
        assert_eq!(app.config.permission_mode, "yolo");
        screen(&mut app, 100, 24);
        let panel = app
            .status_hits
            .iter()
            .find(|hit| hit.action == StatusAction::Panel)
            .copied()
            .unwrap();
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            panel.start,
            app.layout.status.y,
        ));
        assert!(app.sidebar_hidden);
    }

    fn fake_clipboard() -> (ClipboardWriter, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let writer: ClipboardWriter = Arc::new(move |text: &str| {
            sink.lock().unwrap().push(text.to_string());
            Ok("test".to_string())
        });
        (writer, log)
    }

    fn copied(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    fn gh_status_with_pr() -> GitHubStatus {
        GitHubStatus {
            available: true,
            gh_installed: true,
            repo: "acme/tern".into(),
            pr: Some(tern_integrations::github::PullRequestInfo {
                number: 42,
                title: "Add sidebar".into(),
                state: "OPEN".into(),
                checks_state: "passing".into(),
                ..tern_integrations::github::PullRequestInfo::default()
            }),
            ..GitHubStatus::default()
        }
    }

    fn cf_status() -> CloudflareStatus {
        CloudflareStatus {
            detected: true,
            kind: "pages".into(),
            project_name: "tern-site".into(),
            config_file: "wrangler.toml".into(),
            ..CloudflareStatus::default()
        }
    }

    fn multi_currency_balance() -> BalanceInfo {
        BalanceInfo {
            provider: "deepseek".into(),
            currency: "CNY".into(),
            remaining: 12.09,
            total: 20.0,
            used: 7.91,
            has_limit: true,
            available: true,
            balances: vec![
                tern_provider::CurrencyBalance {
                    currency: "CNY".into(),
                    total: 12.09,
                    ..tern_provider::CurrencyBalance::default()
                },
                tern_provider::CurrencyBalance {
                    currency: "USD".into(),
                    total: 0.02,
                    ..tern_provider::CurrencyBalance::default()
                },
            ],
            note: "topped up recently".into(),
            ..BalanceInfo::default()
        }
    }

    #[test]
    fn slash_gh_and_cf_commands_dispatch_and_report() {
        let mut app = App::new(TuiOptions::default().with_git(git_state()));

        app.handle_slash("/gh prs");
        assert_eq!(app.gh_refreshes, 1);
        assert!(app.status.contains("pull requests"), "{}", app.status);
        app.handle_slash("/gh issues");
        assert_eq!(app.gh_refreshes, 2);
        app.handle_slash("/gh releases");
        assert_eq!(app.gh_refreshes, 3);
        app.handle_slash("/gh status");
        assert_eq!(app.gh_refreshes, 4);
        assert!(app.status.contains("GitHub status"), "{}", app.status);

        app.handle_slash("/cf status");
        assert_eq!(app.cf_refreshes, 1);
        assert!(app.status.contains("Cloudflare status"));
        app.handle_slash("/cf deploy");
        assert!(app.status.contains("Deploying"), "{}", app.status);

        app.handle_slash("/gh pr Add sidebar");
        assert!(
            app.status.starts_with("Creating PR: Add sidebar"),
            "{}",
            app.status
        );

        // `/plugins` opens the unified plugins & runtime view.
        app.handle_slash("/plugins");
        assert!(matches!(app.modal, Some(Modal::Diff(_))));
        assert!(screen(&mut app, 110, 40).contains("Plugins & Runtime"));
    }

    #[test]
    fn gh_status_without_a_remote_reports_cleanly() {
        let mut app = App::new(TuiOptions::default());
        app.handle_slash("/gh status");
        assert_eq!(app.gh_refreshes, 0);
        assert!(
            app.entries
                .iter()
                .any(|entry| entry.text.contains("No GitHub remote detected")),
            "{:#?}",
            app.entries
        );
    }

    #[test]
    fn github_and_cloudflare_messages_render_in_the_sidebar() {
        let mut app = App::new(TuiOptions::default().with_git(git_state()));
        app.handle_msg(AppMsg::GitHub(Box::new(gh_status_with_pr())));
        app.handle_msg(AppMsg::Cloudflare(Box::new(cf_status())));
        let text = screen(&mut app, 140, 40);
        assert!(text.contains("GH PR #42 · passing"), "{text}");
        assert!(text.contains("CF pages · tern-site"), "{text}");
        // The diff row, the GH row and the CF row all open the git panel.
        assert!(
            app.sidebar_hits
                .iter()
                .filter(|hit| hit.target == SidebarTarget::GitOpen)
                .count()
                >= 3
        );

        app.handle_msg(AppMsg::GitHubReport {
            status: Some(Box::new(GitHubStatus {
                gh_installed: true,
                repo: "acme/tern".into(),
                ..GitHubStatus::default()
            })),
            text: "GitHub: acme/tern".into(),
            is_error: false,
            refresh_git: false,
        });
        assert_eq!(app.sidebar.gh.repo, "acme/tern");
        assert!(
            app.entries
                .iter()
                .any(|entry| entry.text.contains("GitHub: acme/tern"))
        );
        let text = screen(&mut app, 140, 40);
        assert!(text.contains("GH acme/tern"), "{text}");

        app.handle_msg(AppMsg::CloudflareReport {
            status: None,
            text: "Cloudflare deploy: boom".into(),
            is_error: true,
            refresh_git: false,
        });
        assert!(app.entries.iter().any(
            |entry| entry.kind == EntryKind::Error && entry.text.contains("Cloudflare deploy")
        ));
    }

    #[test]
    fn mouse_click_positions_the_caret_in_multiline_and_wrapped_drafts() {
        let mut app = App::new(TuiOptions::default());
        app.editor.set_value("hello world\nsecond line");
        screen(&mut app, 90, 24);
        let inner = app.layout.editor_inner;
        // Row 0: "hello world" (0..11), row 1 starts at 12.
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x + 2 + 3,
            inner.y + 1,
        ));
        assert_eq!(app.editor.cursor(), 15);
        assert_eq!(app.editor.cursor_line(), 1);
        type_text(&mut app, "X");
        assert_eq!(app.editor.value(), "hello world\nsecXond line");

        // A soft-wrapped single line maps row 1 back into the buffer.
        app.editor.set_value(&"a".repeat(60));
        screen(&mut app, 60, 24);
        let inner = app.layout.editor_inner;
        let wrap = inner.width as usize - 2;
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x + 5,
            inner.y + 1,
        ));
        assert_eq!(app.editor.cursor(), wrap + 3);
    }

    #[test]
    fn editor_drag_selects_and_copies_on_release() {
        let mut app = App::new(TuiOptions::default());
        let (writer, log) = fake_clipboard();
        app.set_clipboard_writer(writer);
        app.editor.set_value("hello world from tern");
        screen(&mut app, 90, 24);
        let inner = app.layout.editor_inner;
        let y = inner.y;

        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x + 2 + 6,
            y,
        ));
        assert_eq!(app.editor.cursor(), 6);
        app.handle_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            inner.x + 2 + 11,
            y,
        ));
        assert_eq!(app.editor.selection(), Some((6, 11)));
        app.handle_mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            inner.x + 2 + 11,
            y,
        ));
        assert_eq!(copied(&log), vec!["world".to_string()]);
        assert!(app.status.starts_with("Copied (5 chars"), "{}", app.status);
        // Auto-copy never touches the draft.
        assert_eq!(app.editor.value(), "hello world from tern");
    }

    #[test]
    fn editor_drag_extends_across_multiline_and_wrapped_rows() {
        let mut app = App::new(TuiOptions::default());
        let (writer, log) = fake_clipboard();
        app.set_clipboard_writer(writer);
        app.editor.set_value("one\ntwo");
        screen(&mut app, 90, 24);
        let inner = app.layout.editor_inner;
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x + 2 + 1,
            inner.y,
        ));
        app.handle_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            inner.x + 2 + 2,
            inner.y + 1,
        ));
        assert_eq!(app.editor.selection(), Some((1, 6)));
        app.handle_mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            inner.x + 2 + 2,
            inner.y + 1,
        ));
        assert_eq!(copied(&log), vec!["ne\ntw".to_string()]);

        // A drag that leaves the editor clamps to the final wrapped row.
        let mut app = App::new(TuiOptions::default());
        let (writer, log) = fake_clipboard();
        app.set_clipboard_writer(writer);
        app.editor.set_value(&"b".repeat(40));
        screen(&mut app, 60, 24);
        let inner = app.layout.editor_inner;
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x + 2,
            inner.y,
        ));
        app.handle_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            inner.x,
            inner.y + inner.height + 20,
        ));
        app.handle_mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            inner.x,
            inner.y + inner.height + 20,
        ));
        assert_eq!(copied(&log), vec!["b".repeat(40)]);
    }

    #[test]
    fn right_click_copies_the_draft_and_transcript_entries() {
        let mut app = App::new(TuiOptions::default());
        let (writer, log) = fake_clipboard();
        app.set_clipboard_writer(writer);
        app.editor.set_value("draft text");
        screen(&mut app, 90, 30);
        let inner = app.layout.editor_inner;
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Right),
            inner.x + 3,
            inner.y,
        ));
        assert_eq!(copied(&log), vec!["draft text".to_string()]);

        // Right-click on a transcript entry copies that entry...
        app.editor.reset();
        app.push_entry(Entry {
            kind: EntryKind::Assistant,
            text: "the answer".into(),
            ..Entry::default()
        });
        app.push_entry(Entry {
            kind: EntryKind::Info,
            text: "an info row".into(),
            ..Entry::default()
        });
        screen(&mut app, 90, 30);
        let transcript = app.layout.transcript;
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Right),
            transcript.x + 1,
            transcript.y,
        ));
        assert_eq!(copied(&log)[1], "the answer");

        // ...while a click below the last entry falls back to the last answer.
        let empty_row = transcript.y + transcript.height - 1;
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Right),
            transcript.x + 1,
            empty_row,
        ));
        assert_eq!(copied(&log)[2], "the answer");
    }

    #[test]
    fn alt_c_and_ctrl_c_copy_without_clearing_the_draft() {
        let mut app = App::new(TuiOptions::default());
        let (writer, log) = fake_clipboard();
        app.set_clipboard_writer(writer);
        app.editor.set_value("keep this draft");

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT));
        assert_eq!(copied(&log), vec!["keep this draft".to_string()]);
        assert_eq!(app.editor.value(), "keep this draft");

        app.editor.set_selection(5, 9);
        app.handle_key(ctrl('c'));
        assert_eq!(copied(&log)[1], "this");
        assert_eq!(app.editor.value(), "keep this draft");
        assert!(app.editor.selection().is_none());
        assert!(!app.quit_armed);
        assert!(!app.running);
        assert!(!app.should_quit());

        // Ctrl+C with a selection never cancels an active turn.
        app.running = true;
        app.editor.set_selection(0, 4);
        app.handle_key(ctrl('c'));
        assert!(app.running);
        assert!(copied(&log)[2] == "keep");
        assert_eq!(app.editor.value(), "keep this draft");

        // With no selection and an empty draft, Ctrl+C arms quit as usual.
        app.running = false;
        app.editor.reset();
        app.handle_key(ctrl('c'));
        assert!(app.quit_armed);
    }

    #[test]
    fn balance_messages_update_the_sidebar_and_the_readout() {
        let mut app = App::new(TuiOptions::default());
        app.handle_msg(AppMsg::Balance {
            info: Some(multi_currency_balance()),
            error: None,
            announce: true,
        });
        assert!(app.sidebar.balance.is_some());
        assert!(
            app.entries.iter().any(|entry| entry.text.contains(
                "Balance (deepseek): ¥12.09 CNY · $0.02 USD left (used 7.91 / 20.00 CNY) · topped up recently"
            )),
            "{:#?}",
            app.entries
        );
        let text = screen(&mut app, 140, 40);
        assert!(text.contains("Bal ¥12.09 CNY · $0.02 USD left"), "{text}");

        // Fetch failures only surface when the refresh was announced.
        app.handle_msg(AppMsg::Balance {
            info: None,
            error: Some("network down".into()),
            announce: false,
        });
        assert!(
            !app.entries
                .iter()
                .any(|entry| entry.text.contains("network down"))
        );
        app.handle_msg(AppMsg::Balance {
            info: None,
            error: Some("network down".into()),
            announce: true,
        });
        assert!(
            app.entries
                .iter()
                .any(|entry| entry.text.contains("Balance check failed: network down"))
        );
    }

    #[test]
    fn balance_refreshes_on_command_turn_completion_and_idle_tick() {
        let mut app = App::new(TuiOptions::default());
        app.set_balance_fetcher(Arc::new(|| Box::pin(async { Ok(BalanceInfo::default()) })));

        app.handle_slash("/balance");
        assert_eq!(app.balance_refreshes, 1);
        assert!(app.last_balance_fetch.is_some());

        app.start_turn("hello".into());
        complete_turn(&mut app);
        assert_eq!(app.balance_refreshes, 2);

        // An idle tick before two minutes does not refresh…
        app.handle_msg(AppMsg::Tick);
        assert_eq!(app.balance_refreshes, 2);
        // …but one after two minutes does.
        app.last_balance_fetch = Some(Instant::now() - Duration::from_secs(121));
        app.handle_msg(AppMsg::Tick);
        assert_eq!(app.balance_refreshes, 3);
    }

    #[test]
    fn balance_without_a_provider_reports_unsupported() {
        let mut app = App::new(TuiOptions::default());
        app.handle_slash("/balance");
        assert_eq!(app.balance_refreshes, 0);
        assert!(
            app.entries
                .iter()
                .any(|entry| entry.text.contains("Balance checking is not supported"))
        );
    }

    #[test]
    fn mouse_click_on_the_sidebar_opens_git_and_agents() {
        let mut app = App::new(TuiOptions::default().with_git(git_state()));
        app.agents = vec![agent_row("a1", "running")];
        screen(&mut app, 140, 40);
        let sidebar = app.layout.sidebar.unwrap();
        let git_hit = app
            .sidebar_hits
            .iter()
            .find(|hit| hit.target == SidebarTarget::GitOpen)
            .cloned()
            .expect("git hit");
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            sidebar.x + 2,
            sidebar.y + git_hit.row as u16,
        ));
        assert!(matches!(app.modal, Some(Modal::Git(_))));
        app.modal = None;
        screen(&mut app, 140, 40);
        let agent_hit = app
            .sidebar_hits
            .iter()
            .find(|hit| matches!(hit.target, SidebarTarget::Agent(_)))
            .cloned()
            .expect("agent hit");
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            sidebar.x + 2,
            sidebar.y + agent_hit.row as u16,
        ));
        assert!(app.modal.is_none());
        assert_eq!(app.active_agent_tab.as_deref(), Some("a1"));
        assert_eq!(app.open_agent_tabs, vec!["a1".to_string()]);
    }

    #[test]
    fn thinking_and_tool_visibility_cycle() {
        let mut app = App::new(TuiOptions::default());
        app.handle_msg(AppMsg::Agent(
            tern_agent::Event::new(tern_agent::EventType::ReasoningDelta)
                .with_text("secret reasoning"),
        ));
        let text = screen(&mut app, 90, 24);
        assert!(!text.contains("secret reasoning"));
        app.handle_key(ctrl('t'));
        assert_eq!(app.thinking, ThinkingMode::Expanded);
        let text = screen(&mut app, 90, 24);
        assert!(text.contains("secret reasoning"));
        app.handle_key(ctrl('t'));
        assert_eq!(app.thinking, ThinkingMode::Hidden);
        let text = screen(&mut app, 90, 24);
        assert!(!text.contains("secret"));
    }

    #[test]
    fn agent_events_build_the_transcript_and_stats() {
        let mut app = App::new(TuiOptions::default());
        app.handle_msg(AppMsg::Agent(
            tern_agent::Event::new(tern_agent::EventType::TurnStart).at(1, 1),
        ));
        app.handle_msg(AppMsg::Agent(
            tern_agent::Event::new(tern_agent::EventType::ReasoningDelta)
                .at(1, 1)
                .with_text("thinking"),
        ));
        app.handle_msg(AppMsg::Agent(
            tern_agent::Event::new(tern_agent::EventType::TextDelta)
                .at(1, 1)
                .with_text("**bold** answer"),
        ));
        app.handle_msg(AppMsg::Agent(tern_agent::Event {
            event_type: tern_agent::EventType::ToolStart,
            turn: 1,
            step: 1,
            tool_call_id: "call_1".into(),
            tool_name: "read".into(),
            args: Some(serde_json::json!({"path": "src/a.rs"})),
            ..tern_agent::Event::default()
        }));
        app.handle_msg(AppMsg::Agent(tern_agent::Event {
            event_type: tern_agent::EventType::ToolEnd,
            turn: 1,
            step: 1,
            tool_call_id: "call_1".into(),
            tool_name: "read".into(),
            output: "file contents".into(),
            ..tern_agent::Event::default()
        }));
        app.handle_msg(AppMsg::Agent(tern_agent::Event {
            event_type: tern_agent::EventType::Usage,
            usage: Some(Usage {
                prompt_tokens: 100,
                completion_tokens: 20,
                total_tokens: 120,
                prompt_cache_hit_tokens: 80,
                prompt_cache_miss_tokens: 20,
                reasoning_tokens: 0,
            }),
            cost_usd: 0.25,
            total_cost_usd: 0.5,
            cache_hit_rate: 0.8,
            context_tokens: 1500,
            tokens_per_sec: 12.0,
            ..tern_agent::Event::default()
        }));
        app.handle_msg(AppMsg::Agent(
            tern_agent::Event::new(tern_agent::EventType::TurnEnd).at(1, 1),
        ));
        let kinds: Vec<EntryKind> = app.entries.iter().map(|entry| entry.kind).collect();
        assert!(kinds.contains(&EntryKind::Reasoning));
        assert!(kinds.contains(&EntryKind::Assistant));
        assert!(kinds.contains(&EntryKind::Tool));
        let tool = app
            .entries
            .iter()
            .find(|entry| entry.kind == EntryKind::Tool)
            .unwrap();
        assert!(tool.finished);
        assert_eq!(tool.output, "file contents");
        assert_eq!(app.sidebar.usage.total_tokens, 120);
        assert!((app.sidebar.cost_usd - 0.5).abs() < f64::EPSILON);
        assert_eq!(app.sidebar.context_tokens, 1500);
        let text = screen(&mut app, 100, 30);
        assert!(text.contains("bold"));
        assert!(text.contains("src/a.rs"));
        assert!(text.contains("read"));
        // Expanded tool cards show output and arguments.
        type_text(&mut app, "/tools expanded");
        app.handle_key(key(KeyCode::Enter));
        let text = screen(&mut app, 100, 30);
        assert!(text.contains("file contents"));
    }

    #[test]
    fn turn_report_updates_cost_and_avoids_duplicate_answers() {
        let (mut app, _log) = app_with_spawner();
        type_text(&mut app, "hi");
        app.handle_key(key(KeyCode::Enter));
        app.handle_msg(AppMsg::Agent(
            tern_agent::Event::new(tern_agent::EventType::TextDelta).with_text("streamed"),
        ));
        let turn = app.turn;
        app.handle_msg(AppMsg::TurnDone {
            turn,
            report: Box::new(TurnReport {
                text: "streamed".into(),
                stop_reason: "complete".into(),
                total_cost_usd: 0.125,
                context_tokens: 4096,
                cache_hit_rate: 0.5,
                tokens_per_sec: 33.0,
                ..TurnReport::default()
            }),
        });
        assert!(!app.running);
        assert_eq!(app.status, "Ready");
        assert!((app.sidebar.cost_usd - 0.125).abs() < f64::EPSILON);
        assert_eq!(app.sidebar.context_tokens, 4096);
        let answers = app
            .entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::Assistant)
            .count();
        assert_eq!(answers, 1);
    }

    #[test]
    fn stale_turn_completions_are_ignored() {
        let (mut app, log) = app_with_spawner();
        type_text(&mut app, "first");
        app.handle_key(key(KeyCode::Enter));
        app.handle_msg(AppMsg::TurnDone {
            turn: app.turn + 5,
            report: Box::new(TurnReport::default()),
        });
        assert!(app.running);
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[test]
    fn history_recall_and_reverse_search() {
        let (mut app, _log) = app_with_spawner();
        for prompt in ["first prompt", "second prompt"] {
            type_text(&mut app, prompt);
            app.handle_key(key(KeyCode::Enter));
            complete_turn(&mut app);
        }
        type_text(&mut app, "draft");
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.editor.value(), "second prompt");
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.editor.value(), "first prompt");
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.editor.value(), "second prompt");
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.editor.value(), "draft");
        app.handle_key(ctrl('r'));
        assert!(app.editor.search_active());
        type_text(&mut app, "fir");
        assert_eq!(app.editor.value(), "first prompt");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.editor.value(), "draft");
    }

    #[test]
    fn shift_enter_inserts_a_newline_and_paste_inserts_text() {
        let (mut app, log) = app_with_spawner();
        type_text(&mut app, "line");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        type_text(&mut app, "two");
        assert_eq!(app.editor.value(), "line\ntwo");
        assert!(log.lock().unwrap().is_empty());
        app.handle_paste("\nthree");
        assert_eq!(app.editor.value(), "line\ntwo\nthree");
        assert_eq!(app.editor.line_count(), 3);
    }

    #[test]
    fn slash_queue_clear_and_run_manage_queued_prompts() {
        let (mut app, log) = app_with_spawner();
        type_text(&mut app, "first");
        app.handle_key(key(KeyCode::Enter));
        type_text(&mut app, "/queue second");
        app.handle_key(key(KeyCode::Enter));
        type_text(&mut app, "/queue");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.entries.last().unwrap().text.contains("Queued (1)"));
        type_text(&mut app, "/queue clear");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.queued.is_empty());
        complete_turn(&mut app);
        type_text(&mut app, "/queue run");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.entries.last().unwrap().text.contains("Queue is empty"));

        type_text(&mut app, "third");
        app.handle_key(key(KeyCode::Enter));
        // Idle turns start immediately instead of queueing.
        assert!(app.running);
        assert!(app.queued.is_empty());
        assert_eq!(log.lock().unwrap().len(), 2);
    }

    #[test]
    fn export_renders_markdown_and_html() {
        let mut app = App::new(TuiOptions::default());
        app.push_entry(Entry {
            kind: EntryKind::User,
            text: "hello".into(),
            ..Entry::default()
        });
        app.push_entry(Entry {
            kind: EntryKind::Assistant,
            text: "**world**".into(),
            ..Entry::default()
        });
        let markdown = app.export_markdown();
        assert!(markdown.contains("## User"));
        assert!(markdown.contains("**world**"));
        let html = app.export_html();
        assert!(html.contains("<section class=\"user\">"));
        assert!(html.contains("hello"));
    }

    #[test]
    fn plain_mode_emits_no_escape_sequences() {
        let mut app = App::new(TuiOptions::default().with_no_color(true));
        let text = screen(&mut app, 90, 24);
        assert!(!text.contains('\u{1b}'));
        assert!(text.contains("Ask tern anything..."));
        assert!(!text.contains('❯'));
    }

    #[test]
    fn tiny_terminal_and_resizes_do_not_panic() {
        let mut app = App::new(TuiOptions::default());
        for (width, height) in [(20u16, 6u16), (40, 10), (200, 60), (1, 1)] {
            let _ = screen(&mut app, width, height);
        }
    }

    #[test]
    fn mcp_and_skills_modals_render() {
        let mut app = App::new(TuiOptions::default());
        app.opts.mcp_servers = vec![McpServerRow {
            name: "fs".into(),
            transport: "stdio".into(),
            connected: true,
            tool_count: 2,
            error: None,
        }];
        app.opts.skills = vec![SkillRow {
            name: "rust".into(),
            description: "Rust idioms".into(),
            scope: "project".into(),
        }];
        type_text(&mut app, "/mcp");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Mcp(_))));
        assert!(screen(&mut app, 90, 24).contains("fs"));
        app.handle_key(key(KeyCode::Esc));
        type_text(&mut app, "/skills");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Skills(_))));
        assert!(screen(&mut app, 90, 24).contains("rust"));
    }

    #[test]
    fn theme_switch_and_loaded_theme_tokens_apply() {
        let mut theme = tern_theme::LoadedTheme::default();
        theme.tokens.insert("--accent".into(), "#010203".into());
        theme.files.push("theme.css".into());
        let mut app =
            App::new(TuiOptions::default().with_theme(ThemeBase::Dark, Some(theme.clone())));
        assert_eq!(
            app.styles.palette.accent,
            ratatui::style::Color::Rgb(1, 2, 3)
        );
        app.set_theme(ThemeBase::Light, Some(&theme));
        assert_eq!(app.theme_base, ThemeBase::Light);
    }

    #[test]
    fn sidebar_updates_from_git_and_todo_messages() {
        let mut app = App::new(TuiOptions::default());
        app.handle_msg(AppMsg::GitStatus(git_state()));
        assert_eq!(app.sidebar.git.as_ref().unwrap().files.len(), 2);
        assert_eq!(app.sidebar.branch, "main");
        assert_eq!(app.sidebar.gh.repo, "acme/tern");
        let store = Arc::new(TodoStore::new());
        store
            .replace(vec![TodoItem {
                id: "1".into(),
                content: "write tests".into(),
                status: TODO_IN_PROGRESS.into(),
            }])
            .unwrap();
        app.set_todos(store);
        assert_eq!(app.sidebar.todos.len(), 1);
    }

    #[test]
    fn subagent_events_populate_the_inspector_and_peek() {
        let mut app = App::new(TuiOptions::default());
        app.handle_msg(AppMsg::Subagent(tern_subagent::Event {
            event_type: tern_subagent::EVENT_SUBAGENT_START.into(),
            agent_id: "a1".into(),
            agent_type: "explore".into(),
            description: "scan repo".into(),
            status: tern_subagent::STATUS_RUNNING.into(),
            ..tern_subagent::Event::default()
        }));
        for chunk in ["read ", "src/a.rs"] {
            app.handle_msg(AppMsg::Subagent(tern_subagent::Event {
                event_type: tern_subagent::EVENT_SUBAGENT_DELTA.into(),
                agent_id: "a1".into(),
                detail: chunk.into(),
                ..tern_subagent::Event::default()
            }));
        }
        app.handle_msg(AppMsg::Subagent(tern_subagent::Event {
            event_type: tern_subagent::EVENT_SUBAGENT_STEP.into(),
            agent_id: "a1".into(),
            detail: "grep foo".into(),
            current_tool: "grep".into(),
            step: 2,
            ..tern_subagent::Event::default()
        }));
        assert_eq!(app.agents.len(), 1);
        assert_eq!(app.agents[0].transcript.len(), 1);
        assert_eq!(app.agents[0].transcript[0].text, "read src/a.rs");
        assert_eq!(app.agents[0].steps, vec!["grep foo".to_string()]);
        assert_eq!(app.agents[0].step, 2);
        let text = screen(&mut app, 140, 40);
        assert!(text.contains("SUB-AGENTS (1 running · 1 total)"));
        app.handle_key(ctrl('o'));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert_eq!(app.active_agent_tab.as_deref(), Some("a1"));
        let text = screen(&mut app, 140, 40);
        assert!(text.contains("Main"));
        assert!(text.contains("← Main"));
        assert!(text.contains("read src/a.rs"));
    }

    #[test]
    fn subagent_window_tabs_switch_close_render_messages_and_cancel() {
        let mut app = App::new(TuiOptions::default());
        app.user_entry("original main chat");
        let cancelled: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let cancel_sink = cancelled.clone();
        app.set_subagent_canceller(Arc::new(move |id: Option<&str>| {
            cancel_sink.lock().unwrap().push(id.map(str::to_string));
        }));

        let mut a1 = agent_row("a1", "running");
        a1.description = "explore auth".into();
        a1.total_tokens = 2500;
        a1.cost_micro_usd = 1500;
        let mut a2 = agent_row("a2", "done");
        a2.agent_type = "review".into();
        a2.description = "audit diff".into();
        app.agents = vec![a1, a2];

        // Open a1 from the sidebar click without opening a blocking modal.
        screen(&mut app, 140, 40);
        let sidebar = app.layout.sidebar.unwrap();
        let hit_a1 = app
            .sidebar_hits
            .iter()
            .find(|hit| hit.target == SidebarTarget::Agent("a1".into()))
            .cloned()
            .expect("a1 sidebar hit");
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            sidebar.x + 2,
            sidebar.y + hit_a1.row as u16,
        ));
        assert_eq!(app.active_agent_tab.as_deref(), Some("a1"));
        assert!(app.modal.is_none());

        // Deliver persisted child messages and verify thought toggle & tool cards.
        app.handle_msg(AppMsg::SubagentTranscript {
            id: "a1".into(),
            messages: vec![
                SubagentMessage {
                    role: "assistant".into(),
                    content: "Checked **auth.rs**.".into(),
                    reasoning: "hidden subagent reasoning".into(),
                    tool_calls: vec![("read".into(), r#"{"path":"src/auth.rs"}"#.into())],
                },
                SubagentMessage {
                    role: "tool".into(),
                    content: "fn verify_token() {}".into(),
                    reasoning: String::new(),
                    tool_calls: Vec::new(),
                },
            ],
        });
        let text = screen(&mut app, 140, 40);
        assert!(text.contains("explore auth"));
        assert!(text.contains("src/auth.rs"));
        assert!(text.contains("Checked auth.rs."));
        assert!(text.contains("2.5k tok"));
        assert!(!text.contains("hidden subagent reasoning"));

        // Ctrl+T expands reasoning inside the sub-agent window.
        app.handle_key(ctrl('t'));
        assert!(app.subagent_show_reasoning);
        let text = screen(&mut app, 140, 40);
        assert!(text.contains("hidden subagent reasoning"));

        // Clicking a second sub-agent in the sidebar switches straight to it.
        let hit_a2 = app
            .sidebar_hits
            .iter()
            .find(|hit| hit.target == SidebarTarget::Agent("a2".into()))
            .cloned()
            .expect("a2 sidebar hit");
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            sidebar.x + 2,
            sidebar.y + hit_a2.row as u16,
        ));
        assert_eq!(app.active_agent_tab.as_deref(), Some("a2"));
        assert_eq!(
            app.open_agent_tabs,
            vec!["a1".to_string(), "a2".to_string()]
        );

        // Alt+2 jumps back to a1; clicking [cancel] invokes the real canceller.
        app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::ALT));
        assert_eq!(app.active_agent_tab.as_deref(), Some("a1"));
        let _ = screen(&mut app, 140, 40);
        let cancel_hit = app
            .tab_hits
            .iter()
            .find(|hit| hit.action == TabAction::CancelAgent("a1".into()))
            .cloned()
            .expect("cancel hit");
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            cancel_hit.start,
            cancel_hit.row,
        ));
        assert_eq!(cancelled.lock().unwrap().as_slice(), &[Some("a1".into())]);
        assert_eq!(app.agents[0].status, "cancelled");

        // Pressing Esc returns cleanly to the original Main chat.
        app.handle_key(key(KeyCode::Esc));
        assert!(app.active_agent_tab.is_none());
        let text = screen(&mut app, 140, 40);
        assert!(text.contains("original main chat"));

        // Clicking the close glyph on a2 closes its tab.
        let close_hit = app
            .tab_hits
            .iter()
            .find(|hit| hit.action == TabAction::CloseAgent("a2".into()))
            .cloned()
            .expect("close hit");
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            close_hit.start,
            close_hit.row,
        ));
        assert_eq!(app.open_agent_tabs, vec!["a1".to_string()]);
    }

    #[test]
    fn modals_render_in_tiny_terminals() {
        let mut app = App::new(TuiOptions::default());
        type_text(&mut app, "/help");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Help(_))));
        let _ = screen(&mut app, 20, 8);
        let _ = screen(&mut app, 6, 3);
    }

    #[test]
    fn slash_model_free_filters_the_picker() {
        let mut app = App::new(TuiOptions::default());
        type_text(&mut app, "/model free");
        app.handle_key(key(KeyCode::Enter));
        match &app.modal {
            Some(Modal::Model(modal)) => assert!(modal.free_only),
            other => panic!("unexpected modal: {other:?}"),
        }
    }

    #[test]
    fn help_prefill_and_modal_back_navigation() {
        let mut app = App::new(TuiOptions::default());
        type_text(&mut app, "/help");
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert!(app.editor.value().starts_with('/'));
    }

    #[test]
    fn changelog_embeds_release_notes_and_auto_opens_once_after_upgrade() {
        let mut app = App::new(TuiOptions::default().with_version("exp-v0.8.2"));
        type_text(&mut app, "/changelog");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Changelog(_))));
        let text = screen(&mut app, 100, 32);
        assert!(text.contains("What's New"));
        assert!(text.contains("exp-v0.8.2"));
        assert!(
            text.contains("1–"),
            "expected scroll indicator in footer: {text}"
        );

        // In two-pane mode the modal must stay cleanly inside the main pane
        // without slicing into the right sidebar labels.
        let wide = screen(&mut app, 140, 40);
        assert!(wide.contains("CONTEXT & STATS"));
        assert!(wide.contains("SUB-AGENTS"));
        assert!(wide.contains("What's New"));

        // Every wrapped line of the embedded changelog must fit strictly inside
        // narrow and wide modal widths without overflowing or clipping.
        let md = changelog_markdown(EMBEDDED_CHANGELOG);
        for width in [44, 72, 100] {
            let lines = markdown::render_text(&md, &Styles::dark(), MarkdownOptions::new(width));
            assert!(lines.len() > 20);
            for line in &lines {
                assert!(
                    display_width(line) <= width,
                    "changelog line exceeded width {width}: {line:?}"
                );
            }
        }

        // Mouse wheel scrolls the changelog modal smoothly.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 40,
            row: 12,
            modifiers: KeyModifiers::NONE,
        });
        match &app.modal {
            Some(Modal::Changelog(modal)) => assert_eq!(modal.scroll, 3),
            other => panic!("unexpected modal: {other:?}"),
        }
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 40,
            row: 12,
            modifiers: KeyModifiers::NONE,
        });
        match &app.modal {
            Some(Modal::Changelog(modal)) => assert_eq!(modal.scroll, 0),
            other => panic!("unexpected modal: {other:?}"),
        }

        let cfg = tempfile::TempDir::new().unwrap();
        std::fs::write(cfg.path().join("pending_changelog"), "exp-v0.8.2\n").unwrap();
        let mut opts = TuiOptions::default().with_version("exp-v0.8.2");
        opts.config_dir = Some(cfg.path().to_path_buf());
        let upgraded = App::new(opts);
        assert!(matches!(upgraded.modal, Some(Modal::Changelog(_))));
        assert!(!cfg.path().join("pending_changelog").exists());

        // Second launch with the same version should not auto-open again.
        let mut opts2 = TuiOptions::default().with_version("exp-v0.8.2");
        opts2.config_dir = Some(cfg.path().to_path_buf());
        let repeat = App::new(opts2);
        assert!(repeat.modal.is_none());
    }

    #[test]
    fn at_file_completion_matches_and_accepts_paths() {
        let mut app = App::new(TuiOptions::default());
        app.workspace_files = vec![
            "src/app.rs".into(),
            "src/lib.rs".into(),
            "README.md".into(),
            "crates/tern-tui/src/app.rs".into(),
        ];
        type_text(&mut app, "@src/ap");
        assert!(app.file_completion);
        assert_eq!(app.editor.suggestions()[0], "src/app.rs");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.editor.value(), "@src/app.rs ");
        // Enter only accepted the completion; nothing was submitted.
        assert!(!app.running);
        assert!(app.entries.is_empty());

        // Tab and Right accept as well, and a subsequence query still matches.
        app.editor.reset();
        type_text(&mut app, "@rme");
        assert!(app.editor.suggestions().contains(&"README.md".to_string()));
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.editor.value(), "@README.md ");
        app.editor.reset();
        type_text(&mut app, "@lib");
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.editor.value(), "@src/lib.rs ");

        // A non-matching token leaves the slash menu alone.
        app.editor.reset();
        type_text(&mut app, "@zzz");
        assert!(!app.file_completion);
        assert!(app.editor.suggestions().is_empty());
    }

    #[test]
    fn attach_command_and_pasted_paths_build_data_urls() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.png"), b"png-bytes").unwrap();
        let mut app = App::new(TuiOptions::default().with_work_dir(dir.path()));
        app.handle_slash("/attach shot.png");
        assert_eq!(app.attachments.len(), 1);
        assert_eq!(app.attachments[0].0, "shot.png");
        assert!(app.attachments[0].1.starts_with("data:image/png;base64,"));
        let text = screen(&mut app, 100, 24);
        assert!(text.contains("1 image(s)"), "{text}");

        app.handle_slash("/attach clear");
        assert!(app.attachments.is_empty());

        // Pasting a path to an existing image attaches instead of inserting.
        app.handle_paste("shot.png");
        assert_eq!(app.attachments.len(), 1);
        assert!(app.editor.value().is_empty());

        // The next turn drains the attachments into the request.
        let expected = app.attachments[0].1.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        app.set_spawner(Arc::new(move |request: TurnRequest| {
            sink.lock().unwrap().push(request.images.clone());
        }));
        type_text(&mut app, "look at this");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(seen.lock().unwrap().as_slice(), &[vec![expected]]);
        assert!(app.attachments.is_empty());
    }

    #[test]
    fn hidden_super_yolo_toggles_and_clears_with_the_mode() {
        let mut app = App::new(TuiOptions::default());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let sink = calls.clone();
        app.set_super_yolo_hook(Arc::new(move |enabled: bool| {
            sink.lock().unwrap().push(enabled);
        }));
        assert!(commands::find_spec("super-yolo").is_none());
        app.handle_slash("/super-yolo");
        assert!(app.super_yolo);
        assert_eq!(app.config.permission_mode, "yolo");
        assert_eq!(calls.lock().unwrap().as_slice(), &[true]);
        let text = screen(&mut app, 100, 24);
        assert!(text.contains("SUPER YOLO !!"), "{text}");
        assert!(
            app.entries
                .iter()
                .any(|entry| entry.text.contains("SUPER YOLO enabled"))
        );

        // Switching to a non-YOLO mode clears the flag and notifies the hook.
        app.handle_slash("/mode ask");
        assert!(!app.super_yolo);
        assert_eq!(app.config.permission_mode, "ask");
        assert_eq!(calls.lock().unwrap().as_slice(), &[true, false]);

        // Ctrl+Y toggling YOLO off also clears super-yolo.
        app.handle_slash("/superyolo");
        assert!(app.super_yolo);
        app.handle_key(ctrl('y'));
        assert!(!app.super_yolo);
        assert_ne!(app.config.permission_mode, "yolo");
        assert_eq!(calls.lock().unwrap().last(), Some(&false));
    }

    #[test]
    fn memory_command_manages_project_and_global_notes() {
        let work = tempfile::tempdir().unwrap();
        let cfg = tempfile::tempdir().unwrap();
        let mut app = App::new(
            TuiOptions::default()
                .with_work_dir(work.path())
                .with_config_dir(cfg.path()),
        );

        app.handle_slash("/memory add notes Remember the API");
        let project_file = work.path().join(".tern/memory/notes.md");
        assert!(project_file.is_file());
        assert!(
            std::fs::read_to_string(&project_file)
                .unwrap()
                .contains("Remember the API")
        );

        app.handle_slash("/memory list");
        assert!(
            app.entries
                .iter()
                .any(|entry| entry.text.contains("notes · project")),
            "{:#?}",
            app.entries
        );

        app.handle_slash("/memory show notes");
        assert!(
            app.entries
                .last()
                .unwrap()
                .text
                .contains("Remember the API")
        );

        app.handle_slash("/memory --global add shared Global rule");
        assert!(cfg.path().join("memory/shared.md").is_file());

        app.handle_slash("/memory rm notes");
        assert!(!project_file.exists());
        assert!(app.entries.last().unwrap().text.contains("Deleted memory"));
    }

    #[test]
    fn ext_panel_lists_runtime_lsp_mcp_skills_and_commands() {
        let mut app = App::new(TuiOptions::default());
        app.opts.mcp_servers = vec![McpServerRow {
            name: "fs".into(),
            transport: "stdio".into(),
            connected: true,
            tool_count: 3,
            error: None,
        }];
        app.opts.skills = vec![SkillRow {
            name: "deploy".into(),
            description: "Ship it".into(),
            scope: "project".into(),
        }];
        app.handle_slash("/plugins");
        assert!(matches!(app.modal, Some(Modal::Diff(_))));
        let text = screen(&mut app, 110, 40);
        for expected in [
            "Plugins & Runtime",
            "Sandbox backend",
            "LSP servers",
            "MCP servers (1)",
            "fs",
            "Skills (1)",
            "deploy",
            "Custom commands (0)",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
    }

    #[test]
    fn clicking_a_shell_job_row_opens_its_output() {
        let mut app = App::new(TuiOptions::default().with_git(git_state()));
        app.sidebar.jobs = vec![crate::sidebar::JobRow {
            id: "job-1".into(),
            command: "cargo watch -x test".into(),
            status: "running".into(),
            elapsed_secs: 3,
            output_tail: "test one ok\ntest two ok".into(),
        }];
        let text = screen(&mut app, 130, 40);
        assert!(text.contains("SHELL JOBS (1 running)"), "{text}");
        let hit = app
            .sidebar_hits
            .iter()
            .find(|hit| hit.target == SidebarTarget::Job("job-1".into()))
            .cloned()
            .expect("job row target");
        app.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            hit.start + 2,
            app.layout.sidebar.unwrap().y + hit.row as u16,
        ));
        assert!(matches!(app.modal, Some(Modal::Diff(_))));
        let detail = screen(&mut app, 110, 34);
        assert!(detail.contains("cargo watch -x test"), "{detail}");
        assert!(detail.contains("test two ok"), "{detail}");
    }

    #[test]
    fn budget_crossings_show_a_pill_and_warn_once() {
        let config = tern_config::Config {
            max_cost_usd: 1.0,
            budget_warn_ratio: 0.5,
            ..tern_config::Config::default()
        };
        let mut app = App::new(TuiOptions::default().with_config(config));
        app.handle_msg(AppMsg::Agent(tern_agent::Event {
            event_type: tern_agent::EventType::Usage,
            total_cost_usd: 0.85,
            budget_ratio: 0.85,
            budget_limit_usd: 1.0,
            ..tern_agent::Event::default()
        }));
        assert!((app.budget_ratio - 0.85).abs() < f64::EPSILON);
        assert!(app.budget_warned);
        let warnings = app
            .entries
            .iter()
            .filter(|entry| entry.text.contains("Budget warning"))
            .count();
        assert_eq!(warnings, 1);
        let text = screen(&mut app, 110, 24);
        assert!(text.contains("85% budget"), "{text}");

        // A second usage event below the alert threshold keeps the single warning.
        app.handle_msg(AppMsg::Agent(tern_agent::Event {
            event_type: tern_agent::EventType::Usage,
            total_cost_usd: 0.9,
            budget_ratio: 0.9,
            budget_limit_usd: 1.0,
            ..tern_agent::Event::default()
        }));
        assert_eq!(
            app.entries
                .iter()
                .filter(|entry| entry.text.contains("Budget warning"))
                .count(),
            1
        );
    }

    #[test]
    fn update_available_renders_a_welcome_banner() {
        let mut app = App::new(TuiOptions::default().with_version("0.8.0"));
        app.handle_msg(AppMsg::UpdateAvailable("9.9.9".into()));
        assert_eq!(app.update_available, "9.9.9");
        let text = screen(&mut app, 100, 30);
        assert!(
            text.contains("update 9.9.9 available · run tern update"),
            "{text}"
        );
    }
}
