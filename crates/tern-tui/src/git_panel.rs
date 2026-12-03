//! The `/git` overlay: working-tree status, per-file diff, staging, commit,
//! push and pull-request creation.
//!
//! Ported from Go's `internal/tui/git_panel.go`. The panel owns only UI state;
//! actual git work is performed by the host, which receives a [`GitAction`].

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::{Line, Span};

use crate::panels::PanelView;
use crate::sidebar::{GitFile, GitSummary};
use crate::styles::Styles;
use crate::util::{display_width, truncate};

/// One git operation requested by the panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitAction {
    /// Nothing to do.
    None,
    /// Close the panel.
    Close,
    /// Refresh the status snapshot.
    Refresh,
    /// Load the diff for `path` (staged or working tree).
    LoadDiff {
        /// Repository-relative path.
        path: String,
        /// Whether to read the staged diff.
        staged: bool,
    },
    /// Stage `path`.
    Stage(String),
    /// Unstage `path`.
    Unstage(String),
    /// Stage every change.
    StageAll,
    /// Unstage everything.
    UnstageAll,
    /// Commit `message`, optionally pushing afterwards.
    Commit {
        /// Commit message.
        message: String,
        /// Whether to push after committing.
        push: bool,
    },
    /// Push the current branch.
    Push,
    /// Draft a commit message with the model.
    DraftMessage,
    /// Create a pull request with `title`.
    CreatePr(String),
}

/// The git overlay state machine.
#[derive(Debug, Clone, Default)]
pub struct GitModal {
    /// Latest status snapshot.
    pub status: GitSummary,
    /// Selected file index.
    pub index: usize,
    /// Path of the diff currently displayed.
    pub diff_path: Option<String>,
    /// Diff body lines.
    pub diff_lines: Vec<String>,
    /// First visible diff line.
    pub diff_scroll: usize,
    /// Whether a diff is being fetched.
    pub diff_loading: bool,
    /// Commit-message input mode.
    pub commit_focus: bool,
    /// Commit-message buffer.
    pub commit_input: String,
    /// PR-title input mode.
    pub pr_focus: bool,
    /// PR-title buffer.
    pub pr_input: String,
    /// Transient feedback line.
    pub feedback: Option<String>,
    /// Whether `feedback` is an error.
    pub is_error: bool,
    /// Whether a git operation is in flight.
    pub busy: bool,
}

impl GitModal {
    /// Builds the panel from a status snapshot.
    pub fn new(status: GitSummary) -> Self {
        Self {
            status,
            ..Self::default()
        }
    }

    /// Replaces the status snapshot, clamping the selection.
    pub fn set_status(&mut self, status: GitSummary) {
        self.status = status;
        self.clamp();
        if self.diff_path.is_none()
            && let Some(file) = self.selected_file()
        {
            self.diff_path = Some(file.path.clone());
        }
    }

    /// Replaces the displayed diff.
    pub fn set_diff(&mut self, path: &str, lines: Vec<String>) {
        self.diff_path = Some(path.to_string());
        self.diff_lines = lines;
        self.diff_scroll = 0;
        self.diff_loading = false;
    }

    /// The selected file.
    pub fn selected_file(&self) -> Option<&GitFile> {
        self.status.files.get(self.index)
    }

    fn clamp(&mut self) {
        if self.status.files.is_empty() {
            self.index = 0;
        } else if self.index >= self.status.files.len() {
            self.index = self.status.files.len() - 1;
        }
    }

    /// Sets the feedback line.
    pub fn set_feedback(&mut self, message: impl Into<String>, is_error: bool) {
        self.feedback = Some(message.into());
        self.is_error = is_error;
    }

    fn max_scroll(&self) -> usize {
        self.diff_lines.len().saturating_sub(1)
    }

    /// Handles one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> GitAction {
        if self.pr_focus {
            return match key.code {
                KeyCode::Esc => {
                    self.pr_focus = false;
                    GitAction::None
                }
                KeyCode::Enter => {
                    let title = self.pr_input.trim().to_string();
                    if title.is_empty() {
                        self.set_feedback("Enter a PR title first.", true);
                        return GitAction::None;
                    }
                    self.busy = true;
                    self.set_feedback("Creating GitHub PR…", false);
                    GitAction::CreatePr(title)
                }
                KeyCode::Backspace => {
                    self.pr_input.pop();
                    GitAction::None
                }
                KeyCode::Char(ch) => {
                    self.pr_input.push(ch);
                    GitAction::None
                }
                _ => GitAction::None,
            };
        }
        if self.commit_focus {
            return match key.code {
                KeyCode::Esc => {
                    self.commit_focus = false;
                    GitAction::None
                }
                KeyCode::Enter => {
                    let message = self.commit_input.trim().to_string();
                    if message.is_empty() {
                        self.set_feedback("Commit message is empty.", true);
                        return GitAction::None;
                    }
                    GitAction::Commit {
                        message,
                        push: false,
                    }
                }
                KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let message = self.commit_input.trim().to_string();
                    if message.is_empty() {
                        self.set_feedback("Commit message is empty.", true);
                        return GitAction::None;
                    }
                    GitAction::Commit {
                        message,
                        push: true,
                    }
                }
                KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    GitAction::DraftMessage
                }
                KeyCode::Backspace => {
                    self.commit_input.pop();
                    GitAction::None
                }
                KeyCode::Char(ch) => {
                    self.commit_input.push(ch);
                    GitAction::None
                }
                _ => GitAction::None,
            };
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => GitAction::Close,
            KeyCode::Up => {
                if self.index > 0 {
                    self.index -= 1;
                    return self.load_selected();
                }
                GitAction::None
            }
            KeyCode::Down => {
                if self.index + 1 < self.status.files.len() {
                    self.index += 1;
                    return self.load_selected();
                }
                GitAction::None
            }
            KeyCode::PageUp => {
                self.diff_scroll = self.diff_scroll.saturating_sub(10);
                GitAction::None
            }
            KeyCode::PageDown => {
                self.diff_scroll = (self.diff_scroll + 10).min(self.max_scroll());
                GitAction::None
            }
            KeyCode::Char(' ') | KeyCode::Enter => match self.selected_file() {
                Some(file) => {
                    if file.staged {
                        GitAction::Unstage(file.path.clone())
                    } else {
                        GitAction::Stage(file.path.clone())
                    }
                }
                None => GitAction::None,
            },
            KeyCode::Char('c') => {
                self.commit_focus = true;
                GitAction::None
            }
            KeyCode::Char('a') => GitAction::StageAll,
            KeyCode::Char('u') => GitAction::UnstageAll,
            KeyCode::Char('r') => GitAction::Refresh,
            KeyCode::Char('p') => GitAction::Push,
            KeyCode::Char('P') => {
                if self.status.repo.is_empty() {
                    self.set_feedback("No GitHub remote detected.", true);
                } else {
                    self.pr_focus = true;
                    self.pr_input.clear();
                }
                GitAction::None
            }
            KeyCode::Char('g') => {
                self.diff_scroll = 0;
                GitAction::None
            }
            KeyCode::Char('G') => {
                self.diff_scroll = self.max_scroll();
                GitAction::None
            }
            KeyCode::Char('j') => {
                self.diff_scroll = (self.diff_scroll + 3).min(self.max_scroll());
                GitAction::None
            }
            KeyCode::Char('D') => GitAction::DraftMessage,
            _ => GitAction::None,
        }
    }

    fn load_selected(&mut self) -> GitAction {
        let Some((path, staged)) = self
            .selected_file()
            .map(|file| (file.path.clone(), file.staged))
        else {
            return GitAction::None;
        };
        self.diff_path = Some(path.clone());
        self.diff_scroll = 0;
        self.diff_loading = true;
        GitAction::LoadDiff { path, staged }
    }

    /// Renders the panel body.
    pub fn view(&self, width: usize, rows: usize, styles: &Styles) -> PanelView {
        let width = width.max(24);
        let mut body: Vec<Line<'static>> = Vec::new();
        let mut meta = self.status.branch.clone();
        if self.status.ahead > 0 {
            meta.push_str(&format!(" ↑{}", self.status.ahead));
        }
        if self.status.behind > 0 {
            meta.push_str(&format!(" ↓{}", self.status.behind));
        }
        if !meta.trim().is_empty() {
            body.push(Line::from(Span::styled(
                truncate(&meta, width),
                styles.dim(),
            )));
        }

        if self.status.files.is_empty() {
            body.push(Line::from(Span::styled(
                "Working tree clean — nothing to commit.",
                styles.success(),
            )));
        } else {
            let (start, end) = crate::util::window_range(self.status.files.len(), self.index, 8);
            for index in start..end {
                let file = &self.status.files[index];
                let marker = if index == self.index { "▸ " } else { "  " };
                let staged = if file.staged { "✓" } else { " " };
                let numbers = format!(" +{} -{}", file.added, file.removed);
                let available = width.saturating_sub(display_width(&numbers) + 7).max(8);
                let line = format!(
                    "{marker}{staged} {} {}",
                    file.status,
                    truncate(&file.path, available)
                );
                body.push(Line::from(vec![
                    Span::styled(
                        truncate(&line, width),
                        if index == self.index {
                            styles.selected()
                        } else {
                            styles.text()
                        },
                    ),
                    Span::styled(numbers, styles.dim()),
                ]));
            }
        }

        body.push(Line::default());
        let diff_title = match &self.diff_path {
            Some(path) if self.diff_loading => format!("Diff · {path} (loading…)"),
            Some(path) => format!("Diff · {path}"),
            None => "Diff".to_string(),
        };
        body.push(Line::from(Span::styled(
            truncate(&diff_title, width),
            styles.accent(),
        )));

        let diff_rows = rows.max(4);
        if self.diff_lines.is_empty() {
            body.push(Line::from(Span::styled(
                if self.diff_loading {
                    "  fetching diff…"
                } else {
                    "  no diff to show"
                },
                styles.dim(),
            )));
        } else {
            for line in self
                .diff_lines
                .iter()
                .skip(self.diff_scroll)
                .take(diff_rows)
            {
                let style = diff_line_style(line, styles);
                body.push(Line::from(Span::styled(truncate(line, width), style)));
            }
        }

        body.push(Line::default());
        if self.commit_focus {
            body.push(Line::from(vec![
                Span::styled("commit: ", styles.amber()),
                Span::styled(self.commit_input.clone(), styles.text()),
                Span::styled("▌", styles.cursor()),
            ]));
            body.push(Line::from(Span::styled(
                "enter commit · ^P commit & push · ^G draft message · esc cancel",
                styles.dim(),
            )));
        } else if self.pr_focus {
            body.push(Line::from(vec![
                Span::styled("PR title: ", styles.amber()),
                Span::styled(self.pr_input.clone(), styles.text()),
                Span::styled("▌", styles.cursor()),
            ]));
        } else {
            body.push(Line::from(Span::styled(
                "space stage/unstage · c commit · a stage all · u unstage all · p push · P PR · r refresh · esc close",
                styles.dim(),
            )));
        }

        if let Some(feedback) = &self.feedback {
            body.push(Line::from(Span::styled(
                truncate(feedback, width),
                if self.is_error {
                    styles.error()
                } else {
                    styles.success()
                },
            )));
        }

        PanelView {
            title: "Git".to_string(),
            footer: "↑/↓ file · j/k diff · space stage · enter commit · esc close".to_string(),
            body,
        }
    }
}

/// Style for one diff line.
pub fn diff_line_style(line: &str, styles: &Styles) -> ratatui::style::Style {
    if styles.plain {
        return ratatui::style::Style::default();
    }
    if line.starts_with("+++") || line.starts_with("---") {
        styles.dim()
    } else if line.starts_with("@@") {
        styles.diff_hunk()
    } else if line.starts_with('+') {
        styles.diff_add()
    } else if line.starts_with('-') {
        styles.diff_del()
    } else {
        styles.code_block()
    }
}

/// Counts added and removed lines, ignoring `+++`/`---` file headers.
pub fn diff_stats(lines: &[String]) -> (usize, usize) {
    let mut added = 0;
    let mut removed = 0;
    for line in lines {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn modal() -> GitModal {
        GitModal::new(GitSummary {
            is_repo: true,
            branch: "main".into(),
            ahead: 1,
            behind: 2,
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
                    added: 0,
                    removed: 0,
                },
            ],
            repo: "acme/tern".into(),
            ..GitSummary::default()
        })
    }

    fn texts(view: &PanelView) -> Vec<String> {
        view.body
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn navigation_loads_the_selected_diff() {
        let mut modal = modal();
        assert_eq!(
            modal.handle_key(key(KeyCode::Down)),
            GitAction::LoadDiff {
                path: "src/b.rs".into(),
                staged: false
            }
        );
        assert_eq!(modal.index, 1);
        assert_eq!(
            modal.handle_key(key(KeyCode::Up)),
            GitAction::LoadDiff {
                path: "src/a.rs".into(),
                staged: true
            }
        );
        assert_eq!(modal.index, 0);
    }

    #[test]
    fn space_stages_and_unstages() {
        let mut modal = modal();
        assert_eq!(
            modal.handle_key(key(KeyCode::Char(' '))),
            GitAction::Unstage("src/a.rs".into())
        );
        modal.index = 1;
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            GitAction::Stage("src/b.rs".into())
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('a'))),
            GitAction::StageAll
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('u'))),
            GitAction::UnstageAll
        );
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('r'))),
            GitAction::Refresh
        );
        assert_eq!(modal.handle_key(key(KeyCode::Char('p'))), GitAction::Push);
    }

    #[test]
    fn commit_and_pr_input_modes() {
        let mut modal = modal();
        modal.handle_key(key(KeyCode::Char('c')));
        assert!(modal.commit_focus);
        for ch in "feat: add".chars() {
            modal.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(modal.commit_input, "feat: add");
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            GitAction::Commit {
                message: "feat: add".into(),
                push: false
            }
        );
        assert_eq!(
            modal.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            GitAction::Commit {
                message: "feat: add".into(),
                push: true
            }
        );
        assert_eq!(
            modal.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
            GitAction::DraftMessage
        );
        modal.handle_key(key(KeyCode::Esc));
        assert!(!modal.commit_focus);

        modal.handle_key(key(KeyCode::Char('P')));
        assert!(modal.pr_focus);
        for ch in "My PR".chars() {
            modal.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            GitAction::CreatePr("My PR".into())
        );
    }

    #[test]
    fn empty_commit_and_missing_remote_report_feedback() {
        let mut modal = modal();
        modal.handle_key(key(KeyCode::Char('c')));
        assert_eq!(modal.handle_key(key(KeyCode::Enter)), GitAction::None);
        assert!(modal.is_error);
        modal.handle_key(key(KeyCode::Esc));
        modal.status.repo.clear();
        assert_eq!(modal.handle_key(key(KeyCode::Char('P'))), GitAction::None);
        assert!(modal.feedback.as_deref().unwrap().contains("GitHub"));
    }

    #[test]
    fn diff_scrolling_is_clamped() {
        let mut modal = modal();
        modal.set_diff("src/a.rs", (0..20).map(|i| format!("line {i}")).collect());
        modal.handle_key(key(KeyCode::Char('j')));
        assert_eq!(modal.diff_scroll, 3);
        modal.handle_key(key(KeyCode::PageDown));
        assert_eq!(modal.diff_scroll, 13);
        modal.handle_key(key(KeyCode::Char('G')));
        assert_eq!(modal.diff_scroll, 19);
        modal.handle_key(key(KeyCode::Char('g')));
        assert_eq!(modal.diff_scroll, 0);
        modal.handle_key(key(KeyCode::PageUp));
        assert_eq!(modal.diff_scroll, 0);
    }

    #[test]
    fn view_shows_branch_files_diff_and_clean_tree() {
        let mut modal = modal();
        modal.set_diff(
            "src/a.rs",
            vec![
                "--- a".into(),
                "+++ b".into(),
                "@@ -1 +1 @@".into(),
                "+added".into(),
                "-removed".into(),
            ],
        );
        let view = modal.view(80, 6, &Styles::dark());
        let text = texts(&view).join("\n");
        assert!(text.contains("main ↑1 ↓2"));
        assert!(text.contains("src/a.rs"));
        assert!(text.contains("@@"));

        let styles = Styles::dark();
        assert_eq!(diff_line_style("+x", &styles), styles.diff_add());
        assert_eq!(diff_line_style("-x", &styles), styles.diff_del());
        assert_eq!(diff_line_style("@@ x", &styles), styles.diff_hunk());
        assert_eq!(diff_line_style("--- a", &styles), styles.dim());

        let mut clean = GitModal::new(GitSummary {
            is_repo: true,
            branch: "main".into(),
            ..GitSummary::default()
        });
        clean.set_status(GitSummary {
            is_repo: true,
            branch: "main".into(),
            ..GitSummary::default()
        });
        let text = texts(&clean.view(60, 4, &styles)).join("\n");
        assert!(text.contains("nothing to commit"));
        assert!(clean.handle_key(key(KeyCode::Esc)) == GitAction::Close);
    }

    #[test]
    fn diff_stats_ignores_headers() {
        let lines = vec![
            "--- a".to_string(),
            "+++ b".to_string(),
            "@@ -1 +1 @@".to_string(),
            "+add".to_string(),
            "-del".to_string(),
            "+add2".to_string(),
        ];
        assert_eq!(diff_stats(&lines), (2, 1));
    }
}
