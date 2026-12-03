//! Headless integration tests for the public `tern-tui` API.
//!
//! These drive [`App`] exactly like the `crossterm` event loop does and assert
//! on a real `ratatui` [`TestBackend`](ratatui::backend::TestBackend) cell grid.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tern_tui::{App, AppMsg, ApprovalDecision, TuiOptions, commands};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn screen(app: &mut App, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn welcome_and_status_bar_render() {
    let mut app = App::new(TuiOptions::default().with_version("9.9.9"));
    app.handle_msg(AppMsg::RepoSummary(
        "indexed 42 files · 3ms · .gitignore respected".into(),
    ));
    let text = screen(&mut app, 100, 28);
    assert!(text.contains("tern 9.9.9"));
    assert!(text.contains("indexed 42 files · 3ms · .gitignore respected"));
    assert!(text.contains("Ask tern anything"));
    assert!(text.contains("^B panel"));
    assert_eq!(app.layout.status.height, 1);
}

#[test]
fn slash_help_and_model_switch_through_the_editor() {
    let mut app = App::new(TuiOptions::default());
    for ch in "/help".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    app.handle_key(key(KeyCode::Enter));
    assert!(screen(&mut app, 100, 30).contains("Commands"));
    app.handle_key(key(KeyCode::Esc));

    app.editor.set_value("/model test-model");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.config.model, "test-model");
}

#[test]
fn ctrl_y_toggles_yolo_and_shift_tab_cycles_effort() {
    let mut app = App::new(TuiOptions::default());
    app.handle_key(ctrl('y'));
    assert_eq!(app.config.permission_mode, "yolo");
    app.handle_key(ctrl('y'));
    assert_eq!(app.config.permission_mode, "ask");

    let before = app.config.reasoning_effort.clone();
    app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE));
    assert_ne!(app.config.reasoning_effort, before);
}

#[test]
fn approval_requests_are_rendered_and_answered() {
    let mut app = App::new(TuiOptions::default());
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.handle_msg(AppMsg::Approval {
        request: tern_agent::ApprovalRequest {
            tool_name: "bash".into(),
            reason: "runs a mutating command".into(),
            command: Some("rm -rf build".into()),
            ..tern_agent::ApprovalRequest::default()
        },
        responder: Some(tx),
    });
    let text = screen(&mut app, 100, 30);
    assert!(text.contains("Approval required"));
    assert!(text.contains("rm -rf build"));
    app.handle_key(key(KeyCode::Char('y')));
    assert_eq!(rx.try_recv().unwrap(), ApprovalDecision::Allow);
    assert!(app.approval.is_none());
}

#[test]
fn command_registry_and_parser_are_public() {
    assert!(commands::find_spec("model").is_some());
    assert_eq!(
        commands::parse("/effort max", &[]).unwrap(),
        tern_tui::Parsed::Builtin(tern_tui::Command::Effort("max".into()))
    );
    assert!(
        commands::complete("/th")
            .iter()
            .any(|spec| spec.name == "theme")
    );
}

#[test]
fn tiny_terminals_never_panic() {
    let mut app = App::new(TuiOptions::default());
    for (width, height) in [(1u16, 1u16), (8, 4), (24, 8), (300, 80)] {
        let _ = screen(&mut app, width, height);
    }
}

#[test]
fn gh_and_cf_commands_and_sidebar_status_render() {
    use tern_integrations::cloudflare::CloudflareStatus;
    use tern_integrations::github::{GitHubStatus, PullRequestInfo};

    let mut app = App::new(TuiOptions::default());

    // Command dispatch is observable even before the async fetch lands.
    app.handle_slash("/gh prs");
    assert!(app.status.contains("pull requests"), "{}", app.status);
    app.handle_slash("/cf status");
    assert!(app.status.contains("Cloudflare status"), "{}", app.status);
    app.handle_slash("/cf deploy");
    assert!(app.status.contains("Deploying"), "{}", app.status);

    app.handle_msg(AppMsg::GitHub(Box::new(GitHubStatus {
        available: true,
        gh_installed: true,
        repo: "acme/tern".into(),
        pr: Some(PullRequestInfo {
            number: 7,
            title: "Wire the sidebar".into(),
            state: "OPEN".into(),
            checks_state: "passing".into(),
            ..PullRequestInfo::default()
        }),
        ..GitHubStatus::default()
    })));
    app.handle_msg(AppMsg::Cloudflare(Box::new(CloudflareStatus {
        detected: true,
        kind: "pages".into(),
        project_name: "tern-site".into(),
        config_file: "wrangler.toml".into(),
        ..CloudflareStatus::default()
    })));

    let text = screen(&mut app, 140, 40);
    assert!(text.contains("GH PR #7 · passing"), "{text}");
    assert!(text.contains("CF pages · tern-site"), "{text}");
}

#[test]
fn balance_is_rendered_in_the_sidebar() {
    use tern_provider::{BalanceInfo, CurrencyBalance};

    let mut app = App::new(TuiOptions::default());
    app.handle_msg(AppMsg::Balance {
        info: Some(BalanceInfo {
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
        }),
        error: None,
        announce: true,
    });
    let text = screen(&mut app, 140, 40);
    assert!(text.contains("Bal ¥12.09 CNY · $0.02 USD left"), "{text}");
    assert!(
        app.entries.iter().any(|entry| entry
            .text
            .contains("Balance (deepseek): ¥12.09 CNY · $0.02 USD left")),
        "{:#?}",
        app.entries
    );
}
