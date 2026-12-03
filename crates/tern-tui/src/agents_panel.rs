//! Sub-agent list and live transcript peek.
//!
//! Ported from Go's `internal/tui/agents_panel.go` and `agent_peek.go`. The
//! panels consume [`AgentRow`] snapshots, which keeps them independent from the
//! concrete sub-agent manager.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::{Line, Span};

use crate::panels::PanelView;
use crate::sidebar::AgentRow;
use crate::styles::Styles;
use crate::util::{compact_duration_secs, spinner, truncate};

/// Actions produced by the agents panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentsAction {
    /// Nothing to do.
    None,
    /// Close the panel.
    Close,
    /// Open the transcript peek for `id`.
    Peek(String),
    /// Cancel `id`.
    Cancel(String),
    /// Cancel every sub-agent.
    CancelAll,
}

/// The sub-agent list panel.
#[derive(Debug, Clone, Default)]
pub struct AgentsModal {
    /// Known agents.
    pub agents: Vec<AgentRow>,
    /// Selected row.
    pub index: usize,
    /// Spinner frame.
    pub spinner: usize,
}

impl AgentsModal {
    /// Builds the panel.
    pub fn new(agents: Vec<AgentRow>) -> Self {
        Self {
            agents,
            index: 0,
            spinner: 0,
        }
    }

    /// Replaces the agent list, keeping the selection in range.
    pub fn set_agents(&mut self, agents: Vec<AgentRow>) {
        self.agents = agents;
        if self.agents.is_empty() {
            self.index = 0;
        } else if self.index >= self.agents.len() {
            self.index = self.agents.len() - 1;
        }
    }

    /// The selected agent.
    pub fn selected(&self) -> Option<&AgentRow> {
        self.agents.get(self.index)
    }

    /// Handles one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> AgentsAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => AgentsAction::Close,
            KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                AgentsAction::Close
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if !self.agents.is_empty() {
                    self.index = if self.index == 0 {
                        self.agents.len() - 1
                    } else {
                        self.index - 1
                    };
                }
                AgentsAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.agents.is_empty() {
                    self.index = (self.index + 1) % self.agents.len();
                }
                AgentsAction::None
            }
            KeyCode::Enter => match self.selected() {
                Some(agent) => AgentsAction::Peek(agent.id.clone()),
                None => AgentsAction::None,
            },
            KeyCode::Char('c') => match self.selected() {
                Some(agent) => AgentsAction::Cancel(agent.id.clone()),
                None => AgentsAction::None,
            },
            KeyCode::Char('C') => AgentsAction::CancelAll,
            _ => AgentsAction::None,
        }
    }

    /// Renders the panel body.
    pub fn view(&self, width: usize, rows: usize, styles: &Styles) -> PanelView {
        let width = width.max(24);
        let mut body = Vec::new();
        if self.agents.is_empty() {
            body.push(Line::from(Span::styled(
                "No sub-agents yet. Ask the model to delegate work with the task tool.",
                styles.dim(),
            )));
            return PanelView {
                title: "Sub-agents".to_string(),
                footer: "esc close".to_string(),
                body,
            };
        }
        let running = self.agents.iter().filter(|agent| agent.is_active()).count();
        body.push(Line::from(Span::styled(
            format!("{running} running · {} total", self.agents.len()),
            styles.dim(),
        )));
        body.push(Line::default());
        let (start, end) = crate::util::window_range(self.agents.len(), self.index, rows.max(5));
        for index in start..end {
            let agent = &self.agents[index];
            let selected = index == self.index;
            let icon = status_icon(&agent.status, styles, self.spinner);
            let elapsed = if agent.elapsed_secs > 0 {
                format!(" {}", compact_duration_secs(agent.elapsed_secs))
            } else {
                String::new()
            };
            let current = if agent.current_tool.is_empty() {
                String::new()
            } else {
                format!(" · {}", agent.current_tool)
            };
            let status = if agent.status.is_empty() || agent.status == "running" {
                String::new()
            } else {
                format!(" · {}", agent.status)
            };
            let line = format!(
                "{icon} {} · {}{}{}{}",
                truncate(&agent.agent_type, 12),
                truncate(&agent.description, width.saturating_sub(24)),
                truncate(&current, width.saturating_sub(20)),
                status,
                ""
            );
            body.push(Line::from(vec![
                Span::styled(
                    truncate(&line, width.saturating_sub(6)),
                    if selected {
                        styles.selected()
                    } else {
                        styles.text()
                    },
                ),
                Span::styled(elapsed, styles.dim()),
            ]));
            let detail = if agent.status == "failed" || agent.status == "cancelled" {
                &agent.error
            } else {
                &agent.summary
            };
            if !detail.trim().is_empty() {
                body.push(Line::from(Span::styled(
                    truncate(&format!("    {}", detail.trim()), width),
                    if agent.status == "failed" {
                        styles.error()
                    } else {
                        styles.dim()
                    },
                )));
            }
        }
        body.push(Line::default());
        body.push(Line::from(Span::styled(
            truncate(
                "enter peek · ↑/↓ select · c cancel · C cancel all · esc close",
                width,
            ),
            styles.dim(),
        )));
        PanelView {
            title: "Sub-agents".to_string(),
            footer: "enter peek · c cancel · C cancel all · esc close".to_string(),
            body,
        }
    }
}

/// Actions produced by the transcript peek.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeekAction {
    /// Nothing to do.
    None,
    /// Close the peek (back to the agents panel).
    Close,
}

/// Live transcript peek for one sub-agent.
#[derive(Debug, Clone, Default)]
pub struct AgentPeekModal {
    /// Agent being inspected.
    pub agent: AgentRow,
    /// First visible transcript line.
    pub scroll: usize,
    /// Whether reasoning lines are shown.
    pub show_reasoning: bool,
    /// Last render height (for scroll clamping).
    pub visible_rows: usize,
}

impl AgentPeekModal {
    /// Builds the peek for `agent`.
    pub fn new(agent: AgentRow) -> Self {
        Self {
            agent,
            scroll: 0,
            show_reasoning: false,
            visible_rows: 12,
        }
    }

    /// Replaces the snapshot, preserving the scroll offset.
    pub fn set_agent(&mut self, agent: AgentRow) {
        self.agent = agent;
        self.clamp();
    }

    /// The transcript lines that are visible given [`Self::show_reasoning`].
    pub fn visible_lines(&self) -> Vec<(bool, &str)> {
        self.agent
            .transcript
            .iter()
            .filter(|line| self.show_reasoning || !line.reasoning)
            .map(|line| (line.reasoning, line.text.as_str()))
            .collect()
    }

    fn clamp(&mut self) {
        let max = self.visible_lines().len().saturating_sub(1);
        if self.scroll > max {
            self.scroll = max;
        }
    }

    /// Handles one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> PeekAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => PeekAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll = self.scroll.saturating_sub(1);
                PeekAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll = (self.scroll + 1).min(self.visible_lines().len().saturating_sub(1));
                PeekAction::None
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(10);
                PeekAction::None
            }
            KeyCode::PageDown => {
                self.scroll = (self.scroll + 10).min(self.visible_lines().len().saturating_sub(1));
                PeekAction::None
            }
            KeyCode::Char('r') => {
                self.show_reasoning = !self.show_reasoning;
                self.clamp();
                PeekAction::None
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.scroll = 0;
                PeekAction::None
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.scroll = self.visible_lines().len().saturating_sub(1);
                PeekAction::None
            }
            _ => PeekAction::None,
        }
    }

    /// Renders the panel body.
    pub fn view(&mut self, width: usize, rows: usize, styles: &Styles) -> PanelView {
        let width = width.max(24);
        self.visible_rows = rows.max(4);
        let mut body = Vec::new();
        let agent = &self.agent;
        let mut meta = format!(
            "{} · {}",
            if agent.agent_type.is_empty() {
                "agent"
            } else {
                &agent.agent_type
            },
            agent.status
        );
        if agent.step > 0 {
            meta.push_str(&format!(" · step {}", agent.step));
        }
        if agent.elapsed_secs > 0 {
            meta.push_str(&format!(" · {}", compact_duration_secs(agent.elapsed_secs)));
        }
        if !agent.current_tool.is_empty() {
            meta.push_str(&format!(" · {}", agent.current_tool));
        }
        body.push(Line::from(Span::styled(
            truncate(&meta, width),
            styles.accent(),
        )));
        if !agent.description.is_empty() {
            body.push(Line::from(Span::styled(
                truncate(&agent.description, width),
                styles.dim(),
            )));
        }
        body.push(Line::default());

        let lines = self.visible_lines();
        if lines.is_empty() {
            if !agent.summary.trim().is_empty() {
                for line in crate::util::wrap_plain(&agent.summary, width) {
                    body.push(Line::from(Span::styled(line, styles.text())));
                }
            } else if !agent.steps.is_empty() {
                for step in &agent.steps {
                    body.push(Line::from(Span::styled(
                        truncate(&format!("· {step}"), width),
                        styles.dim(),
                    )));
                }
            } else {
                body.push(Line::from(Span::styled(
                    "No transcript recorded yet.",
                    styles.dim(),
                )));
            }
        } else {
            for (reasoning, text) in lines.iter().skip(self.scroll).take(self.visible_rows) {
                if *reasoning {
                    body.push(Line::from(vec![
                        Span::styled("│ ", styles.border()),
                        Span::styled(truncate(text, width.saturating_sub(2)), styles.reasoning()),
                    ]));
                } else {
                    body.push(Line::from(Span::styled(
                        truncate(text, width),
                        styles.text(),
                    )));
                }
            }
        }

        if !agent.error.trim().is_empty() {
            body.push(Line::default());
            body.push(Line::from(Span::styled(
                truncate(&format!("error: {}", agent.error), width),
                styles.error(),
            )));
        }
        let reasoning = if self.show_reasoning { "on" } else { "off" };
        PanelView {
            title: format!("Agent · {}", agent.id),
            footer: format!("↑/↓ scroll · r reasoning ({reasoning}) · esc back"),
            body,
        }
    }
}

/// Renders the status glyph for an agent.
pub fn status_icon(status: &str, styles: &Styles, spinner_frame: usize) -> String {
    if styles.plain {
        return match status {
            "running" | "waiting_approval" | "done" => "*".to_string(),
            "queued" => "o".to_string(),
            "failed" | "cancelled" => "x".to_string(),
            "limit_reached" => "[-]".to_string(),
            _ => "-".to_string(),
        };
    }
    match status {
        "running" | "waiting_approval" => spinner(spinner_frame).to_string(),
        "queued" => "◌".to_string(),
        "done" => "●".to_string(),
        "failed" | "cancelled" => "✕".to_string(),
        "limit_reached" => "⊘".to_string(),
        _ => "○".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidebar::AgentTranscriptLine;
    use crate::util::display_width;

    fn agent() -> AgentRow {
        AgentRow {
            id: "a1".into(),
            agent_type: "explore".into(),
            description: "scan the repo".into(),
            status: "running".into(),
            step: 2,
            current_tool: "grep".into(),
            elapsed_secs: 7,
            transcript: vec![
                AgentTranscriptLine {
                    text: "thinking about files".into(),
                    reasoning: true,
                },
                AgentTranscriptLine {
                    text: "tool grep foo".into(),
                    reasoning: false,
                },
            ],
            ..AgentRow::default()
        }
    }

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
    fn list_navigation_and_actions() {
        let mut modal = AgentsModal::new(vec![
            agent(),
            AgentRow {
                id: "a2".into(),
                status: "done".into(),
                ..AgentRow::default()
            },
        ]);
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('j'))),
            AgentsAction::None
        );
        assert_eq!(modal.index, 1);
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            AgentsAction::Peek("a2".into())
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('c'))),
            AgentsAction::Cancel("a2".into())
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('C'))),
            AgentsAction::CancelAll
        );
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), AgentsAction::Close);
        let text = texts(&modal.view(70, 10, &Styles::dark())).join("\n");
        assert!(text.contains("total"));
        assert!(text.contains("done"));
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('q'))),
            AgentsAction::Close
        );
    }

    #[test]
    fn list_handles_empty_state() {
        let mut modal = AgentsModal::default();
        let text = texts(&modal.view(60, 10, &Styles::dark())).join("\n");
        assert!(text.contains("No sub-agents"));
        assert_eq!(modal.handle_key(key(KeyCode::Enter)), AgentsAction::None);
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('c'))),
            AgentsAction::None
        );
    }

    #[test]
    fn peek_toggles_reasoning_and_scrolls() {
        let mut peek = AgentPeekModal::new(agent());
        assert_eq!(peek.visible_lines().len(), 1);
        assert_eq!(peek.handle_key(key(KeyCode::Char('r'))), PeekAction::None);
        assert_eq!(peek.visible_lines().len(), 2);
        peek.scroll = 0;
        peek.handle_key(key(KeyCode::Down));
        assert_eq!(peek.scroll, 1);
        peek.handle_key(key(KeyCode::Char('G')));
        assert_eq!(peek.scroll, 1);
        peek.handle_key(key(KeyCode::Char('g')));
        assert_eq!(peek.scroll, 0);
        let view = peek.view(60, 8, &Styles::dark());
        let text = texts(&view).join("\n");
        assert!(text.contains("thinking about files"));
        assert!(text.contains("tool grep foo"));
        assert!(view.footer.contains("reasoning (on)"));
        assert_eq!(peek.handle_key(key(KeyCode::Esc)), PeekAction::Close);
    }

    #[test]
    fn peek_falls_back_to_summary_and_errors() {
        let mut peek = AgentPeekModal::new(AgentRow {
            id: "a3".into(),
            agent_type: "review".into(),
            status: "failed".into(),
            summary: "could not finish".into(),
            error: "boom".into(),
            ..AgentRow::default()
        });
        let text = texts(&peek.view(60, 8, &Styles::dark())).join("\n");
        assert!(text.contains("could not finish"));
        assert!(text.contains("error: boom"));
    }

    #[test]
    fn status_icons_follow_the_plain_policy() {
        assert_eq!(status_icon("running", &Styles::dark(), 1), "⠙");
        assert_eq!(status_icon("done", &Styles::plain(), 0), "*");
        assert_eq!(status_icon("queued", &Styles::dark(), 0), "◌");
        // Width stays bounded.
        let modal = AgentsModal::new(vec![agent()]);
        for line in texts(&modal.view(30, 8, &Styles::dark())) {
            assert!(display_width(&line) <= 30, "too wide: {line:?}");
        }
    }
}
