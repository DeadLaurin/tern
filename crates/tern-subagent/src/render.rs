//! Compact and expanded status rendering for sub-agent blocks.
//!
//! Ported from `internal/subagent/render.go`. The renderer emits plain text
//! only, which makes `NO_COLOR` trivially correct; [`no_color`] exists so
//! callers and tests can assert the policy.
//!
//! Two shapes are produced:
//!
//! * collapsed: one line, `▸ type · "description" · 3 steps · done · 12s`;
//! * expanded: a header with a right-aligned status, one indented line per tool
//!   step, an optional failure/cancel note and a stats footer.

use std::time::Duration;

use tern_provider::Usage;

use crate::types::{
    STATUS_CANCELLED, STATUS_DONE, STATUS_FAILED, STATUS_LIMIT_REACHED, STATUS_QUEUED,
    STATUS_RUNNING, STATUS_WAITING_APPROVAL,
};

/// One rendered tool step inside a sub-agent block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepView {
    /// Tool name.
    pub tool: String,
    /// Path, command or query the tool acted on.
    pub detail: String,
    /// Step status.
    pub status: String,
}

impl StepView {
    /// Builds a step view.
    pub fn new(
        tool: impl Into<String>,
        detail: impl Into<String>,
        status: impl Into<String>,
    ) -> Self {
        Self {
            tool: tool.into(),
            detail: detail.into(),
            status: status.into(),
        }
    }
}

/// The render model for one sub-agent block.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentView {
    /// Agent identifier.
    pub id: String,
    /// Agent type name.
    pub agent_type: String,
    /// Short task description.
    pub description: String,
    /// Current status.
    pub status: String,
    /// Current (one-based) step.
    pub step: usize,
    /// Tool currently executing.
    pub current_tool: String,
    /// Rendered tool steps.
    pub steps: Vec<StepView>,
    /// Token usage.
    pub usage: Usage,
    /// Estimated USD cost.
    pub cost_usd: f64,
    /// Elapsed wall-clock time.
    pub elapsed: Duration,
    /// Failure text.
    pub error: String,
    /// Summary text.
    pub summary: String,
}

impl AgentView {
    /// Builds a view for an agent with the given type, description and status.
    pub fn new(
        agent_type: impl Into<String>,
        description: impl Into<String>,
        status: impl Into<String>,
    ) -> Self {
        Self {
            agent_type: agent_type.into(),
            description: description.into(),
            status: status.into(),
            ..Self::default()
        }
    }
}

/// Renders a single sub-agent block.
///
/// When `expanded` is false only a one-line summary is produced.
pub fn render_agent(view: &AgentView, expanded: bool) -> String {
    render_view(view, expanded)
}

/// Renders a single sub-agent block, using the status to decide whether detail
/// is useful: terminal failures and approvals stay expanded, successful agents
/// collapse.
pub fn render(view: &AgentView) -> String {
    let expanded = normalize_render_status(&view.status) != STATUS_DONE;
    render_view(view, expanded)
}

/// Renders a stacked group of sub-agent blocks separated by one blank line.
pub fn render_group(views: &[AgentView], expanded: bool) -> String {
    views
        .iter()
        .map(|view| render_view(view, expanded))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Alias for [`render_group`].
pub fn render_blocks(views: &[AgentView], expanded: bool) -> String {
    render_group(views, expanded)
}

fn render_view(view: &AgentView, expanded: bool) -> String {
    let agent_type = {
        let trimmed = view.agent_type.trim();
        if trimmed.is_empty() { "agent" } else { trimmed }
    };
    let description = {
        let trimmed = view.description.trim();
        if trimmed.is_empty() {
            "sub-agent"
        } else {
            trimmed
        }
    };
    let header = format!("▸ {agent_type} · {description:?}");
    let status = normalize_render_status(&view.status);

    if !expanded {
        let mut parts = vec![header];
        if view.step > 0 || !view.steps.is_empty() {
            parts.push(format!("{} steps", effective_steps(view)));
        }
        parts.push(status.to_string());
        let suffix = status_suffix(view);
        if !suffix.is_empty() {
            parts.push(suffix);
        }
        return parts.join(" · ");
    }

    let mut out = header.clone();
    let right = status_right(view, status);
    if !right.is_empty() {
        let padding = align(56, &header, &right);
        out.push_str(&" ".repeat(padding));
        out.push_str(&right);
    }
    out.push('\n');

    let mut steps = view.steps.clone();
    if status == STATUS_WAITING_APPROVAL
        && !view.current_tool.is_empty()
        && !has_tool(&steps, &view.current_tool)
    {
        steps.push(StepView {
            tool: view.current_tool.clone(),
            detail: "approval required".to_string(),
            status: STATUS_WAITING_APPROVAL.to_string(),
        });
    }
    if steps.is_empty() && !view.current_tool.is_empty() {
        steps.push(StepView {
            tool: view.current_tool.clone(),
            status: status.to_string(),
            ..StepView::default()
        });
    }
    for (index, step) in steps.iter().enumerate() {
        let branch = if index + 1 == steps.len() {
            "└"
        } else {
            "├"
        };
        let tool = step.tool.trim();
        let detail = step.detail.trim();
        let mut label = tool.to_string();
        if !detail.is_empty() {
            label.push(' ');
            label.push_str(detail);
        }
        let step_status = {
            let trimmed = step.status.trim();
            match trimmed {
                "" => STATUS_DONE,
                STATUS_RUNNING => "running…",
                STATUS_WAITING_APPROVAL => "waiting…",
                other => other,
            }
        };
        let padding = align(36, &label, "");
        out.push_str(&format!(
            "  {branch} {label}{}{step_status}\n",
            " ".repeat(padding)
        ));
    }

    if status == STATUS_FAILED && !view.error.is_empty() {
        out.push_str(&format!("  ! {}\n", one_line(&view.error)));
    } else if status == STATUS_CANCELLED && !view.summary.is_empty() {
        out.push_str(&format!("  ⊘ {}\n", one_line(&view.summary)));
    }

    out.push_str(&format!("  {}\n", stats_line(view)));
    out.trim_end_matches('\n').to_string()
}

fn status_right(view: &AgentView, status: &str) -> String {
    match status {
        STATUS_QUEUED => "queued".to_string(),
        STATUS_RUNNING => format!("⠋ {}", format_elapsed(view.elapsed)),
        STATUS_WAITING_APPROVAL => {
            if view.elapsed > Duration::ZERO {
                format!("⚠ approval · {}", format_elapsed(view.elapsed))
            } else {
                "⚠ approval".to_string()
            }
        }
        STATUS_DONE => format!("✓ {}", format_elapsed(view.elapsed)),
        STATUS_FAILED => "✗ failed".to_string(),
        STATUS_CANCELLED => "⊘ cancelled".to_string(),
        STATUS_LIMIT_REACHED => "! limit reached".to_string(),
        other => other.to_string(),
    }
}

fn status_suffix(view: &AgentView) -> String {
    if view.elapsed.is_zero() {
        return String::new();
    }
    match normalize_render_status(&view.status) {
        STATUS_QUEUED => "queued".to_string(),
        _ => format_elapsed(view.elapsed),
    }
}

fn normalize_render_status(status: &str) -> &str {
    match status.trim() {
        STATUS_QUEUED => STATUS_QUEUED,
        STATUS_RUNNING => STATUS_RUNNING,
        STATUS_WAITING_APPROVAL => STATUS_WAITING_APPROVAL,
        STATUS_DONE => STATUS_DONE,
        STATUS_FAILED => STATUS_FAILED,
        STATUS_CANCELLED => STATUS_CANCELLED,
        STATUS_LIMIT_REACHED => STATUS_LIMIT_REACHED,
        _ => STATUS_RUNNING,
    }
}

fn stats_line(view: &AgentView) -> String {
    let mut tokens = view.usage.total_tokens;
    if tokens == 0 {
        tokens = view.usage.prompt_tokens + view.usage.completion_tokens;
    }
    let mut parts = vec![
        format!("{} steps", effective_steps(view)),
        format!("{} tok", format_tokens(tokens)),
    ];
    if let Some(cache) = cache_percent(&view.usage) {
        parts.push(format!("cache {cache}%"));
    }
    parts.push(format_cost(view.cost_usd));
    parts.join(" · ")
}

fn effective_steps(view: &AgentView) -> usize {
    view.step.max(view.steps.len())
}

fn has_tool(steps: &[StepView], tool: &str) -> bool {
    steps.iter().any(|step| step.tool == tool)
}

fn cache_percent(usage: &Usage) -> Option<u32> {
    let total = usage.prompt_cache_hit_tokens + usage.prompt_cache_miss_tokens;
    if total == 0 {
        return None;
    }
    let ratio = usage.prompt_cache_hit_tokens as f64 / total as f64 * 100.0 + 0.5;
    Some(ratio as u32)
}

fn format_tokens(tokens: usize) -> String {
    if tokens >= 1_000_000 {
        format!(
            "{}M",
            trim_zero(format!("{:.1}", tokens as f64 / 1_000_000.0))
        )
    } else if tokens >= 1_000 {
        format!("{}k", trim_zero(format!("{:.1}", tokens as f64 / 1_000.0)))
    } else {
        tokens.to_string()
    }
}

fn trim_zero(value: String) -> String {
    value.strip_suffix(".0").unwrap_or(&value).to_string()
}

fn format_cost(cost: f64) -> String {
    if cost <= 0.0 {
        return "$0.000".to_string();
    }
    if cost < 0.01 {
        let mut text = format!("{cost:.4}");
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
        // Keep at least three decimal places for consistency.
        while text.strip_prefix("0.").map(str::len).unwrap_or(0) < 3 {
            text.push('0');
        }
        return format!("${text}");
    }
    if cost < 1.0 {
        let mut text = format!("{cost:.3}");
        while text.ends_with('0') {
            text.pop();
        }
        return format!("${text}");
    }
    format!("${cost:.2}")
}

fn format_elapsed(elapsed: Duration) -> String {
    if elapsed < Duration::from_secs(1) {
        return format!("{}ms", elapsed.as_millis());
    }
    if elapsed < Duration::from_secs(60) {
        return format!("{}s", elapsed.as_secs());
    }
    let minutes = elapsed.as_secs() / 60;
    let seconds = elapsed.as_secs() % 60;
    format!("{minutes}m{seconds:02}s")
}

/// Returns the padding needed to align `right` after `left` at `column`,
/// never less than two spaces and never negative.
fn align(column: i64, left: &str, right: &str) -> usize {
    let padding = column - display_width(left) as i64 - display_width(right) as i64;
    padding.max(2) as usize
}

fn display_width(text: &str) -> usize {
    // The renderer only emits ASCII decoration plus wide runes from the fixed
    // symbol set; rune count is a sufficiently accurate alignment estimate.
    text.chars().count()
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Reports whether colored output is disabled.
///
/// The renderer emits plain text only, so this is trivially correct; it exists
/// so callers and tests can assert the policy.
pub fn no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_tokens_and_costs() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1_000), "1k");
        assert_eq!(format_tokens(10_400), "10.4k");
        assert_eq!(format_tokens(1_000_000), "1M");
        assert_eq!(format_tokens(2_500_000), "2.5M");

        assert_eq!(format_cost(0.0), "$0.000");
        assert_eq!(format_cost(0.002), "$0.002");
        assert_eq!(format_cost(0.0001), "$0.0001");
        assert_eq!(format_cost(0.5), "$0.5");
        assert_eq!(format_cost(3.0), "$3.00");
    }

    #[test]
    fn formats_elapsed_durations() {
        assert_eq!(format_elapsed(Duration::from_millis(250)), "250ms");
        assert_eq!(format_elapsed(Duration::from_secs(12)), "12s");
        assert_eq!(format_elapsed(Duration::from_secs(75)), "1m15s");
        assert_eq!(format_elapsed(Duration::from_secs(600)), "10m00s");
    }

    #[test]
    fn cache_percent_rounds_and_skips_empty_usage() {
        assert_eq!(cache_percent(&Usage::default()), None);
        let usage = Usage {
            prompt_cache_hit_tokens: 8200,
            prompt_cache_miss_tokens: 1800,
            ..Usage::default()
        };
        assert_eq!(cache_percent(&usage), Some(82));
    }

    #[test]
    fn unknown_status_renders_as_running() {
        assert_eq!(normalize_render_status("nope"), STATUS_RUNNING);
        assert_eq!(normalize_render_status(""), STATUS_RUNNING);
        assert_eq!(normalize_render_status(" queued "), STATUS_QUEUED);
    }

    #[test]
    fn one_line_collapses_whitespace() {
        assert_eq!(one_line(" a\n b\t c "), "a b c");
    }
}
