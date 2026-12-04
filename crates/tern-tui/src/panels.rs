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
use tern_context::SkillMeta;

use crate::commands::{HelpItem, help_items};
use crate::markdown::{self, MarkdownOptions};
use crate::styles::Styles;
use crate::util::{compact_tokens, truncate, window_range, wrap_plain};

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
                "(type to search, / to force)"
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
                format!("Choose Model · {}", self.provider)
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
            footer: "↑/↓ select · enter open · n new · f fork · r rename · d delete · esc close"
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
            footer: "↑/↓ select · enter rewind · esc close".to_string(),
            body,
        }
    }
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
            scroll: 0,
            max_scroll,
            last_visible: 0,
            last_total: total,
            footer: footer.into(),
        }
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
                for wrapped in wrap_plain(line, width) {
                    out.push(Line::from(Span::styled(wrapped, styles.text())));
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
}
