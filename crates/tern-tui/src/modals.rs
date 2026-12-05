//! Overlay modal dispatch and card rendering.
//!
//! [`Modal`] is the single enum the app's key router and renderer use. Each
//! variant owns its state machine (see [`crate::panels`],
//! [`crate::git_panel`], [`crate::agents_panel`] and [`crate::setup_modal`])
//! and reports a [`ModalAction`] the app applies.
//!
//! Ported from Go's `internal/tui/panels.go` (`modalKind`/`modalState`).

use crossterm::event::KeyEvent;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};

use crate::agents_panel::{AgentPeekModal, AgentsAction, AgentsModal, PeekAction};
use crate::git_panel::{GitAction, GitModal};
use crate::panels::{
    AccountsAction, AccountsModal, HelpModal, JobsAction, JobsModal, McpModal, MemoryAction,
    MemoryModal, ModelAction, ModelModal, PanelView, RewindAction, RewindModal, SessionsAction,
    SessionsModal, SkillsAction, SkillsModal, StatsModal, TextModal,
};
use crate::setup_modal::{SetupAction, SetupModal, SetupResult};
use crate::styles::Styles;

/// Every overlay the app can show.
#[derive(Debug, Clone)]
pub enum Modal {
    /// Model / reasoning picker.
    Model(ModelModal),
    /// Session switcher.
    Sessions(SessionsModal),
    /// Checkpoint rewind picker.
    Rewind(RewindModal),
    /// Git status/diff/commit panel.
    Git(GitModal),
    /// Sub-agent list.
    Agents(AgentsModal),
    /// Sub-agent transcript peek.
    Peek(AgentPeekModal),
    /// Help and shortcuts.
    Help(HelpModal),
    /// Provider setup wizard.
    Setup(SetupModal),
    /// Multi-account manager and failover switches.
    Accounts(AccountsModal),
    /// Usage, cache, environment and provider/account dashboard.
    Stats(Box<StatsModal>),
    /// Skills browser.
    Skills(SkillsModal),
    /// MCP inspector.
    Mcp(McpModal),
    /// What's new.
    Changelog(TextModal),
    /// Scrollable diff pager for `/diff`.
    Diff(TextModal),
    /// Interactive background shell jobs.
    Jobs(JobsModal),
    /// Interactive project memory.
    Memory(MemoryModal),
}

/// What the app should do after a modal consumes a key.
#[derive(Debug, Clone, PartialEq)]
pub enum ModalAction {
    /// Nothing to do.
    None,
    /// Close the overlay.
    Close,
    /// Return to the previous overlay (agents → peek).
    Back,
    /// Apply a model and reasoning effort.
    ApplyModel {
        /// Selected model, when one was chosen.
        model: Option<String>,
        /// Selected effort.
        effort: String,
    },
    /// Open the provider setup wizard.
    OpenProvider,
    /// Log out of a provider and reopen setup.
    LogoutProvider(String),
    /// Open the multi-account / failover manager (optionally focused on a provider).
    OpenAccounts(Option<String>),
    /// Apply an accounts-modal action.
    Account(AccountsAction),
    /// Refresh the model list from the provider.
    RefreshModels,
    /// Resume a session.
    OpenSession(String),
    /// Fork a session.
    ForkSession(String),
    /// Delete a session.
    DeleteSession(String),
    /// Delete all non-active sessions for this workspace.
    DeleteAllSessions,
    /// Create a new session.
    CreateSession,
    /// Rename a session.
    RenameSession(String, String),
    /// Rewind to before a checkpointed turn.
    Rewind(i64),
    /// Rewind to a checkpointed turn and pre-fill its prompt for editing.
    EditAndFork(i64),
    /// Kill one background shell job.
    KillJob(String),
    /// Refresh the background shell jobs.
    RefreshJobs,
    /// Delete one project memory.
    DeleteMemory {
        /// Memory name.
        name: String,
        /// Scope the memory belongs to.
        scope: tern_context::Scope,
    },
    /// Save a new project memory.
    SaveMemory {
        /// Memory name.
        name: String,
        /// Memory contents.
        content: String,
    },
    /// Perform a git action.
    Git(GitAction),
    /// Open the transcript peek for an agent.
    Peek(String),
    /// Cancel one agent.
    CancelAgent(String),
    /// Cancel every agent.
    CancelAllAgents,
    /// Load a skill into the transcript.
    LoadSkill(String),
    /// Pre-fill the editor with a command.
    Prefill(String),
    /// Apply a completed provider setup.
    CommitSetup(SetupResult),
}

impl Modal {
    /// The overlay title.
    pub fn title(&self) -> &'static str {
        match self {
            Self::Model(_) => "Model",
            Self::Sessions(_) => "Sessions",
            Self::Rewind(_) => "Rewind",
            Self::Git(_) => "Git",
            Self::Agents(_) => "Sub-agents",
            Self::Peek(_) => "Agent",
            Self::Help(_) => "Help",
            Self::Setup(_) => "Provider setup",
            Self::Accounts(_) => "Accounts",
            Self::Stats(_) => "Stats",
            Self::Skills(_) => "Skills",
            Self::Mcp(_) => "MCP",
            Self::Changelog(_) => "What's new",
            Self::Diff(_) => "Diff",
            Self::Jobs(_) => "Shell jobs",
            Self::Memory(_) => "Memory",
        }
    }

    /// Routes one key to the active overlay.
    pub fn handle_key(&mut self, key: KeyEvent) -> ModalAction {
        match self {
            Self::Model(modal) => match modal.handle_key(key) {
                ModelAction::None => ModalAction::None,
                ModelAction::Close => ModalAction::Close,
                ModelAction::Apply { model, effort } => ModalAction::ApplyModel { model, effort },
                ModelAction::OpenProvider => ModalAction::OpenProvider,
                ModelAction::Refresh => ModalAction::RefreshModels,
            },
            Self::Sessions(modal) => match modal.handle_key(key) {
                SessionsAction::None => ModalAction::None,
                SessionsAction::Close => ModalAction::Close,
                SessionsAction::Open(id) => ModalAction::OpenSession(id),
                SessionsAction::Fork(id) => ModalAction::ForkSession(id),
                SessionsAction::Delete(id) => ModalAction::DeleteSession(id),
                SessionsAction::DeleteAll => ModalAction::DeleteAllSessions,
                SessionsAction::Create => ModalAction::CreateSession,
                SessionsAction::Rename(id, name) => ModalAction::RenameSession(id, name),
            },
            Self::Rewind(modal) => match modal.handle_key(key) {
                RewindAction::None => ModalAction::None,
                RewindAction::Close => ModalAction::Close,
                RewindAction::Rewind(turn) => ModalAction::Rewind(turn),
                RewindAction::EditAndFork(turn) => ModalAction::EditAndFork(turn),
            },
            Self::Jobs(modal) => match modal.handle_key(key) {
                JobsAction::None => ModalAction::None,
                JobsAction::Close => ModalAction::Close,
                JobsAction::Kill(id) => ModalAction::KillJob(id),
                JobsAction::Refresh => ModalAction::RefreshJobs,
            },
            Self::Memory(modal) => match modal.handle_key(key) {
                MemoryAction::None => ModalAction::None,
                MemoryAction::Close => ModalAction::Close,
                MemoryAction::Delete { name, scope } => ModalAction::DeleteMemory { name, scope },
                MemoryAction::Save { name, content } => ModalAction::SaveMemory { name, content },
            },
            Self::Git(modal) => match modal.handle_key(key) {
                GitAction::None => ModalAction::None,
                GitAction::Close => ModalAction::Close,
                other => ModalAction::Git(other),
            },
            Self::Agents(modal) => match modal.handle_key(key) {
                AgentsAction::None => ModalAction::None,
                AgentsAction::Close => ModalAction::Close,
                AgentsAction::Peek(id) => ModalAction::Peek(id),
                AgentsAction::Cancel(id) => ModalAction::CancelAgent(id),
                AgentsAction::CancelAll => ModalAction::CancelAllAgents,
            },
            Self::Peek(modal) => match modal.handle_key(key) {
                PeekAction::None => ModalAction::None,
                PeekAction::Close => ModalAction::Back,
            },
            Self::Help(modal) => match modal.handle_key(key) {
                None => ModalAction::None,
                Some(prefill) if prefill.is_empty() => ModalAction::Close,
                Some(prefill) => ModalAction::Prefill(prefill),
            },
            Self::Setup(modal) => match modal.handle_key(key) {
                SetupAction::None => ModalAction::None,
                SetupAction::Close => ModalAction::Close,
                SetupAction::Back => ModalAction::Back,
                SetupAction::Logout(provider) => ModalAction::LogoutProvider(provider),
                SetupAction::Accounts(provider) => {
                    ModalAction::OpenAccounts(if provider.is_empty() {
                        None
                    } else {
                        Some(provider)
                    })
                }
                SetupAction::Commit(result) => ModalAction::CommitSetup(result),
            },
            Self::Accounts(modal) => match modal.handle_key(key) {
                AccountsAction::None => ModalAction::None,
                AccountsAction::Close => ModalAction::Close,
                other => ModalAction::Account(other),
            },
            Self::Stats(modal) => {
                if modal.handle_key(key) {
                    ModalAction::Close
                } else {
                    ModalAction::None
                }
            }
            Self::Changelog(modal) | Self::Diff(modal) => {
                if modal.handle_key(key) {
                    ModalAction::Close
                } else {
                    ModalAction::None
                }
            }
            Self::Skills(modal) => match modal.handle_key(key) {
                SkillsAction::None => ModalAction::None,
                SkillsAction::Close => ModalAction::Close,
                SkillsAction::Load(name) => ModalAction::LoadSkill(name),
            },
            Self::Mcp(modal) => {
                if modal.handle_key(key) {
                    ModalAction::Close
                } else {
                    ModalAction::None
                }
            }
        }
    }

    /// Renders the active overlay body.
    pub fn view(&mut self, width: usize, rows: usize, styles: &Styles) -> PanelView {
        match self {
            Self::Model(modal) => modal.view(width, styles),
            Self::Sessions(modal) => modal.view(width, styles),
            Self::Rewind(modal) => modal.view(width, styles),
            Self::Git(modal) => modal.view(width, rows, styles),
            Self::Agents(modal) => modal.view(width, rows, styles),
            Self::Peek(modal) => modal.view(width, rows, styles),
            Self::Help(modal) => modal.view(width, rows, styles),
            Self::Setup(modal) => modal.view(width, styles),
            Self::Accounts(modal) => modal.view(width, styles),
            Self::Stats(modal) => modal.view(width, rows, styles),
            Self::Changelog(modal) | Self::Diff(modal) => modal.view(width, rows, styles),
            Self::Skills(modal) => modal.view(width, styles),
            Self::Mcp(modal) => modal.view(width, styles),
            Self::Jobs(modal) => modal.view(width, styles),
            Self::Memory(modal) => modal.view(width, styles),
        }
    }
}

/// The maximum modal card width.
pub const MODAL_MAX_WIDTH: u16 = 96;
/// The minimum modal card width.
pub const MODAL_MIN_WIDTH: u16 = 32;

fn max_card_height(area: Rect) -> u16 {
    if area.height >= 16 {
        area.height.saturating_sub(4)
    } else {
        area.height.saturating_sub(2)
    }
}

/// Computes the centered card rectangle for a modal of `body_rows` rows.
pub fn card_rect(area: Rect, body_rows: usize) -> Rect {
    let width = area
        .width
        .saturating_sub(6)
        .clamp(MODAL_MIN_WIDTH, MODAL_MAX_WIDTH)
        .min(area.width);
    let desired = u16::try_from(body_rows)
        .unwrap_or(u16::MAX)
        .saturating_add(4);
    let height = desired.min(max_card_height(area)).max(4).min(area.height);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect {
        x,
        y,
        width,
        height,
    }
}

/// Computes the inner content width of a centered modal card for `area`.
pub fn modal_inner_width(area: Rect) -> usize {
    let outer = area
        .width
        .saturating_sub(6)
        .clamp(MODAL_MIN_WIDTH, MODAL_MAX_WIDTH)
        .min(area.width);
    // 2 border columns + 4 horizontal padding columns (2 left, 2 right).
    outer.saturating_sub(6).max(16) as usize
}

/// Computes the inner body row budget of a centered modal card for `area`.
pub fn modal_inner_rows(area: Rect) -> usize {
    // 2 border rows + 2 vertical padding rows (1 top, 1 bottom).
    max_card_height(area).saturating_sub(4).max(4) as usize
}

/// Draws a modal card centered inside `area`.
pub fn draw_panel(frame: &mut Frame<'_>, area: Rect, view: &PanelView, styles: &Styles) {
    draw_panel_in(frame, area, area, view, None, styles);
}

/// Draws an elevated modal card centered inside `host_area` while gently
/// dimming the entire `full_area` backdrop so the sheet floats cleanly above
/// the workspace without clipping into the side panel.
pub fn draw_panel_in(
    frame: &mut Frame<'_>,
    full_area: Rect,
    host_area: Rect,
    view: &PanelView,
    scroll: Option<(usize, usize, usize)>,
    styles: &Styles,
) {
    if full_area.width == 0
        || full_area.height == 0
        || host_area.width == 0
        || host_area.height == 0
    {
        return;
    }
    let rect = card_rect(host_area, view.body.len());

    if !styles.plain {
        dim_backdrop(frame, full_area, rect, styles);
        clear_air_cushion(frame, host_area, rect);
    }

    frame.render_widget(Clear, rect);
    let title = styled_modal_title(&view.title, styles);
    let padding = if rect.width >= 24 && rect.height >= 6 {
        Padding::new(2, 2, 1, 1)
    } else {
        Padding::horizontal(1)
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(styles.modal_border_glow(0.0))
        .padding(padding)
        .title(title);
    if !view.footer.is_empty() {
        block = block.title_bottom(Line::from(Span::styled(
            format!(" {} ", view.footer),
            styles.dim(),
        )));
    }
    if let Some((offset, visible, total)) = scroll
        && total > visible
        && rect.width >= 36
    {
        let start = offset + 1;
        let end = (offset + visible).min(total);
        let badge = format!(" {start}–{end} / {total} ");
        let badge_style = if styles.plain {
            ratatui::style::Style::default()
        } else {
            styles.teal()
        };
        block = block.title_bottom(Line::from(Span::styled(badge, badge_style)).right_aligned());
    }
    let inner = block.inner(rect);
    let body: Vec<Line<'static>> = view
        .body
        .iter()
        .take(inner.height as usize)
        .cloned()
        .collect();
    let paragraph = Paragraph::new(body).block(block);
    frame.render_widget(paragraph, rect);

    if !styles.plain {
        apply_corner_glow(frame, rect, styles);
    }
    if let Some((offset, visible, total)) = scroll
        && total > visible
        && inner.height >= 3
        && rect.width >= 24
    {
        draw_scrollbar(frame, rect, inner, offset, visible, total, styles);
    }
}

fn styled_modal_title(raw: &str, styles: &Styles) -> Line<'static> {
    let trimmed = raw.trim();
    if styles.plain {
        return Line::from(format!(" {trimmed} "));
    }
    if let Some((lead, tail)) = trimmed.split_once(" · ") {
        Line::from(vec![
            Span::styled(format!(" {lead} "), styles.heading()),
            Span::styled(format!("· {tail} "), styles.teal()),
        ])
    } else {
        Line::from(Span::styled(format!(" {trimmed} "), styles.heading()))
    }
}

fn dim_backdrop(frame: &mut Frame<'_>, full_area: Rect, rect: Rect, styles: &Styles) {
    let buf = frame.buffer_mut();
    let right = rect.x.saturating_add(rect.width);
    let bottom = rect.y.saturating_add(rect.height);
    let max_x = full_area.x.saturating_add(full_area.width);
    let max_y = full_area.y.saturating_add(full_area.height);
    for y in full_area.y..max_y {
        for x in full_area.x..max_x {
            if x >= rect.x && x < right && y >= rect.y && y < bottom {
                continue;
            }
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_style(styles.scrim_dim(cell.fg));
            }
        }
    }
}

fn clear_air_cushion(frame: &mut Frame<'_>, host_area: Rect, rect: Rect) {
    let host_right = host_area.x.saturating_add(host_area.width);
    let host_bottom = host_area.y.saturating_add(host_area.height);
    let left = rect.x.saturating_sub(1).max(host_area.x);
    let top = rect.y.saturating_sub(1).max(host_area.y);
    let right = rect
        .x
        .saturating_add(rect.width)
        .saturating_add(1)
        .min(host_right);
    let bottom = rect
        .y
        .saturating_add(rect.height)
        .saturating_add(1)
        .min(host_bottom);
    let cushion = Rect {
        x: left,
        y: top,
        width: right.saturating_sub(left),
        height: bottom.saturating_sub(top),
    };
    if cushion.width > 0 && cushion.height > 0 {
        frame.render_widget(Clear, cushion);
    }
}

fn apply_corner_glow(frame: &mut Frame<'_>, rect: Rect, styles: &Styles) {
    if rect.width < 2 || rect.height < 2 {
        return;
    }
    let buf = frame.buffer_mut();
    let left = rect.x;
    let right = rect.x + rect.width - 1;
    let top = rect.y;
    let bottom = rect.y + rect.height - 1;

    let tint = |cell: &mut ratatui::buffer::Cell, x: u16, y: u16| {
        if !matches!(cell.symbol(), "╭" | "╮" | "╰" | "╯" | "─" | "│") {
            return;
        }
        let dx = x.saturating_sub(left).min(right.saturating_sub(x)) as f32;
        let dy = y.saturating_sub(top).min(bottom.saturating_sub(y)) as f32;
        let dist = (dx / 5.5).hypot(dy / 3.0);
        let intensity = (1.0 - dist).max(0.0).powf(1.8);
        cell.set_style(styles.modal_border_glow(intensity));
    };

    for x in left..=right {
        if let Some(cell) = buf.cell_mut((x, top)) {
            tint(cell, x, top);
        }
        if let Some(cell) = buf.cell_mut((x, bottom)) {
            tint(cell, x, bottom);
        }
    }
    for y in (top + 1)..bottom {
        if let Some(cell) = buf.cell_mut((left, y)) {
            tint(cell, left, y);
        }
        if let Some(cell) = buf.cell_mut((right, y)) {
            tint(cell, right, y);
        }
    }
}

fn draw_scrollbar(
    frame: &mut Frame<'_>,
    rect: Rect,
    inner: Rect,
    offset: usize,
    visible: usize,
    total: usize,
    styles: &Styles,
) {
    let track_h = inner.height as usize;
    if track_h < 3 || total <= visible {
        return;
    }
    let col = rect.x + rect.width.saturating_sub(2);
    let thumb_h = ((visible * track_h) / total).clamp(1, track_h);
    let max_offset = total.saturating_sub(visible).max(1);
    let max_thumb_top = track_h.saturating_sub(thumb_h);
    let thumb_top = (offset.min(max_offset) * max_thumb_top + max_offset / 2) / max_offset;
    let buf = frame.buffer_mut();
    let track_glyph = if styles.plain { "|" } else { "│" };
    let thumb_glyph = if styles.plain { "#" } else { "┃" };
    let track_style = styles.modal_border_glow(0.0);
    let thumb_style = if styles.plain {
        ratatui::style::Style::default()
    } else {
        styles.teal()
    };
    for row in 0..track_h {
        let y = inner.y + row as u16;
        if let Some(cell) = buf.cell_mut((col, y)) {
            let is_thumb = row >= thumb_top && row < thumb_top + thumb_h;
            cell.set_symbol(if is_thumb { thumb_glyph } else { track_glyph });
            cell.set_style(if is_thumb { thumb_style } else { track_style });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panels::{ModelChoice, SessionRow};
    use crate::sidebar::{AgentRow, GitSummary};
    use crossterm::event::{KeyCode, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn model_modal_maps_apply_and_close() {
        let mut modal = Modal::Model(ModelModal::new(
            vec![ModelChoice::new("deepseek-flash")],
            "deepseek-flash",
            "high",
            "deepseek",
        ));
        assert_eq!(modal.title(), "Model");
        match modal.handle_key(key(KeyCode::Enter)) {
            ModalAction::ApplyModel { model, effort } => {
                assert_eq!(model.as_deref(), Some("deepseek-flash"));
                assert_eq!(effort, "high");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), ModalAction::Close);
    }

    #[test]
    fn sessions_modal_maps_actions() {
        let mut modal = Modal::Sessions(SessionsModal::new(
            vec![SessionRow {
                id: "s1".into(),
                name: "one".into(),
                ..SessionRow::default()
            }],
            "s1",
        ));
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            ModalAction::OpenSession("s1".into())
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('f'))),
            ModalAction::ForkSession("s1".into())
        );
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), ModalAction::Close);
    }

    #[test]
    fn agents_peek_back_and_cancel() {
        let row = AgentRow {
            id: "a1".into(),
            status: "running".into(),
            ..AgentRow::default()
        };
        let mut modal = Modal::Agents(AgentsModal::new(vec![row.clone()]));
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            ModalAction::Peek("a1".into())
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('c'))),
            ModalAction::CancelAgent("a1".into())
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('C'))),
            ModalAction::CancelAllAgents
        );

        let mut peek = Modal::Peek(AgentPeekModal::new(row));
        assert_eq!(peek.handle_key(key(KeyCode::Esc)), ModalAction::Back);
    }

    #[test]
    fn setup_modal_maps_commit_and_back() {
        let options = crate::setup_modal::provider_options(None);
        let mut modal = Modal::Setup(SetupModal::new(true, options, "ollama"));
        modal.handle_key(key(KeyCode::Enter));
        match modal.handle_key(key(KeyCode::Enter)) {
            ModalAction::CommitSetup(result) => assert_eq!(result.provider, "ollama"),
            other => panic!("unexpected {other:?}"),
        }
        // Back from configure.
        let options = crate::setup_modal::provider_options(None);
        let mut modal = Modal::Setup(SetupModal::new(false, options, "deepseek"));
        modal.handle_key(key(KeyCode::Enter));
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), ModalAction::Back);
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), ModalAction::Close);
    }

    #[test]
    fn help_and_git_and_text_modals_dispatch() {
        let mut help = Modal::Help(HelpModal::new(&[]));
        assert_eq!(help.handle_key(key(KeyCode::Esc)), ModalAction::Close);
        assert!(matches!(
            help.handle_key(key(KeyCode::Enter)),
            ModalAction::Prefill(_)
        ));

        let mut git = Modal::Git(GitModal::new(GitSummary::default()));
        assert_eq!(git.handle_key(key(KeyCode::Esc)), ModalAction::Close);
        assert_eq!(
            git.handle_key(key(KeyCode::Char('r'))),
            ModalAction::Git(GitAction::Refresh)
        );

        let mut stats = Modal::Stats(Box::new(StatsModal::new(
            crate::panels::StatsData::default(),
        )));
        assert_eq!(stats.title(), "Stats");
        assert_eq!(stats.handle_key(key(KeyCode::Down)), ModalAction::None);
        assert_eq!(stats.handle_key(key(KeyCode::Esc)), ModalAction::Close);

        let mut mcp = Modal::Mcp(McpModal::default());
        assert_eq!(mcp.handle_key(key(KeyCode::Esc)), ModalAction::Close);
    }

    #[test]
    fn card_rect_is_centered_and_bounded() {
        let area = Rect::new(0, 0, 120, 40);
        let rect = card_rect(area, 10);
        assert_eq!(rect.width, MODAL_MAX_WIDTH);
        assert_eq!(rect.height, 14);
        assert_eq!(rect.x, (120 - MODAL_MAX_WIDTH) / 2);
        let narrow = card_rect(Rect::new(0, 0, 24, 8), 30);
        assert_eq!(narrow.width, 24);
        assert!(narrow.height <= 8);
    }

    #[test]
    fn all_titles_are_stable() {
        assert_eq!(Modal::Rewind(RewindModal::default()).title(), "Rewind");
        assert_eq!(Modal::Skills(SkillsModal::default()).title(), "Skills");
        assert_eq!(
            Modal::Changelog(TextModal::new("x", Vec::new(), "")).title(),
            "What's new"
        );
    }

    #[test]
    fn draw_panel_in_dims_backdrop_glows_corners_and_stays_inside_host() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::style::Modifier;

        let styles = Styles::dark();
        let full = Rect::new(0, 0, 140, 36);
        let host = Rect::new(0, 0, 102, 36);
        let view = PanelView {
            title: "What's New · tern exp-v0.8.2".into(),
            footer: "↑↓ scroll · esc close".into(),
            body: (0..28)
                .map(|i| Line::from(format!("Entry line {i}")))
                .collect(),
        };
        let backend = TestBackend::new(full.width, full.height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                // Seed sidebar text outside host_area.
                frame.render_widget(Paragraph::new("CONTEXT & STATS"), Rect::new(106, 1, 20, 1));
                draw_panel_in(frame, full, host, &view, Some((0, 28, 120)), &styles);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        // Sidebar text stays completely intact and softly dimmed behind the scrim.
        let mut sidebar_row = String::new();
        for x in 106..121 {
            sidebar_row.push_str(buf[(x, 1)].symbol());
            assert!(
                buf[(x, 1)].modifier.contains(Modifier::DIM),
                "expected dimmed sidebar scrim at col {x}"
            );
        }
        assert_eq!(sidebar_row, "CONTEXT & STATS");

        // Corner border cell has stronger glow color than the middle of the edge.
        let rect = card_rect(host, view.body.len());
        assert!(rect.x + rect.width <= host.width);
        let corner_fg = buf[(rect.x, rect.y)].fg;
        let mid_bottom_fg = buf[(rect.x + rect.width / 2, rect.y + rect.height - 1)].fg;
        assert_ne!(corner_fg, mid_bottom_fg);
        assert_eq!(corner_fg, styles.modal_border_glow(1.0).fg.unwrap());
    }

    #[test]
    fn setup_logout_and_accounts_actions_dispatch() {
        let options = crate::setup_modal::provider_options(None);
        let mut modal = Modal::Setup(SetupModal::new(false, options, "deepseek"));
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('x'))),
            ModalAction::LogoutProvider("deepseek".into())
        );

        let mut modal = Modal::Accounts(crate::panels::AccountsModal::new(
            vec![crate::panels::AccountRow {
                id: "work".into(),
                provider: "deepseek".into(),
                ..crate::panels::AccountRow::default()
            }],
            "deepseek",
            true,
        ));
        assert_eq!(modal.title(), "Accounts");
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('f'))),
            ModalAction::Account(crate::panels::AccountsAction::ToggleFailover {
                provider: "deepseek".into()
            })
        );
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), ModalAction::Close);
    }
}
