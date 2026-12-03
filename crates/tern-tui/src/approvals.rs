//! Inline tool-approval and `ask_user` overlays.
//!
//! Approval prompts are true modal cards: `y` allows once, `a` allows for the
//! rest of the turn, `n`/Esc denies, and `d` toggles a wider unified-diff
//! preview. `ask_user` offers the model's suggested options plus free-form
//! input.
//!
//! Ported from Go's `internal/tui/agents_panel.go` and `model.go`.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::{Line, Span};
use tern_agent::ApprovalRequest;

use crate::panels::PanelView;
use crate::styles::Styles;
use crate::util::truncate;

/// The user's answer to an approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// Allow this one call.
    Allow,
    /// Allow every remaining call in this turn.
    AllowAlways,
    /// Deny the call.
    Deny,
}

/// Number of diff rows shown while the card is collapsed.
pub const COMPACT_DIFF_ROWS: usize = 12;
/// Number of diff rows shown while the card is expanded.
pub const EXPANDED_DIFF_ROWS: usize = 32;

/// One approval request rendered as a card.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApprovalCard {
    /// Tool being called.
    pub tool_name: String,
    /// Why approval is required.
    pub reason: String,
    /// Target path, for file tools.
    pub path: Option<String>,
    /// Shell command, for the bash tool.
    pub command: Option<String>,
    /// Unified diff preview.
    pub diff: String,
    /// Whether the call reaches the public network.
    pub is_web: bool,
    /// Whether the call is read-only.
    pub read_only: bool,
    /// Whether the full diff is shown.
    pub expanded: bool,
}

impl ApprovalCard {
    /// Builds a card from an agent approval request.
    pub fn from_request(request: &ApprovalRequest) -> Self {
        Self {
            tool_name: request.tool_name.clone(),
            reason: request.reason.clone(),
            path: request.path.clone().filter(|path| !path.trim().is_empty()),
            command: request.command.clone().filter(|cmd| !cmd.trim().is_empty()),
            diff: request.diff.clone(),
            is_web: request.is_web,
            read_only: request.read_only,
            expanded: false,
        }
    }

    /// Flips between the compact and expanded diff preview.
    pub fn toggle_diff(&mut self) {
        self.expanded = !self.expanded;
    }

    /// Added and removed line counts, ignoring `+++`/`---` headers.
    pub fn diff_stats(&self) -> (usize, usize) {
        let mut added = 0;
        let mut removed = 0;
        for line in self.diff.replace("\r\n", "\n").lines() {
            if line.starts_with("+++") || line.starts_with("---") {
                continue;
            }
            if line.starts_with('+') {
                added += 1;
            } else if line.starts_with('-') {
                removed += 1;
            }
        }
        (added, removed)
    }

    /// The diff lines visible in the current mode.
    pub fn visible_diff(&self) -> Vec<String> {
        if self.diff.trim().is_empty() {
            return Vec::new();
        }
        let limit = if self.expanded {
            EXPANDED_DIFF_ROWS
        } else {
            COMPACT_DIFF_ROWS
        };
        self.diff
            .replace("\r\n", "\n")
            .lines()
            .take(limit)
            .map(str::to_string)
            .collect()
    }

    /// Handles one key, returning the decision when the user answers.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<ApprovalDecision> {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                Some(ApprovalDecision::Allow)
            }
            KeyCode::Char('a') | KeyCode::Char('A') => Some(ApprovalDecision::AllowAlways),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(ApprovalDecision::Deny),
            KeyCode::Char('d') | KeyCode::Char('D') => {
                self.toggle_diff();
                None
            }
            _ => None,
        }
    }

    /// Renders the card body.
    pub fn view(&self, width: usize, styles: &Styles) -> PanelView {
        let width = width.max(24);
        let mut body: Vec<Line<'static>> = Vec::new();
        let mut flags: Vec<&str> = Vec::new();
        if self.read_only {
            flags.push("read-only");
        }
        if self.is_web {
            flags.push("network");
        }
        let mut header = self.tool_name.clone();
        if !flags.is_empty() {
            header.push_str(&format!(" ({})", flags.join(", ")));
        }
        body.push(Line::from(Span::styled(
            truncate(&header, width),
            styles.amber(),
        )));
        if !self.reason.trim().is_empty() {
            for line in crate::util::wrap_plain(self.reason.trim(), width) {
                body.push(Line::from(Span::styled(line, styles.dim())));
            }
        }
        if let Some(path) = &self.path {
            body.push(Line::from(vec![
                Span::styled("path ", styles.dim()),
                Span::styled(truncate(path, width.saturating_sub(6)), styles.text()),
            ]));
        }
        if let Some(command) = &self.command {
            body.push(Line::from(Span::styled(
                truncate(&format!("$ {command}"), width),
                styles.code_block(),
            )));
        }

        if !self.diff.trim().is_empty() {
            let (added, removed) = self.diff_stats();
            body.push(Line::from(Span::styled(
                format!("diff +{added} -{removed}"),
                styles.dim(),
            )));
            for line in self.visible_diff() {
                body.push(Line::from(Span::styled(
                    truncate(&line, width),
                    crate::git_panel::diff_line_style(&line, styles),
                )));
            }
            if !self.expanded && self.diff.lines().count() > COMPACT_DIFF_ROWS {
                body.push(Line::from(Span::styled(
                    "… press d for the full diff",
                    styles.dim(),
                )));
            }
        }

        PanelView {
            title: "Approval required".to_string(),
            footer: "y allow · a allow for this turn · n deny · d diff".to_string(),
            body,
        }
    }
}

/// The user's answer to an `ask_user` prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskResolution {
    /// The selected or typed answer.
    Answer(String),
    /// The user dismissed the prompt.
    Cancel,
}

/// One `ask_user` prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AskCard {
    /// The model's question.
    pub question: String,
    /// Suggested answers.
    pub options: Vec<String>,
    /// Selected option.
    pub selected: usize,
    /// Free-form input.
    pub input: String,
}

impl AskCard {
    /// Builds an ask card.
    pub fn new(question: impl Into<String>, options: Vec<String>) -> Self {
        Self {
            question: question.into(),
            options,
            selected: 0,
            input: String::new(),
        }
    }

    /// Handles one key, returning the answer when the user responds.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<AskResolution> {
        match key.code {
            KeyCode::Esc => Some(AskResolution::Cancel),
            KeyCode::Up => {
                if !self.options.is_empty() {
                    self.selected = if self.selected == 0 {
                        self.options.len() - 1
                    } else {
                        self.selected - 1
                    };
                }
                None
            }
            KeyCode::Down => {
                if !self.options.is_empty() {
                    self.selected = (self.selected + 1) % self.options.len();
                }
                None
            }
            KeyCode::Enter => {
                if !self.options.is_empty() {
                    Some(AskResolution::Answer(self.options[self.selected].clone()))
                } else {
                    Some(AskResolution::Answer(self.input.trim().to_string()))
                }
            }
            KeyCode::Backspace => {
                self.input.pop();
                None
            }
            KeyCode::Char(ch) => {
                self.input.push(ch);
                None
            }
            _ => None,
        }
    }

    /// Renders the card body.
    pub fn view(&self, width: usize, styles: &Styles) -> PanelView {
        let width = width.max(24);
        let mut body = Vec::new();
        for line in crate::util::wrap_plain(&self.question, width) {
            body.push(Line::from(Span::styled(line, styles.text())));
        }
        body.push(Line::default());
        if self.options.is_empty() {
            body.push(Line::from(vec![
                Span::styled("> ", styles.prompt()),
                Span::styled(self.input.clone(), styles.text()),
                Span::styled("▌", styles.cursor()),
            ]));
        } else {
            for (index, option) in self.options.iter().enumerate() {
                let selected = index == self.selected;
                let marker = if selected { "▸ " } else { "  " };
                body.push(Line::from(Span::styled(
                    truncate(&format!("{marker}{option}"), width),
                    if selected {
                        styles.selected()
                    } else {
                        styles.dim()
                    },
                )));
            }
            if !self.input.is_empty() {
                body.push(Line::from(vec![
                    Span::styled("> ", styles.prompt()),
                    Span::styled(self.input.clone(), styles.text()),
                    Span::styled("▌", styles.cursor()),
                ]));
            }
        }
        PanelView {
            title: "Question".to_string(),
            footer: "↑/↓ select · enter answer · esc cancel".to_string(),
            body,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn request() -> ApprovalRequest {
        ApprovalRequest {
            tool_name: "edit".into(),
            reason: "write outside the workspace".into(),
            path: Some("src/main.rs".into()),
            command: Some("rm -rf build".into()),
            diff: "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new\n".into(),
            is_web: true,
            read_only: false,
            ..ApprovalRequest::default()
        }
    }

    fn texts(view: &PanelView) -> Vec<String> {
        view.body
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn decisions_and_diff_toggle() {
        let mut card = ApprovalCard::from_request(&request());
        assert_eq!(card.diff_stats(), (1, 1));
        assert_eq!(card.handle_key(key(KeyCode::Char('d'))), None);
        assert!(card.expanded);
        assert_eq!(
            card.handle_key(key(KeyCode::Char('y'))),
            Some(ApprovalDecision::Allow)
        );
        assert_eq!(
            card.handle_key(key(KeyCode::Char('a'))),
            Some(ApprovalDecision::AllowAlways)
        );
        assert_eq!(
            card.handle_key(key(KeyCode::Char('n'))),
            Some(ApprovalDecision::Deny)
        );
        assert_eq!(
            card.handle_key(key(KeyCode::Esc)),
            Some(ApprovalDecision::Deny)
        );
        assert_eq!(
            card.handle_key(key(KeyCode::Enter)),
            Some(ApprovalDecision::Allow)
        );
    }

    #[test]
    fn view_shows_tool_reason_path_and_diff() {
        let card = ApprovalCard::from_request(&request());
        let view = card.view(60, &Styles::dark());
        let text = texts(&view).join("\n");
        assert!(text.contains("edit"));
        assert!(text.contains("network"));
        assert!(text.contains("write outside"));
        assert!(text.contains("src/main.rs"));
        assert!(text.contains("rm -rf build"));
        assert!(text.contains("+new"));
        assert!(text.contains("diff +1 -1"));
    }

    #[test]
    fn large_diffs_are_truncated_until_expanded() {
        let mut diff = String::new();
        for index in 0..40 {
            diff.push_str(&format!("+line {index}\n"));
        }
        let mut card = ApprovalCard {
            diff,
            ..ApprovalCard::default()
        };
        assert_eq!(card.visible_diff().len(), COMPACT_DIFF_ROWS);
        card.toggle_diff();
        assert_eq!(card.visible_diff().len(), EXPANDED_DIFF_ROWS);
    }

    #[test]
    fn ask_card_selects_options_and_accepts_input() {
        let mut card = AskCard::new("Which file?", vec!["a.rs".into(), "b.rs".into()]);
        assert_eq!(card.handle_key(key(KeyCode::Down)), None);
        assert_eq!(
            card.handle_key(key(KeyCode::Enter)),
            Some(AskResolution::Answer("b.rs".into()))
        );
        assert_eq!(
            card.handle_key(key(KeyCode::Esc)),
            Some(AskResolution::Cancel)
        );

        let mut free = AskCard::new("Name?", Vec::new());
        for ch in "client".chars() {
            free.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            free.handle_key(key(KeyCode::Enter)),
            Some(AskResolution::Answer("client".into()))
        );
        let text = texts(&free.view(40, &Styles::dark())).join("\n");
        assert!(text.contains("Name?"));
        assert!(text.contains("client"));
    }
}
