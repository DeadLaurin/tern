//! Renderer golden tests ported from `internal/subagent/render.go`'s testdata.

mod common;

use std::time::Duration;

use tern_provider::Usage;
use tern_subagent::{
    AGENT_EXPLORE, AgentView, STATUS_CANCELLED, STATUS_DONE, STATUS_FAILED, STATUS_LIMIT_REACHED,
    STATUS_QUEUED, STATUS_RUNNING, STATUS_WAITING_APPROVAL, StepView, no_color, render,
    render_agent, render_group,
};

fn sample_views() -> Vec<(&'static str, AgentView)> {
    let base = AgentView {
        id: "agent-1".to_string(),
        agent_type: AGENT_EXPLORE.to_string(),
        description: "Find where auth tokens are validated".to_string(),
        step: 3,
        usage: Usage {
            prompt_cache_hit_tokens: 8200,
            prompt_cache_miss_tokens: 1800,
            completion_tokens: 400,
            total_tokens: 10_400,
            prompt_tokens: 10_000,
            ..Usage::default()
        },
        cost_usd: 0.002,
        elapsed: Duration::from_secs(12),
        steps: vec![
            StepView::new("grep", "\"validateToken\"", STATUS_DONE),
            StepView::new("read", "internal/auth/token.go", STATUS_DONE),
            StepView::new("read", "internal/auth/middleware.go", STATUS_RUNNING),
        ],
        ..AgentView::default()
    };

    let mut views = Vec::new();
    for status in [
        STATUS_QUEUED,
        STATUS_RUNNING,
        STATUS_WAITING_APPROVAL,
        STATUS_DONE,
        STATUS_FAILED,
        STATUS_CANCELLED,
        STATUS_LIMIT_REACHED,
    ] {
        let mut view = base.clone();
        view.status = status.to_string();
        view.summary = "Partial findings".to_string();
        view.error = "boom".to_string();
        if status == STATUS_QUEUED {
            view.step = 0;
            view.steps = Vec::new();
            view.usage = Usage::default();
            view.cost_usd = 0.0;
            view.elapsed = Duration::ZERO;
        }
        if status == STATUS_WAITING_APPROVAL {
            view.current_tool = "bash".to_string();
        }
        views.push((status, view));
    }
    views
}

fn check_golden(name: &str, got: &str) {
    let path = format!("{}/testdata/{name}", env!("CARGO_MANIFEST_DIR"));
    let want =
        std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("read golden {path}: {err}"));
    let want = want.trim_end_matches('\n');
    assert_eq!(
        got, want,
        "golden mismatch for {name}\n--- got ---\n{got}\n--- want ---\n{want}"
    );
}

#[test]
fn expanded_blocks_match_goldens() {
    for (status, view) in sample_views() {
        let got = render_agent(&view, true);
        check_golden(&format!("render_{status}.golden"), &got);
    }
}

#[test]
fn collapsed_block_matches_golden() {
    let views = sample_views();
    let done = views
        .iter()
        .find(|(status, _)| *status == STATUS_DONE)
        .map(|(_, view)| view)
        .unwrap();
    check_golden("render_collapsed.golden", &render_agent(done, false));
}

#[test]
fn group_matches_golden() {
    let views = sample_views();
    let running = views
        .iter()
        .find(|(status, _)| *status == STATUS_RUNNING)
        .map(|(_, view)| view.clone())
        .unwrap();
    let done = views
        .iter()
        .find(|(status, _)| *status == STATUS_DONE)
        .map(|(_, view)| view.clone())
        .unwrap();
    check_golden(
        "render_group.golden",
        &render_group(&[running, done], false),
    );
}

#[test]
fn render_picks_detail_based_on_status() {
    let views = sample_views();
    let done = views
        .iter()
        .find(|(status, _)| *status == STATUS_DONE)
        .map(|(_, view)| view)
        .unwrap();
    let failed = views
        .iter()
        .find(|(status, _)| *status == STATUS_FAILED)
        .map(|(_, view)| view)
        .unwrap();
    // Successful agents collapse to a single line; failures keep the detail.
    assert_eq!(render(done).lines().count(), 1);
    assert!(render(failed).lines().count() > 1);
}

#[test]
fn no_color_tracks_the_environment() {
    assert_eq!(no_color(), std::env::var_os("NO_COLOR").is_some());
}

#[test]
fn long_headers_keep_at_least_two_spaces_of_padding() {
    let view = AgentView {
        agent_type: "x".repeat(60),
        description: "y".repeat(60),
        status: STATUS_FAILED.to_string(),
        ..AgentView::default()
    };
    let first_line = render_agent(&view, true)
        .lines()
        .next()
        .unwrap()
        .to_string();
    assert!(first_line.contains("  "), "{first_line}");
    assert!(first_line.trim_end().ends_with("✗ failed"), "{first_line}");
}
