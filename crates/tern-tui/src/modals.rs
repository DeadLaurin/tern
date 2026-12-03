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
    HelpModal, McpModal, ModelAction, ModelModal, PanelView, RewindAction, RewindModal,
    SessionsAction, SessionsModal, SkillsAction, SkillsModal, TextModal,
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
    /// Usage and cache dashboard.
    Stats(TextModal),
    /// Skills browser.
    Skills(SkillsModal),
    /// MCP inspector.
    Mcp(McpModal),
    /// What's new.
    Changelog(TextModal),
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
    /// Refresh the model list from the provider.
    RefreshModels,
    /// Resume a session.
    OpenSession(String),
    /// Fork a session.
    ForkSession(String),
    /// Delete a session.
    DeleteSession(String),
    /// Create a new session.
    CreateSession,
    /// Rename a session.
    RenameSession(String, String),
    /// Rewind to before a checkpointed turn.
    Rewind(i64),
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
            Self::Stats(_) => "Stats",
            Self::Skills(_) => "Skills",
            Self::Mcp(_) => "MCP",
            Self::Changelog(_) => "What's new",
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
                SessionsAction::Create => ModalAction::CreateSession,
                SessionsAction::Rename(id, name) => ModalAction::RenameSession(id, name),
            },
            Self::Rewind(modal) => match modal.handle_key(key) {
                RewindAction::None => ModalAction::None,
                RewindAction::Close => ModalAction::Close,
                RewindAction::Rewind(turn) => ModalAction::Rewind(turn),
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
                SetupAction::Commit(result) => ModalAction::CommitSetup(result),
            },
            Self::Stats(modal) | Self::Changelog(modal) => {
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
            Self::Stats(modal) | Self::Changelog(modal) => modal.view(width, rows, styles),
            Self::Skills(modal) => modal.view(width, styles),
            Self::Mcp(modal) => modal.view(width, styles),
        }
    }
}

/// The maximum modal card width.
pub const MODAL_MAX_WIDTH: u16 = 104;
/// The minimum modal card width.
pub const MODAL_MIN_WIDTH: u16 = 32;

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
    let height = desired
        .min(area.height.saturating_sub(2))
        .max(4)
        .min(area.height);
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
    // 2 border columns + 2 horizontal padding columns.
    outer.saturating_sub(4).max(16) as usize
}

/// Computes the inner body row budget of a centered modal card for `area`.
pub fn modal_inner_rows(area: Rect) -> usize {
    area.height.saturating_sub(4).max(4) as usize
}

/// Draws a modal card into `area`, centered, over the cleared background.
pub fn draw_panel(frame: &mut Frame<'_>, area: Rect, view: &PanelView, styles: &Styles) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let rect = card_rect(area, view.body.len());
    frame.render_widget(Clear, rect);
    let padded_title = format!(" {} ", view.title.trim());
    let title = if styles.plain {
        Line::from(padded_title)
    } else {
        Line::from(Span::styled(padded_title, styles.heading()))
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(styles.border())
        .padding(Padding::horizontal(1))
        .title(title);
    if !view.footer.is_empty() {
        block = block.title_bottom(Line::from(Span::styled(
            format!(" {} ", view.footer),
            styles.dim(),
        )));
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

        let mut stats = Modal::Stats(TextModal::new("Stats", vec!["a".into()], "esc"));
        assert_eq!(stats.handle_key(key(KeyCode::Esc)), ModalAction::Close);
        assert_eq!(stats.handle_key(key(KeyCode::Down)), ModalAction::None);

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
}
