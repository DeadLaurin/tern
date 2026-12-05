//! The toggleable right-hand inspector.
//!
//! Shows the active model/provider, reasoning effort, provider balance, context
//! and cache gauges, token/cost stats, git branch and changes, GitHub PR/CI
//! status, Cloudflare Pages/Workers status, todos, and live sub-agents.
//!
//! Ported from Go's `internal/tui/sidebar.go`. Rendering is pure: the caller
//! fills a [`SidebarState`] snapshot and gets back styled [`Line`]s.

use ratatui::text::{Line, Span};
use tern_integrations::cloudflare::CloudflareStatus;
use tern_integrations::github::GitHubStatus;
use tern_provider::{BalanceInfo, Usage};
use tern_tools::{TODO_CANCELLED, TODO_COMPLETED, TODO_IN_PROGRESS, TodoItem};

use crate::styles::Styles;
use crate::util::{
    clamp, compact_duration_secs, compact_tokens, display_width, format_tokens_per_sec, spinner,
    truncate,
};

/// One changed file in the git summary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitFile {
    /// Repository-relative path.
    pub path: String,
    /// Porcelain status letter.
    pub status: String,
    /// Whether the change is staged.
    pub staged: bool,
    /// Added lines.
    pub added: i64,
    /// Removed lines.
    pub removed: i64,
}

/// One background shell job shown in the inspector.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobRow {
    /// Job identifier, `job-N`.
    pub id: String,
    /// Command string that was executed.
    pub command: String,
    /// Lifecycle status (`running`, `completed`, `failed`, `killed`).
    pub status: String,
    /// Elapsed run time in seconds.
    pub elapsed_secs: u64,
    /// Tail of the captured output, already truncated for display.
    pub output_tail: String,
}

impl JobRow {
    /// Whether the job is still running.
    pub fn is_running(&self) -> bool {
        self.status == "running"
    }
}

/// A compact git snapshot for the inspector.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitSummary {
    /// Whether the workspace is a git repository.
    pub is_repo: bool,
    /// Current branch.
    pub branch: String,
    /// Commits ahead of upstream.
    pub ahead: i64,
    /// Commits behind upstream.
    pub behind: i64,
    /// Total added lines.
    pub total_added: i64,
    /// Total removed lines.
    pub total_removed: i64,
    /// Changed files.
    pub files: Vec<GitFile>,
    /// `owner/repo` for a GitHub remote.
    pub repo: String,
}

impl GitSummary {
    /// Whether the working tree has no changes.
    pub fn is_clean(&self) -> bool {
        self.files.is_empty()
    }
}

/// One live transcript line of a sub-agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentTranscriptLine {
    /// Line text.
    pub text: String,
    /// Whether the line is reasoning.
    pub reasoning: bool,
}

/// A sub-agent row shown in the inspector, agents panel and peek modal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentRow {
    /// Agent identifier.
    pub id: String,
    /// Agent type (`explore`, `general`, …).
    pub agent_type: String,
    /// Short task description.
    pub description: String,
    /// Lifecycle status.
    pub status: String,
    /// Current step number.
    pub step: usize,
    /// Tool currently executing.
    pub current_tool: String,
    /// Recent step descriptions.
    pub steps: Vec<String>,
    /// Final or partial summary.
    pub summary: String,
    /// Failure text.
    pub error: String,
    /// Elapsed wall-clock seconds.
    pub elapsed_secs: u64,
    /// Cumulative tokens reported by this sub-agent.
    pub total_tokens: usize,
    /// Cumulative cost in micro-USD (millionths of a dollar) for `Eq` compatibility.
    pub cost_micro_usd: u64,
    /// Captured child transcript.
    pub transcript: Vec<AgentTranscriptLine>,
}

impl AgentRow {
    /// Whether the agent is still active.
    pub fn is_active(&self) -> bool {
        matches!(
            self.status.as_str(),
            "running" | "queued" | "waiting_approval"
        )
    }
}

/// A clickable target inside the inspector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarTarget {
    /// Open the git panel with `path` selected.
    Git(String),
    /// Open the git panel.
    GitOpen,
    /// Open the transcript peek for an agent id.
    Agent(String),
    /// Open the background shell job detail for a job id.
    Job(String),
}

/// Everything the inspector renders.
#[derive(Debug, Clone, Default)]
pub struct SidebarState {
    /// Active model name.
    pub model: String,
    /// Active provider preset.
    pub provider: String,
    /// Reasoning effort.
    pub effort: String,
    /// Build version.
    pub version: String,
    /// A newer release, when known.
    pub update_available: Option<String>,
    /// Git branch from the workspace.
    pub branch: String,
    /// Current single-request context size.
    pub context_tokens: usize,
    /// Model context window.
    pub context_window: usize,
    /// Cumulative usage.
    pub usage: Usage,
    /// Cumulative cost.
    pub cost_usd: f64,
    /// Cumulative prompt-cache hit rate (`0.0..=1.0`).
    pub cache_hit_rate: f64,
    /// Session wall-clock seconds.
    pub session_secs: u64,
    /// Current/last generation speed.
    pub tokens_per_sec: f64,
    /// Git snapshot.
    pub git: Option<GitSummary>,
    /// Latest GitHub PR/CI status (rendered under `CHANGES`).
    pub gh: GitHubStatus,
    /// Detected Cloudflare Pages/Workers project (rendered under `CHANGES`).
    pub cloudflare: CloudflareStatus,
    /// Remaining provider credit balance.
    pub balance: Option<BalanceInfo>,
    /// Structured todo list.
    pub todos: Vec<TodoItem>,
    /// Sub-agents.
    pub agents: Vec<AgentRow>,
    /// Background shell jobs.
    pub jobs: Vec<JobRow>,
    /// Selected agent index.
    pub agent_focus: usize,
    /// Sub-agent currently open in the main pane tab, if any.
    pub active_agent_id: Option<String>,
    /// Whether a turn is running.
    pub running: bool,
    /// Whether a tool is currently executing.
    pub using_tools: bool,
    /// Name of the active tool.
    pub active_tool: Option<String>,
    /// Elapsed seconds inside the active turn.
    pub active_secs: u64,
    /// Active permission mode.
    pub mode: String,
}

impl SidebarState {
    /// Number of agents that are still running.
    pub fn active_agents(&self) -> usize {
        self.agents.iter().filter(|agent| agent.is_active()).count()
    }

    /// Context usage percentage, rounded.
    pub fn context_percent(&self) -> usize {
        if self.context_window == 0 || self.context_tokens == 0 {
            return 0;
        }
        clamp(
            (self.context_tokens as f64 / self.context_window as f64 * 100.0).round() as usize,
            0,
            100,
        )
    }

    /// Cache hit percentage, rounded.
    pub fn cache_percent(&self) -> usize {
        if self.cache_hit_rate <= 0.0 {
            0
        } else {
            clamp((self.cache_hit_rate * 100.0).round() as usize, 0, 100)
        }
    }
}

/// The preferred inspector width for a terminal `total` columns wide.
pub fn sidebar_width(total: usize) -> usize {
    clamp(total / 3, 32, 42)
}

/// The chat pane width next to the inspector.
pub fn left_pane_width(total: usize) -> usize {
    total.saturating_sub(sidebar_width(total) + 3).max(24)
}

/// Whether the responsive two-pane layout applies.
pub fn is_two_pane(total: usize, hidden: bool) -> bool {
    total >= 108 && !hidden
}

/// A full-height hairline divider between the panes.
pub fn render_divider(height: usize, styles: &Styles) -> Vec<Line<'static>> {
    let glyph = if styles.plain { " | " } else { " │ " };
    (0..height.max(1))
        .map(|_| Line::from(Span::styled(glyph.to_string(), styles.border())))
        .collect()
}

/// Renders the inspector into at most `height` full-width lines.
pub fn render(
    state: &SidebarState,
    width: usize,
    height: usize,
    styles: &Styles,
    spinner_frame: usize,
) -> Vec<Line<'static>> {
    render_with_targets(state, width, height, styles, spinner_frame).0
}

/// Rendered sidebar lines paired with their exact row-to-target hit map.
pub type SidebarRender = (Vec<Line<'static>>, Vec<(usize, SidebarTarget)>);

/// Renders the inspector and returns exact row-index hit targets so mouse
/// clicks map reliably to git files and sub-agent windows.
pub fn render_with_targets(
    state: &SidebarState,
    width: usize,
    height: usize,
    styles: &Styles,
    spinner_frame: usize,
) -> SidebarRender {
    if width == 0 || height == 0 {
        return (Vec::new(), Vec::new());
    }
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut targets: Vec<(usize, SidebarTarget)> = Vec::new();

    lines.push(header("CONTEXT & STATS", width, styles));
    lines.extend(render_context(state, width, styles));
    lines.push(Line::default());

    if let Some((git_lines, git_targets)) = render_changes(state, width, styles) {
        let base = lines.len();
        for (offset, target) in git_targets {
            targets.push((base + offset, target));
        }
        lines.extend(git_lines);
        lines.push(Line::default());
    }

    let remaining = height.saturating_sub(lines.len() + 4);
    let agent_base = lines.len();
    let (agent_lines, agent_targets) =
        render_agents(state, width, remaining, styles, spinner_frame);
    for (offset, target) in agent_targets {
        targets.push((agent_base + offset, target));
    }
    lines.extend(agent_lines);

    if let Some((job_lines, job_targets)) = render_jobs(state, width, styles) {
        lines.push(Line::default());
        let base = lines.len();
        for (offset, target) in job_targets {
            targets.push((base + offset, target));
        }
        lines.extend(job_lines);
    }

    if let Some(todos) = render_todos(state, width, styles) {
        lines.push(Line::default());
        lines.extend(todos);
    }

    if let Some(active) = render_active_task(state, width, styles) {
        lines.push(Line::default());
        lines.extend(active);
    }

    lines.truncate(height);
    targets.retain(|(row, _)| *row < height);
    while lines.len() < height {
        lines.push(Line::default());
    }
    (lines, targets)
}

fn header(title: &str, width: usize, styles: &Styles) -> Line<'static> {
    let rule = width.saturating_sub(display_width(title) + 1);
    if styles.plain {
        return Line::from(Span::styled(
            format!("{title} {}", "-".repeat(rule)),
            styles.dim(),
        ));
    }
    Line::from(vec![
        Span::styled(title.to_string(), styles.section_header()),
        Span::styled(format!(" {}", "─".repeat(rule)), styles.border()),
    ])
}

fn render_context(state: &SidebarState, width: usize, styles: &Styles) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let model_name = if state.model.is_empty() {
        "unknown"
    } else {
        state.model.as_str()
    };
    let mut model_spans: Vec<Span<'static>> = Vec::new();
    let mut remaining = width;
    if !state.provider.is_empty() {
        let prov = truncate(&state.provider, remaining);
        remaining = remaining.saturating_sub(display_width(&prov));
        model_spans.push(Span::styled(prov, styles.muted()));
        if remaining >= 3 {
            model_spans.push(Span::styled(" · ".to_string(), styles.dim()));
            remaining = remaining.saturating_sub(3);
        }
    }
    if remaining > 0 {
        let model = truncate(model_name, remaining);
        remaining = remaining.saturating_sub(display_width(&model));
        model_spans.push(Span::styled(model, styles.accent()));
    }
    if !state.effort.is_empty() && remaining > 3 {
        model_spans.push(Span::styled(" · ".to_string(), styles.dim()));
        remaining = remaining.saturating_sub(3);
        let effort = truncate(&state.effort, remaining);
        model_spans.push(Span::styled(effort, styles.amber()));
    }
    lines.push(Line::from(model_spans));

    if !state.version.is_empty() {
        match &state.update_available {
            Some(update) => lines.push(Line::from(Span::styled(
                truncate(&format!("tern {} · ↑ {update}", state.version), width),
                styles.warn(),
            ))),
            None => lines.push(Line::from(Span::styled(
                truncate(&format!("tern {}", state.version), width),
                styles.dim(),
            ))),
        }
    }
    if !state.branch.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("branch ".to_string(), styles.dim()),
            Span::styled(
                truncate(&state.branch, width.saturating_sub(7)),
                styles.sage(),
            ),
        ]));
    }
    if let Some(balance) = &state.balance {
        let compact = balance.format_compact();
        if !compact.is_empty() {
            // Low credit turns amber; a paid, healthy balance is sage and a
            // free/local tier stays muted, mirroring Go's `sidebar.go`.
            let style = if balance.has_limit && (!balance.available || balance.remaining < 1.0) {
                styles.amber()
            } else if balance.is_free_tier {
                styles.dim()
            } else {
                styles.sage()
            };
            lines.push(Line::from(Span::styled(
                truncate(&format!("Bal {compact}"), width),
                style,
            )));
        }
    }

    let bar_width = if width < 36 { 10 } else { 12 };
    let context_suffix = if state.context_window > 0 && state.context_tokens > 0 {
        format!(
            "{}/{}",
            compact_tokens(state.context_tokens),
            compact_tokens(state.context_window)
        )
    } else {
        String::new()
    };
    lines.push(gauge(
        "Ctx",
        state.context_percent(),
        bar_width,
        &context_suffix,
        false,
        width,
        styles,
    ));
    lines.push(gauge(
        "Cache",
        state.cache_percent(),
        bar_width,
        "",
        true,
        width,
        styles,
    ));

    let mut stats: Vec<String> = Vec::new();
    let speed = format_tokens_per_sec(state.tokens_per_sec);
    if !speed.is_empty() {
        stats.push(speed);
    }
    if state.cost_usd > 0.0 {
        stats.push(format!("${:.3}", state.cost_usd));
    }
    if state.usage.total_tokens > 0 {
        stats.push(format!("{} tok", compact_tokens(state.usage.total_tokens)));
    }
    if state.session_secs > 0 {
        stats.push(compact_duration_secs(state.session_secs));
    }
    if !stats.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate(&stats.join(" · "), width),
            styles.dim(),
        )));
    }
    lines
}

fn gauge(
    label: &str,
    percent: usize,
    bar_width: usize,
    suffix: &str,
    sage: bool,
    width: usize,
    styles: &Styles,
) -> Line<'static> {
    let percent = clamp(percent, 0, 100);
    let filled = (percent * bar_width + 50) / 100;
    let mut spans = Vec::new();
    if styles.plain {
        spans.push(Span::styled(
            format!(
                "{label:<5} {}{} {percent:>3}%",
                "#".repeat(filled),
                "-".repeat(bar_width - filled)
            ),
            styles.dim(),
        ));
    } else {
        spans.push(Span::styled(format!("{label:<5} "), styles.status_value()));
        let fill_style = if sage {
            styles.sage()
        } else if percent >= 80 {
            styles.amber()
        } else {
            styles.status_value()
        };
        spans.push(Span::styled("━".repeat(filled), fill_style));
        spans.push(Span::styled(
            "─".repeat(bar_width - filled),
            styles.border(),
        ));
        spans.push(Span::styled(
            format!(" {percent:>3}%"),
            styles.status_value(),
        ));
    }
    if !suffix.is_empty() {
        spans.push(Span::styled(format!(" {suffix}"), styles.dim()));
    }
    let line = Line::from(spans);
    if display_width(&line_text(&line)) > width {
        Line::from(Span::styled(
            truncate(&line_text(&line), width),
            styles.dim(),
        ))
    } else {
        line
    }
}

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn render_changes(state: &SidebarState, width: usize, styles: &Styles) -> Option<SidebarRender> {
    let git = state.git.as_ref().filter(|git| git.is_repo);
    if git.is_none() && !state.cloudflare.detected {
        return None;
    }
    let file_count = git.map(|git| git.files.len()).unwrap_or(0);
    let title = if file_count == 0 {
        "CHANGES".to_string()
    } else {
        format!("CHANGES ({file_count})")
    };
    let mut lines = vec![header(&title, width, styles)];
    let mut targets = Vec::new();

    if let Some(git) = git {
        let mut meta = git.branch.clone();
        if git.ahead > 0 {
            meta.push_str(&format!(" ↑{}", git.ahead));
        }
        if git.behind > 0 {
            meta.push_str(&format!(" ↓{}", git.behind));
        }
        if git.total_added > 0 || git.total_removed > 0 {
            meta.push_str(&format!(" +{} -{}", git.total_added, git.total_removed));
        }
        if !meta.trim().is_empty() {
            lines.push(Line::from(Span::styled(
                truncate(meta.trim(), width),
                styles.dim(),
            )));
        }

        if git.files.is_empty() {
            lines.push(Line::from(Span::styled("Working tree clean", styles.dim())));
        } else {
            for (index, file) in git.files.iter().enumerate() {
                if index >= 5 {
                    targets.push((lines.len(), SidebarTarget::GitOpen));
                    lines.push(Line::from(Span::styled(
                        format!("  … {} more (/git)", git.files.len() - index),
                        styles.dim(),
                    )));
                    break;
                }
                let marker = if file.staged { "✓" } else { "·" };
                let numbers = if file.added > 0 || file.removed > 0 {
                    format!(" +{} -{}", file.added, file.removed)
                } else {
                    String::new()
                };
                let available = width.saturating_sub(display_width(&numbers) + 5).max(8);
                let row = format!(
                    "{marker} {} {}",
                    file.status,
                    truncate(&file.path, available)
                );
                targets.push((lines.len(), SidebarTarget::Git(file.path.clone())));
                lines.push(Line::from(vec![
                    Span::styled(row, styles.text()),
                    Span::styled(numbers, styles.dim()),
                ]));
            }
        }
        targets.push((lines.len(), SidebarTarget::GitOpen));
        lines.push(Line::from(Span::styled(
            truncate("[Diff · Commit & Push] (/git)", width),
            styles.accent(),
        )));
    }

    // GitHub PR/CI status, exactly like Go's `GH PR #42 · passing` line.
    if !state.gh.repo.is_empty() {
        let gh_line = if let Some(pr) = &state.gh.pr {
            format!(
                "GH PR #{} · {}",
                pr.number,
                fallback(&pr.checks_state, &pr.state)
            )
        } else if let Some(run) = &state.gh.latest_run {
            format!("GH CI · {}", fallback(&run.conclusion, &run.status))
        } else {
            format!("GH {}", state.gh.repo)
        };
        targets.push((lines.len(), SidebarTarget::GitOpen));
        lines.push(Line::from(Span::styled(
            truncate(&gh_line, width),
            styles.dim(),
        )));
    }

    // Cloudflare Pages/Workers status.
    if state.cloudflare.detected {
        let cf_line = format!(
            "CF {} · {}",
            state.cloudflare.kind,
            fallback(
                &state.cloudflare.project_name,
                &state.cloudflare.config_file
            )
        );
        targets.push((lines.len(), SidebarTarget::GitOpen));
        lines.push(Line::from(Span::styled(
            truncate(&cf_line, width),
            styles.amber(),
        )));
    }

    Some((lines, targets))
}

/// Returns `primary` when non-empty, else `secondary`.
fn fallback<'a>(primary: &'a str, secondary: &'a str) -> &'a str {
    if primary.trim().is_empty() {
        secondary
    } else {
        primary
    }
}

fn render_agents(
    state: &SidebarState,
    width: usize,
    budget: usize,
    styles: &Styles,
    spinner_frame: usize,
) -> SidebarRender {
    let total = state.agents.len();
    let running = state.active_agents();
    let title = if total == 0 {
        "SUB-AGENTS · idle".to_string()
    } else {
        format!("SUB-AGENTS ({running} running · {total} total)")
    };
    let mut lines = vec![header(&title, width, styles)];
    let mut targets = Vec::new();
    if total == 0 {
        lines.push(Line::from(Span::styled("No sub-agents yet.", styles.dim())));
        return (lines, targets);
    }
    let limit = clamp(if budget == 0 { 5 } else { budget }, 2, 8);
    let (start, end) = crate::util::window_range(total, state.agent_focus, limit);
    for index in start..end {
        let agent = &state.agents[index];
        let viewing = state.active_agent_id.as_deref() == Some(agent.id.as_str());
        let selected = viewing || (state.active_agent_id.is_none() && index == state.agent_focus);
        let icon = status_icon(&agent.status, styles, spinner_frame);
        let mut label = if agent.agent_type.is_empty() {
            "agent".to_string()
        } else {
            agent.agent_type.clone()
        };
        if !agent.current_tool.is_empty() && agent.status == "running" {
            label = format!("{label}:{}", agent.current_tool);
        }
        let elapsed = if agent.elapsed_secs > 0 {
            format!(" {}", compact_duration_secs(agent.elapsed_secs))
        } else {
            String::new()
        };
        let prefix = if viewing {
            if styles.plain { "> " } else { "▸ " }
        } else {
            ""
        };
        let available = width
            .saturating_sub(display_width(&elapsed) + display_width(prefix) + 4)
            .max(8);
        let description = if agent.description.is_empty() {
            "working"
        } else {
            agent.description.as_str()
        };
        let row = format!(
            "{prefix}{icon} {}",
            truncate(&format!("{label} · {description}"), available)
        );
        let style = if viewing {
            styles.accent()
        } else if selected {
            styles.selected()
        } else {
            styles.text()
        };
        targets.push((lines.len(), SidebarTarget::Agent(agent.id.clone())));
        lines.push(Line::from(vec![
            Span::styled(row, style),
            Span::styled(elapsed, styles.dim()),
        ]));
        if selected && agent.is_active() {
            for step in agent.steps.iter().rev().take(3).rev() {
                targets.push((lines.len(), SidebarTarget::Agent(agent.id.clone())));
                lines.push(Line::from(Span::styled(
                    truncate(&format!("  {step}"), width),
                    styles.dim(),
                )));
            }
        }
    }
    (lines, targets)
}

fn render_jobs(state: &SidebarState, width: usize, styles: &Styles) -> Option<SidebarRender> {
    if state.jobs.is_empty() {
        return None;
    }
    let running = state.jobs.iter().filter(|job| job.is_running()).count();
    let mut lines = vec![header(
        &format!("SHELL JOBS ({running} running)"),
        width,
        styles,
    )];
    let mut targets = Vec::new();
    for job in &state.jobs {
        let (glyph, style) = if job.is_running() {
            (if styles.plain { "*" } else { "●" }, styles.amber())
        } else if job.status == "failed" {
            (if styles.plain { "x" } else { "✕" }, styles.error())
        } else {
            (if styles.plain { "+" } else { "✓" }, styles.dim())
        };
        let elapsed = if job.elapsed_secs > 0 {
            compact_duration_secs(job.elapsed_secs)
        } else {
            String::new()
        };
        let label = if job.command.trim().is_empty() {
            job.id.clone()
        } else {
            job.command.clone()
        };
        let available = width
            .saturating_sub(display_width(&elapsed) + display_width(glyph) + 4)
            .max(8);
        targets.push((lines.len(), SidebarTarget::Job(job.id.clone())));
        lines.push(Line::from(vec![
            Span::styled(format!("  {glyph} {}", truncate(&label, available)), style),
            Span::styled(
                if elapsed.is_empty() {
                    String::new()
                } else {
                    format!(" {elapsed}")
                },
                styles.dim(),
            ),
        ]));
    }
    Some((lines, targets))
}

fn status_icon(status: &str, styles: &Styles, spinner_frame: usize) -> String {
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

fn render_todos(state: &SidebarState, width: usize, styles: &Styles) -> Option<Vec<Line<'static>>> {
    if state.todos.is_empty() {
        return None;
    }
    let completed = state
        .todos
        .iter()
        .filter(|item| item.status == TODO_COMPLETED)
        .count();
    let mut lines = vec![header(
        &format!("TODOS ({completed}/{})", state.todos.len()),
        width,
        styles,
    )];
    for (index, item) in state.todos.iter().enumerate() {
        if index >= 6 {
            lines.push(Line::from(Span::styled(
                format!("  … {} more", state.todos.len() - index),
                styles.dim(),
            )));
            break;
        }
        let (marker, style) = match item.status.as_str() {
            TODO_IN_PROGRESS => ("▸", styles.accent()),
            TODO_COMPLETED => ("✓", styles.dim()),
            TODO_CANCELLED => ("⊘", styles.dim()),
            _ => ("○", styles.dim()),
        };
        let marker = if styles.plain {
            match item.status.as_str() {
                TODO_IN_PROGRESS => ">",
                TODO_COMPLETED => "x",
                TODO_CANCELLED => "-",
                _ => " ",
            }
        } else {
            marker
        };
        let wrapped = crate::util::wrap_plain(&item.content, width.saturating_sub(2).max(10));
        for (row, part) in wrapped.iter().enumerate() {
            let prefix = if row == 0 {
                format!("{marker} ")
            } else {
                "  ".to_string()
            };
            lines.push(Line::from(Span::styled(
                truncate(&format!("{prefix}{part}"), width),
                style,
            )));
        }
    }
    Some(lines)
}

fn render_active_task(
    state: &SidebarState,
    width: usize,
    styles: &Styles,
) -> Option<Vec<Line<'static>>> {
    if !state.running && !state.using_tools {
        return None;
    }
    let phase = if state.using_tools {
        format!(
            "Running {}… {}",
            state.active_tool.as_deref().unwrap_or("tool"),
            compact_duration_secs(state.active_secs)
        )
    } else if state.tokens_per_sec > 0.0 {
        format!("Streaming… {}", format_tokens_per_sec(state.tokens_per_sec))
    } else {
        format!("Thinking… {}", compact_duration_secs(state.active_secs))
    };
    Some(vec![
        header("ACTIVE TASK", width, styles),
        Line::from(Span::styled(truncate(&phase, width), styles.accent())),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> SidebarState {
        SidebarState {
            model: "deepseek-flash".into(),
            provider: "deepseek".into(),
            effort: "high".into(),
            version: "0.8.0".into(),
            branch: "main".into(),
            context_tokens: 250_000,
            context_window: 1_000_000,
            usage: Usage {
                prompt_tokens: 1000,
                completion_tokens: 200,
                total_tokens: 1200,
                ..Usage::default()
            },
            cost_usd: 0.0123,
            cache_hit_rate: 0.42,
            session_secs: 65,
            tokens_per_sec: 12.5,
            git: Some(GitSummary {
                is_repo: true,
                branch: "main".into(),
                ahead: 2,
                behind: 1,
                total_added: 10,
                total_removed: 3,
                files: vec![GitFile {
                    path: "src/main.rs".into(),
                    status: "M".into(),
                    staged: true,
                    added: 10,
                    removed: 3,
                }],
                repo: "acme/tern".into(),
            }),
            todos: vec![TodoItem {
                id: "1".into(),
                content: "wire sidebar".into(),
                status: TODO_IN_PROGRESS.into(),
            }],
            agents: vec![AgentRow {
                id: "a1".into(),
                agent_type: "explore".into(),
                description: "scan repo".into(),
                status: "running".into(),
                current_tool: "grep".into(),
                elapsed_secs: 5,
                ..AgentRow::default()
            }],
            running: true,
            using_tools: true,
            active_tool: Some("grep".into()),
            ..SidebarState::default()
        }
    }

    fn texts(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(line_text).collect()
    }

    #[test]
    fn renders_every_section() {
        let styles = Styles::dark();
        let lines = render(&state(), 36, 40, &styles, 0);
        let text = texts(&lines).join("\n");
        assert!(text.contains("CONTEXT & STATS"));
        assert!(text.contains("deepseek · deepseek-flash · high"));
        assert!(text.contains("branch main"));
        assert!(text.contains("Ctx"));
        assert!(text.contains("Cache"));
        assert!(text.contains("CHANGES (1)"));
        assert!(text.contains("src/main.rs"));
        assert!(text.contains("SUB-AGENTS (1 running · 1 total)"));
        assert!(text.contains("TODOS (0/1)"));
        assert!(text.contains("ACTIVE TASK"));
        assert!(text.contains("Running grep"));
        assert_eq!(lines.len(), 40);
    }

    #[test]
    fn clips_to_height_and_pads_short_panels() {
        let styles = Styles::plain();
        let lines = render(&state(), 32, 6, &styles, 0);
        assert_eq!(lines.len(), 6);
        let lines = render(&SidebarState::default(), 32, 12, &styles, 0);
        assert_eq!(lines.len(), 12);
    }

    #[test]
    fn gauges_and_percentages() {
        let state = state();
        assert_eq!(state.context_percent(), 25);
        assert_eq!(state.cache_percent(), 42);
        let mut empty = SidebarState::default();
        assert_eq!(empty.context_percent(), 0);
        assert_eq!(empty.cache_percent(), 0);
        empty.context_tokens = 2_000_000;
        empty.context_window = 1_000_000;
        assert_eq!(empty.context_percent(), 100);
    }

    #[test]
    fn status_icons_follow_the_plain_policy() {
        let styled = Styles::dark();
        assert_eq!(status_icon("running", &styled, 0), "⠋");
        assert_eq!(status_icon("done", &styled, 0), "●");
        assert_eq!(status_icon("failed", &styled, 0), "✕");
        let plain = Styles::plain();
        assert_eq!(status_icon("running", &plain, 0), "*");
        assert_eq!(status_icon("done", &plain, 0), "*");
        assert_eq!(status_icon("cancelled", &plain, 0), "x");
    }

    #[test]
    fn pane_geometry_is_responsive() {
        assert_eq!(sidebar_width(120), 40);
        assert_eq!(sidebar_width(60), 32);
        assert_eq!(sidebar_width(300), 42);
        assert_eq!(left_pane_width(120), 77);
        assert!(is_two_pane(120, false));
        assert!(!is_two_pane(120, true));
        assert!(!is_two_pane(100, false));
        assert_eq!(render_divider(3, &Styles::dark()).len(), 3);
    }

    #[test]
    fn clean_repo_and_missing_git_are_handled() {
        let mut state = state();
        let git = state.git.as_mut().unwrap();
        git.files.clear();
        let text = texts(&render(&state, 36, 30, &Styles::dark(), 0)).join("\n");
        assert!(text.contains("Working tree clean"));
        state.git = None;
        let text = texts(&render(&state, 36, 30, &Styles::dark(), 0)).join("\n");
        assert!(!text.contains("CHANGES"));
    }

    #[test]
    fn renders_github_and_cloudflare_status_under_changes() {
        use tern_integrations::cloudflare::CloudflareStatus;
        use tern_integrations::github::{GitHubStatus, PullRequestInfo, WorkflowRunInfo};

        let mut state = state();
        state.gh = GitHubStatus {
            available: true,
            gh_installed: true,
            repo: "DeadLaurin/tern".into(),
            pr: Some(PullRequestInfo {
                number: 42,
                title: "Add git sidebar".into(),
                state: "OPEN".into(),
                checks_state: "passing".into(),
                ..PullRequestInfo::default()
            }),
            ..GitHubStatus::default()
        };
        state.cloudflare = CloudflareStatus {
            detected: true,
            kind: "pages".into(),
            project_name: "tern-site".into(),
            config_file: "wrangler.toml".into(),
            ..CloudflareStatus::default()
        };
        let text = texts(&render(&state, 40, 40, &Styles::dark(), 0)).join("\n");
        assert!(text.contains("GH PR #42 · passing"), "{text}");
        assert!(text.contains("CF pages · tern-site"), "{text}");

        // Without a pull request, the latest CI run is shown instead.
        state.gh.pr = None;
        state.gh.latest_run = Some(WorkflowRunInfo {
            name: "ci".into(),
            status: "completed".into(),
            conclusion: "success".into(),
            ..WorkflowRunInfo::default()
        });
        let text = texts(&render(&state, 40, 40, &Styles::dark(), 0)).join("\n");
        assert!(text.contains("GH CI · success"), "{text}");

        // A bare repository slug is the final fallback.
        state.gh.latest_run = None;
        let text = texts(&render(&state, 40, 40, &Styles::dark(), 0)).join("\n");
        assert!(text.contains("GH DeadLaurin/tern"), "{text}");
    }

    #[test]
    fn cloudflare_alone_still_renders_the_changes_section() {
        use tern_integrations::cloudflare::CloudflareStatus;

        let mut state = state();
        state.git = None;
        state.cloudflare = CloudflareStatus {
            detected: true,
            kind: "workers".into(),
            config_file: "wrangler.jsonc".into(),
            ..CloudflareStatus::default()
        };
        let text = texts(&render(&state, 40, 30, &Styles::dark(), 0)).join("\n");
        assert!(text.contains("CHANGES"), "{text}");
        // With no project name the config file is the fallback label.
        assert!(text.contains("CF workers · wrangler.jsonc"), "{text}");
    }

    #[test]
    fn balance_line_formats_every_currency() {
        use tern_provider::{BalanceInfo, CurrencyBalance};

        let mut state = state();
        state.balance = Some(BalanceInfo {
            provider: "deepseek".into(),
            currency: "CNY".into(),
            remaining: 12.09,
            has_limit: true,
            available: true,
            balances: vec![
                CurrencyBalance {
                    currency: "CNY".into(),
                    total: 12.09,
                    ..CurrencyBalance::default()
                },
                CurrencyBalance {
                    currency: "USD".into(),
                    total: 0.02,
                    ..CurrencyBalance::default()
                },
            ],
            ..BalanceInfo::default()
        });
        let text = texts(&render(&state, 40, 40, &Styles::dark(), 0)).join("\n");
        assert!(text.contains("Bal ¥12.09 CNY · $0.02 USD left"), "{text}");

        // A low paid balance is amber, not sage.
        state.balance = Some(BalanceInfo {
            provider: "deepseek".into(),
            currency: "USD".into(),
            remaining: 0.5,
            has_limit: true,
            available: true,
            ..BalanceInfo::default()
        });
        let lines = render(&state, 40, 40, &Styles::dark(), 0);
        let bal = lines
            .iter()
            .find(|line| line_text(line).contains("Bal "))
            .expect("balance line");
        assert_eq!(bal.spans[0].style, Styles::dark().amber());

        state.balance = Some(BalanceInfo {
            provider: "ollama".into(),
            is_free_tier: true,
            available: true,
            ..BalanceInfo::default()
        });
        let text = texts(&render(&state, 40, 40, &Styles::dark(), 0)).join("\n");
        assert!(text.contains("Bal free tier"), "{text}");
    }
}
