//! Interactive overlay panels: model picker, session switcher, checkpoint
//! rewind, help, stats, skills and MCP.
//!
//! Every panel is a plain state machine: [`crossterm::event::KeyEvent`] goes in,
//! a panel-specific action comes out. Rendering is pure (`view(width)`), which
//! keeps the widgets headless-testable through
//! [`ratatui::backend::TestBackend`].
//!
//! Ported from Go's `internal/tui/panels.go`.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::{Line, Span};
use tern_config::ProviderKind;
use tern_context::{MemoryEntry, Scope, SkillMeta};
use tern_provider::Usage;
use tern_session::{AggregateStats, SubagentStatRow, ToolStatRow};

use crate::commands::{HelpItem, help_items};
use crate::markdown::{self, MarkdownOptions};
use crate::sidebar::JobRow;
use crate::styles::Styles;
use crate::util::{
    collapse_whitespace, compact_duration_secs, compact_tokens, truncate, window_range, wrap_plain,
};

/// Reasoning effort levels, in cycle order.
pub const REASONING_EFFORTS: [&str; 4] = ["none", "low", "high", "max"];

/// One selectable model.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelChoice {
    /// Model identifier.
    pub name: String,
    /// Human-readable label.
    pub label: String,
    /// Whether the model is free to use.
    pub is_free: bool,
    /// Context window in tokens.
    pub context: usize,
    /// USD per million prompt tokens.
    pub prompt_per_m: f64,
    /// USD per million completion tokens.
    pub output_per_m: f64,
    /// Whether the model came from a remote `/models` listing.
    pub remote: bool,
}

impl ModelChoice {
    /// Builds a model choice from an identifier.
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            label: name.clone(),
            name,
            ..Self::default()
        }
    }

    /// A compact metadata suffix.
    pub fn detail(&self) -> String {
        let mut parts = Vec::new();
        if self.context > 0 {
            parts.push(format!("{} ctx", compact_tokens(self.context)));
        }
        if self.is_free {
            parts.push("free".to_string());
        } else if self.prompt_per_m > 0.0 || self.output_per_m > 0.0 {
            parts.push(format!(
                "${:.2}/${:.2} per M",
                self.prompt_per_m, self.output_per_m
            ));
        }
        parts.join(" · ")
    }
}

/// Model sort orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModelSort {
    /// Free models first, then by name.
    #[default]
    Free,
    /// Cheapest prompt price first.
    Price,
    /// Largest context window first.
    Context,
    /// Alphabetical.
    Name,
}

impl ModelSort {
    /// Cycles to the next sort order.
    pub fn next(self) -> Self {
        match self {
            Self::Free => Self::Price,
            Self::Price => Self::Context,
            Self::Context => Self::Name,
            Self::Name => Self::Free,
        }
    }

    /// Display label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Price => "price",
            Self::Context => "context",
            Self::Name => "name",
        }
    }
}

/// Actions produced by the model picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelAction {
    /// Nothing to do.
    None,
    /// Close the picker.
    Close,
    /// Apply the selected model (or only the effort when the list is empty).
    Apply {
        /// Selected model name.
        model: Option<String>,
        /// Selected reasoning effort.
        effort: String,
    },
    /// Open the provider setup modal.
    OpenProvider,
    /// Ask the host to refresh the model list.
    Refresh,
}

/// The interactive model/reasoning picker.
#[derive(Debug, Clone)]
pub struct ModelModal {
    /// Every known model.
    pub all: Vec<ModelChoice>,
    /// Filtered/sorted models.
    pub models: Vec<ModelChoice>,
    /// Selected row.
    pub index: usize,
    /// Filter text.
    pub filter: String,
    /// Whether keystrokes edit the filter.
    pub filter_active: bool,
    /// Selected reasoning effort.
    pub effort: String,
    /// Whether only free models are shown.
    pub free_only: bool,
    /// Active sort order.
    pub sort: ModelSort,
    /// Transient notice.
    pub notice: Option<String>,
    /// Whether the picker was opened from provider setup.
    pub from_setup: bool,
    /// Active provider name.
    pub provider: String,
    /// Currently configured model.
    pub current: String,
}

impl ModelModal {
    /// Builds a picker for `models`.
    pub fn new(models: Vec<ModelChoice>, current: &str, effort: &str, provider: &str) -> Self {
        let effort = if REASONING_EFFORTS.contains(&effort) {
            effort.to_string()
        } else {
            "high".to_string()
        };
        let mut modal = Self {
            all: models,
            models: Vec::new(),
            index: 0,
            filter: String::new(),
            filter_active: false,
            effort,
            free_only: false,
            sort: ModelSort::default(),
            notice: None,
            from_setup: false,
            provider: provider.to_string(),
            current: current.to_string(),
        };
        modal.rebuild(Some(current.to_string()));
        modal
    }

    /// Replaces the model list, keeping `keep` selected when possible.
    pub fn set_models(&mut self, models: Vec<ModelChoice>, keep: Option<String>) {
        self.all = models;
        self.rebuild(keep);
    }

    /// Rebuilds the filtered list, keeping `keep` selected when possible.
    pub fn rebuild(&mut self, keep: Option<String>) {
        let needle = self.filter.to_ascii_lowercase();
        let mut items: Vec<ModelChoice> = self
            .all
            .iter()
            .filter(|model| {
                if self.free_only && !model.is_free {
                    return false;
                }
                needle.is_empty()
                    || model.name.to_ascii_lowercase().contains(&needle)
                    || model.label.to_ascii_lowercase().contains(&needle)
            })
            .cloned()
            .collect();
        match self.sort {
            ModelSort::Free => items.sort_by(|left, right| {
                right
                    .is_free
                    .cmp(&left.is_free)
                    .then_with(|| left.name.cmp(&right.name))
            }),
            ModelSort::Price => items.sort_by(|left, right| {
                left.prompt_per_m
                    .partial_cmp(&right.prompt_per_m)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| left.name.cmp(&right.name))
            }),
            ModelSort::Context => items.sort_by(|left, right| {
                right
                    .context
                    .cmp(&left.context)
                    .then_with(|| left.name.cmp(&right.name))
            }),
            ModelSort::Name => items.sort_by(|left, right| left.name.cmp(&right.name)),
        }
        self.models = items;
        if let Some(keep) = keep
            && let Some(position) = self.models.iter().position(|model| model.name == keep)
        {
            self.index = position;
            return;
        }
        self.clamp();
    }

    /// The selected model.
    pub fn selected(&self) -> Option<&ModelChoice> {
        self.models.get(self.index)
    }

    fn clamp(&mut self) {
        if self.models.is_empty() {
            self.index = 0;
        } else if self.index >= self.models.len() {
            self.index = self.models.len() - 1;
        }
    }

    fn cycle_effort(&mut self, delta: isize) {
        let position = REASONING_EFFORTS
            .iter()
            .position(|effort| *effort == self.effort)
            .unwrap_or(2) as isize;
        let next = (position + delta).rem_euclid(REASONING_EFFORTS.len() as isize) as usize;
        self.effort = REASONING_EFFORTS[next].to_string();
    }

    /// The row limit used by PgUp/PgDn.
    pub fn row_limit(&self) -> usize {
        12
    }

    /// Handles one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> ModelAction {
        if self.filter_active {
            return match key.code {
                KeyCode::Esc => {
                    self.filter_active = false;
                    if !self.filter.is_empty() {
                        self.filter.clear();
                        self.rebuild(None);
                    }
                    ModelAction::None
                }
                KeyCode::Enter => {
                    self.filter_active = false;
                    self.apply()
                }
                KeyCode::Up => {
                    self.previous();
                    ModelAction::None
                }
                KeyCode::Down => {
                    self.next();
                    ModelAction::None
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.rebuild(None);
                    ModelAction::None
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter.clear();
                    self.rebuild(None);
                    ModelAction::None
                }
                KeyCode::Char(ch) if !key.modifiers.intersects(KeyModifiers::CONTROL) => {
                    self.filter.push(ch);
                    self.rebuild(None);
                    ModelAction::None
                }
                _ => ModelAction::None,
            };
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.rebuild(None);
                    return ModelAction::None;
                }
                ModelAction::Close
            }
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                ModelAction::Close
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.previous();
                ModelAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.next();
                ModelAction::None
            }
            KeyCode::PageUp => {
                self.index = self.index.saturating_sub(self.row_limit());
                ModelAction::None
            }
            KeyCode::PageDown => {
                if !self.models.is_empty() {
                    self.index = (self.index + self.row_limit()).min(self.models.len() - 1);
                }
                ModelAction::None
            }
            KeyCode::Left | KeyCode::BackTab => {
                self.cycle_effort(-1);
                ModelAction::None
            }
            KeyCode::Right | KeyCode::Tab => {
                self.cycle_effort(1);
                ModelAction::None
            }
            KeyCode::Enter => self.apply(),
            KeyCode::Char('/') => {
                self.filter_active = true;
                ModelAction::None
            }
            KeyCode::Char(ch) => match ch {
                '1'..='4' => {
                    self.effort = REASONING_EFFORTS[ch as usize - '1' as usize].to_string();
                    ModelAction::None
                }
                'f' | 'F' => {
                    self.free_only = !self.free_only;
                    let keep = self.selected().map(|model| model.name.clone());
                    self.rebuild(keep);
                    ModelAction::None
                }
                's' | 'S' => {
                    self.sort = self.sort.next();
                    let keep = self.selected().map(|model| model.name.clone());
                    self.rebuild(keep);
                    ModelAction::None
                }
                'p' | 'P' => ModelAction::OpenProvider,
                'r' | 'R' => ModelAction::Refresh,
                _ => ModelAction::None,
            },
            _ => ModelAction::None,
        }
    }

    fn previous(&mut self) {
        if self.models.is_empty() {
            return;
        }
        self.index = if self.index == 0 {
            self.models.len() - 1
        } else {
            self.index - 1
        };
    }

    fn next(&mut self) {
        if self.models.is_empty() {
            return;
        }
        self.index = (self.index + 1) % self.models.len();
    }

    fn apply(&self) -> ModelAction {
        ModelAction::Apply {
            model: self.selected().map(|model| model.name.clone()),
            effort: self.effort.clone(),
        }
    }

    /// Renders the panel body.
    pub fn view(&self, width: usize, styles: &Styles) -> PanelView {
        let width = width.max(16);
        let mut body: Vec<Line<'static>> = Vec::new();
        let mut header = format!(
            "filter: {}",
            if self.filter.is_empty() {
                "(press / to search)"
            } else {
                self.filter.as_str()
            }
        );
        if self.free_only {
            header.push_str(" · free only");
        }
        header.push_str(&format!(" · sort {}", self.sort.label()));
        body.push(Line::from(Span::styled(
            truncate(&header, width),
            styles.dim(),
        )));

        body.push(Line::from(Span::styled(
            truncate(
                &format!(
                    "effort {}",
                    REASONING_EFFORTS
                        .iter()
                        .map(|effort| {
                            if *effort == self.effort {
                                format!("[{effort}]")
                            } else {
                                (*effort).to_string()
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                ),
                width,
            ),
            styles.dim(),
        )));
        body.push(Line::default());

        if self.models.is_empty() {
            body.push(Line::from(Span::styled(
                "No models match the current filter.",
                styles.dim(),
            )));
        } else {
            let limit = self.row_limit();
            let (start, end) = window_range(self.models.len(), self.index, limit);
            if start > 0 {
                body.push(Line::from(Span::styled(
                    format!("  … {start} above"),
                    styles.dim(),
                )));
            }
            for index in start..end {
                let model = &self.models[index];
                let selected = index == self.index;
                let marker = if selected { "▸ " } else { "  " };
                let active = if model.name == self.current { "*" } else { " " };
                let line = format!(
                    "{marker}{active} {:<28} {}",
                    truncate(&model.name, 28),
                    truncate(&model.detail(), width.saturating_sub(34))
                );
                body.push(Line::from(Span::styled(
                    truncate(&line, width),
                    if selected {
                        styles.selected()
                    } else {
                        styles.dim()
                    },
                )));
            }
            if end < self.models.len() {
                body.push(Line::from(Span::styled(
                    format!("  … {} below", self.models.len() - end),
                    styles.dim(),
                )));
            }
        }
        if let Some(notice) = &self.notice {
            body.push(Line::default());
            body.push(Line::from(Span::styled(
                truncate(notice, width),
                styles.warn(),
            )));
        }
        PanelView {
            title: if self.from_setup {
                format!("Step 3/3 · Choose Model · {}", self.provider)
            } else if !self.provider.is_empty() {
                format!("Model · {}", self.provider)
            } else {
                "Model".to_string()
            },
            footer: "↑/↓ select · ←/→ or 1-4 effort · f free · s sort · / filter · enter apply · esc close".to_string(),
            body,
        }
    }
}

/// One row in the session switcher.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionRow {
    /// Session id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Model used for the session.
    pub model: String,
    /// Active message count.
    pub messages: usize,
    /// Number of user turns.
    pub turns: usize,
    /// Total tokens.
    pub total_tokens: usize,
    /// Cost in USD.
    pub cost_usd: f64,
    /// Updated timestamp (`01-02 15:04`).
    pub updated: String,
    /// Preview of the newest message.
    pub preview: String,
    /// Whether this is the active session.
    pub is_active: bool,
}

impl SessionRow {
    /// The row label: name or derived id.
    pub fn display_name(&self) -> &str {
        if self.name.trim().is_empty() {
            &self.id
        } else {
            &self.name
        }
    }
}

/// Actions produced by the session switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionsAction {
    /// Nothing to do.
    None,
    /// Close the panel.
    Close,
    /// Resume `id`.
    Open(String),
    /// Fork `id`.
    Fork(String),
    /// Delete `id`.
    Delete(String),
    /// Delete all non-active sessions in the list.
    DeleteAll,
    /// Create a new session.
    Create,
    /// Rename `id` to the given name.
    Rename(String, String),
}

/// The session switcher with search, fork, rename and delete.
#[derive(Debug, Clone)]
pub struct SessionsModal {
    /// Every session.
    pub all: Vec<SessionRow>,
    /// Selected row index into the filtered list.
    pub index: usize,
    /// Filter text.
    pub filter: String,
    /// Whether keystrokes edit the filter.
    pub filter_active: bool,
    /// Rename input mode.
    pub rename: bool,
    /// Rename buffer.
    pub rename_text: String,
    /// Delete confirmation armed.
    pub confirm_delete: bool,
    /// Delete-all confirmation armed.
    pub confirm_delete_all: bool,
    /// Transient notice.
    pub notice: Option<String>,
    /// Active session id.
    pub active_id: String,
}

impl SessionsModal {
    /// Builds the switcher for `sessions`.
    pub fn new(sessions: Vec<SessionRow>, active_id: &str) -> Self {
        Self {
            all: sessions,
            index: 0,
            filter: String::new(),
            filter_active: false,
            rename: false,
            rename_text: String::new(),
            confirm_delete: false,
            confirm_delete_all: false,
            notice: None,
            active_id: active_id.to_string(),
        }
    }

    /// Replaces the session list.
    pub fn set_sessions(&mut self, sessions: Vec<SessionRow>) {
        self.all = sessions;
        self.clamp();
    }

    /// The sessions matching the filter.
    pub fn filtered(&self) -> Vec<&SessionRow> {
        let needle = self.filter.to_ascii_lowercase();
        self.all
            .iter()
            .filter(|session| {
                needle.is_empty()
                    || session.name.to_ascii_lowercase().contains(&needle)
                    || session.id.to_ascii_lowercase().contains(&needle)
                    || session.model.to_ascii_lowercase().contains(&needle)
                    || session.preview.to_ascii_lowercase().contains(&needle)
            })
            .collect()
    }

    /// The selected session.
    pub fn selected(&self) -> Option<&SessionRow> {
        self.filtered().get(self.index).copied()
    }

    fn clamp(&mut self) {
        let count = self.filtered().len();
        if count == 0 {
            self.index = 0;
        } else if self.index >= count {
            self.index = count - 1;
        }
    }

    /// Handles one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> SessionsAction {
        if self.rename {
            return match key.code {
                KeyCode::Esc => {
                    self.rename = false;
                    self.rename_text.clear();
                    SessionsAction::None
                }
                KeyCode::Enter => {
                    let name = self.rename_text.trim().to_string();
                    let id = self
                        .selected()
                        .map(|session| session.id.clone())
                        .unwrap_or_default();
                    self.rename = false;
                    self.rename_text.clear();
                    if name.is_empty() || id.is_empty() {
                        SessionsAction::None
                    } else {
                        SessionsAction::Rename(id, name)
                    }
                }
                KeyCode::Backspace => {
                    self.rename_text.pop();
                    SessionsAction::None
                }
                KeyCode::Char(ch) => {
                    self.rename_text.push(ch);
                    SessionsAction::None
                }
                _ => SessionsAction::None,
            };
        }
        if self.confirm_delete_all {
            return match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.confirm_delete_all = false;
                    self.notice = None;
                    SessionsAction::DeleteAll
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.confirm_delete_all = false;
                    self.notice = None;
                    SessionsAction::None
                }
                _ => SessionsAction::None,
            };
        }
        if self.confirm_delete {
            return match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    self.confirm_delete = false;
                    match self.selected() {
                        Some(session) => SessionsAction::Delete(session.id.clone()),
                        None => SessionsAction::None,
                    }
                }
                KeyCode::Char('n') | KeyCode::Esc => {
                    self.confirm_delete = false;
                    self.notice = None;
                    SessionsAction::None
                }
                _ => SessionsAction::None,
            };
        }
        match key.code {
            KeyCode::Esc => SessionsAction::Close,
            KeyCode::Up => {
                if !self.filtered().is_empty() {
                    let count = self.filtered().len();
                    self.index = if self.index == 0 {
                        count - 1
                    } else {
                        self.index - 1
                    };
                }
                SessionsAction::None
            }
            KeyCode::Down => {
                let count = self.filtered().len();
                if count > 0 {
                    self.index = (self.index + 1) % count;
                }
                SessionsAction::None
            }
            KeyCode::Enter => match self.selected() {
                Some(session) => SessionsAction::Open(session.id.clone()),
                None => SessionsAction::None,
            },
            KeyCode::Backspace => {
                self.filter.pop();
                if self.filter.is_empty() {
                    self.filter_active = false;
                }
                self.index = 0;
                SessionsAction::None
            }
            KeyCode::Char('/') if self.filter.is_empty() && !self.filter_active => {
                self.filter_active = true;
                self.notice = Some("filter: type to narrow sessions".to_string());
                SessionsAction::None
            }
            KeyCode::Char(ch) => {
                if !self.filter_active && self.filter.is_empty() {
                    match ch {
                        'n' => return SessionsAction::Create,
                        'f' => {
                            if let Some(session) = self.selected() {
                                return SessionsAction::Fork(session.id.clone());
                            }
                        }
                        'r' => {
                            if let Some(name) = self.selected().map(|session| session.name.clone())
                            {
                                self.rename = true;
                                self.rename_text = name;
                                return SessionsAction::None;
                            }
                        }
                        'd' => {
                            if self.selected().is_some() {
                                self.confirm_delete = true;
                                self.notice = Some("Delete this session? (y/n)".to_string());
                            }
                            return SessionsAction::None;
                        }
                        'D' => {
                            let deletable = self
                                .all
                                .iter()
                                .filter(|session| session.id != self.active_id)
                                .count();
                            if deletable > 0 {
                                self.confirm_delete_all = true;
                                self.notice =
                                    Some(format!("Delete all {deletable} other session(s)? (y/n)"));
                            } else if !self.all.is_empty() {
                                self.notice = Some("Only the active session exists.".to_string());
                            }
                            return SessionsAction::None;
                        }
                        _ => {}
                    }
                }
                self.filter_active = true;
                self.filter.push(ch);
                self.index = 0;
                SessionsAction::None
            }
            _ => SessionsAction::None,
        }
    }

    /// Renders the panel body.
    pub fn view(&self, width: usize, styles: &Styles) -> PanelView {
        let width = width.max(16);
        let mut body: Vec<Line<'static>> = Vec::new();
        if self.rename {
            body.push(Line::from(Span::styled(
                truncate(&format!("rename: {}▌", self.rename_text), width),
                styles.amber(),
            )));
        } else {
            let label = if self.filter.is_empty() {
                "filter: (type to narrow, / to force)".to_string()
            } else {
                format!("filter: {}", self.filter)
            };
            body.push(Line::from(Span::styled(
                truncate(&label, width),
                styles.dim(),
            )));
        }
        body.push(Line::default());

        let items = self.filtered();
        if items.is_empty() {
            body.push(Line::from(Span::styled(
                "No sessions found. Press n to create one.",
                styles.dim(),
            )));
        } else {
            let (start, end) = window_range(items.len(), self.index, 14);
            if start > 0 {
                body.push(Line::from(Span::styled(
                    format!("  … {start} above"),
                    styles.dim(),
                )));
            }
            for (index, item) in items
                .iter()
                .enumerate()
                .skip(start)
                .take(end.saturating_sub(start))
            {
                let item = *item;
                let selected = index == self.index;
                let marker = if selected { "▸ " } else { "  " };
                let active = if item.id == self.active_id { "*" } else { " " };
                let line = format!(
                    "{marker}{active} {:<22} {:<14} {:>2}t {:>3}m {:>6} ${:.3} {:<6} {}",
                    truncate(item.display_name(), 22),
                    truncate(&item.model, 14),
                    item.turns,
                    item.messages,
                    compact_tokens(item.total_tokens),
                    item.cost_usd,
                    item.updated,
                    "",
                );
                body.push(Line::from(Span::styled(
                    truncate(&line, width),
                    if selected {
                        styles.selected()
                    } else {
                        styles.dim()
                    },
                )));
            }
            if end < items.len() {
                body.push(Line::from(Span::styled(
                    format!("  … {} below", items.len() - end),
                    styles.dim(),
                )));
            }
            if let Some(session) = self.selected() {
                body.push(Line::default());
                body.push(Line::from(Span::styled(
                    truncate(
                        &format!(
                            "Preview · {} ({} · {} msgs)",
                            session.display_name(),
                            session.model,
                            session.messages
                        ),
                        width,
                    ),
                    styles.accent(),
                )));
                let preview = session.preview.trim();
                if preview.is_empty() {
                    body.push(Line::from(Span::styled("  (empty session)", styles.dim())));
                } else {
                    for line in crate::util::wrap_plain(preview, width.saturating_sub(2))
                        .into_iter()
                        .take(3)
                    {
                        body.push(Line::from(Span::styled(format!("  {line}"), styles.dim())));
                    }
                }
            }
        }
        if let Some(notice) = &self.notice {
            body.push(Line::default());
            body.push(Line::from(Span::styled(
                truncate(notice, width),
                styles.amber(),
            )));
        }
        PanelView {
            title: "Sessions".to_string(),
            footer:
                "↑/↓ select · enter open · n new · f fork · r rename · d del · D del all · esc close"
                    .to_string(),
            body,
        }
    }
}

/// One checkpointed turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RewindTurn {
    /// Turn id.
    pub turn_id: i64,
    /// Local timestamp string.
    pub timestamp: String,
    /// Number of recorded files.
    pub file_count: usize,
    /// Turn summary.
    pub summary: String,
}

/// Actions produced by the rewind picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewindAction {
    /// Nothing to do.
    None,
    /// Close the picker.
    Close,
    /// Rewind to before `turn_id`.
    Rewind(i64),
    /// Rewind to before `turn_id` and pre-fill that turn's prompt for editing.
    EditAndFork(i64),
}

/// The checkpoint rewind picker.
#[derive(Debug, Clone, Default)]
pub struct RewindModal {
    /// Checkpointed turns, oldest first.
    pub turns: Vec<RewindTurn>,
    /// Selected row.
    pub index: usize,
}

impl RewindModal {
    /// Builds the picker for `turns`.
    pub fn new(turns: Vec<RewindTurn>) -> Self {
        let index = turns.len().saturating_sub(1);
        Self { turns, index }
    }

    /// The selected turn.
    pub fn selected(&self) -> Option<&RewindTurn> {
        self.turns.get(self.index)
    }

    /// Handles one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> RewindAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => RewindAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.index = self.index.saturating_sub(1);
                RewindAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.index + 1 < self.turns.len() {
                    self.index += 1;
                }
                RewindAction::None
            }
            KeyCode::Enter => match self.selected() {
                Some(turn) => RewindAction::Rewind(turn.turn_id),
                None => RewindAction::None,
            },
            KeyCode::Char('e') => match self.selected() {
                Some(turn) => RewindAction::EditAndFork(turn.turn_id),
                None => RewindAction::None,
            },
            _ => RewindAction::None,
        }
    }

    /// Renders the panel body.
    pub fn view(&self, width: usize, styles: &Styles) -> PanelView {
        let width = width.max(16);
        let mut body = Vec::new();
        if self.turns.is_empty() {
            body.push(Line::from(Span::styled(
                "No checkpointed turns yet.",
                styles.dim(),
            )));
        } else {
            body.push(Line::from(Span::styled(
                "Restoring a turn reverts every file it touched.",
                styles.dim(),
            )));
            body.push(Line::default());
            let (start, end) = window_range(self.turns.len(), self.index, 14);
            for index in start..end {
                let turn = &self.turns[index];
                let marker = if index == self.index { "▸ " } else { "  " };
                let line = format!(
                    "{marker}{}  {}  {} file(s)  {}",
                    turn.turn_id,
                    truncate(&turn.timestamp, 16),
                    turn.file_count,
                    truncate(&turn.summary, width.saturating_sub(34))
                );
                body.push(Line::from(Span::styled(
                    truncate(&line, width),
                    if index == self.index {
                        styles.selected()
                    } else {
                        styles.dim()
                    },
                )));
            }
        }
        PanelView {
            title: "Rewind".to_string(),
            footer: "↑/↓ select · enter rewind · e edit & fork · esc close".to_string(),
            body,
        }
    }
}

/// Actions produced by the background jobs panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobsAction {
    /// Nothing to do.
    None,
    /// Close the panel.
    Close,
    /// Kill the selected job.
    Kill(String),
    /// Refresh the job list.
    Refresh,
}

/// Interactive `/jobs` panel.
#[derive(Debug, Clone, Default)]
pub struct JobsModal {
    /// Jobs shown in the list.
    pub jobs: Vec<JobRow>,
    /// Selected row.
    pub index: usize,
}

impl JobsModal {
    /// Builds the panel for `jobs`.
    pub fn new(jobs: Vec<JobRow>) -> Self {
        Self { jobs, index: 0 }
    }

    /// Replaces the rows while keeping the selection in range.
    pub fn set_jobs(&mut self, jobs: Vec<JobRow>) {
        self.jobs = jobs;
        if self.index >= self.jobs.len() {
            self.index = self.jobs.len().saturating_sub(1);
        }
    }

    /// The selected job.
    pub fn selected(&self) -> Option<&JobRow> {
        self.jobs.get(self.index)
    }

    /// Handles one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> JobsAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => JobsAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.index = self.index.saturating_sub(1);
                JobsAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.index + 1 < self.jobs.len() {
                    self.index += 1;
                }
                JobsAction::None
            }
            KeyCode::Char('r') => JobsAction::Refresh,
            KeyCode::Char('x') | KeyCode::Char('K') => match self.selected() {
                Some(job) if job.is_running() => JobsAction::Kill(job.id.clone()),
                _ => JobsAction::None,
            },
            _ => JobsAction::None,
        }
    }

    /// Renders the panel body.
    pub fn view(&self, width: usize, styles: &Styles) -> PanelView {
        let width = width.max(16);
        let mut body = Vec::new();
        if self.jobs.is_empty() {
            body.push(Line::from(Span::styled(
                "No background shell jobs.",
                styles.dim(),
            )));
        } else {
            let (start, end) = window_range(self.jobs.len(), self.index, 10);
            for index in start..end {
                let job = &self.jobs[index];
                let marker = if index == self.index { "▸ " } else { "  " };
                let glyph = if job.is_running() { "▶" } else { "•" };
                let line = format!(
                    "{marker}{glyph} {:<9} {:>5}s  {}",
                    job.status,
                    job.elapsed_secs,
                    truncate(&job.command, width.saturating_sub(24))
                );
                body.push(Line::from(Span::styled(
                    truncate(&line, width),
                    if index == self.index {
                        styles.selected()
                    } else if job.is_running() {
                        styles.amber()
                    } else {
                        styles.dim()
                    },
                )));
            }
            body.push(Line::default());
            if let Some(job) = self.selected() {
                body.push(Line::from(Span::styled(
                    format!("Output · {}", job.id),
                    styles.heading(),
                )));
                if job.output_tail.trim().is_empty() {
                    body.push(Line::from(Span::styled(
                        "(no output captured yet)",
                        styles.dim(),
                    )));
                } else {
                    let tail: Vec<&str> = job.output_tail.lines().rev().take(8).collect();
                    for line in tail.into_iter().rev() {
                        body.push(Line::from(Span::styled(
                            truncate(line, width),
                            styles.dim(),
                        )));
                    }
                }
            }
        }
        PanelView {
            title: "Shell jobs".to_string(),
            footer: "↑/↓ select · x kill · r refresh · enter output · esc close".to_string(),
            body,
        }
    }
}

/// Actions produced by the project-memory panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryAction {
    /// Nothing to do.
    None,
    /// Close the panel.
    Close,
    /// Delete the named memory.
    Delete {
        /// Memory name.
        name: String,
        /// Scope the memory belongs to.
        scope: Scope,
    },
    /// Save a new project memory.
    Save {
        /// Memory name.
        name: String,
        /// Memory contents.
        content: String,
    },
}

/// Interactive `/memory` panel.
#[derive(Debug, Clone, Default)]
pub struct MemoryModal {
    /// Loaded memories.
    pub entries: Vec<MemoryEntry>,
    /// Selected row.
    pub index: usize,
    /// Inline "name: content" draft while adding a memory.
    pub input: Option<String>,
    /// Validation error shown while adding a memory.
    pub error: Option<String>,
}

impl MemoryModal {
    /// Builds the panel for `entries`.
    pub fn new(entries: Vec<MemoryEntry>) -> Self {
        Self {
            entries,
            index: 0,
            input: None,
            error: None,
        }
    }

    /// Replaces the rows while keeping the selection in range.
    pub fn set_entries(&mut self, entries: Vec<MemoryEntry>) {
        self.entries = entries;
        if self.index >= self.entries.len() {
            self.index = self.entries.len().saturating_sub(1);
        }
    }

    /// The selected memory.
    pub fn selected(&self) -> Option<&MemoryEntry> {
        self.entries.get(self.index)
    }

    /// Handles one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> MemoryAction {
        if let Some(draft) = &mut self.input {
            match key.code {
                KeyCode::Esc => {
                    self.input = None;
                    self.error = None;
                    return MemoryAction::None;
                }
                KeyCode::Backspace => {
                    draft.pop();
                    self.error = None;
                    return MemoryAction::None;
                }
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    draft.push(ch);
                    self.error = None;
                    return MemoryAction::None;
                }
                KeyCode::Enter => {
                    let value = draft.trim().to_string();
                    let (name, content) = match value.split_once(':') {
                        Some((name, content)) => (name.trim(), content.trim()),
                        None => match value.split_once(char::is_whitespace) {
                            Some((name, content)) => (name.trim(), content.trim()),
                            None => (value.as_str(), ""),
                        },
                    };
                    if name.is_empty() || content.is_empty() {
                        self.error = Some(
                            "Both a name and content are required (name: content).".to_string(),
                        );
                        return MemoryAction::None;
                    }
                    self.input = None;
                    self.error = None;
                    return MemoryAction::Save {
                        name: name.to_string(),
                        content: format!("{content}\n"),
                    };
                }
                _ => return MemoryAction::None,
            }
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => MemoryAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.index = self.index.saturating_sub(1);
                MemoryAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.index + 1 < self.entries.len() {
                    self.index += 1;
                }
                MemoryAction::None
            }
            KeyCode::Char('d') => match self.selected() {
                Some(entry) => MemoryAction::Delete {
                    name: entry.name.clone(),
                    scope: entry.scope,
                },
                None => MemoryAction::None,
            },
            KeyCode::Char('n') => {
                self.input = Some(String::new());
                self.error = None;
                MemoryAction::None
            }
            _ => MemoryAction::None,
        }
    }

    /// Renders the panel body.
    pub fn view(&self, width: usize, styles: &Styles) -> PanelView {
        let width = width.max(16);
        let mut body = Vec::new();
        if let Some(input) = &self.input {
            body.push(Line::from(Span::styled(
                "New project memory",
                styles.heading(),
            )));
            body.push(Line::from(Span::styled(
                "name: content — enter saves · esc cancels",
                styles.dim(),
            )));
            if let Some(error) = &self.error {
                body.push(Line::from(Span::styled(
                    truncate(error, width),
                    styles.amber(),
                )));
            }
            body.push(Line::default());
            body.push(Line::from(vec![
                Span::styled("❯ ", styles.prompt()),
                Span::styled(input.clone(), styles.text()),
                Span::styled("▏", styles.cursor()),
            ]));
            return PanelView {
                title: "Memory".to_string(),
                footer: "enter save · esc cancel".to_string(),
                body,
            };
        }
        if self.entries.is_empty() {
            body.push(Line::from(Span::styled(
                "No memories yet. Press n to add one.",
                styles.dim(),
            )));
        } else {
            let (start, end) = window_range(self.entries.len(), self.index, 12);
            for index in start..end {
                let entry = &self.entries[index];
                let marker = if index == self.index { "▸ " } else { "  " };
                let preview = collapse_whitespace(entry.content.trim());
                let line = format!(
                    "{marker}{} · {:<7} {}",
                    entry.name,
                    entry.scope,
                    truncate(&preview, width.saturating_sub(entry.name.len() + 12))
                );
                body.push(Line::from(Span::styled(
                    truncate(&line, width),
                    if index == self.index {
                        styles.selected()
                    } else {
                        styles.dim()
                    },
                )));
            }
            body.push(Line::default());
            if let Some(entry) = self.selected() {
                body.push(Line::from(Span::styled(
                    format!("{} · {}", entry.name, entry.path.display()),
                    styles.heading(),
                )));
                for line in entry.content.lines().take(8) {
                    body.push(Line::from(Span::styled(
                        truncate(line, width),
                        styles.text(),
                    )));
                }
            }
        }
        PanelView {
            title: "Memory".to_string(),
            footer: "↑/↓ select · d delete · n new · esc close".to_string(),
            body,
        }
    }
}

fn diff_line_style(line: &str, styles: &Styles) -> ratatui::style::Style {
    if line.starts_with("diff --git")
        || line.starts_with("+++")
        || line.starts_with("---")
        || line.starts_with("index ")
    {
        styles.heading()
    } else if line.starts_with("@@") {
        styles.diff_hunk()
    } else if line.starts_with('+') {
        styles.diff_add()
    } else if line.starts_with('-') {
        styles.diff_del()
    } else {
        styles.text()
    }
}

/// Tabs inside the [`StatsModal`] dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatsTab {
    /// Current session KPIs, tool and sub-agent charts.
    #[default]
    Session,
    /// All-session rollup with sparkline and provider/model charts.
    Environment,
    /// Live per-provider analytics and configured account failover.
    Providers,
}

impl StatsTab {
    /// Tab order.
    pub const ALL: [StatsTab; 3] = [
        StatsTab::Session,
        StatsTab::Environment,
        StatsTab::Providers,
    ];

    /// Zero-based tab index.
    pub fn index(self) -> usize {
        match self {
            Self::Session => 0,
            Self::Environment => 1,
            Self::Providers => 2,
        }
    }

    /// Short label used in the tab strip.
    pub fn label(self) -> &'static str {
        match self {
            Self::Session => "This Session",
            Self::Environment => "Environment (All)",
            Self::Providers => "Providers & Accounts",
        }
    }

    /// Next tab, wrapping around.
    pub fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    /// Previous tab, wrapping around.
    pub fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Per-session numbers shown on the first stats tab.
#[derive(Debug, Clone, Default)]
pub struct StatsSession {
    /// Active provider.
    pub provider: String,
    /// Active model.
    pub model: String,
    /// Cumulative session usage.
    pub usage: Usage,
    /// Cumulative session cost.
    pub cost_usd: f64,
    /// Prompt cache hit rate in `0.0..=1.0`.
    pub cache_hit_rate: f64,
    /// Current generation speed.
    pub tokens_per_sec: f64,
    /// Completed turns.
    pub turns: usize,
    /// Transcript messages.
    pub messages: usize,
    /// Current context tokens.
    pub context_tokens: usize,
    /// Model context window.
    pub context_window: usize,
    /// Session wall-clock seconds.
    pub session_secs: u64,
    /// Running sub-agents.
    pub subagent_running: usize,
    /// Per-tool calls and errors.
    pub tools: Vec<ToolStatRow>,
    /// Per-sub-agent usage.
    pub subagents: Vec<SubagentStatRow>,
}

impl StatsSession {
    /// Cache hit percentage, rounded and clamped.
    pub fn cache_percent(&self) -> usize {
        if self.cache_hit_rate <= 0.0 {
            0
        } else {
            (self.cache_hit_rate * 100.0).round().clamp(0.0, 100.0) as usize
        }
    }
}

/// Everything the stats dashboard renders.
#[derive(Debug, Clone, Default)]
pub struct StatsData {
    /// Current session summary.
    pub session: StatsSession,
    /// All-session rollup, when session storage is available.
    pub environment: Option<AggregateStats>,
    /// Configured provider accounts and their failover state.
    pub accounts: Vec<AccountRow>,
}

/// The interactive `/stats` dashboard.
#[derive(Debug, Clone)]
pub struct StatsModal {
    /// Dashboard data.
    pub data: StatsData,
    /// Active tab.
    pub tab: StatsTab,
    /// Scroll offset per tab.
    pub scroll: [usize; 3],
    max_scroll: [usize; 3],
    last_visible: usize,
    last_total: usize,
}

impl StatsModal {
    /// Builds the dashboard on the first tab.
    pub fn new(data: StatsData) -> Self {
        Self {
            data,
            tab: StatsTab::Session,
            scroll: [0; 3],
            max_scroll: [0; 3],
            last_visible: 0,
            last_total: 0,
        }
    }

    /// Replaces the dashboard data (for example after accounts change).
    pub fn set_data(&mut self, data: StatsData) {
        self.data = data;
    }

    /// Returns `(offset, visible, total)` when the active tab overflows.
    pub fn scroll_info(&self) -> Option<(usize, usize, usize)> {
        if self.last_total > self.last_visible && self.last_visible > 0 {
            Some((
                self.scroll[self.tab.index()],
                self.last_visible,
                self.last_total,
            ))
        } else {
            None
        }
    }

    fn scroll_mut(&mut self) -> &mut usize {
        &mut self.scroll[self.tab.index()]
    }

    /// Scrolls the active tab by `delta` rows.
    pub fn scroll_by(&mut self, delta: isize) {
        let index = self.tab.index();
        let limit = self.max_scroll[index];
        let scroll = &mut self.scroll[index];
        if delta < 0 {
            *scroll = scroll.saturating_sub(delta.unsigned_abs());
        } else {
            *scroll = (*scroll + delta as usize).min(limit);
        }
    }

    /// Handles one key. Returns `true` when the modal should close.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => return true,
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => self.tab = self.tab.next(),
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => self.tab = self.tab.prev(),
            KeyCode::Char('1') => self.tab = StatsTab::Session,
            KeyCode::Char('2') => self.tab = StatsTab::Environment,
            KeyCode::Char('3') => self.tab = StatsTab::Providers,
            KeyCode::Up | KeyCode::Char('k') => self.scroll_by(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_by(1),
            KeyCode::PageUp => self.scroll_by(-8),
            KeyCode::PageDown => self.scroll_by(8),
            KeyCode::Home | KeyCode::Char('g') => *self.scroll_mut() = 0,
            KeyCode::End | KeyCode::Char('G') => {
                let index = self.tab.index();
                *self.scroll_mut() = self.max_scroll[index];
            }
            _ => {}
        }
        false
    }

    /// Renders the dashboard body, slicing the active tab to `rows`.
    pub fn view(&mut self, width: usize, rows: usize, styles: &Styles) -> PanelView {
        let width = width.max(24);
        let rows = rows.max(1);
        let mut content = vec![self.tab_strip(width, styles), Line::default()];
        match self.tab {
            StatsTab::Session => self.session_lines(width, styles, &mut content),
            StatsTab::Environment => self.environment_lines(width, styles, &mut content),
            StatsTab::Providers => self.provider_lines(width, styles, &mut content),
        }

        let index = self.tab.index();
        let total = content.len();
        let max_scroll = total.saturating_sub(rows);
        self.max_scroll[index] = max_scroll;
        self.scroll[index] = self.scroll[index].min(max_scroll);
        self.last_total = total;
        self.last_visible = rows;
        let start = self.scroll[index].min(total);
        let body = content.into_iter().skip(start).take(rows).collect();
        PanelView {
            title: format!("Stats · {}", self.tab.label()),
            footer: "←/→ or 1-3 tabs · ↑↓ scroll · esc close".to_string(),
            body,
        }
    }

    fn tab_strip(&self, width: usize, styles: &Styles) -> Line<'static> {
        let mut spans = Vec::new();
        for tab in StatsTab::ALL {
            let active = tab == self.tab;
            let label = format!(" [{}] {} ", tab.index() + 1, tab.label());
            spans.push(Span::styled(
                truncate(&label, width.saturating_sub(2)),
                if active {
                    styles.selected()
                } else {
                    styles.dim()
                },
            ));
        }
        Line::from(spans)
    }

    fn session_lines(&self, width: usize, styles: &Styles, body: &mut Vec<Line<'static>>) {
        let session = &self.data.session;
        body.push(kpi(
            "Provider",
            format!(
                "{} · {}",
                if session.provider.is_empty() {
                    "unknown"
                } else {
                    &session.provider
                },
                if session.model.is_empty() {
                    "unknown"
                } else {
                    &session.model
                }
            ),
            width,
            styles,
        ));
        body.push(kpi(
            "Tokens",
            format!(
                "{} prompt · {} completion · {} total",
                session.usage.prompt_tokens,
                session.usage.completion_tokens,
                session.usage.total_tokens
            ),
            width,
            styles,
        ));
        body.push(kpi(
            "Cost",
            format!("${:.4}", session.cost_usd),
            width,
            styles,
        ));
        let percent = session.cache_percent();
        body.push(Line::from(vec![
            Span::styled("  Cache     ", styles.dim()),
            Span::styled(
                block_bar(percent, 100, 10),
                if percent >= 60 {
                    styles.success()
                } else {
                    styles.warn()
                },
            ),
            Span::styled(format!(" {percent}% hit"), styles.text()),
        ]));
        body.push(kpi(
            "Speed",
            if session.tokens_per_sec > 0.0 {
                format!("{:.1} tok/s", session.tokens_per_sec)
            } else {
                "—".to_string()
            },
            width,
            styles,
        ));
        body.push(kpi(
            "Activity",
            format!(
                "{} turns · {} messages · {} sub-agent(s) ({} running)",
                session.turns,
                session.messages,
                session.subagents.len(),
                session.subagent_running
            ),
            width,
            styles,
        ));
        body.push(kpi(
            "Context",
            format!(
                "{} / {} tokens",
                compact_tokens(session.context_tokens),
                compact_tokens(session.context_window)
            ),
            width,
            styles,
        ));

        body.push(Line::default());
        body.push(section_line(
            &format!("TOOL CALLS & ERRORS ({})", session.tools.len()),
            styles,
        ));
        if session.tools.is_empty() {
            body.push(Line::from(Span::styled(
                "  no tool calls recorded yet",
                styles.dim(),
            )));
        } else {
            let max_calls = session
                .tools
                .iter()
                .map(|tool| tool.calls)
                .max()
                .unwrap_or(1);
            let max_errors = session
                .tools
                .iter()
                .map(|tool| tool.errors)
                .max()
                .unwrap_or(1);
            let bar_width = width.saturating_sub(34).clamp(6, 24);
            let error_width = (bar_width / 3).max(2);
            for tool in session.tools.iter().take(12) {
                let mut spans = vec![
                    Span::styled(format!("  {:<16}", truncate(&tool.name, 16)), styles.text()),
                    Span::styled(block_bar(tool.calls, max_calls, bar_width), styles.teal()),
                    Span::styled(format!(" {:>3} calls", tool.calls), styles.dim()),
                ];
                if tool.errors > 0 {
                    spans.push(Span::styled(
                        format!(" · {}", block_bar(tool.errors, max_errors, error_width)),
                        styles.error(),
                    ));
                    spans.push(Span::styled(
                        format!(" {} err", tool.errors),
                        styles.error(),
                    ));
                }
                body.push(Line::from(spans));
            }
        }

        body.push(Line::default());
        body.push(section_line(
            &format!("SUB-AGENT COST & TOKENS ({})", session.subagents.len()),
            styles,
        ));
        if session.subagents.is_empty() {
            body.push(Line::from(Span::styled(
                "  no sub-agents in this session",
                styles.dim(),
            )));
        } else {
            let max_cost = session
                .subagents
                .iter()
                .map(|agent| agent.cost_usd)
                .fold(0.0_f64, f64::max);
            let max_tokens = session
                .subagents
                .iter()
                .map(|agent| agent.tokens)
                .max()
                .unwrap_or(1);
            let bar_width = width.saturating_sub(46).clamp(4, 16);
            for agent in session.subagents.iter().take(10) {
                let label = if agent.agent_type.is_empty() {
                    agent.agent_id.as_str()
                } else {
                    agent.agent_type.as_str()
                };
                let cost = scaled(agent.cost_usd, max_cost);
                let mut spans = vec![
                    Span::styled(format!("  {:<12}", truncate(label, 12)), styles.text()),
                    Span::styled(block_bar(cost, 100, bar_width), styles.warn()),
                    Span::styled(format!(" ${:.4}", agent.cost_usd), styles.dim()),
                    Span::styled(
                        format!(" {}", block_bar(agent.tokens, max_tokens.max(1), bar_width)),
                        styles.teal(),
                    ),
                    Span::styled(
                        format!(" {} tok", compact_tokens(agent.tokens)),
                        styles.dim(),
                    ),
                ];
                if !agent.status.is_empty() {
                    spans.push(Span::styled(format!(" {}", agent.status), styles.muted()));
                }
                body.push(Line::from(spans));
            }
        }
    }

    fn environment_lines(&self, width: usize, styles: &Styles, body: &mut Vec<Line<'static>>) {
        let Some(stats) = &self.data.environment else {
            body.push(Line::from(Span::styled(
                "Session storage is not configured, so environment totals are unavailable.",
                styles.warn(),
            )));
            body.push(Line::default());
            body.push(Line::from(Span::styled(
                "Per-session stats remain available on the first tab.",
                styles.dim(),
            )));
            return;
        };

        body.push(kpi(
            "Sessions",
            format!(
                "{} sessions · {} sub-agents · {} turns · {} messages",
                stats.session_count, stats.subagent_count, stats.turn_count, stats.message_count
            ),
            width,
            styles,
        ));
        body.push(kpi(
            "Tokens",
            format!(
                "{} prompt · {} completion · {} total",
                stats.total_usage.prompt_tokens,
                stats.total_usage.completion_tokens,
                stats.total_usage.total_tokens
            ),
            width,
            styles,
        ));
        body.push(kpi(
            "Spend",
            format!(
                "${:.4} · ${:.4} cache savings",
                stats.total_cost_usd, stats.estimated_cache_savings_usd
            ),
            width,
            styles,
        ));
        let percent = (stats.cache_hit_rate * 100.0).round().clamp(0.0, 100.0) as usize;
        body.push(Line::from(vec![
            Span::styled("  Cache     ", styles.dim()),
            Span::styled(
                block_bar(percent, 100, 10),
                if percent >= 60 {
                    styles.success()
                } else {
                    styles.warn()
                },
            ),
            Span::styled(format!(" {percent}% hit"), styles.text()),
        ]));
        body.push(kpi(
            "Speed",
            format!(
                "{:.1} tok/s · {} active",
                stats.avg_tokens_per_sec,
                compact_duration_secs(stats.total_duration.as_secs())
            ),
            width,
            styles,
        ));

        body.push(Line::default());
        body.push(section_line("14-DAY ACTIVITY SPARKLINE", styles));
        let values: Vec<usize> = stats.daily.iter().map(|day| day.total_tokens).collect();
        let spark = sparkline(&values);
        let first = stats
            .daily
            .first()
            .map(|day| day.date.as_str())
            .unwrap_or("—");
        let last = stats
            .daily
            .last()
            .map(|day| day.date.as_str())
            .unwrap_or("—");
        body.push(Line::from(vec![
            Span::styled("  daily ", styles.dim()),
            Span::styled(spark, styles.teal()),
        ]));
        body.push(Line::from(Span::styled(
            format!("  {first} → {last}"),
            styles.dim(),
        )));

        body.push(Line::default());
        body.push(section_line("PROVIDERS (API · LOCAL)", styles));
        if stats.providers.is_empty() {
            body.push(Line::from(Span::styled(
                "  no provider usage yet",
                styles.dim(),
            )));
        } else {
            let max_tokens = stats
                .providers
                .iter()
                .map(|provider| provider.tokens)
                .max()
                .unwrap_or(1);
            let bar_width = width.saturating_sub(38).clamp(6, 24);
            let mut categories = [0usize; 2];
            for provider in &stats.providers {
                let kind = provider_kind(&provider.provider);
                let category = provider_kind_index(kind);
                categories[category] = categories[category].saturating_add(provider.tokens);
                body.push(Line::from(vec![
                    Span::styled(
                        format!("  {:<20}", truncate(&provider.provider, 20)),
                        styles.text(),
                    ),
                    Span::styled(
                        block_bar(provider.tokens, max_tokens, bar_width),
                        styles.teal(),
                    ),
                    Span::styled(
                        format!(" {:>8} tok", compact_tokens(provider.tokens)),
                        styles.dim(),
                    ),
                    Span::styled(format!(" · ${:.3}", provider.cost_usd), styles.dim()),
                    Span::styled(format!("  {}", kind.label()), styles.muted()),
                ]));
            }
            body.push(Line::default());
            let max_category = categories.iter().copied().max().unwrap_or(1).max(1);
            for (index, kind) in [ProviderKind::Api, ProviderKind::Local]
                .into_iter()
                .enumerate()
            {
                body.push(Line::from(vec![
                    Span::styled(format!("  {:<20}", kind.label()), styles.heading()),
                    Span::styled(
                        block_bar(categories[index], max_category, bar_width),
                        styles.sage(),
                    ),
                    Span::styled(
                        format!(" {} tok", compact_tokens(categories[index])),
                        styles.dim(),
                    ),
                ]));
            }
        }

        body.push(Line::default());
        body.push(section_line("MODELS", styles));
        if stats.models.is_empty() {
            body.push(Line::from(Span::styled(
                "  no model usage yet",
                styles.dim(),
            )));
        } else {
            let max_tokens = stats
                .models
                .iter()
                .map(|model| model.usage.total_tokens)
                .max()
                .unwrap_or(1);
            let bar_width = width.saturating_sub(38).clamp(6, 24);
            for model in stats.models.iter().take(10) {
                body.push(Line::from(vec![
                    Span::styled(
                        format!("  {:<20}", truncate(&model.model, 20)),
                        styles.text(),
                    ),
                    Span::styled(
                        block_bar(model.usage.total_tokens, max_tokens, bar_width),
                        styles.accent(),
                    ),
                    Span::styled(
                        format!(" {} tok", compact_tokens(model.usage.total_tokens)),
                        styles.dim(),
                    ),
                    Span::styled(format!(" · ${:.3}", model.cost_usd), styles.dim()),
                ]));
            }
        }

        body.push(Line::default());
        body.push(section_line("TOP TOOLS ACROSS ENVIRONMENT", styles));
        if stats.top_tools.is_empty() {
            body.push(Line::from(Span::styled(
                "  no tool calls yet",
                styles.dim(),
            )));
        } else {
            let max_calls = stats
                .top_tools
                .iter()
                .map(|tool| tool.calls)
                .max()
                .unwrap_or(1);
            let bar_width = width.saturating_sub(34).clamp(6, 24);
            for tool in stats.top_tools.iter().take(12) {
                body.push(Line::from(vec![
                    Span::styled(format!("  {:<16}", truncate(&tool.name, 16)), styles.text()),
                    Span::styled(block_bar(tool.calls, max_calls, bar_width), styles.teal()),
                    Span::styled(format!(" {:>4} calls", tool.calls), styles.dim()),
                    Span::styled(
                        if tool.errors > 0 {
                            format!(" · {} err", tool.errors)
                        } else {
                            String::new()
                        },
                        if tool.errors > 0 {
                            styles.error()
                        } else {
                            styles.dim()
                        },
                    ),
                ]));
            }
        }
    }

    fn provider_lines(&self, width: usize, styles: &Styles, body: &mut Vec<Line<'static>>) {
        body.push(Line::from(Span::styled(
            "Configured accounts and per-provider usage. Manage them with /accounts.",
            styles.dim(),
        )));
        body.push(Line::default());

        body.push(section_line("CONFIGURED ACCOUNTS", styles));
        if self.data.accounts.is_empty() {
            body.push(Line::from(Span::styled(
                "  no accounts yet — press /accounts to add an API key account",
                styles.dim(),
            )));
        } else {
            let mut provider: Option<String> = None;
            for row in &self.data.accounts {
                if provider.as_deref() != Some(row.provider.as_str()) {
                    provider = Some(row.provider.clone());
                    let count = self
                        .data
                        .accounts
                        .iter()
                        .filter(|other| other.provider == row.provider)
                        .count();
                    body.push(Line::from(vec![
                        Span::styled(format!("  {} ", row.provider), styles.heading()),
                        Span::styled(
                            format!(
                                "· {count} {} · auto-failover {}",
                                if count == 1 { "account" } else { "accounts" },
                                if row.auto_failover { "on" } else { "off" }
                            ),
                            if row.auto_failover {
                                styles.success()
                            } else {
                                styles.dim()
                            },
                        ),
                    ]));
                }
                let marker = if row.active { "●" } else { "○" };
                let detail = if row.masked_key.trim().is_empty() {
                    "—".to_string()
                } else {
                    row.masked_key.clone()
                };
                let cooldown = match &row.cooldown_until {
                    Some(until) => format!(
                        " · cooling until {until}{}",
                        if row.cooldown_reason.is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", row.cooldown_reason)
                        }
                    ),
                    None => String::new(),
                };
                let line = format!(
                    "    {marker} {:<18} {:<12} priority {}{}",
                    truncate(&row.label, 18),
                    truncate(&detail, width.saturating_sub(48)),
                    row.priority,
                    cooldown
                );
                body.push(Line::from(Span::styled(
                    truncate(&line, width),
                    if row.cooldown_until.is_some() {
                        styles.warn()
                    } else if row.active {
                        styles.success()
                    } else {
                        styles.dim()
                    },
                )));
            }
        }

        body.push(Line::default());
        body.push(section_line("USAGE BY PROVIDER", styles));
        let providers = self
            .data
            .environment
            .as_ref()
            .map(|stats| stats.providers.as_slice())
            .unwrap_or_default();
        if providers.is_empty() {
            body.push(Line::from(Span::styled(
                "  no provider usage recorded yet",
                styles.dim(),
            )));
        } else {
            let max_tokens = providers
                .iter()
                .map(|provider| provider.tokens)
                .max()
                .unwrap_or(1);
            let bar_width = width.saturating_sub(46).clamp(6, 24);
            for provider in providers.iter().take(12) {
                body.push(Line::from(vec![
                    Span::styled(
                        format!("  {:<16}", truncate(&provider.provider, 16)),
                        styles.text(),
                    ),
                    Span::styled(
                        block_bar(provider.tokens, max_tokens, bar_width),
                        styles.teal(),
                    ),
                    Span::styled(
                        format!(" {:>8} tok", compact_tokens(provider.tokens)),
                        styles.dim(),
                    ),
                    Span::styled(format!(" · ${:.3}", provider.cost_usd), styles.dim()),
                    Span::styled(
                        format!("  {}", provider_kind(&provider.provider).label()),
                        styles.muted(),
                    ),
                ]));
            }
        }

        body.push(Line::default());
        body.push(section_line("FAILOVER SUMMARY", styles));
        if self.data.accounts.is_empty() {
            body.push(Line::from(Span::styled(
                "  add two or more accounts for one provider to enable failover",
                styles.dim(),
            )));
        } else {
            let mut names: Vec<&str> = self
                .data
                .accounts
                .iter()
                .map(|row| row.provider.as_str())
                .collect();
            names.sort_unstable();
            names.dedup();
            let failover_ready = names
                .iter()
                .filter(|name| {
                    let count = self
                        .data
                        .accounts
                        .iter()
                        .filter(|row| row.provider.eq_ignore_ascii_case(name))
                        .count();
                    let auto = self
                        .data
                        .accounts
                        .iter()
                        .find(|row| row.provider.eq_ignore_ascii_case(name))
                        .map(|row| row.auto_failover)
                        .unwrap_or(true);
                    count > 1 && auto
                })
                .count();
            body.push(kpi(
                "Accounts",
                format!(
                    "{} accounts across {} provider(s)",
                    self.data.accounts.len(),
                    names.len()
                ),
                width,
                styles,
            ));
            body.push(kpi(
                "Failover",
                if failover_ready > 0 {
                    format!("{failover_ready} provider(s) will fail over automatically")
                } else {
                    "no provider has 2+ accounts with failover enabled".to_string()
                },
                width,
                styles,
            ));
        }
    }
}

fn provider_kind_index(kind: ProviderKind) -> usize {
    match kind {
        ProviderKind::Api => 0,
        ProviderKind::Local => 1,
    }
}

fn provider_kind(name: &str) -> ProviderKind {
    tern_config::providers::lookup_provider(name)
        .map(|preset| preset.kind)
        .unwrap_or(ProviderKind::Api)
}

fn scaled(value: f64, max: f64) -> usize {
    if max <= 0.0 {
        0
    } else {
        ((value / max) * 100.0).round().clamp(0.0, 100.0) as usize
    }
}

fn kpi(label: &str, value: String, width: usize, styles: &Styles) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("  {label:<10}"), styles.dim()),
        Span::styled(truncate(&value, width.saturating_sub(12)), styles.text()),
    ])
}

fn section_line(title: &str, styles: &Styles) -> Line<'static> {
    Line::from(Span::styled(format!("  {title}"), styles.heading()))
}

/// Renders a Unicode block bar with a filled and an empty track.
pub fn block_bar(value: usize, max: usize, width: usize) -> String {
    let width = width.max(1);
    let filled = if max == 0 {
        0
    } else {
        ((value.min(max) as f64 / max as f64) * width as f64).round() as usize
    }
    .min(width);
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

/// Renders a 14-day activity sparkline using `▁▂▃▄▅▆▇█`.
pub fn sparkline(values: &[usize]) -> String {
    const LEVELS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let max = values.iter().copied().max().unwrap_or(0);
    values
        .iter()
        .map(|value| {
            if max == 0 {
                LEVELS[0]
            } else {
                let index = ((*value).min(max) as f64 / max as f64 * 7.0).round() as usize;
                LEVELS[index.min(7)]
            }
        })
        .collect()
}

/// A read-only scrolling text panel (stats, changelog).
#[derive(Debug, Clone, Default)]
pub struct TextModal {
    /// Panel title.
    pub title: String,
    /// Plain body lines (used when `markdown` is `None`).
    pub lines: Vec<String>,
    /// Optional Markdown body rendered with word wrapping and styling.
    pub markdown: Option<String>,
    /// Whether plain lines should be syntax-colored as a unified diff.
    pub diff: bool,
    /// First visible wrapped line.
    pub scroll: usize,
    /// Last computed maximum scroll offset.
    max_scroll: usize,
    /// Last rendered viewport height (wrapped rows).
    last_visible: usize,
    /// Last rendered total wrapped line count.
    last_total: usize,
    /// Footer hint.
    pub footer: String,
}

impl TextModal {
    /// Builds a scrolling plain-text panel.
    pub fn new(title: impl Into<String>, lines: Vec<String>, footer: impl Into<String>) -> Self {
        let total = lines.len();
        let max_scroll = total.saturating_sub(1);
        Self {
            title: title.into(),
            lines,
            markdown: None,
            diff: false,
            scroll: 0,
            max_scroll,
            last_visible: 0,
            last_total: total,
            footer: footer.into(),
        }
    }

    /// Builds a scrolling Markdown-rendered panel (used for `/changelog`).
    pub fn from_markdown(
        title: impl Into<String>,
        markdown: impl Into<String>,
        footer: impl Into<String>,
    ) -> Self {
        let md = markdown.into();
        let total = md.lines().count();
        let max_scroll = total.saturating_sub(1);
        Self {
            title: title.into(),
            lines: Vec::new(),
            markdown: Some(md),
            diff: false,
            scroll: 0,
            max_scroll,
            last_visible: 0,
            last_total: total,
            footer: footer.into(),
        }
    }

    /// Builds a scrolling unified-diff panel with added/removed/hunk coloring.
    pub fn from_diff(
        title: impl Into<String>,
        diff_text: impl Into<String>,
        footer: impl Into<String>,
    ) -> Self {
        let mut modal = Self::new(
            title,
            diff_text.into().lines().map(str::to_string).collect(),
            footer,
        );
        modal.diff = true;
        modal
    }

    /// Returns `(offset, visible, total)` when the modal content overflows its
    /// viewport and can be scrolled.
    pub fn scroll_info(&self) -> Option<(usize, usize, usize)> {
        if self.last_total > self.last_visible && self.last_visible > 0 {
            Some((self.scroll, self.last_visible, self.last_total))
        } else {
            None
        }
    }

    /// Scrolls by `delta` wrapped lines (negative scrolls up, positive down).
    pub fn scroll_by(&mut self, delta: isize) {
        if delta < 0 {
            self.scroll = self.scroll.saturating_sub(delta.unsigned_abs());
        } else {
            self.scroll = (self.scroll + delta as usize).min(self.max_scroll);
        }
    }

    /// Handles one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        let limit = self.max_scroll;
        match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => return true,
            KeyCode::Up | KeyCode::Char('k') => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll = (self.scroll + 1).min(limit);
            }
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(8),
            KeyCode::PageDown => {
                self.scroll = (self.scroll + 8).min(limit);
            }
            KeyCode::Home | KeyCode::Char('g') => self.scroll = 0,
            KeyCode::End | KeyCode::Char('G') => {
                self.scroll = limit;
            }
            _ => {}
        }
        false
    }

    /// Renders the panel body, word-wrapping cleanly to `width`.
    pub fn view(&mut self, width: usize, rows: usize, styles: &Styles) -> PanelView {
        let width = width.max(16);
        let rows = rows.max(1);
        let rendered: Vec<Line<'static>> = if let Some(md) = &self.markdown {
            markdown::render(md, styles, MarkdownOptions::new(width))
        } else {
            let mut out = Vec::new();
            for line in &self.lines {
                if line.trim().is_empty() {
                    out.push(Line::default());
                    continue;
                }
                let style = if self.diff {
                    diff_line_style(line, styles)
                } else {
                    styles.text()
                };
                for wrapped in wrap_plain(line, width) {
                    out.push(Line::from(Span::styled(wrapped, style)));
                }
            }
            out
        };

        let total = rendered.len();
        self.last_total = total;
        self.last_visible = rows;
        self.max_scroll = total.saturating_sub(rows);
        if self.scroll > self.max_scroll {
            self.scroll = self.max_scroll;
        }
        let body: Vec<Line<'static>> = rendered.into_iter().skip(self.scroll).take(rows).collect();
        PanelView {
            title: self.title.clone(),
            footer: self.footer.clone(),
            body,
        }
    }
}

/// The `/help` modal.
#[derive(Debug, Clone)]
pub struct HelpModal {
    /// Selectable rows.
    pub items: Vec<HelpItem>,
    /// Selected row.
    pub index: usize,
    /// First visible row.
    pub scroll: usize,
}

impl HelpModal {
    /// Builds the help panel, including custom commands.
    pub fn new(custom: &[tern_context::SlashCommand]) -> Self {
        Self {
            items: help_items(custom),
            index: 0,
            scroll: 0,
        }
    }

    /// The selected row.
    pub fn selected(&self) -> Option<&HelpItem> {
        self.items.get(self.index)
    }

    /// Handles one key. Returns the command to pre-fill, when accepted.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<String> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => Some(String::new()),
            KeyCode::Up | KeyCode::Char('k') => {
                self.index = self.index.saturating_sub(1);
                None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.index + 1 < self.items.len() {
                    self.index += 1;
                }
                None
            }
            KeyCode::PageUp => {
                self.index = self.index.saturating_sub(10);
                None
            }
            KeyCode::PageDown => {
                self.index = (self.index + 10).min(self.items.len().saturating_sub(1));
                None
            }
            KeyCode::Enter => self.selected().map(|item| {
                if item.takes_args {
                    format!("{} ", item.usage.split(' ').next().unwrap_or(&item.usage))
                } else {
                    item.usage.clone()
                }
            }),
            _ => None,
        }
    }

    /// Renders the panel body.
    pub fn view(&self, width: usize, rows: usize, styles: &Styles) -> PanelView {
        let width = width.max(16);
        let mut body = Vec::new();
        body.push(Line::from(Span::styled("Commands", styles.bold())));
        if self.items.is_empty() {
            body.push(Line::from(Span::styled(
                "No commands available.",
                styles.dim(),
            )));
        } else {
            let (start, end) = window_range(self.items.len(), self.index, rows.max(6));
            if start > 0 {
                body.push(Line::from(Span::styled(
                    format!("  … {start} above"),
                    styles.dim(),
                )));
            }
            for index in start..end {
                let item = &self.items[index];
                let marker = if index == self.index { "▸ " } else { "  " };
                let line = format!("{marker}{:<24} {}", item.usage, item.detail);
                body.push(Line::from(Span::styled(
                    truncate(&line, width),
                    if index == self.index {
                        styles.selected()
                    } else {
                        styles.dim()
                    },
                )));
            }
            if end < self.items.len() {
                body.push(Line::from(Span::styled(
                    format!("  … {} below", self.items.len() - end),
                    styles.dim(),
                )));
            }
            body.push(Line::default());
            if let Some(item) = self.selected() {
                body.push(Line::from(Span::styled(
                    truncate(&format!("/{} — {}", item.name, item.detail), width),
                    styles.accent(),
                )));
            }
        }
        body.push(Line::default());
        body.push(Line::from(Span::styled(
            truncate(
                "Keys  Enter send/steer · Ctrl+Enter queue · Ctrl+S steer queued · Ctrl+P model · Shift+Tab effort · Ctrl+T details · Ctrl+O agents · Ctrl+B sidebar · Ctrl+C cancel/quit",
                width,
            ),
            styles.dim(),
        )));
        PanelView {
            title: "Help".to_string(),
            footer: "↑/↓ select · enter insert · esc close".to_string(),
            body,
        }
    }
}

/// A row in the skills panel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillRow {
    /// Skill name.
    pub name: String,
    /// One-line description.
    pub description: String,
    /// Scope label (`global`/`project`).
    pub scope: String,
}

impl From<&SkillMeta> for SkillRow {
    fn from(meta: &SkillMeta) -> Self {
        Self {
            name: meta.name.clone(),
            description: meta.description.clone(),
            scope: format!("{:?}", meta.scope).to_lowercase(),
        }
    }
}

/// Actions produced by the skills panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillsAction {
    /// Nothing to do.
    None,
    /// Close the panel.
    Close,
    /// Load the named skill into the transcript.
    Load(String),
}

/// The skills browser.
#[derive(Debug, Clone, Default)]
pub struct SkillsModal {
    /// Known skills.
    pub skills: Vec<SkillRow>,
    /// Selected row.
    pub index: usize,
}

impl SkillsModal {
    /// Builds the browser.
    pub fn new(skills: Vec<SkillRow>) -> Self {
        Self { skills, index: 0 }
    }

    /// Handles one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> SkillsAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => SkillsAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.index = self.index.saturating_sub(1);
                SkillsAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.index + 1 < self.skills.len() {
                    self.index += 1;
                }
                SkillsAction::None
            }
            KeyCode::Enter => self
                .skills
                .get(self.index)
                .map(|skill| SkillsAction::Load(skill.name.clone()))
                .unwrap_or(SkillsAction::None),
            _ => SkillsAction::None,
        }
    }

    /// Renders the panel body.
    pub fn view(&self, width: usize, styles: &Styles) -> PanelView {
        let width = width.max(16);
        let mut body = Vec::new();
        if self.skills.is_empty() {
            body.push(Line::from(Span::styled(
                "No skills installed. Add markdown files to .tern/skills/.",
                styles.dim(),
            )));
        } else {
            let (start, end) = window_range(self.skills.len(), self.index, 14);
            for index in start..end {
                let skill = &self.skills[index];
                let marker = if index == self.index { "▸ " } else { "  " };
                let line = format!(
                    "{marker}{:<24} {:<8} {}",
                    truncate(&skill.name, 24),
                    skill.scope,
                    skill.description
                );
                body.push(Line::from(Span::styled(
                    truncate(&line, width),
                    if index == self.index {
                        styles.selected()
                    } else {
                        styles.dim()
                    },
                )));
            }
        }
        PanelView {
            title: "Skills".to_string(),
            footer: "↑/↓ select · enter load · esc close".to_string(),
            body,
        }
    }
}

/// One MCP server row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpServerRow {
    /// Server name.
    pub name: String,
    /// Transport label.
    pub transport: String,
    /// Whether the handshake succeeded.
    pub connected: bool,
    /// Advertised tool count.
    pub tool_count: usize,
    /// Last error.
    pub error: Option<String>,
}

/// The MCP inspector.
#[derive(Debug, Clone, Default)]
pub struct McpModal {
    /// Known servers.
    pub servers: Vec<McpServerRow>,
}

impl McpModal {
    /// Builds the inspector.
    pub fn new(servers: Vec<McpServerRow>) -> Self {
        Self { servers }
    }

    /// Handles one key; returns true when the panel should close.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        matches!(key.code, KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter)
    }

    /// Renders the panel body.
    pub fn view(&self, width: usize, styles: &Styles) -> PanelView {
        let width = width.max(16);
        let mut body = Vec::new();
        if self.servers.is_empty() {
            body.push(Line::from(Span::styled(
                "No MCP servers configured.",
                styles.dim(),
            )));
        } else {
            body.push(Line::from(Span::styled(
                format!("{:<20} {:<12} {:<12} tools", "server", "transport", "state"),
                styles.bold(),
            )));
            for server in &self.servers {
                let state = if server.connected {
                    "connected"
                } else {
                    "disconnected"
                };
                body.push(Line::from(Span::styled(
                    truncate(
                        &format!(
                            "{:<20} {:<12} {:<12} {}",
                            truncate(&server.name, 20),
                            server.transport,
                            state,
                            server.tool_count
                        ),
                        width,
                    ),
                    if server.connected {
                        styles.success()
                    } else {
                        styles.dim()
                    },
                )));
                if let Some(error) = &server.error {
                    body.push(Line::from(Span::styled(
                        truncate(&format!("    error: {error}"), width),
                        styles.error(),
                    )));
                }
            }
        }
        PanelView {
            title: "MCP".to_string(),
            footer: "esc close".to_string(),
            body,
        }
    }
}

/// One configured provider account row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountRow {
    /// Stable account id.
    pub id: String,
    /// Provider the account belongs to.
    pub provider: String,
    /// Human-readable label.
    pub label: String,
    /// Redacted API key.
    pub masked_key: String,
    /// Whether this is the provider's sticky active account.
    pub active: bool,
    /// Failover priority (lower runs first).
    pub priority: u32,
    /// RFC3339 cooldown expiry.
    pub cooldown_until: Option<String>,
    /// Human-readable cooldown reason.
    pub cooldown_reason: String,
    /// Whether automatic failover is enabled for the provider.
    pub auto_failover: bool,
}

/// Actions produced by the accounts modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountsAction {
    /// Nothing to do.
    None,
    /// Close the modal.
    Close,
    /// Make an account the sticky active one.
    Select {
        /// Provider name.
        provider: String,
        /// Account id.
        id: String,
    },
    /// Add a new account for a provider.
    Add {
        /// Provider name.
        provider: String,
        /// Human-readable label.
        label: String,
        /// API key for the account.
        api_key: String,
    },
    /// Log out of one account.
    Logout {
        /// Provider name.
        provider: String,
        /// Account id.
        id: String,
    },
    /// Toggle automatic failover for a provider.
    ToggleFailover {
        /// Provider name.
        provider: String,
    },
    /// Reset one account's cooldown.
    ClearCooldown {
        /// Provider name.
        provider: String,
        /// Account id.
        id: String,
    },
    /// Delete one account.
    Delete {
        /// Provider name.
        provider: String,
        /// Account id.
        id: String,
    },
}

/// Inline two-step "label" / "API key" draft used by [`AccountsModal`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountDraft {
    /// Provider the account will be added to.
    pub provider: String,
    /// Account label.
    pub label: String,
    /// API key buffer.
    pub api_key: String,
    /// Whether the draft is on the API-key step.
    pub key_stage: bool,
}

/// Providers selectable inside [`AccountsModal`].
pub const ACCOUNT_PROVIDERS: &[&str] = &[
    "deepseek",
    "openrouter",
    "openai",
    "claude",
    "gemini",
    "xai",
    "groq",
    "mistral",
    "together",
];

fn cycle_account_provider(current: &str, delta: isize) -> String {
    let cur = current.trim().to_ascii_lowercase();
    let idx = ACCOUNT_PROVIDERS
        .iter()
        .position(|p| *p == cur)
        .unwrap_or(0) as isize;
    let next = (idx + delta).rem_euclid(ACCOUNT_PROVIDERS.len() as isize) as usize;
    ACCOUNT_PROVIDERS[next].to_string()
}

/// Interactive `/accounts` panel.
#[derive(Debug, Clone, Default)]
pub struct AccountsModal {
    /// Rows shown in the list.
    pub rows: Vec<AccountRow>,
    /// Selected row.
    pub index: usize,
    /// Provider used for "add account".
    pub provider: String,
    /// Whether auto-failover is enabled for [`provider`](Self::provider).
    pub auto_failover: bool,
    /// Inline add-account draft.
    pub input: Option<AccountDraft>,
    /// Transient notice shown inside the modal.
    pub notice: Option<String>,
}

impl AccountsModal {
    /// Builds the panel for `rows`, targeting `current_provider` for new accounts.
    pub fn new(rows: Vec<AccountRow>, current_provider: &str, auto_failover: bool) -> Self {
        let normalized = current_provider.trim().to_ascii_lowercase();
        let provider = if normalized.is_empty() {
            ACCOUNT_PROVIDERS[0].to_string()
        } else {
            normalized
        };
        Self {
            rows,
            index: 0,
            provider,
            auto_failover,
            input: None,
            notice: None,
        }
    }

    /// Sets an in-modal notice banner.
    pub fn set_notice(&mut self, notice: impl Into<String>) {
        self.notice = Some(notice.into());
    }

    /// Cycles the target provider used for adding new accounts.
    pub fn cycle_provider(&mut self, delta: isize) {
        self.provider = cycle_account_provider(&self.provider, delta);
    }

    /// Replaces the rows while keeping the selection in range.
    pub fn set_rows(&mut self, rows: Vec<AccountRow>) {
        self.rows = rows;
        if self.index >= self.rows.len() {
            self.index = self.rows.len().saturating_sub(1);
        }
    }

    /// The selected account.
    pub fn selected(&self) -> Option<&AccountRow> {
        self.rows.get(self.index)
    }

    fn target_provider(&self) -> String {
        self.selected()
            .map(|row| row.provider.clone())
            .unwrap_or_else(|| self.provider.clone())
    }

    fn begin_draft(&mut self) {
        let provider = if self.provider.trim().is_empty() {
            self.target_provider()
        } else {
            self.provider.clone()
        };
        self.input = Some(AccountDraft {
            provider,
            ..AccountDraft::default()
        });
    }

    fn handle_draft_key(&mut self, key: KeyEvent) -> AccountsAction {
        let Some(draft) = &mut self.input else {
            return AccountsAction::None;
        };
        match key.code {
            KeyCode::Esc => {
                self.input = None;
                AccountsAction::None
            }
            KeyCode::Left | KeyCode::BackTab => {
                draft.provider = cycle_account_provider(&draft.provider, -1);
                self.provider = draft.provider.clone();
                AccountsAction::None
            }
            KeyCode::Right | KeyCode::Tab => {
                draft.provider = cycle_account_provider(&draft.provider, 1);
                self.provider = draft.provider.clone();
                AccountsAction::None
            }
            KeyCode::Backspace => {
                if draft.key_stage {
                    draft.api_key.pop();
                } else {
                    draft.label.pop();
                }
                AccountsAction::None
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if draft.key_stage {
                    if !ch.is_whitespace() {
                        draft.api_key.push(ch);
                    }
                } else if !ch.is_control() {
                    draft.label.push(ch);
                }
                AccountsAction::None
            }
            KeyCode::Enter => {
                let label = draft.label.trim().to_string();
                if label.is_empty() {
                    return AccountsAction::None;
                }
                let provider = draft.provider.clone();
                if !draft.key_stage {
                    draft.key_stage = true;
                    return AccountsAction::None;
                }
                let api_key = draft.api_key.trim().to_string();
                self.input = None;
                AccountsAction::Add {
                    provider,
                    label,
                    api_key,
                }
            }
            _ => AccountsAction::None,
        }
    }

    /// Handles one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> AccountsAction {
        if self.input.is_some() {
            return self.handle_draft_key(key);
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => AccountsAction::Close,
            KeyCode::Left | KeyCode::BackTab => {
                self.cycle_provider(-1);
                AccountsAction::None
            }
            KeyCode::Right | KeyCode::Tab => {
                self.cycle_provider(1);
                AccountsAction::None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.index = self.index.saturating_sub(1);
                AccountsAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.index + 1 < self.rows.len() {
                    self.index += 1;
                }
                AccountsAction::None
            }
            KeyCode::Enter => self
                .selected()
                .map(|row| AccountsAction::Select {
                    provider: row.provider.clone(),
                    id: row.id.clone(),
                })
                .unwrap_or(AccountsAction::None),
            KeyCode::Char('a') => {
                self.begin_draft();
                AccountsAction::None
            }
            KeyCode::Char('x') => self
                .selected()
                .map(|row| AccountsAction::Logout {
                    provider: row.provider.clone(),
                    id: row.id.clone(),
                })
                .unwrap_or(AccountsAction::None),
            KeyCode::Char('f') => AccountsAction::ToggleFailover {
                provider: self.target_provider(),
            },
            KeyCode::Char('r') => self
                .selected()
                .map(|row| AccountsAction::ClearCooldown {
                    provider: row.provider.clone(),
                    id: row.id.clone(),
                })
                .unwrap_or(AccountsAction::None),
            KeyCode::Char('d') => self
                .selected()
                .map(|row| AccountsAction::Delete {
                    provider: row.provider.clone(),
                    id: row.id.clone(),
                })
                .unwrap_or(AccountsAction::None),
            _ => AccountsAction::None,
        }
    }

    /// Renders the panel body.
    pub fn view(&self, width: usize, styles: &Styles) -> PanelView {
        let width = width.max(16);
        let mut body = Vec::new();
        if let Some(draft) = &self.input {
            body.push(Line::from(Span::styled(
                "New account · API key account",
                styles.heading(),
            )));
            body.push(Line::from(vec![
                Span::styled("Provider  ", styles.dim()),
                Span::styled(format!("◂ {} ▸", draft.provider), styles.selected()),
                Span::styled("  (←/→ or tab to change)", styles.dim()),
            ]));
            body.push(Line::default());
            if !draft.key_stage {
                body.push(Line::from(vec![
                    Span::styled("Label     ", styles.dim()),
                    Span::styled(draft.label.clone(), styles.text()),
                    Span::styled("▏", styles.cursor()),
                ]));
                body.push(Line::from(Span::styled(
                    "Enter continues to the API key.",
                    styles.dim(),
                )));
            } else {
                body.push(Line::from(vec![
                    Span::styled("Label     ", styles.dim()),
                    Span::styled(draft.label.clone(), styles.text()),
                ]));
                body.push(Line::from(vec![
                    Span::styled("API key   ", styles.dim()),
                    Span::styled(tern_config::mask_api_key(&draft.api_key), styles.text()),
                    Span::styled("▏", styles.cursor()),
                ]));
            }
            return PanelView {
                title: "Accounts · Add".to_string(),
                footer: "←/→ or tab provider · enter next/save · esc cancel".to_string(),
                body,
            };
        }

        body.push(Line::from(vec![
            Span::styled("Provider  ", styles.dim()),
            Span::styled(format!("◂ {} ▸", self.provider), styles.selected()),
            Span::styled(
                format!(
                    " · auto-failover {}",
                    if self.auto_failover { "on" } else { "off" }
                ),
                styles.heading(),
            ),
        ]));
        if self.rows.is_empty() {
            body.push(Line::from(Span::styled(
                "No accounts yet. Use ←/→ to pick a provider, then press a to add one.",
                styles.dim(),
            )));
        } else {
            let (start, end) = window_range(self.rows.len(), self.index, 12);
            for index in start..end {
                let row = &self.rows[index];
                let marker = if index == self.index { "▸ " } else { "  " };
                let active = if row.active { "●" } else { "○" };
                let detail = row.masked_key.clone();
                let cooldown = match &row.cooldown_until {
                    Some(until) => format!(
                        " · cooling until {until}{}",
                        if row.cooldown_reason.is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", row.cooldown_reason)
                        }
                    ),
                    None => String::new(),
                };
                let line = format!(
                    "{marker}{active} {:<13} {:<18} {}{}",
                    truncate(&row.provider, 13),
                    truncate(&row.label, 18),
                    truncate(&detail, width.saturating_sub(52)),
                    cooldown
                );
                body.push(Line::from(Span::styled(
                    truncate(&line, width),
                    if index == self.index {
                        styles.selected()
                    } else if row.cooldown_until.is_some() {
                        styles.warn()
                    } else if row.active {
                        styles.success()
                    } else {
                        styles.dim()
                    },
                )));
            }
            body.push(Line::default());
            if let Some(row) = self.selected() {
                body.push(Line::from(Span::styled(
                    format!("{} · {} · priority {}", row.provider, row.id, row.priority),
                    styles.dim(),
                )));
            }
        }
        if let Some(notice) = &self.notice {
            body.push(Line::default());
            for line in crate::util::wrap_plain(notice, width) {
                body.push(Line::from(Span::styled(line, styles.warn())));
            }
        }
        PanelView {
            title: "Accounts".to_string(),
            footer: "←/→ provider · ↑/↓ select · a add · enter use · f failover · x logout · r reset · d del · esc close"
                .to_string(),
            body,
        }
    }
}

/// A rendered overlay panel: title, footer and body lines.
#[derive(Debug, Clone, Default)]
pub struct PanelView {
    /// Panel title.
    pub title: String,
    /// Footer hint.
    pub footer: String,
    /// Body lines.
    pub body: Vec<Line<'static>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::styles::Styles;
    use crate::util::display_width;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn texts(view: &PanelView) -> Vec<String> {
        view.body
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn model_picker_filters_sorts_and_applies() {
        let models = vec![
            ModelChoice {
                name: "paid".into(),
                is_free: false,
                context: 1000,
                prompt_per_m: 2.0,
                ..ModelChoice::new("paid")
            },
            ModelChoice {
                name: "free-one".into(),
                is_free: true,
                context: 2000,
                ..ModelChoice::new("free-one")
            },
        ];
        let mut modal = ModelModal::new(models, "paid", "high", "deepseek");
        assert_eq!(modal.models[0].name, "free-one");
        assert_eq!(modal.selected().unwrap().name, "paid");

        // Effort cycling and numeric shortcuts.
        modal.handle_key(key(KeyCode::Right));
        assert_eq!(modal.effort, "max");
        modal.handle_key(key(KeyCode::Char('1')));
        assert_eq!(modal.effort, "none");

        // Free filter keeps free models only.
        modal.handle_key(key(KeyCode::Char('f')));
        assert!(modal.free_only);
        assert_eq!(modal.models.len(), 1);

        // Filter mode.
        modal.handle_key(key(KeyCode::Char('/')));
        assert!(modal.filter_active);
        modal.handle_key(key(KeyCode::Char('p')));
        assert_eq!(modal.models.len(), 0);
        modal.handle_key(key(KeyCode::Esc));
        assert!(!modal.filter_active);
        assert!(modal.filter.is_empty());

        match modal.handle_key(key(KeyCode::Enter)) {
            ModelAction::Apply { model, effort } => {
                assert_eq!(effort, "none");
                assert!(model.is_some());
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn model_picker_handles_empty_list_and_actions() {
        let mut modal = ModelModal::new(Vec::new(), "", "", "custom");
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            ModelAction::Apply {
                model: None,
                effort: "high".into()
            }
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('p'))),
            ModelAction::OpenProvider
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('r'))),
            ModelAction::Refresh
        );
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), ModelAction::Close);
        let view = modal.view(60, &Styles::dark());
        assert!(
            texts(&view)
                .iter()
                .any(|line| line.contains("No models match"))
        );
    }

    #[test]
    fn sessions_filter_fork_rename_and_delete() {
        let sessions = vec![
            SessionRow {
                id: "s1".into(),
                name: "alpha".into(),
                model: "deepseek-flash".into(),
                messages: 4,
                turns: 2,
                total_tokens: 1234,
                cost_usd: 0.01,
                updated: "01-02 03:04".into(),
                preview: "hello world".into(),
                is_active: true,
            },
            SessionRow {
                id: "s2".into(),
                name: "beta".into(),
                model: "openrouter/x".into(),
                messages: 9,
                turns: 3,
                ..SessionRow::default()
            },
        ];
        let mut modal = SessionsModal::new(sessions, "s1");
        assert_eq!(modal.filtered().len(), 2);
        assert_eq!(modal.handle_key(key(KeyCode::Down)), SessionsAction::None);

        assert_eq!(
            modal.handle_key(key(KeyCode::Char('f'))),
            SessionsAction::Fork("s2".into())
        );
        modal.handle_key(key(KeyCode::Char('r')));
        assert!(modal.rename);
        modal.handle_key(key(KeyCode::Char('!')));
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), SessionsAction::None);
        assert!(!modal.rename);

        modal.handle_key(key(KeyCode::Char('d')));
        assert!(modal.confirm_delete);
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('n'))),
            SessionsAction::None
        );
        modal.handle_key(key(KeyCode::Char('d')));
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('y'))),
            SessionsAction::Delete("s2".into())
        );

        modal.handle_key(key(KeyCode::Char('D')));
        assert!(modal.confirm_delete_all);
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('n'))),
            SessionsAction::None
        );
        assert!(!modal.confirm_delete_all);
        modal.handle_key(key(KeyCode::Char('D')));
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('y'))),
            SessionsAction::DeleteAll
        );

        modal.handle_key(key(KeyCode::Char('b')));
        assert_eq!(modal.filter, "b");
        assert_eq!(modal.filtered().len(), 1);
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            SessionsAction::Open("s2".into())
        );
        modal.handle_key(key(KeyCode::Backspace));
        assert!(modal.filter.is_empty());
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('n'))),
            SessionsAction::Create
        );
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), SessionsAction::Close);
    }

    #[test]
    fn sessions_rename_commits() {
        let mut modal = SessionsModal::new(
            vec![SessionRow {
                id: "s1".into(),
                name: "old".into(),
                ..SessionRow::default()
            }],
            "",
        );
        modal.handle_key(key(KeyCode::Char('r')));
        modal.rename_text.clear();
        modal.handle_key(key(KeyCode::Char('n')));
        modal.handle_key(key(KeyCode::Char('e')));
        modal.handle_key(key(KeyCode::Char('w')));
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            SessionsAction::Rename("s1".into(), "new".into())
        );
    }

    #[test]
    fn rewind_picker_selects_and_returns_turn() {
        let mut modal = RewindModal::new(vec![
            RewindTurn {
                turn_id: 1,
                summary: "first".into(),
                ..RewindTurn::default()
            },
            RewindTurn {
                turn_id: 2,
                summary: "second".into(),
                ..RewindTurn::default()
            },
        ]);
        assert_eq!(modal.index, 1);
        assert_eq!(modal.handle_key(key(KeyCode::Up)), RewindAction::None);
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            RewindAction::Rewind(1)
        );
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), RewindAction::Close);
        assert!(
            texts(&modal.view(40, &Styles::dark()))
                .join("\n")
                .contains("first")
        );
    }

    #[test]
    fn help_modal_selection_prefills_usage() {
        let mut modal = HelpModal::new(&[]);
        assert!(modal.items.iter().any(|item| item.name == "help"));
        modal.handle_key(key(KeyCode::Down));
        assert!(modal.index >= 1);
        let prefill = modal.handle_key(key(KeyCode::Enter));
        assert!(prefill.is_some());
        let empty = modal.handle_key(key(KeyCode::Esc));
        assert_eq!(empty, Some(String::new()));
    }

    #[test]
    fn text_modal_scrolls_and_closes() {
        let mut modal = TextModal::new(
            "Stats",
            (0..20).map(|index| format!("line {index}")).collect(),
            "esc close",
        );
        assert!(!modal.handle_key(key(KeyCode::Down)));
        assert_eq!(modal.scroll, 1);
        assert!(!modal.handle_key(key(KeyCode::PageDown)));
        assert_eq!(modal.scroll, 9);
        assert!(!modal.handle_key(key(KeyCode::Char('g'))));
        assert_eq!(modal.scroll, 0);
        assert!(modal.handle_key(key(KeyCode::Esc)));
        let view = modal.view(40, 5, &Styles::dark());
        assert_eq!(view.body.len(), 5);
        assert_eq!(view.title, "Stats");
    }

    #[test]
    fn skills_and_mcp_panels_render_rows() {
        let mut skills = SkillsModal::new(vec![SkillRow {
            name: "rust".into(),
            description: "Rust idioms".into(),
            scope: "project".into(),
        }]);
        assert_eq!(
            skills.handle_key(key(KeyCode::Enter)),
            SkillsAction::Load("rust".into())
        );
        let text = texts(&skills.view(60, &Styles::dark())).join("\n");
        assert!(text.contains("Rust idioms"));

        let mut mcp = McpModal::new(vec![McpServerRow {
            name: "fs".into(),
            transport: "stdio".into(),
            connected: true,
            tool_count: 3,
            error: None,
        }]);
        let text = texts(&mcp.view(60, &Styles::dark())).join("\n");
        assert!(text.contains("connected"));
        assert!(mcp.handle_key(key(KeyCode::Esc)));
        assert!(
            texts(&McpModal::default().view(60, &Styles::dark()))
                .join("\n")
                .contains("No MCP servers")
        );
    }

    #[test]
    fn block_bars_and_sparklines_render_unicode_glyphs() {
        assert_eq!(block_bar(5, 10, 10), "█████░░░░░");
        assert_eq!(block_bar(0, 0, 4), "░░░░");
        assert_eq!(sparkline(&[0, 1, 2, 3, 4, 5, 6, 7]), "▁▂▃▄▅▆▇█".to_string());
        assert_eq!(sparkline(&[0, 0, 0]), "▁▁▁");
    }

    fn stats_fixture() -> StatsData {
        StatsData {
            session: StatsSession {
                provider: "claude".into(),
                model: "claude-sonnet-4-5".into(),
                usage: Usage {
                    prompt_tokens: 1200,
                    completion_tokens: 300,
                    total_tokens: 1500,
                    prompt_cache_hit_tokens: 1000,
                    ..Usage::default()
                },
                cost_usd: 0.42,
                cache_hit_rate: 0.8,
                tokens_per_sec: 18.5,
                turns: 3,
                messages: 9,
                context_tokens: 1500,
                context_window: 200_000,
                session_secs: 90,
                subagent_running: 1,
                tools: vec![
                    ToolStatRow {
                        name: "read".into(),
                        calls: 5,
                        errors: 1,
                    },
                    ToolStatRow {
                        name: "edit".into(),
                        calls: 2,
                        errors: 0,
                    },
                ],
                subagents: vec![SubagentStatRow {
                    agent_id: "a1".into(),
                    agent_type: "explore".into(),
                    status: "done".into(),
                    tokens: 800,
                    cost_usd: 0.12,
                    ..SubagentStatRow::default()
                }],
            },
            environment: Some(AggregateStats {
                session_count: 2,
                subagent_count: 1,
                total_subagents: 1,
                turn_count: 6,
                message_count: 14,
                total_usage: Usage {
                    total_tokens: 4200,
                    ..Usage::default()
                },
                cache_hit_rate: 0.75,
                total_cost_usd: 1.25,
                estimated_cache_savings_usd: 0.33,
                daily: (0..14)
                    .map(|day| tern_session::DailyStatRow {
                        date: format!("2025-01-{day:02}"),
                        total_tokens: day * 100,
                        ..tern_session::DailyStatRow::default()
                    })
                    .collect(),
                providers: vec![
                    tern_session::ProviderStatRow {
                        provider: "claude".into(),
                        tokens: 3000,
                        cost_usd: 1.0,
                        ..tern_session::ProviderStatRow::default()
                    },
                    tern_session::ProviderStatRow {
                        provider: "ollama".into(),
                        tokens: 1200,
                        cost_usd: 0.25,
                        ..tern_session::ProviderStatRow::default()
                    },
                ],
                models: vec![tern_session::ModelStats {
                    model: "claude-sonnet-4-5".into(),
                    usage: Usage {
                        total_tokens: 3000,
                        ..Usage::default()
                    },
                    cost_usd: 1.0,
                    ..tern_session::ModelStats::default()
                }],
                top_tools: vec![ToolStatRow {
                    name: "read".into(),
                    calls: 7,
                    errors: 2,
                }],
                ..AggregateStats::default()
            }),
            accounts: vec![
                AccountRow {
                    id: "work".into(),
                    provider: "claude".into(),
                    label: "Work".into(),
                    masked_key: "••••1234".into(),
                    active: true,
                    auto_failover: true,
                    ..AccountRow::default()
                },
                AccountRow {
                    id: "backup".into(),
                    provider: "claude".into(),
                    label: "Backup".into(),
                    masked_key: "••••5678".into(),
                    priority: 1,
                    auto_failover: true,
                    ..AccountRow::default()
                },
            ],
        }
    }

    #[test]
    fn stats_modal_switches_tabs_and_renders_charts() {
        let mut modal = StatsModal::new(stats_fixture());
        let styles = Styles::dark();
        let session = texts(&modal.view(90, 40, &styles)).join("\n");
        assert!(modal.view(90, 40, &styles).title.contains("This Session"));
        assert!(session.contains("TOOL CALLS & ERRORS"));
        assert!(session.contains("read"));
        assert!(session.contains('█'));
        assert!(session.contains("80% hit"));
        assert!(session.contains("SUB-AGENT COST & TOKENS"));
        assert!(session.contains("explore"));

        assert!(!modal.handle_key(key(KeyCode::Tab)));
        assert_eq!(modal.tab, StatsTab::Environment);
        let environment = texts(&modal.view(90, 40, &styles)).join("\n");
        assert!(environment.contains("14-DAY ACTIVITY SPARKLINE"));
        assert!(environment.contains('▁'));
        assert!(environment.contains("PROVIDERS (API · LOCAL)"));
        assert!(environment.contains("MODELS"));
        assert!(environment.contains("TOP TOOLS ACROSS ENVIRONMENT"));

        assert!(!modal.handle_key(key(KeyCode::Char('3'))));
        assert_eq!(modal.tab, StatsTab::Providers);
        let view = modal.view(90, 40, &styles);
        assert!(view.title.contains("Providers & Accounts"));
        let providers = texts(&view).join("\n");
        assert!(providers.contains("CONFIGURED ACCOUNTS"));
        assert!(providers.contains("claude"));
        assert!(providers.contains("Work"));
        assert!(providers.contains("Backup"));
        assert!(providers.contains("auto-failover on"));
        assert!(providers.contains("USAGE BY PROVIDER"));
        assert!(providers.contains("FAILOVER SUMMARY"));
        assert!(providers.contains("2 accounts across 1 provider(s)"));
    }

    #[test]
    fn stats_modal_scrolls_the_active_tab() {
        let mut data = stats_fixture();
        data.session.tools = (0..80)
            .map(|index| ToolStatRow {
                name: format!("tool-{index:02}"),
                calls: index + 1,
                errors: usize::from(index % 7 == 0),
            })
            .collect();
        let mut modal = StatsModal::new(data);
        let styles = Styles::dark();
        let first = texts(&modal.view(80, 12, &styles)).join("\n");
        assert!(!modal.handle_key(key(KeyCode::Down)));
        assert_eq!(modal.scroll[0], 1);
        assert!(modal.handle_key(key(KeyCode::Esc)));
        let _ = first;
        let mut modal = StatsModal::new(stats_fixture());
        modal.view(80, 8, &styles);
        assert!(!modal.handle_key(key(KeyCode::PageDown)));
        assert!(modal.scroll[0] > 0);
        assert!(!modal.handle_key(key(KeyCode::Char('g'))));
        assert_eq!(modal.scroll[0], 0);
        assert!(modal.scroll_info().is_some());
    }

    #[test]
    fn panel_views_stay_within_width() {
        let modal = ModelModal::new(
            vec![ModelChoice::new("a-very-long-model-name")],
            "",
            "high",
            "p",
        );
        for line in texts(&modal.view(20, &Styles::dark())) {
            assert!(display_width(&line) <= 20, "too wide: {line:?}");
        }
    }

    fn account_row(provider: &str, id: &str) -> AccountRow {
        AccountRow {
            id: id.into(),
            provider: provider.into(),
            label: id.into(),
            priority: 0,
            auto_failover: true,
            ..AccountRow::default()
        }
    }

    fn type_chars(modal: &mut AccountsModal, text: &str) {
        for ch in text.chars() {
            modal.handle_key(key(KeyCode::Char(ch)));
        }
    }

    #[test]
    fn accounts_modal_navigates_and_emits_row_actions() {
        let rows = vec![
            account_row("deepseek", "work"),
            account_row("deepseek", "personal"),
            account_row("openrouter", "backup"),
        ];
        let mut modal = AccountsModal::new(rows, "deepseek", true);
        assert_eq!(modal.handle_key(key(KeyCode::Down)), AccountsAction::None);
        assert_eq!(modal.index, 1);
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            AccountsAction::Select {
                provider: "deepseek".into(),
                id: "personal".into()
            }
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('x'))),
            AccountsAction::Logout {
                provider: "deepseek".into(),
                id: "personal".into()
            }
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('r'))),
            AccountsAction::ClearCooldown {
                provider: "deepseek".into(),
                id: "personal".into()
            }
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('d'))),
            AccountsAction::Delete {
                provider: "deepseek".into(),
                id: "personal".into()
            }
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('f'))),
            AccountsAction::ToggleFailover {
                provider: "deepseek".into()
            }
        );
        assert_eq!(modal.handle_key(key(KeyCode::Up)), AccountsAction::None);
        assert_eq!(modal.index, 0);
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), AccountsAction::Close);
    }

    #[test]
    fn accounts_modal_adds_api_key_accounts_and_switches_provider() {
        let mut modal = AccountsModal::new(Vec::new(), "deepseek", true);
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('a'))),
            AccountsAction::None
        );
        type_chars(&mut modal, "Personal");
        assert_eq!(modal.handle_key(key(KeyCode::Enter)), AccountsAction::None);
        assert!(modal.input.as_ref().unwrap().key_stage);
        type_chars(&mut modal, "sk-test-key");
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            AccountsAction::Add {
                provider: "deepseek".into(),
                label: "Personal".into(),
                api_key: "sk-test-key".into()
            }
        );
        assert!(modal.input.is_none());

        // ←/→ and tab cycle the target provider while drafting.
        let mut modal = AccountsModal::new(Vec::new(), "deepseek", true);
        modal.handle_key(key(KeyCode::Char('a')));
        modal.handle_key(key(KeyCode::Right));
        assert_eq!(modal.input.as_ref().unwrap().provider, "openrouter");
        modal.handle_key(key(KeyCode::Left));
        assert_eq!(modal.input.as_ref().unwrap().provider, "deepseek");
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), AccountsAction::None);
        assert!(modal.input.is_none());
    }

    #[test]
    fn accounts_modal_renders_badges_and_footer() {
        let mut row = account_row("deepseek", "work");
        row.active = true;
        row.masked_key = "••••1234".into();
        let mut other = account_row("deepseek", "backup");
        other.cooldown_until = Some("2030-01-01T00:00:00Z".into());
        other.cooldown_reason = "rate limited".into();
        let modal = AccountsModal::new(vec![row, other], "deepseek", true);
        let view = modal.view(110, &Styles::dark());
        let text = texts(&view).join("\n");
        assert!(text.contains("auto-failover on"));
        assert!(text.contains("work"));
        assert!(text.contains("••••1234"));
        assert!(text.contains("cooling until"));
        assert!(view.footer.contains("x logout"));
        assert!(view.footer.contains("f failover"));
    }

    #[test]
    fn memory_modal_keeps_incomplete_draft_and_shows_an_error() {
        let mut modal = MemoryModal::new(Vec::new());
        modal.handle_key(key(KeyCode::Char('n')));
        for ch in "only-a-name".chars() {
            modal.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(modal.handle_key(key(KeyCode::Enter)), MemoryAction::None);
        assert_eq!(modal.input.as_deref(), Some("only-a-name"));
        assert!(modal.error.is_some());
        let text = texts(&modal.view(60, &Styles::dark())).join("\n");
        assert!(text.contains("name and content"), "{text}");
    }
}
