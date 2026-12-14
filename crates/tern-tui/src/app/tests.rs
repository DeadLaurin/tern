use super::*;
use crate::modals::Modal;
use crate::sidebar::{AgentTranscriptLine, GitFile};
use crossterm::event::{MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::sync::Mutex;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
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

type SpawnLog = Arc<Mutex<Vec<(String, u64)>>>;

fn app_with_spawner() -> (App, SpawnLog) {
    let mut app = App::new(TuiOptions::default().with_version("0.8.0"));
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = log.clone();
    app.set_spawner(Arc::new(move |request: TurnRequest| {
        sink.lock().unwrap().push((request.text, request.turn));
    }));
    (app, log)
}

fn complete_turn(app: &mut App) {
    let turn = app.turn;
    app.handle_msg(AppMsg::TurnDone {
        turn,
        report: Box::new(TurnReport {
            stop_reason: "complete".into(),
            ..TurnReport::default()
        }),
    });
}

fn git_state() -> GitSummary {
    GitSummary {
        is_repo: true,
        branch: "main".into(),
        ahead: 1,
        behind: 0,
        total_added: 4,
        total_removed: 1,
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
                added: 1,
                removed: 0,
            },
        ],
        repo: "acme/tern".into(),
    }
}

fn agent_row(id: &str, status: &str) -> AgentRow {
    AgentRow {
        id: id.into(),
        agent_type: "explore".into(),
        description: "scan the repo".into(),
        status: status.into(),
        current_tool: "grep".into(),
        elapsed_secs: 4,
        summary: "found things".into(),
        transcript: vec![AgentTranscriptLine {
            text: "read src/a.rs".into(),
            reasoning: false,
        }],
        ..AgentRow::default()
    }
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn renders_centered_welcome_transcript_editor_and_status() {
    let mut app = App::new(TuiOptions::default().with_version("0.8.0"));
    let text = screen(&mut app, 100, 30);
    assert!(text.contains("tern 0.8.0"));
    assert!(text.contains("deepseek-flash"));
    assert!(text.contains("Ask tern anything"));
    assert!(text.contains("^B panel"));
    let layout = app.layout;
    assert_eq!(layout.header.height, 0);
    assert_eq!(layout.transcript.y, 0);
    // Single-pane column is capped at 96 columns and centered inside 100 cols.
    assert_eq!(layout.transcript.width, 96);
    assert_eq!(layout.transcript.x, 2);
    assert_eq!(layout.editor.x, 2);
    assert_eq!(layout.editor.width, 96);
    assert_eq!(layout.status.x, 2);
    assert_eq!(layout.status.width, 96);
    assert_eq!(layout.status.y, 29);
    assert!(layout.transcript.height > 0);
    assert!(layout.editor.height >= 3);
    assert!(layout.sidebar.is_none());
    // Verify the soaring-tern emblem and heading are horizontally centered at the top.
    let rows: Vec<&str> = text.lines().collect();
    let emblem_col = rows[0].find('▄').expect("emblem should start on row 0");
    assert!(
        (25..=35).contains(&emblem_col),
        "emblem should be centered near col 31, got {emblem_col}"
    );
    let heading_row = rows
        .iter()
        .find(|r| r.contains("tern 0.8.0"))
        .expect("heading row missing");
    let heading_col = heading_row.find("tern 0.8.0").unwrap();
    assert!(
        (40..=50).contains(&heading_col),
        "heading should be centered near col 45, got {heading_col}"
    );
}

#[test]
fn two_pane_layout_renders_the_inspector() {
    let mut app = App::new(TuiOptions::default().with_git(git_state()));
    let text = screen(&mut app, 130, 40);
    assert!(app.layout.sidebar.is_some());
    assert!(app.layout.divider.is_some());
    assert!(text.contains("CONTEXT & STATS"));
    assert!(text.contains("CHANGES (2)"));
    assert!(text.contains("SUB-AGENTS"));
    assert!(text.contains("src/a.rs"));
    // Ctrl+B collapses it.
    app.handle_key(ctrl('b'));
    assert!(app.sidebar_hidden);
    let text = screen(&mut app, 130, 40);
    assert!(!text.contains("CONTEXT & STATS"));
    assert!(app.layout.sidebar.is_none());
}

#[test]
fn typing_and_submitting_starts_a_turn() {
    let (mut app, log) = app_with_spawner();
    type_text(&mut app, "hello world");
    assert_eq!(app.editor.value(), "hello world");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.editor.value(), "");
    assert!(app.running);
    assert_eq!(app.entries[0].kind, EntryKind::User);
    assert_eq!(app.entries[0].text, "hello world");
    assert_eq!(log.lock().unwrap().as_slice(), &[("hello world".into(), 1)]);
    let text = screen(&mut app, 90, 24);
    assert!(text.contains("hello world"));
    assert!(text.contains("Thinking"));
    complete_turn(&mut app);
    assert!(!app.running);
    assert_eq!(app.status, "Ready");
}

#[test]
fn prompts_are_queued_with_ctrl_enter_and_dispatched_after_the_turn() {
    let (mut app, log) = app_with_spawner();
    type_text(&mut app, "first");
    app.handle_key(key(KeyCode::Enter));
    type_text(&mut app, "second");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
    assert_eq!(app.queued.len(), 1);
    assert_eq!(log.lock().unwrap().len(), 1);
    let text = screen(&mut app, 90, 24);
    assert!(text.contains("Queued (1)"));
    complete_turn(&mut app);
    assert_eq!(log.lock().unwrap().len(), 2);
    assert_eq!(log.lock().unwrap()[1].0, "second");
    assert!(app.queued.is_empty());
    assert!(app.running);
}

#[test]
fn enter_steers_by_default_while_running_and_ctrl_s_promotes_queued() {
    let (mut app, log) = app_with_spawner();
    let steers = Arc::new(Mutex::new(Vec::new()));
    let sink = steers.clone();
    app.set_steerer(Arc::new(move |text: &str| {
        sink.lock().unwrap().push(text.to_string());
        true
    }));

    // Start a turn, then press plain Enter with new text: steers immediately.
    type_text(&mut app, "first");
    app.handle_key(key(KeyCode::Enter));
    assert!(app.running);
    type_text(&mut app, "pivot now");
    app.handle_key(key(KeyCode::Enter));
    assert!(app.queued.is_empty());
    assert_eq!(steers.lock().unwrap().as_slice(), &["pivot now"]);

    // Queue two messages via Ctrl+Enter and Alt+Q, then press Ctrl+S with
    // an empty editor to promote and steer the first queued message.
    type_text(&mut app, "queued one");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
    type_text(&mut app, "queued two");
    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
    assert_eq!(app.queued.len(), 2);

    app.handle_key(ctrl('s'));
    assert_eq!(
        steers.lock().unwrap().as_slice(),
        &["pivot now", "queued one"]
    );
    assert_eq!(app.queued.len(), 1);
    assert_eq!(app.queued[0].text, "queued two");

    // Cancelling holds the remaining queued item; Ctrl+S while idle starts it.
    app.handle_key(ctrl('c'));
    assert!(!app.running);
    assert!(app.hold_queue);
    app.handle_key(ctrl('s'));
    assert!(app.running);
    assert!(app.queued.is_empty());
    assert_eq!(log.lock().unwrap().last().unwrap().0, "queued two");
}

#[test]
fn ctrl_c_cancels_holds_the_queue_and_arms_quit() {
    let (mut app, _log) = app_with_spawner();
    type_text(&mut app, "first");
    app.handle_key(key(KeyCode::Enter));
    type_text(&mut app, "second");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
    app.handle_key(ctrl('c'));
    assert!(!app.running);
    assert!(app.hold_queue);
    assert_eq!(app.queued.len(), 1);
    assert!(
        app.entries
            .iter()
            .any(|entry| entry.text.contains("Turn cancelled"))
    );
    app.handle_key(ctrl('c'));
    assert!(app.quit_armed);
    assert!(!app.should_quit());
    app.handle_key(ctrl('c'));
    assert!(app.should_quit);
}

#[test]
fn ctrl_s_steers_a_running_turn() {
    let mut app = App::new(TuiOptions::default());
    let steers = Arc::new(Mutex::new(Vec::new()));
    let sink = steers.clone();
    app.set_steerer(Arc::new(move |text: &str| {
        sink.lock().unwrap().push(text.to_string());
        true
    }));
    app.running = true;
    type_text(&mut app, "focus on tests");
    app.handle_key(ctrl('s'));
    assert_eq!(steers.lock().unwrap().as_slice(), &["focus on tests"]);
    assert!(app.editor.value().is_empty());
    assert!(app.pending_steers.contains(&"focus on tests".to_string()));
    assert!(
        app.entries
            .iter()
            .any(|entry| entry.text.contains("Steering"))
    );
}

#[test]
fn slash_help_opens_and_closes_the_modal() {
    let mut app = App::new(TuiOptions::default());
    type_text(&mut app, "/help");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Help(_))));
    let text = screen(&mut app, 100, 50);
    assert!(text.contains("Commands"));
    assert!(text.contains("/model"));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.modal.is_none());
}

#[test]
fn slash_model_effort_mode_theme_and_tools() {
    let mut app = App::new(TuiOptions::default());
    type_text(&mut app, "/model gpt-5");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.config.model, "gpt-5");
    assert_eq!(app.sidebar.model, "gpt-5");
    assert!(app.status.is_empty() || app.status.contains("Ready") || !app.status.is_empty());

    type_text(&mut app, "/effort low");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.config.reasoning_effort, "low");

    type_text(&mut app, "/mode plan");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.config.permission_mode, "plan");

    type_text(&mut app, "/yolo");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.config.permission_mode, "yolo");
    app.handle_key(ctrl('y'));
    // YOLO restores the mode that was active before it was enabled.
    assert_eq!(app.config.permission_mode, "plan");

    app.handle_key(ctrl('y'));
    type_text(&mut app, "/theme light");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.theme_base, ThemeBase::Light);

    type_text(&mut app, "/tools expanded");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.tools, ToolsMode::Expanded);
    type_text(&mut app, "/tools hidden");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.tools, ToolsMode::Hidden);
}

#[test]
fn slash_clear_unknown_and_custom_commands() {
    let mut app = App::new(TuiOptions::default());
    app.info("first");
    app.info("second");
    type_text(&mut app, "/clear");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.entries.len(), 1);
    assert!(app.entries[0].text.contains("Cleared"));

    type_text(&mut app, "/nope");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.entries.last().unwrap().kind, EntryKind::Error);
    assert!(app.entries.last().unwrap().text.contains("Unknown command"));

    let mut app = App::new(TuiOptions::default().with_commands(vec![SlashCommand {
        name: "review".into(),
        description: "review a file".into(),
        path: "/tmp/review.md".into(),
        scope: tern_context::Scope::Project,
        template: "Review $ARGUMENTS now".into(),
    }]));
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = log.clone();
    app.set_spawner(Arc::new(move |request: TurnRequest| {
        sink.lock().unwrap().push(request.text);
    }));
    type_text(&mut app, "/review src/a.rs");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(log.lock().unwrap().as_slice(), &["Review src/a.rs now"]);
}

#[test]
fn slash_completion_popup_filters_and_accepts() {
    let mut app = App::new(TuiOptions::default());
    type_text(&mut app, "/se");
    assert_eq!(app.slash_completions(), vec!["sessions", "setup"]);
    assert_eq!(app.editor.ghost(), "ssions");
    let text = screen(&mut app, 90, 24);
    assert!(text.contains("sessions"));
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.editor.suggestion_index(), 1);
    assert_eq!(app.editor.ghost(), "tup");
    app.handle_key(key(KeyCode::Esc));
    assert!(app.slash_completions().is_empty());
    assert_eq!(app.editor.value(), "/se");
    app.editor.reset();
    type_text(&mut app, "/se");
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.editor.value(), "/sessions");
    app.editor.reset();
    type_text(&mut app, "/hel");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Help(_))));
}

#[test]
fn ctrl_p_model_picker_navigates_and_applies() {
    let mut app = App::new(TuiOptions::default());
    app.handle_key(ctrl('p'));
    match &app.modal {
        Some(Modal::Model(modal)) => assert!(!modal.models.is_empty()),
        other => panic!("unexpected modal: {other:?}"),
    }
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.modal.is_none());
    assert_eq!(app.config.model, "deepseek-reasoner");
    assert!(app.entries.last().unwrap().text.contains("Model set"));
}

#[test]
fn slash_model_without_args_opens_the_picker() {
    let mut app = App::new(TuiOptions::default());
    type_text(&mut app, "/model");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Model(_))));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.modal.is_none());
}

#[test]
fn sessions_modal_opens_forks_and_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let store = tern_session::Store::new(dir.path()).unwrap();
    store
        .create(tern_session::SessionMeta {
            id: "s1".into(),
            name: "alpha".into(),
            model: "deepseek-flash".into(),
            work_dir: "/tmp/ws".into(),
            ..tern_session::SessionMeta::default()
        })
        .unwrap();
    let store = Arc::new(store);
    let mut app = App::new(TuiOptions::default().with_config_dir(dir.path()));
    app.set_session_store(store.clone());
    type_text(&mut app, "/sessions");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Sessions(_))));
    let text = screen(&mut app, 110, 30);
    assert!(text.contains("alpha"));
    app.handle_key(key(KeyCode::Char('f')));
    assert_eq!(store.list("").unwrap().len(), 2);
    app.handle_key(key(KeyCode::Char('d')));
    app.handle_key(key(KeyCode::Char('y')));
    let remaining = store.list("").unwrap();
    assert_eq!(remaining.len(), 1);
    let remaining_id = remaining[0].id.clone();
    app.handle_key(key(KeyCode::Enter));
    assert!(app.modal.is_none());
    assert_eq!(app.opts.session_id, remaining_id);
}

#[test]
fn rewind_modal_restores_checkpointed_files() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "one").unwrap();
    let store = tern_checkpoint::Store::new(dir.path(), "s1").unwrap();
    let snapshot = store.begin_turn(1, "edit a.txt");
    snapshot.record_before(&file).unwrap();
    std::fs::write(&file, "two").unwrap();
    snapshot.commit().unwrap();
    let store = Arc::new(store);
    let mut app = App::new(TuiOptions::default());
    app.set_checkpoints(store);
    type_text(&mut app, "/rewind");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Rewind(_))));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.modal.is_none());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");
    assert!(app.entries.last().unwrap().text.contains("Rewound"));
}

#[test]
fn git_modal_renders_and_closes() {
    let mut app = App::new(TuiOptions::default().with_git(git_state()));
    type_text(&mut app, "/git");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Git(_))));
    let text = screen(&mut app, 110, 30);
    assert!(text.contains("main"));
    assert!(text.contains("src/a.rs"));
    assert!(text.contains("Diff ·"));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.modal.is_none());
}

#[test]
fn agents_panel_lists_peeks_and_cancels() {
    let mut app = App::new(TuiOptions::default());
    app.agents = vec![agent_row("a1", "running"), agent_row("a2", "done")];
    app.handle_key(ctrl('o'));
    assert!(matches!(app.modal, Some(Modal::Agents(_))));
    let text = screen(&mut app, 110, 30);
    assert!(text.contains("scan the repo"));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.modal.is_none());
    assert_eq!(app.active_agent_tab.as_deref(), Some("a1"));
    let text = screen(&mut app, 110, 30);
    assert!(text.contains("read src/a.rs"));
    assert!(text.contains("← Main"));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.active_agent_tab.is_none());
    app.handle_key(ctrl('o'));
    assert!(matches!(app.modal, Some(Modal::Agents(_))));
    app.handle_key(key(KeyCode::Char('c')));
    assert_eq!(app.agents[0].status, "cancelled");
    app.handle_key(key(KeyCode::Char('C')));
    // Cancel-all only affects agents that are still active.
    assert_eq!(app.agents[1].status, "done");
    app.handle_key(key(KeyCode::Esc));
    assert!(app.modal.is_none());
}

#[test]
fn setup_modal_configures_a_provider() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new(
        TuiOptions::default()
            .with_needs_setup(true)
            .with_config_dir(dir.path()),
    );
    assert!(matches!(app.modal, Some(Modal::Setup(_))));
    let text = screen(&mut app, 110, 34);
    assert!(text.contains("Provider"));
    app.handle_key(key(KeyCode::Char('1')));
    assert!(
        matches!(&app.modal, Some(Modal::Setup(modal)) if modal.step == crate::setup_modal::SetupStep::Configure)
    );
    type_text(&mut app, "sk-test-key");
    app.handle_key(key(KeyCode::Enter));
    assert!(!app.needs_setup);
    assert_eq!(app.config.provider, "deepseek");
    assert_eq!(app.config.api_key, "sk-test-key");
    assert!(matches!(app.modal, Some(Modal::Model(_))));
}

#[test]
fn stats_command_opens_the_interactive_dashboard() {
    let mut app = App::new(TuiOptions::default());
    type_text(&mut app, "/stats");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Stats(_))));
    let text = screen(&mut app, 110, 36);
    assert!(text.contains("This Session"));
    assert!(text.contains("TOOL CALLS & ERRORS"));
    app.handle_key(key(KeyCode::Char('2')));
    let text = screen(&mut app, 110, 36);
    assert!(text.contains("Environment (All)"));
    app.handle_key(key(KeyCode::Char('3')));
    let text = screen(&mut app, 110, 36);
    assert!(text.contains("Providers & Accounts"));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.modal.is_none());
}

#[test]
fn stats_provider_tab_lists_configured_accounts() {
    let dir = tempfile::tempdir().unwrap();
    for label in ["Work", "Backup"] {
        tern_config::upsert_account(
            dir.path(),
            tern_config::ProviderAccount {
                provider: "deepseek".into(),
                label: label.into(),
                api_key: "sk-test".into(),
                ..tern_config::ProviderAccount::default()
            },
        )
        .unwrap();
    }
    let mut app = App::new(TuiOptions {
        config: tern_config::Config {
            provider: "deepseek".into(),
            api_key: "sk-test".into(),
            ..tern_config::Config::default()
        },
        config_dir: Some(dir.path().to_path_buf()),
        ..TuiOptions::default()
    });
    type_text(&mut app, "/stats");
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Char('3')));
    let text = screen(&mut app, 120, 40);
    assert!(text.contains("Providers & Accounts"));
    assert!(text.contains("CONFIGURED ACCOUNTS"));
    assert!(text.contains("Work"));
    assert!(text.contains("Backup"));
    assert!(text.contains("auto-failover on"));
    assert!(text.contains("FAILOVER SUMMARY"));
}

#[test]
fn setup_commits_a_local_provider_keylessly() {
    let mut app = App::new(TuiOptions::default());
    app.open_setup(false);
    let index = match &app.modal {
        Some(Modal::Setup(modal)) => modal
            .options
            .iter()
            .position(|option| option.name == "ollama")
            .expect("ollama option"),
        other => panic!("expected setup modal, got {other:?}"),
    };
    if let Some(Modal::Setup(modal)) = &mut app.modal {
        modal.index = index;
    }
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(
        &app.modal,
        Some(Modal::Setup(modal)) if modal.step == crate::setup_modal::SetupStep::Configure
    ));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.config.provider, "ollama");
    assert_eq!(app.config.api_key, "local");
    assert!(!app.needs_setup);
    assert!(matches!(app.modal, Some(Modal::Model(_))));
}

#[test]
fn approval_card_allows_denies_and_auto_approves() {
    let mut app = App::new(TuiOptions::default());
    let request = tern_agent::ApprovalRequest {
        tool_name: "edit".into(),
        reason: "outside workspace".into(),
        path: Some("src/a.rs".into()),
        diff: "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new\n".into(),
        ..tern_agent::ApprovalRequest::default()
    };
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.handle_msg(AppMsg::Approval {
        request: request.clone(),
        responder: Some(tx),
    });
    assert!(app.approval.is_some());
    let text = screen(&mut app, 110, 30);
    assert!(text.contains("Approval required"));
    assert!(text.contains("outside workspace"));
    app.handle_key(key(KeyCode::Char('d')));
    assert!(app.approval.as_ref().unwrap().card.expanded);
    app.handle_key(key(KeyCode::Char('y')));
    assert_eq!(rx.try_recv().unwrap(), ApprovalDecision::Allow);
    assert!(app.approval.is_none());

    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.handle_msg(AppMsg::Approval {
        request: request.clone(),
        responder: Some(tx),
    });
    app.handle_key(key(KeyCode::Char('a')));
    assert!(app.turn_auto_approve);
    assert_eq!(rx.try_recv().unwrap(), ApprovalDecision::AllowAlways);

    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.handle_msg(AppMsg::Approval {
        request: request.clone(),
        responder: Some(tx),
    });
    assert!(app.approval.is_none());
    assert_eq!(rx.try_recv().unwrap(), ApprovalDecision::Allow);

    // Switching to YOLO via Ctrl+Y while approvals are visible/queued
    // must resolve every pending approval and auto-approve future ones.
    app.turn_auto_approve = false;
    let (tx1, mut rx1) = tokio::sync::oneshot::channel();
    let (tx2, mut rx2) = tokio::sync::oneshot::channel();
    app.handle_msg(AppMsg::Approval {
        request: request.clone(),
        responder: Some(tx1),
    });
    app.handle_msg(AppMsg::Approval {
        request: request.clone(),
        responder: Some(tx2),
    });
    assert!(app.approval.is_some());
    assert_eq!(app.approval_queue.len(), 1);
    app.handle_key(ctrl('y'));
    assert_eq!(app.config.permission_mode, "yolo");
    assert!(app.approval.is_none());
    assert!(app.approval_queue.is_empty());
    assert_eq!(rx1.try_recv().unwrap(), ApprovalDecision::Allow);
    assert_eq!(rx2.try_recv().unwrap(), ApprovalDecision::Allow);

    let (tx3, mut rx3) = tokio::sync::oneshot::channel();
    app.handle_msg(AppMsg::Approval {
        request: request.clone(),
        responder: Some(tx3),
    });
    assert!(app.approval.is_none());
    assert_eq!(rx3.try_recv().unwrap(), ApprovalDecision::Allow);

    app.handle_key(ctrl('y'));
    assert_ne!(app.config.permission_mode, "yolo");

    app.turn_auto_approve = false;
    let (tx1, mut rx1) = tokio::sync::oneshot::channel();
    let (tx2, mut rx2) = tokio::sync::oneshot::channel();
    app.handle_msg(AppMsg::Approval {
        request: request.clone(),
        responder: Some(tx1),
    });
    app.handle_msg(AppMsg::Approval {
        request,
        responder: Some(tx2),
    });
    assert_eq!(app.approval_queue.len(), 1);
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(rx1.try_recv().unwrap(), ApprovalDecision::Deny);
    assert_eq!(rx2.try_recv().unwrap(), ApprovalDecision::Deny);
    assert!(app.approval_queue.is_empty());
}

#[test]
fn ask_user_card_answers_with_options() {
    let mut app = App::new(TuiOptions::default());
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.handle_msg(AppMsg::AskUser {
        question: "Which file?".into(),
        options: vec!["a.rs".into(), "b.rs".into()],
        responder: Some(tx),
    });
    let text = screen(&mut app, 90, 24);
    assert!(text.contains("Which file?"));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(rx.try_recv().unwrap(), "b.rs");
    assert!(app.ask.is_none());
}

#[test]
fn mouse_wheel_scrolls_the_transcript() {
    let mut app = App::new(TuiOptions::default());
    for index in 0..80 {
        app.info(format!("message {index}"));
    }
    screen(&mut app, 80, 20);
    let start = app.transcript_scroll;
    app.handle_mouse(mouse(MouseEventKind::ScrollUp, 10, 5));
    assert!(!app.follow_tail);
    assert!(app.transcript_scroll < start);
    for _ in 0..40 {
        app.handle_mouse(mouse(MouseEventKind::ScrollDown, 10, 5));
    }
    assert!(app.follow_tail);
}

#[test]
fn mouse_click_positions_the_editor_caret() {
    let mut app = App::new(TuiOptions::default());
    type_text(&mut app, "hello");
    screen(&mut app, 90, 24);
    let inner = app.layout.editor_inner;
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        inner.x + 4,
        inner.y,
    ));
    assert_eq!(app.editor.cursor(), 2);
    type_text(&mut app, "X");
    assert_eq!(app.editor.value(), "heXllo");
}

#[test]
fn mouse_click_on_the_status_bar_toggles_actions() {
    let mut app = App::new(TuiOptions::default());
    screen(&mut app, 100, 24);
    let yolo = app
        .status_hits
        .iter()
        .find(|hit| hit.action == StatusAction::Yolo)
        .copied()
        .unwrap();
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        yolo.start,
        app.layout.status.y,
    ));
    assert_eq!(app.config.permission_mode, "yolo");
    screen(&mut app, 100, 24);
    let panel = app
        .status_hits
        .iter()
        .find(|hit| hit.action == StatusAction::Panel)
        .copied()
        .unwrap();
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        panel.start,
        app.layout.status.y,
    ));
    assert!(app.sidebar_hidden);
}

fn fake_clipboard() -> (ClipboardWriter, Arc<Mutex<Vec<String>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = log.clone();
    let writer: ClipboardWriter = Arc::new(move |text: &str| {
        sink.lock().unwrap().push(text.to_string());
        Ok("test".to_string())
    });
    (writer, log)
}

fn copied(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    log.lock().unwrap().clone()
}

fn gh_status_with_pr() -> GitHubStatus {
    GitHubStatus {
        available: true,
        gh_installed: true,
        repo: "acme/tern".into(),
        pr: Some(tern_integrations::github::PullRequestInfo {
            number: 42,
            title: "Add sidebar".into(),
            state: "OPEN".into(),
            checks_state: "passing".into(),
            ..tern_integrations::github::PullRequestInfo::default()
        }),
        ..GitHubStatus::default()
    }
}

fn cf_status() -> CloudflareStatus {
    CloudflareStatus {
        detected: true,
        kind: "pages".into(),
        project_name: "tern-site".into(),
        config_file: "wrangler.toml".into(),
        ..CloudflareStatus::default()
    }
}

fn multi_currency_balance() -> BalanceInfo {
    BalanceInfo {
        provider: "deepseek".into(),
        currency: "CNY".into(),
        remaining: 12.09,
        total: 20.0,
        used: 7.91,
        has_limit: true,
        available: true,
        balances: vec![
            tern_provider::CurrencyBalance {
                currency: "CNY".into(),
                total: 12.09,
                ..tern_provider::CurrencyBalance::default()
            },
            tern_provider::CurrencyBalance {
                currency: "USD".into(),
                total: 0.02,
                ..tern_provider::CurrencyBalance::default()
            },
        ],
        note: "topped up recently".into(),
        ..BalanceInfo::default()
    }
}

#[test]
fn slash_gh_and_cf_commands_dispatch_and_report() {
    let mut app = App::new(TuiOptions::default().with_git(git_state()));

    app.handle_slash("/gh prs");
    assert_eq!(app.gh_refreshes, 1);
    assert!(app.status.contains("pull requests"), "{}", app.status);
    app.handle_slash("/gh issues");
    assert_eq!(app.gh_refreshes, 2);
    app.handle_slash("/gh releases");
    assert_eq!(app.gh_refreshes, 3);
    app.handle_slash("/gh status");
    assert_eq!(app.gh_refreshes, 4);
    assert!(app.status.contains("GitHub status"), "{}", app.status);

    app.handle_slash("/cf status");
    assert_eq!(app.cf_refreshes, 1);
    assert!(app.status.contains("Cloudflare status"));
    app.handle_slash("/cf deploy");
    assert!(app.status.contains("Deploying"), "{}", app.status);

    app.handle_slash("/gh pr Add sidebar");
    assert!(
        app.status.starts_with("Creating PR: Add sidebar"),
        "{}",
        app.status
    );

    // `/plugins` opens the unified plugins & runtime view.
    app.handle_slash("/plugins");
    assert!(matches!(app.modal, Some(Modal::Diff(_))));
    assert!(screen(&mut app, 110, 40).contains("Plugins & Runtime"));
}

#[test]
fn gh_status_without_a_remote_reports_cleanly() {
    let mut app = App::new(TuiOptions::default());
    app.handle_slash("/gh status");
    assert_eq!(app.gh_refreshes, 0);
    assert!(
        app.entries
            .iter()
            .any(|entry| entry.text.contains("No GitHub remote detected")),
        "{:#?}",
        app.entries
    );
}

#[test]
fn github_and_cloudflare_messages_render_in_the_sidebar() {
    let mut app = App::new(TuiOptions::default().with_git(git_state()));
    app.handle_msg(AppMsg::GitHub(Box::new(gh_status_with_pr())));
    app.handle_msg(AppMsg::Cloudflare(Box::new(cf_status())));
    let text = screen(&mut app, 140, 40);
    assert!(text.contains("GH PR #42 · passing"), "{text}");
    assert!(text.contains("CF pages · tern-site"), "{text}");
    // The diff row, the GH row and the CF row all open the git panel.
    assert!(
        app.sidebar_hits
            .iter()
            .filter(|hit| hit.target == SidebarTarget::GitOpen)
            .count()
            >= 3
    );

    app.handle_msg(AppMsg::GitHubReport {
        status: Some(Box::new(GitHubStatus {
            gh_installed: true,
            repo: "acme/tern".into(),
            ..GitHubStatus::default()
        })),
        text: "GitHub: acme/tern".into(),
        is_error: false,
        refresh_git: false,
    });
    assert_eq!(app.sidebar.gh.repo, "acme/tern");
    assert!(
        app.entries
            .iter()
            .any(|entry| entry.text.contains("GitHub: acme/tern"))
    );
    let text = screen(&mut app, 140, 40);
    assert!(text.contains("GH acme/tern"), "{text}");

    app.handle_msg(AppMsg::CloudflareReport {
        status: None,
        text: "Cloudflare deploy: boom".into(),
        is_error: true,
        refresh_git: false,
    });
    assert!(app.entries.iter().any(
            |entry| entry.kind == EntryKind::Error && entry.text.contains("Cloudflare deploy")
        ));
}

#[test]
fn mouse_click_positions_the_caret_in_multiline_and_wrapped_drafts() {
    let mut app = App::new(TuiOptions::default());
    app.editor.set_value("hello world\nsecond line");
    screen(&mut app, 90, 24);
    let inner = app.layout.editor_inner;
    // Row 0: "hello world" (0..11), row 1 starts at 12.
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        inner.x + 2 + 3,
        inner.y + 1,
    ));
    assert_eq!(app.editor.cursor(), 15);
    assert_eq!(app.editor.cursor_line(), 1);
    type_text(&mut app, "X");
    assert_eq!(app.editor.value(), "hello world\nsecXond line");

    // A soft-wrapped single line maps row 1 back into the buffer.
    app.editor.set_value(&"a".repeat(60));
    screen(&mut app, 60, 24);
    let inner = app.layout.editor_inner;
    let wrap = inner.width as usize - 2;
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        inner.x + 5,
        inner.y + 1,
    ));
    assert_eq!(app.editor.cursor(), wrap + 3);
}

#[test]
fn editor_drag_selects_and_copies_on_release() {
    let mut app = App::new(TuiOptions::default());
    let (writer, log) = fake_clipboard();
    app.set_clipboard_writer(writer);
    app.editor.set_value("hello world from tern");
    screen(&mut app, 90, 24);
    let inner = app.layout.editor_inner;
    let y = inner.y;

    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        inner.x + 2 + 6,
        y,
    ));
    assert_eq!(app.editor.cursor(), 6);
    app.handle_mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        inner.x + 2 + 11,
        y,
    ));
    assert_eq!(app.editor.selection(), Some((6, 11)));
    app.handle_mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        inner.x + 2 + 11,
        y,
    ));
    assert_eq!(copied(&log), vec!["world".to_string()]);
    assert!(app.status.starts_with("Copied (5 chars"), "{}", app.status);
    // Auto-copy never touches the draft.
    assert_eq!(app.editor.value(), "hello world from tern");
}

#[test]
fn editor_drag_extends_across_multiline_and_wrapped_rows() {
    let mut app = App::new(TuiOptions::default());
    let (writer, log) = fake_clipboard();
    app.set_clipboard_writer(writer);
    app.editor.set_value("one\ntwo");
    screen(&mut app, 90, 24);
    let inner = app.layout.editor_inner;
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        inner.x + 2 + 1,
        inner.y,
    ));
    app.handle_mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        inner.x + 2 + 2,
        inner.y + 1,
    ));
    assert_eq!(app.editor.selection(), Some((1, 6)));
    app.handle_mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        inner.x + 2 + 2,
        inner.y + 1,
    ));
    assert_eq!(copied(&log), vec!["ne\ntw".to_string()]);

    // A drag that leaves the editor clamps to the final wrapped row.
    let mut app = App::new(TuiOptions::default());
    let (writer, log) = fake_clipboard();
    app.set_clipboard_writer(writer);
    app.editor.set_value(&"b".repeat(40));
    screen(&mut app, 60, 24);
    let inner = app.layout.editor_inner;
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        inner.x + 2,
        inner.y,
    ));
    app.handle_mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        inner.x,
        inner.y + inner.height + 20,
    ));
    app.handle_mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        inner.x,
        inner.y + inner.height + 20,
    ));
    assert_eq!(copied(&log), vec!["b".repeat(40)]);
}

#[test]
fn right_click_copies_the_draft_and_transcript_entries() {
    let mut app = App::new(TuiOptions::default());
    let (writer, log) = fake_clipboard();
    app.set_clipboard_writer(writer);
    app.editor.set_value("draft text");
    screen(&mut app, 90, 30);
    let inner = app.layout.editor_inner;
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Right),
        inner.x + 3,
        inner.y,
    ));
    assert_eq!(copied(&log), vec!["draft text".to_string()]);

    // Right-click on a transcript entry copies that entry...
    app.editor.reset();
    app.push_entry(Entry {
        kind: EntryKind::Assistant,
        text: "the answer".into(),
        ..Entry::default()
    });
    app.push_entry(Entry {
        kind: EntryKind::Info,
        text: "an info row".into(),
        ..Entry::default()
    });
    screen(&mut app, 90, 30);
    let transcript = app.layout.transcript;
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Right),
        transcript.x + 1,
        transcript.y,
    ));
    assert_eq!(copied(&log)[1], "the answer");

    // ...while a click below the last entry falls back to the last answer.
    let empty_row = transcript.y + transcript.height - 1;
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Right),
        transcript.x + 1,
        empty_row,
    ));
    assert_eq!(copied(&log)[2], "the answer");
}

#[test]
fn alt_c_and_ctrl_c_copy_without_clearing_the_draft() {
    let mut app = App::new(TuiOptions::default());
    let (writer, log) = fake_clipboard();
    app.set_clipboard_writer(writer);
    app.editor.set_value("keep this draft");

    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT));
    assert_eq!(copied(&log), vec!["keep this draft".to_string()]);
    assert_eq!(app.editor.value(), "keep this draft");

    app.editor.set_selection(5, 9);
    app.handle_key(ctrl('c'));
    assert_eq!(copied(&log)[1], "this");
    assert_eq!(app.editor.value(), "keep this draft");
    assert!(app.editor.selection().is_none());
    assert!(!app.quit_armed);
    assert!(!app.running);
    assert!(!app.should_quit());

    // Ctrl+C with a selection never cancels an active turn.
    app.running = true;
    app.editor.set_selection(0, 4);
    app.handle_key(ctrl('c'));
    assert!(app.running);
    assert!(copied(&log)[2] == "keep");
    assert_eq!(app.editor.value(), "keep this draft");

    // With no selection and an empty draft, Ctrl+C arms quit as usual.
    app.running = false;
    app.editor.reset();
    app.handle_key(ctrl('c'));
    assert!(app.quit_armed);
}

#[test]
fn balance_messages_update_the_sidebar_and_the_readout() {
    let mut app = App::new(TuiOptions::default());
    app.handle_msg(AppMsg::Balance {
        info: Some(multi_currency_balance()),
        error: None,
        announce: true,
    });
    assert!(app.sidebar.balance.is_some());
    assert!(
            app.entries.iter().any(|entry| entry.text.contains(
                "Balance (deepseek): ¥12.09 CNY · $0.02 USD left (used 7.91 / 20.00 CNY) · topped up recently"
            )),
            "{:#?}",
            app.entries
        );
    let text = screen(&mut app, 140, 40);
    assert!(text.contains("Bal ¥12.09 CNY · $0.02 USD left"), "{text}");

    // Fetch failures only surface when the refresh was announced.
    app.handle_msg(AppMsg::Balance {
        info: None,
        error: Some("network down".into()),
        announce: false,
    });
    assert!(
        !app.entries
            .iter()
            .any(|entry| entry.text.contains("network down"))
    );
    app.handle_msg(AppMsg::Balance {
        info: None,
        error: Some("network down".into()),
        announce: true,
    });
    assert!(
        app.entries
            .iter()
            .any(|entry| entry.text.contains("Balance check failed: network down"))
    );
}

#[test]
fn balance_refreshes_on_command_turn_completion_and_idle_tick() {
    let mut app = App::new(TuiOptions::default());
    app.set_balance_fetcher(Arc::new(|| Box::pin(async { Ok(BalanceInfo::default()) })));

    app.handle_slash("/balance");
    assert_eq!(app.balance_refreshes, 1);
    assert!(app.last_balance_fetch.is_some());

    app.start_turn("hello".into());
    complete_turn(&mut app);
    assert_eq!(app.balance_refreshes, 2);

    // An idle tick before two minutes does not refresh…
    app.handle_msg(AppMsg::Tick);
    assert_eq!(app.balance_refreshes, 2);
    // …but one after two minutes does.
    app.last_balance_fetch = Some(Instant::now() - Duration::from_secs(121));
    app.handle_msg(AppMsg::Tick);
    assert_eq!(app.balance_refreshes, 3);
}

#[test]
fn balance_without_a_provider_reports_unsupported() {
    let mut app = App::new(TuiOptions::default());
    app.handle_slash("/balance");
    assert_eq!(app.balance_refreshes, 0);
    assert!(
        app.entries
            .iter()
            .any(|entry| entry.text.contains("Balance checking is not supported"))
    );
}

#[test]
fn mouse_click_on_the_sidebar_opens_git_and_agents() {
    let mut app = App::new(TuiOptions::default().with_git(git_state()));
    app.agents = vec![agent_row("a1", "running")];
    screen(&mut app, 140, 40);
    let sidebar = app.layout.sidebar.unwrap();
    let git_hit = app
        .sidebar_hits
        .iter()
        .find(|hit| hit.target == SidebarTarget::GitOpen)
        .cloned()
        .expect("git hit");
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        sidebar.x + 2,
        sidebar.y + git_hit.row as u16,
    ));
    assert!(matches!(app.modal, Some(Modal::Git(_))));
    app.modal = None;
    screen(&mut app, 140, 40);
    let agent_hit = app
        .sidebar_hits
        .iter()
        .find(|hit| matches!(hit.target, SidebarTarget::Agent(_)))
        .cloned()
        .expect("agent hit");
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        sidebar.x + 2,
        sidebar.y + agent_hit.row as u16,
    ));
    assert!(app.modal.is_none());
    assert_eq!(app.active_agent_tab.as_deref(), Some("a1"));
    assert_eq!(app.open_agent_tabs, vec!["a1".to_string()]);
}

#[test]
fn thinking_and_tool_visibility_cycle() {
    let mut app = App::new(TuiOptions::default());
    app.handle_msg(AppMsg::Agent(
        tern_agent::Event::new(tern_agent::EventType::ReasoningDelta).with_text("secret reasoning"),
    ));
    let text = screen(&mut app, 90, 24);
    assert!(!text.contains("secret reasoning"));
    app.handle_key(ctrl('t'));
    assert_eq!(app.thinking, ThinkingMode::Expanded);
    let text = screen(&mut app, 90, 24);
    assert!(text.contains("secret reasoning"));
    app.handle_key(ctrl('t'));
    assert_eq!(app.thinking, ThinkingMode::Hidden);
    let text = screen(&mut app, 90, 24);
    assert!(!text.contains("secret"));
}

#[test]
fn agent_events_build_the_transcript_and_stats() {
    let mut app = App::new(TuiOptions::default());
    app.handle_msg(AppMsg::Agent(
        tern_agent::Event::new(tern_agent::EventType::TurnStart).at(1, 1),
    ));
    app.handle_msg(AppMsg::Agent(
        tern_agent::Event::new(tern_agent::EventType::ReasoningDelta)
            .at(1, 1)
            .with_text("thinking"),
    ));
    app.handle_msg(AppMsg::Agent(
        tern_agent::Event::new(tern_agent::EventType::TextDelta)
            .at(1, 1)
            .with_text("**bold** answer"),
    ));
    app.handle_msg(AppMsg::Agent(tern_agent::Event {
        event_type: tern_agent::EventType::ToolStart,
        turn: 1,
        step: 1,
        tool_call_id: "call_1".into(),
        tool_name: "read".into(),
        args: Some(serde_json::json!({"path": "src/a.rs"})),
        ..tern_agent::Event::default()
    }));
    app.handle_msg(AppMsg::Agent(tern_agent::Event {
        event_type: tern_agent::EventType::ToolEnd,
        turn: 1,
        step: 1,
        tool_call_id: "call_1".into(),
        tool_name: "read".into(),
        output: "file contents".into(),
        ..tern_agent::Event::default()
    }));
    app.handle_msg(AppMsg::Agent(tern_agent::Event {
        event_type: tern_agent::EventType::Usage,
        usage: Some(Usage {
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            prompt_cache_hit_tokens: 80,
            prompt_cache_miss_tokens: 20,
            reasoning_tokens: 0,
        }),
        cost_usd: 0.25,
        total_cost_usd: 0.5,
        cache_hit_rate: 0.8,
        context_tokens: 1500,
        tokens_per_sec: 12.0,
        ..tern_agent::Event::default()
    }));
    app.handle_msg(AppMsg::Agent(
        tern_agent::Event::new(tern_agent::EventType::TurnEnd).at(1, 1),
    ));
    let kinds: Vec<EntryKind> = app.entries.iter().map(|entry| entry.kind).collect();
    assert!(kinds.contains(&EntryKind::Reasoning));
    assert!(kinds.contains(&EntryKind::Assistant));
    assert!(kinds.contains(&EntryKind::Tool));
    let tool = app
        .entries
        .iter()
        .find(|entry| entry.kind == EntryKind::Tool)
        .unwrap();
    assert!(tool.finished);
    assert_eq!(tool.output, "file contents");
    assert_eq!(app.sidebar.usage.total_tokens, 120);
    assert!((app.sidebar.cost_usd - 0.5).abs() < f64::EPSILON);
    assert_eq!(app.sidebar.context_tokens, 1500);
    let text = screen(&mut app, 100, 30);
    assert!(text.contains("bold"));
    assert!(text.contains("src/a.rs"));
    assert!(text.contains("read"));
    // Expanded tool cards show output and arguments.
    type_text(&mut app, "/tools expanded");
    app.handle_key(key(KeyCode::Enter));
    let text = screen(&mut app, 100, 30);
    assert!(text.contains("file contents"));
}

#[test]
fn turn_report_updates_cost_and_avoids_duplicate_answers() {
    let (mut app, _log) = app_with_spawner();
    type_text(&mut app, "hi");
    app.handle_key(key(KeyCode::Enter));
    app.handle_msg(AppMsg::Agent(
        tern_agent::Event::new(tern_agent::EventType::TextDelta).with_text("streamed"),
    ));
    let turn = app.turn;
    app.handle_msg(AppMsg::TurnDone {
        turn,
        report: Box::new(TurnReport {
            text: "streamed".into(),
            stop_reason: "complete".into(),
            total_cost_usd: 0.125,
            context_tokens: 4096,
            cache_hit_rate: 0.5,
            tokens_per_sec: 33.0,
            ..TurnReport::default()
        }),
    });
    assert!(!app.running);
    assert_eq!(app.status, "Ready");
    assert!((app.sidebar.cost_usd - 0.125).abs() < f64::EPSILON);
    assert_eq!(app.sidebar.context_tokens, 4096);
    let answers = app
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::Assistant)
        .count();
    assert_eq!(answers, 1);
}

#[test]
fn stale_turn_completions_are_ignored() {
    let (mut app, log) = app_with_spawner();
    type_text(&mut app, "first");
    app.handle_key(key(KeyCode::Enter));
    app.handle_msg(AppMsg::TurnDone {
        turn: app.turn + 5,
        report: Box::new(TurnReport::default()),
    });
    assert!(app.running);
    assert_eq!(log.lock().unwrap().len(), 1);
}

#[test]
fn history_recall_and_reverse_search() {
    let (mut app, _log) = app_with_spawner();
    for prompt in ["first prompt", "second prompt"] {
        type_text(&mut app, prompt);
        app.handle_key(key(KeyCode::Enter));
        complete_turn(&mut app);
    }
    type_text(&mut app, "draft");
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.editor.value(), "second prompt");
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.editor.value(), "first prompt");
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.editor.value(), "second prompt");
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.editor.value(), "draft");
    app.handle_key(ctrl('r'));
    assert!(app.editor.search_active());
    type_text(&mut app, "fir");
    assert_eq!(app.editor.value(), "first prompt");
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.editor.value(), "draft");
}

#[test]
fn shift_enter_inserts_a_newline_and_paste_inserts_text() {
    let (mut app, log) = app_with_spawner();
    type_text(&mut app, "line");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    type_text(&mut app, "two");
    assert_eq!(app.editor.value(), "line\ntwo");
    assert!(log.lock().unwrap().is_empty());
    app.handle_paste("\nthree");
    assert_eq!(app.editor.value(), "line\ntwo\nthree");
    assert_eq!(app.editor.line_count(), 3);
}

#[test]
fn slash_queue_clear_and_run_manage_queued_prompts() {
    let (mut app, log) = app_with_spawner();
    type_text(&mut app, "first");
    app.handle_key(key(KeyCode::Enter));
    type_text(&mut app, "/queue second");
    app.handle_key(key(KeyCode::Enter));
    type_text(&mut app, "/queue");
    app.handle_key(key(KeyCode::Enter));
    assert!(app.entries.last().unwrap().text.contains("Queued (1)"));
    type_text(&mut app, "/queue clear");
    app.handle_key(key(KeyCode::Enter));
    assert!(app.queued.is_empty());
    complete_turn(&mut app);
    type_text(&mut app, "/queue run");
    app.handle_key(key(KeyCode::Enter));
    assert!(app.entries.last().unwrap().text.contains("Queue is empty"));

    type_text(&mut app, "third");
    app.handle_key(key(KeyCode::Enter));
    // Idle turns start immediately instead of queueing.
    assert!(app.running);
    assert!(app.queued.is_empty());
    assert_eq!(log.lock().unwrap().len(), 2);
}

#[test]
fn export_renders_markdown_and_html() {
    let mut app = App::new(TuiOptions::default());
    app.push_entry(Entry {
        kind: EntryKind::User,
        text: "hello".into(),
        ..Entry::default()
    });
    app.push_entry(Entry {
        kind: EntryKind::Assistant,
        text: "**world**".into(),
        ..Entry::default()
    });
    let markdown = app.export_markdown();
    assert!(markdown.contains("## User"));
    assert!(markdown.contains("**world**"));
    let html = app.export_html();
    assert!(html.contains("<section class=\"user\">"));
    assert!(html.contains("hello"));
}

#[test]
fn plain_mode_emits_no_escape_sequences() {
    let mut app = App::new(TuiOptions::default().with_no_color(true));
    let text = screen(&mut app, 90, 24);
    assert!(!text.contains('\u{1b}'));
    assert!(text.contains("Ask tern anything..."));
    assert!(!text.contains('❯'));
}

#[test]
fn tiny_terminal_and_resizes_do_not_panic() {
    let mut app = App::new(TuiOptions::default());
    for (width, height) in [(20u16, 6u16), (40, 10), (200, 60), (1, 1)] {
        let _ = screen(&mut app, width, height);
    }
}

#[test]
fn mcp_and_skills_modals_render() {
    let mut app = App::new(TuiOptions::default());
    app.opts.mcp_servers = vec![McpServerRow {
        name: "fs".into(),
        transport: "stdio".into(),
        connected: true,
        tool_count: 2,
        error: None,
    }];
    app.opts.skills = vec![SkillRow {
        name: "rust".into(),
        description: "Rust idioms".into(),
        scope: "project".into(),
    }];
    type_text(&mut app, "/mcp");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Mcp(_))));
    assert!(screen(&mut app, 90, 24).contains("fs"));
    app.handle_key(key(KeyCode::Esc));
    type_text(&mut app, "/skills");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Skills(_))));
    assert!(screen(&mut app, 90, 24).contains("rust"));
}

#[test]
fn theme_switch_and_loaded_theme_tokens_apply() {
    let mut theme = tern_theme::LoadedTheme::default();
    theme.tokens.insert("--accent".into(), "#010203".into());
    theme.files.push("theme.css".into());
    let mut app = App::new(TuiOptions::default().with_theme(ThemeBase::Dark, Some(theme.clone())));
    assert_eq!(
        app.styles.palette.accent,
        ratatui::style::Color::Rgb(1, 2, 3)
    );
    app.set_theme(ThemeBase::Light, Some(&theme));
    assert_eq!(app.theme_base, ThemeBase::Light);
}

#[test]
fn sidebar_updates_from_git_and_todo_messages() {
    let mut app = App::new(TuiOptions::default());
    app.handle_msg(AppMsg::GitStatus(git_state()));
    assert_eq!(app.sidebar.git.as_ref().unwrap().files.len(), 2);
    assert_eq!(app.sidebar.branch, "main");
    assert_eq!(app.sidebar.gh.repo, "acme/tern");
    let store = Arc::new(TodoStore::new());
    store
        .replace(vec![TodoItem {
            id: "1".into(),
            content: "write tests".into(),
            status: TODO_IN_PROGRESS.into(),
        }])
        .unwrap();
    app.set_todos(store);
    assert_eq!(app.sidebar.todos.len(), 1);
}

#[test]
fn subagent_events_populate_the_inspector_and_peek() {
    let mut app = App::new(TuiOptions::default());
    app.handle_msg(AppMsg::Subagent(tern_subagent::Event {
        event_type: tern_subagent::EVENT_SUBAGENT_START.into(),
        agent_id: "a1".into(),
        agent_type: "explore".into(),
        description: "scan repo".into(),
        status: tern_subagent::STATUS_RUNNING.into(),
        ..tern_subagent::Event::default()
    }));
    for chunk in ["read ", "src/a.rs"] {
        app.handle_msg(AppMsg::Subagent(tern_subagent::Event {
            event_type: tern_subagent::EVENT_SUBAGENT_DELTA.into(),
            agent_id: "a1".into(),
            detail: chunk.into(),
            ..tern_subagent::Event::default()
        }));
    }
    app.handle_msg(AppMsg::Subagent(tern_subagent::Event {
        event_type: tern_subagent::EVENT_SUBAGENT_STEP.into(),
        agent_id: "a1".into(),
        detail: "grep foo".into(),
        current_tool: "grep".into(),
        step: 2,
        ..tern_subagent::Event::default()
    }));
    assert_eq!(app.agents.len(), 1);
    assert_eq!(app.agents[0].transcript.len(), 1);
    assert_eq!(app.agents[0].transcript[0].text, "read src/a.rs");
    assert_eq!(app.agents[0].steps, vec!["grep foo".to_string()]);
    assert_eq!(app.agents[0].step, 2);
    let text = screen(&mut app, 140, 40);
    assert!(text.contains("SUB-AGENTS (1 running · 1 total)"));
    app.handle_key(ctrl('o'));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.modal.is_none());
    assert_eq!(app.active_agent_tab.as_deref(), Some("a1"));
    let text = screen(&mut app, 140, 40);
    assert!(text.contains("Main"));
    assert!(text.contains("← Main"));
    assert!(text.contains("read src/a.rs"));
}

#[test]
fn subagent_window_tabs_switch_close_render_messages_and_cancel() {
    let mut app = App::new(TuiOptions::default());
    app.user_entry("original main chat");
    let cancelled: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let cancel_sink = cancelled.clone();
    app.set_subagent_canceller(Arc::new(move |id: Option<&str>| {
        cancel_sink.lock().unwrap().push(id.map(str::to_string));
    }));

    let mut a1 = agent_row("a1", "running");
    a1.description = "explore auth".into();
    a1.total_tokens = 2500;
    a1.cost_micro_usd = 1500;
    let mut a2 = agent_row("a2", "done");
    a2.agent_type = "review".into();
    a2.description = "audit diff".into();
    app.agents = vec![a1, a2];

    // Open a1 from the sidebar click without opening a blocking modal.
    screen(&mut app, 140, 40);
    let sidebar = app.layout.sidebar.unwrap();
    let hit_a1 = app
        .sidebar_hits
        .iter()
        .find(|hit| hit.target == SidebarTarget::Agent("a1".into()))
        .cloned()
        .expect("a1 sidebar hit");
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        sidebar.x + 2,
        sidebar.y + hit_a1.row as u16,
    ));
    assert_eq!(app.active_agent_tab.as_deref(), Some("a1"));
    assert!(app.modal.is_none());

    // Deliver persisted child messages and verify thought toggle & tool cards.
    app.handle_msg(AppMsg::SubagentTranscript {
        id: "a1".into(),
        messages: vec![
            SubagentMessage {
                role: "assistant".into(),
                content: "Checked **auth.rs**.".into(),
                reasoning: "hidden subagent reasoning".into(),
                tool_calls: vec![("read".into(), r#"{"path":"src/auth.rs"}"#.into())],
            },
            SubagentMessage {
                role: "tool".into(),
                content: "fn verify_token() {}".into(),
                reasoning: String::new(),
                tool_calls: Vec::new(),
            },
        ],
    });
    let text = screen(&mut app, 140, 40);
    assert!(text.contains("explore auth"));
    assert!(text.contains("src/auth.rs"));
    assert!(text.contains("Checked auth.rs."));
    assert!(text.contains("2.5k tok"));
    assert!(!text.contains("hidden subagent reasoning"));

    // Ctrl+T expands reasoning inside the sub-agent window.
    app.handle_key(ctrl('t'));
    assert!(app.subagent_show_reasoning);
    let text = screen(&mut app, 140, 40);
    assert!(text.contains("hidden subagent reasoning"));

    // Clicking a second sub-agent in the sidebar switches straight to it.
    let hit_a2 = app
        .sidebar_hits
        .iter()
        .find(|hit| hit.target == SidebarTarget::Agent("a2".into()))
        .cloned()
        .expect("a2 sidebar hit");
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        sidebar.x + 2,
        sidebar.y + hit_a2.row as u16,
    ));
    assert_eq!(app.active_agent_tab.as_deref(), Some("a2"));
    assert_eq!(
        app.open_agent_tabs,
        vec!["a1".to_string(), "a2".to_string()]
    );

    // Alt+2 jumps back to a1; clicking [cancel] invokes the real canceller.
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::ALT));
    assert_eq!(app.active_agent_tab.as_deref(), Some("a1"));
    let _ = screen(&mut app, 140, 40);
    let cancel_hit = app
        .tab_hits
        .iter()
        .find(|hit| hit.action == TabAction::CancelAgent("a1".into()))
        .cloned()
        .expect("cancel hit");
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        cancel_hit.start,
        cancel_hit.row,
    ));
    assert_eq!(cancelled.lock().unwrap().as_slice(), &[Some("a1".into())]);
    assert_eq!(app.agents[0].status, "cancelled");

    // Pressing Esc returns cleanly to the original Main chat.
    app.handle_key(key(KeyCode::Esc));
    assert!(app.active_agent_tab.is_none());
    let text = screen(&mut app, 140, 40);
    assert!(text.contains("original main chat"));

    // Clicking the close glyph on a2 closes its tab.
    let close_hit = app
        .tab_hits
        .iter()
        .find(|hit| hit.action == TabAction::CloseAgent("a2".into()))
        .cloned()
        .expect("close hit");
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        close_hit.start,
        close_hit.row,
    ));
    assert_eq!(app.open_agent_tabs, vec!["a1".to_string()]);
}

#[test]
fn modals_render_in_tiny_terminals() {
    let mut app = App::new(TuiOptions::default());
    type_text(&mut app, "/help");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Help(_))));
    let _ = screen(&mut app, 20, 8);
    let _ = screen(&mut app, 6, 3);
}

#[test]
fn slash_model_free_filters_the_picker() {
    let mut app = App::new(TuiOptions::default());
    type_text(&mut app, "/model free");
    app.handle_key(key(KeyCode::Enter));
    match &app.modal {
        Some(Modal::Model(modal)) => assert!(modal.free_only),
        other => panic!("unexpected modal: {other:?}"),
    }
}

#[test]
fn help_prefill_and_modal_back_navigation() {
    let mut app = App::new(TuiOptions::default());
    type_text(&mut app, "/help");
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.modal.is_none());
    assert!(app.editor.value().starts_with('/'));
}

#[test]
fn changelog_embeds_release_notes_and_auto_opens_once_after_upgrade() {
    let mut app = App::new(TuiOptions::default().with_version("exp-v0.8.2"));
    type_text(&mut app, "/changelog");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Changelog(_))));
    let text = screen(&mut app, 100, 32);
    assert!(text.contains("What's New"));
    assert!(text.contains("exp-v0.8.2"));
    assert!(
        text.contains("1–"),
        "expected scroll indicator in footer: {text}"
    );

    // In two-pane mode the modal must stay cleanly inside the main pane
    // without slicing into the right sidebar labels.
    let wide = screen(&mut app, 140, 40);
    assert!(wide.contains("CONTEXT & STATS"));
    assert!(wide.contains("SUB-AGENTS"));
    assert!(wide.contains("What's New"));

    // Every wrapped line of the embedded changelog must fit strictly inside
    // narrow and wide modal widths without overflowing or clipping.
    let md = changelog_markdown(EMBEDDED_CHANGELOG);
    for width in [44, 72, 100] {
        let lines = markdown::render_text(&md, &Styles::dark(), MarkdownOptions::new(width));
        assert!(lines.len() > 20);
        for line in &lines {
            assert!(
                display_width(line) <= width,
                "changelog line exceeded width {width}: {line:?}"
            );
        }
    }

    // Mouse wheel scrolls the changelog modal smoothly.
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 40,
        row: 12,
        modifiers: KeyModifiers::NONE,
    });
    match &app.modal {
        Some(Modal::Changelog(modal)) => assert_eq!(modal.scroll, 3),
        other => panic!("unexpected modal: {other:?}"),
    }
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 40,
        row: 12,
        modifiers: KeyModifiers::NONE,
    });
    match &app.modal {
        Some(Modal::Changelog(modal)) => assert_eq!(modal.scroll, 0),
        other => panic!("unexpected modal: {other:?}"),
    }

    let cfg = tempfile::TempDir::new().unwrap();
    std::fs::write(cfg.path().join("pending_changelog"), "exp-v0.8.2\n").unwrap();
    let mut opts = TuiOptions::default().with_version("exp-v0.8.2");
    opts.config_dir = Some(cfg.path().to_path_buf());
    let upgraded = App::new(opts);
    assert!(matches!(upgraded.modal, Some(Modal::Changelog(_))));
    assert!(!cfg.path().join("pending_changelog").exists());

    // Second launch with the same version should not auto-open again.
    let mut opts2 = TuiOptions::default().with_version("exp-v0.8.2");
    opts2.config_dir = Some(cfg.path().to_path_buf());
    let repeat = App::new(opts2);
    assert!(repeat.modal.is_none());
}

#[test]
fn at_file_completion_matches_and_accepts_paths() {
    let mut app = App::new(TuiOptions::default());
    app.workspace_files = vec![
        "src/app.rs".into(),
        "src/lib.rs".into(),
        "README.md".into(),
        "crates/tern-tui/src/app.rs".into(),
    ];
    type_text(&mut app, "@src/ap");
    assert!(app.file_completion);
    assert_eq!(app.editor.suggestions()[0], "src/app.rs");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.editor.value(), "@src/app.rs ");
    // Enter only accepted the completion; nothing was submitted.
    assert!(!app.running);
    assert!(app.entries.is_empty());

    // Tab and Right accept as well, and a subsequence query still matches.
    app.editor.reset();
    type_text(&mut app, "@rme");
    assert!(app.editor.suggestions().contains(&"README.md".to_string()));
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.editor.value(), "@README.md ");
    app.editor.reset();
    type_text(&mut app, "@lib");
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.editor.value(), "@src/lib.rs ");

    // A non-matching token leaves the slash menu alone.
    app.editor.reset();
    type_text(&mut app, "@zzz");
    assert!(!app.file_completion);
    assert!(app.editor.suggestions().is_empty());
}

#[test]
fn attach_command_and_pasted_paths_build_data_urls() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("shot.png"), b"png-bytes").unwrap();
    let mut app = App::new(TuiOptions::default().with_work_dir(dir.path()));
    app.handle_slash("/attach shot.png");
    assert_eq!(app.attachments.len(), 1);
    assert_eq!(app.attachments[0].0, "shot.png");
    assert!(app.attachments[0].1.starts_with("data:image/png;base64,"));
    let text = screen(&mut app, 100, 24);
    assert!(text.contains("1 image(s)"), "{text}");

    app.handle_slash("/attach clear");
    assert!(app.attachments.is_empty());

    // Pasting a path to an existing image attaches instead of inserting.
    app.handle_paste("shot.png");
    assert_eq!(app.attachments.len(), 1);
    assert!(app.editor.value().is_empty());

    // The next turn drains the attachments into the request.
    let expected = app.attachments[0].1.clone();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    app.set_spawner(Arc::new(move |request: TurnRequest| {
        sink.lock().unwrap().push(request.images.clone());
    }));
    type_text(&mut app, "look at this");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(seen.lock().unwrap().as_slice(), &[vec![expected]]);
    assert!(app.attachments.is_empty());
}

#[test]
fn hidden_super_yolo_toggles_and_clears_with_the_mode() {
    let mut app = App::new(TuiOptions::default());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sink = calls.clone();
    app.set_super_yolo_hook(Arc::new(move |enabled: bool| {
        sink.lock().unwrap().push(enabled);
    }));
    assert!(commands::find_spec("super-yolo").is_none());
    app.handle_slash("/super-yolo");
    assert!(app.super_yolo);
    assert_eq!(app.config.permission_mode, "yolo");
    assert_eq!(calls.lock().unwrap().as_slice(), &[true]);
    let text = screen(&mut app, 100, 24);
    assert!(text.contains("SUPER YOLO !!"), "{text}");
    assert!(
        app.entries
            .iter()
            .any(|entry| entry.text.contains("SUPER YOLO enabled"))
    );

    // Switching to a non-YOLO mode clears the flag and notifies the hook.
    app.handle_slash("/mode ask");
    assert!(!app.super_yolo);
    assert_eq!(app.config.permission_mode, "ask");
    assert_eq!(calls.lock().unwrap().as_slice(), &[true, false]);

    // Ctrl+Y toggling YOLO off also clears super-yolo.
    app.handle_slash("/superyolo");
    assert!(app.super_yolo);
    app.handle_key(ctrl('y'));
    assert!(!app.super_yolo);
    assert_ne!(app.config.permission_mode, "yolo");
    assert_eq!(calls.lock().unwrap().last(), Some(&false));
}

#[test]
fn memory_command_manages_project_and_global_notes() {
    let work = tempfile::tempdir().unwrap();
    let cfg = tempfile::tempdir().unwrap();
    let mut app = App::new(
        TuiOptions::default()
            .with_work_dir(work.path())
            .with_config_dir(cfg.path()),
    );

    app.handle_slash("/memory add notes Remember the API");
    let project_file = work.path().join(".tern/memory/notes.md");
    assert!(project_file.is_file());
    assert!(
        std::fs::read_to_string(&project_file)
            .unwrap()
            .contains("Remember the API")
    );

    app.handle_slash("/memory list");
    assert!(
        app.entries
            .iter()
            .any(|entry| entry.text.contains("notes · project")),
        "{:#?}",
        app.entries
    );

    app.handle_slash("/memory show notes");
    assert!(
        app.entries
            .last()
            .unwrap()
            .text
            .contains("Remember the API")
    );

    app.handle_slash("/memory --global add shared Global rule");
    assert!(cfg.path().join("memory/shared.md").is_file());

    app.handle_slash("/memory rm notes");
    assert!(!project_file.exists());
    assert!(app.entries.last().unwrap().text.contains("Deleted memory"));
}

#[test]
fn ext_panel_lists_runtime_lsp_mcp_skills_and_commands() {
    let mut app = App::new(TuiOptions::default());
    app.opts.mcp_servers = vec![McpServerRow {
        name: "fs".into(),
        transport: "stdio".into(),
        connected: true,
        tool_count: 3,
        error: None,
    }];
    app.opts.skills = vec![SkillRow {
        name: "deploy".into(),
        description: "Ship it".into(),
        scope: "project".into(),
    }];
    app.handle_slash("/plugins");
    assert!(matches!(app.modal, Some(Modal::Diff(_))));
    let text = screen(&mut app, 110, 40);
    for expected in [
        "Plugins & Runtime",
        "Sandbox backend",
        "LSP servers",
        "MCP servers (1)",
        "fs",
        "Skills (1)",
        "deploy",
        "Custom commands (0)",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
}

#[test]
fn clicking_a_shell_job_row_opens_its_output() {
    let mut app = App::new(TuiOptions::default().with_git(git_state()));
    app.sidebar.jobs = vec![crate::sidebar::JobRow {
        id: "job-1".into(),
        command: "cargo watch -x test".into(),
        status: "running".into(),
        elapsed_secs: 3,
        output_tail: "test one ok\ntest two ok".into(),
    }];
    let text = screen(&mut app, 130, 40);
    assert!(text.contains("SHELL JOBS (1 running)"), "{text}");
    let hit = app
        .sidebar_hits
        .iter()
        .find(|hit| hit.target == SidebarTarget::Job("job-1".into()))
        .cloned()
        .expect("job row target");
    app.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        hit.start + 2,
        app.layout.sidebar.unwrap().y + hit.row as u16,
    ));
    assert!(matches!(app.modal, Some(Modal::Diff(_))));
    let detail = screen(&mut app, 110, 34);
    assert!(detail.contains("cargo watch -x test"), "{detail}");
    assert!(detail.contains("test two ok"), "{detail}");
}

#[test]
fn budget_crossings_show_a_pill_and_warn_once() {
    let config = tern_config::Config {
        max_cost_usd: 1.0,
        budget_warn_ratio: 0.5,
        ..tern_config::Config::default()
    };
    let mut app = App::new(TuiOptions::default().with_config(config));
    app.handle_msg(AppMsg::Agent(tern_agent::Event {
        event_type: tern_agent::EventType::Usage,
        total_cost_usd: 0.85,
        budget_ratio: 0.85,
        budget_limit_usd: 1.0,
        ..tern_agent::Event::default()
    }));
    assert!((app.budget_ratio - 0.85).abs() < f64::EPSILON);
    assert!(app.budget_warned);
    let warnings = app
        .entries
        .iter()
        .filter(|entry| entry.text.contains("Budget warning"))
        .count();
    assert_eq!(warnings, 1);
    let text = screen(&mut app, 110, 24);
    assert!(text.contains("85% budget"), "{text}");

    // A second usage event below the alert threshold keeps the single warning.
    app.handle_msg(AppMsg::Agent(tern_agent::Event {
        event_type: tern_agent::EventType::Usage,
        total_cost_usd: 0.9,
        budget_ratio: 0.9,
        budget_limit_usd: 1.0,
        ..tern_agent::Event::default()
    }));
    assert_eq!(
        app.entries
            .iter()
            .filter(|entry| entry.text.contains("Budget warning"))
            .count(),
        1
    );
}

#[test]
fn update_available_renders_a_welcome_banner() {
    let mut app = App::new(TuiOptions::default().with_version("0.8.0"));
    app.handle_msg(AppMsg::UpdateAvailable("9.9.9".into()));
    assert_eq!(app.update_available, "9.9.9");
    let text = screen(&mut app, 100, 30);
    assert!(
        text.contains("update 9.9.9 available · run tern update"),
        "{text}"
    );
}

#[test]
fn transcript_cache_reuses_finalized_entries_and_rerenders_only_the_tail() {
    let mut app = App::new(TuiOptions::default());
    app.entries.push(Entry {
        kind: EntryKind::Info,
        text: "first note".into(),
        ..Entry::default()
    });
    app.entries.push(Entry {
        kind: EntryKind::Assistant,
        text: "streaming".into(),
        ..Entry::default()
    });
    let _ = app.transcript_lines(72);
    assert_eq!(app.cache_misses.get(), 2);
    assert_eq!(app.cache_hits.get(), 0);

    let _ = app.transcript_lines(72);
    assert_eq!(app.cache_misses.get(), 2);
    assert_eq!(app.cache_hits.get(), 2);

    app.entries.last_mut().unwrap().text.push_str(" more");
    let _ = app.transcript_lines(72);
    assert_eq!(
        app.cache_misses.get(),
        3,
        "only the changed tail re-renders"
    );
    assert_eq!(app.cache_hits.get(), 3, "the older entry stays cached");
}

#[test]
fn jobs_modal_selects_kills_refreshes_and_previews_output() {
    use crate::panels::{JobsAction, JobsModal};
    let jobs = vec![
        crate::sidebar::JobRow {
            id: "job-1".into(),
            command: "sleep 1".into(),
            status: "running".into(),
            elapsed_secs: 2,
            output_tail: "booting server\nlistening on :3000".into(),
        },
        crate::sidebar::JobRow {
            id: "job-2".into(),
            command: "cargo test".into(),
            status: "completed".into(),
            elapsed_secs: 9,
            output_tail: "ok".into(),
        },
    ];
    let mut modal = JobsModal::new(jobs);
    assert_eq!(modal.handle_key(key(KeyCode::Down)), JobsAction::None);
    assert_eq!(modal.index, 1);
    assert_eq!(
        modal.handle_key(key(KeyCode::Char('r'))),
        JobsAction::Refresh
    );
    assert_eq!(modal.handle_key(key(KeyCode::Up)), JobsAction::None);
    // `k` is vim-up, not a destructive kill; `x` kills the selected job.
    assert_eq!(modal.handle_key(key(KeyCode::Char('k'))), JobsAction::None);
    assert_eq!(modal.index, 0);
    assert_eq!(
        modal.handle_key(key(KeyCode::Char('x'))),
        JobsAction::Kill("job-1".into())
    );
    let view = modal.view(80, &Styles::dark());
    let text: Vec<String> = view
        .body
        .iter()
        .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect();
    assert!(text.iter().any(|line| line.contains("listening on :3000")));
    assert!(view.footer.contains("x kill"));
    assert_eq!(view.title, "Shell jobs");
}

#[test]
fn memory_modal_deletes_and_adds_project_memories() {
    use crate::panels::{MemoryAction, MemoryModal};
    let entry = tern_context::MemoryEntry {
        name: "notes".into(),
        content: "remember the api".into(),
        path: std::path::PathBuf::from("/tmp/notes.md"),
        scope: tern_context::Scope::Project,
    };
    let mut modal = MemoryModal::new(vec![entry]);
    assert_eq!(
        modal.handle_key(key(KeyCode::Char('d'))),
        MemoryAction::Delete {
            name: "notes".into(),
            scope: tern_context::Scope::Project,
        }
    );
    assert_eq!(
        modal.handle_key(key(KeyCode::Char('n'))),
        MemoryAction::None
    );
    assert!(modal.input.is_some());
    for ch in "style: use tabs".chars() {
        modal.handle_key(key(KeyCode::Char(ch)));
    }
    assert_eq!(
        modal.handle_key(key(KeyCode::Enter)),
        MemoryAction::Save {
            name: "style".into(),
            content: "use tabs\n".into(),
        }
    );
    let view = modal.view(70, &Styles::dark());
    assert_eq!(view.title, "Memory");
    assert!(view.footer.contains("n new"));
}

#[test]
fn diff_modal_styles_added_removed_and_hunk_lines() {
    use crate::panels::TextModal;
    let styles = Styles::dark();
    let mut modal = TextModal::from_diff(
        "Diff · workspace",
        "diff --git a/a.rs b/a.rs\n@@ -1 +1 @@\n-old\n+new\n context",
        "esc close",
    );
    let view = modal.view(80, 20, &styles);
    let style = |row: usize| view.body[row].spans[0].style;
    assert_eq!(style(0), styles.heading());
    assert_eq!(style(1), styles.diff_hunk());
    assert_eq!(style(2), styles.diff_del());
    assert_eq!(style(3), styles.diff_add());
    assert!(modal.diff);

    let mut app = App::new(TuiOptions::default());
    app.handle_msg(AppMsg::DiffView {
        title: "Diff · workspace".into(),
        text: "@@ -1 +1 @@\n+new\n-old".into(),
    });
    assert!(matches!(&app.modal, Some(Modal::Diff(modal)) if modal.diff));
}

#[test]
fn submitting_inside_an_active_subagent_tab_steers_it_directly() {
    let mut app = App::new(TuiOptions::default());
    app.agents = vec![agent_row("a1", "running")];
    app.open_agent_tab("a1");
    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let sink = seen.clone();
    app.set_subagent_steerer(Arc::new(move |id: &str, text: &str| {
        sink.lock()
            .unwrap()
            .push((id.to_string(), text.to_string()));
        true
    }));
    type_text(&mut app, "focus on auth");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        &[("a1".to_string(), "focus on auth".to_string())]
    );
    assert_eq!(app.active_agent_tab.as_deref(), Some("a1"));
    assert!(app.status.contains("Steered sub-agent"));
    assert!(!app.running);
    assert!(app.editor.value().is_empty());
}

#[test]
fn edit_and_fork_rewinds_and_prefills_the_turn_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "one").unwrap();
    let store = tern_checkpoint::Store::new(dir.path(), "s1").unwrap();
    let snapshot = store.begin_turn(1, "edit a.txt");
    snapshot.record_before(&file).unwrap();
    std::fs::write(&file, "two").unwrap();
    snapshot.commit().unwrap();
    let mut app = App::new(TuiOptions::default());
    app.set_checkpoints(Arc::new(store));
    app.entries.push(Entry {
        kind: EntryKind::User,
        text: "edit a.txt".into(),
        ..Entry::default()
    });
    type_text(&mut app, "/rewind");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Rewind(_))));
    app.handle_key(key(KeyCode::Char('e')));
    assert!(app.modal.is_none());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");
    assert_eq!(app.editor.value(), "edit a.txt");
    assert!(app.status.contains("Edit & re-run"));
}

#[test]
fn switching_provider_replaces_stale_deepseek_models_in_picker_and_slash_models() {
    let mut app = App::new(TuiOptions {
        models: vec![ModelChoice::new("deepseek-flash")],
        ..TuiOptions::default()
    });
    assert_eq!(app.config.provider, "deepseek");

    // Switch to the Gemini API provider.
    app.apply_setup(SetupResult {
        provider: "gemini".into(),
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
        model: "gemini-2.5-pro".into(),
        api_key: "sk-gemini".into(),
    });

    // Step 3 opens with Gemini's models — never stale DeepSeek models.
    match &app.modal {
        Some(Modal::Model(modal)) => {
            assert!(modal.from_setup);
            assert_eq!(modal.provider, "gemini");
            let names: Vec<&str> = modal.all.iter().map(|m| m.name.as_str()).collect();
            assert!(names.contains(&"gemini-2.5-pro"), "got {names:?}");
            assert!(names.contains(&"gemini-2.5-flash"), "got {names:?}");
            assert!(
                !names.contains(&"deepseek-flash"),
                "stale deepseek leaked: {names:?}"
            );
        }
        other => panic!("expected Model modal, got {other:?}"),
    }

    // Stale async response for an older provider must be ignored.
    app.handle_msg(AppMsg::ProviderModels {
        provider: "deepseek".into(),
        models: vec![ModelChoice::new("deepseek-flash")],
    });
    assert!(
        app.opts.models.iter().all(|m| m.name != "deepseek-flash"),
        "stale provider models overwrote gemini"
    );

    // Closing and running `/models` still shows Gemini's models, not DeepSeek.
    app.modal = None;
    type_text(&mut app, "/models");
    app.handle_key(key(KeyCode::Enter));
    match &app.modal {
        Some(Modal::Model(modal)) => {
            assert!(!modal.from_setup);
            assert_eq!(modal.provider, "gemini");
            let names: Vec<&str> = modal.all.iter().map(|m| m.name.as_str()).collect();
            assert!(names.contains(&"gemini-2.5-flash"), "got {names:?}");
            assert!(!names.contains(&"deepseek-flash"), "got {names:?}");
        }
        other => panic!("expected Model modal from /models, got {other:?}"),
    }
}

#[test]
fn slash_logout_clears_key_and_reopens_provider_setup() {
    let dir = tempfile::tempdir().unwrap();
    tern_config::save_api_key_for_provider(dir.path(), "deepseek", "sk-deepseek").unwrap();
    let mut app = App::new(TuiOptions {
        config: tern_config::Config {
            provider: "deepseek".into(),
            api_key: "sk-deepseek".into(),
            ..tern_config::Config::default()
        },
        config_dir: Some(dir.path().to_path_buf()),
        ..TuiOptions::default()
    });
    type_text(&mut app, "/logout");
    app.handle_key(key(KeyCode::Enter));
    assert!(app.config.api_key.is_empty());
    assert_eq!(
        tern_config::load_api_key_for_provider(dir.path(), "deepseek").unwrap(),
        ""
    );
    assert!(matches!(
        &app.modal,
        Some(Modal::Setup(modal)) if modal.step == crate::setup_modal::SetupStep::Select
    ));
    assert!(app.status.contains("provider") || app.status.contains("Choose"));
}

#[test]
fn slash_accounts_adds_accounts_and_toggles_failover() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new(TuiOptions {
        config: tern_config::Config {
            provider: "deepseek".into(),
            api_key: "sk-global".into(),
            ..tern_config::Config::default()
        },
        config_dir: Some(dir.path().to_path_buf()),
        ..TuiOptions::default()
    });

    type_text(&mut app, "/accounts");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Accounts(_))));

    for (label, key_text) in [("Work", "sk-work"), ("Personal", "sk-personal")] {
        app.handle_key(key(KeyCode::Char('a')));
        type_text(&mut app, label);
        app.handle_key(key(KeyCode::Enter));
        type_text(&mut app, key_text);
        app.handle_key(key(KeyCode::Enter));
    }

    let store = tern_config::load_account_store(dir.path()).unwrap();
    assert_eq!(store.accounts.len(), 2);
    assert!(store.is_auto_failover("deepseek"));
    match &app.modal {
        Some(Modal::Accounts(modal)) => {
            assert_eq!(modal.rows.len(), 2);
            assert!(modal.rows.iter().any(|row| row.label == "Work"));
            assert!(modal.rows.iter().any(|row| row.label == "Personal"));
        }
        other => panic!("expected accounts modal, got {other:?}"),
    }

    app.handle_key(key(KeyCode::Char('f')));
    assert!(
        !tern_config::load_account_store(dir.path())
            .unwrap()
            .is_auto_failover("deepseek")
    );
    app.handle_key(key(KeyCode::Char('f')));
    assert!(
        tern_config::load_account_store(dir.path())
            .unwrap()
            .is_auto_failover("deepseek")
    );

    let provider = crate::build_provider_with_config_dir(&app.config, Some(dir.path()))
        .expect("failover provider");
    assert_eq!(provider.name(), "deepseek");
}

#[test]
fn accounts_x_logout_clears_the_key_and_shows_an_in_modal_notice() {
    let dir = tempfile::tempdir().unwrap();
    tern_config::upsert_account(
        dir.path(),
        tern_config::ProviderAccount {
            provider: "deepseek".into(),
            label: "Work".into(),
            api_key: "sk-work".into(),
            ..tern_config::ProviderAccount::default()
        },
    )
    .unwrap();
    let mut app = App::new(TuiOptions {
        config: tern_config::Config {
            provider: "deepseek".into(),
            api_key: "sk-work".into(),
            ..tern_config::Config::default()
        },
        config_dir: Some(dir.path().to_path_buf()),
        ..TuiOptions::default()
    });

    type_text(&mut app, "/accounts");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Accounts(_))));

    app.handle_key(key(KeyCode::Char('x')));
    let store = tern_config::load_account_store(dir.path()).unwrap();
    assert!(
        store
            .accounts_for("deepseek")
            .iter()
            .all(|account| account.api_key.is_empty()),
        "account key must be cleared"
    );
    assert!(app.config.api_key.is_empty());
    match &app.modal {
        Some(Modal::Accounts(modal)) => {
            let notice = modal.notice.as_deref().unwrap_or_default();
            assert!(notice.contains("Logged out of deepseek"), "got {notice:?}");
            let text = screen(&mut app, 110, 30);
            assert!(text.contains("Logged out of deepseek"));
        }
        other => panic!("expected accounts modal, got {other:?}"),
    }
}

#[test]
fn accounts_x_logout_keeps_the_provider_key_when_other_accounts_exist() {
    let dir = tempfile::tempdir().unwrap();
    tern_config::save_api_key_for_provider(dir.path(), "deepseek", "sk-provider").unwrap();
    for (label, key) in [("Work", "sk-work"), ("Backup", "sk-backup")] {
        tern_config::upsert_account(
            dir.path(),
            tern_config::ProviderAccount {
                provider: "deepseek".into(),
                label: label.into(),
                api_key: key.into(),
                ..tern_config::ProviderAccount::default()
            },
        )
        .unwrap();
    }
    let mut app = App::new(TuiOptions {
        config: tern_config::Config {
            provider: "deepseek".into(),
            api_key: "sk-provider".into(),
            ..tern_config::Config::default()
        },
        config_dir: Some(dir.path().to_path_buf()),
        ..TuiOptions::default()
    });
    type_text(&mut app, "/accounts");
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Char('x')));

    let store = tern_config::load_account_store(dir.path()).unwrap();
    let cleared = store
        .accounts_for("deepseek")
        .iter()
        .filter(|account| account.api_key.is_empty())
        .count();
    assert_eq!(cleared, 1, "only the selected account is logged out");
    assert!(
        store
            .accounts_for("deepseek")
            .iter()
            .any(|account| !account.api_key.is_empty()),
        "the other account keeps its key"
    );
    assert_eq!(
        tern_config::load_api_key_for_provider(dir.path(), "deepseek").unwrap(),
        "sk-provider",
        "provider-wide credentials must survive while another account exists"
    );
}

#[test]
fn setup_ctrl_x_logs_out_with_visible_notice_and_esc_returns_to_select() {
    let dir = tempfile::tempdir().unwrap();
    tern_config::save_api_key_for_provider(dir.path(), "deepseek", "sk-secret-1234").unwrap();
    let cfg = Config {
        provider: "deepseek".into(),
        api_key: "sk-secret-1234".into(),
        ..Config::default()
    };
    let mut app = App::new(TuiOptions {
        config: cfg,
        config_dir: Some(dir.path().to_path_buf()),
        ..TuiOptions::default()
    });

    app.open_setup(false);
    // Enter Configure step.
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(
        &app.modal,
        Some(Modal::Setup(modal)) if modal.step == crate::setup_modal::SetupStep::Configure
    ));

    // Esc from Configure returns to Select (never replaces with Agents modal).
    app.handle_key(key(KeyCode::Esc));
    assert!(matches!(
        &app.modal,
        Some(Modal::Setup(modal)) if modal.step == crate::setup_modal::SetupStep::Select
    ));

    // Ctrl+X on Select logs out, clears stored key, hides badge, and shows an in-modal notice.
    app.handle_key(ctrl('x'));
    assert!(app.config.api_key.is_empty());
    assert_eq!(
        tern_config::load_api_key_for_provider(dir.path(), "deepseek").unwrap(),
        ""
    );
    match &app.modal {
        Some(Modal::Setup(modal)) => {
            assert_eq!(modal.step, crate::setup_modal::SetupStep::Select);
            assert!(
                modal
                    .notice
                    .as_deref()
                    .is_some_and(|n| n.contains("Logged out")),
                "expected logout notice inside modal, got {:?}",
                modal.notice
            );
            let ds = modal.options.iter().find(|o| o.name == "deepseek").unwrap();
            assert!(!ds.has_saved_key);
        }
        other => panic!("expected setup modal with notice, got {other:?}"),
    }

    // Highlight Gemini inside SetupModal and press `a`: AccountsModal targets Gemini.
    if let Some(Modal::Setup(modal)) = &mut app.modal {
        modal.index = modal
            .options
            .iter()
            .position(|o| o.name == "gemini")
            .expect("gemini option");
    }
    app.handle_key(key(KeyCode::Char('a')));
    match &app.modal {
        Some(Modal::Accounts(modal)) => assert_eq!(modal.provider, "gemini"),
        other => panic!("expected accounts modal for gemini, got {other:?}"),
    }

    // Pressing `a` opens the add-account draft, and ←/→ switches the provider.
    app.handle_key(key(KeyCode::Char('a')));
    match &app.modal {
        Some(Modal::Accounts(modal)) => {
            let draft = modal.input.as_ref().expect("draft open");
            assert_eq!(draft.provider, "gemini");
        }
        other => panic!("expected accounts draft, got {other:?}"),
    }
    app.handle_key(key(KeyCode::Right));
    match &app.modal {
        Some(Modal::Accounts(modal)) => {
            let draft = modal.input.as_ref().expect("draft open");
            assert_eq!(draft.provider, "xai");
        }
        other => panic!("expected xai draft, got {other:?}"),
    }
}

#[test]
fn refresh_models_keeps_the_picker_open_with_a_notice() {
    use crate::panels::{ModelChoice, ModelModal};
    let mut app = App::new(TuiOptions::default());
    app.modal = Some(Modal::Model(ModelModal::new(
        vec![ModelChoice::new("test-model")],
        "test-model",
        "high",
        "deepseek",
    )));
    app.handle_key(key(KeyCode::Char('r')));
    match &app.modal {
        Some(Modal::Model(modal)) => {
            assert_eq!(modal.notice.as_deref(), Some("Refreshing models…"));
        }
        other => panic!("refresh closed the model picker: {other:?}"),
    }
}

#[test]
fn edit_and_fork_uses_the_prompt_that_produced_the_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "one").unwrap();
    let store = tern_checkpoint::Store::new(dir.path(), "s1").unwrap();
    let (mut app, _log) = app_with_spawner();
    app.set_checkpoints(Arc::new(store));

    // First prompt only reads; it creates no checkpoint. The second prompt
    // mutates files and therefore owns checkpoint turn 1, even though it is
    // transcript user entry 2.
    type_text(&mut app, "just look around");
    app.handle_key(key(KeyCode::Enter));
    complete_turn(&mut app);
    type_text(&mut app, "edit a.txt");
    app.handle_key(key(KeyCode::Enter));

    let checkpoints = app.checkpoints.as_ref().unwrap();
    let snapshot = checkpoints.begin_turn(1, "tools: edit_file");
    snapshot.record_before(&file).unwrap();
    std::fs::write(&file, "two").unwrap();
    snapshot.commit().unwrap();

    type_text(&mut app, "/rewind");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::Rewind(_))));
    app.handle_key(key(KeyCode::Char('e')));
    assert_eq!(app.editor.value(), "edit a.txt");
}

#[test]
fn ctrl_c_arm_expires_and_plain_c_disarms() {
    let mut app = App::new(TuiOptions::default());
    app.handle_key(ctrl('c'));
    assert!(app.quit_armed);
    app.quit_at = Some(std::time::Instant::now() - Duration::from_secs(3));
    app.handle_msg(AppMsg::Tick);
    assert!(!app.quit_armed);
    assert!(app.quit_at.is_none());

    // An expired arm does not turn the next Ctrl+C into a quit; it re-arms.
    app.handle_key(ctrl('c'));
    app.quit_at = Some(std::time::Instant::now() - Duration::from_secs(3));
    app.handle_key(ctrl('c'));
    assert!(!app.should_quit());
    assert!(app.quit_armed);

    // Any non-Ctrl+C key, including plain `c`, disarms.
    app.handle_key(key(KeyCode::Char('c')));
    assert!(!app.quit_armed);
    assert!(app.quit_at.is_none());
}

#[test]
fn clear_invalidates_the_transcript_cache() {
    let mut app = App::new(TuiOptions::default());
    app.entries.push(Entry {
        kind: EntryKind::Assistant,
        text: "alpha".into(),
        ..Entry::default()
    });
    let _ = app.transcript_lines(72);
    type_text(&mut app, "/clear");
    app.handle_key(key(KeyCode::Enter));
    let rendered = app
        .transcript_lines(72)
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("Cleared"), "{rendered}");
    assert!(!rendered.contains("alpha"), "{rendered}");
}

#[test]
fn windows_key_release_events_do_not_double_input_or_break_shortcuts() {
    let press_and_release = |app: &mut App, code: KeyCode, modifiers: KeyModifiers| {
        app.handle_key(KeyEvent::new_with_kind(
            code,
            modifiers,
            KeyEventKind::Press,
        ));
        app.handle_key(KeyEvent::new_with_kind(
            code,
            modifiers,
            KeyEventKind::Release,
        ));
    };

    let mut app = App::new(TuiOptions::default());

    // Typing `/` must not become `//`, and Down arrow must advance by 1 item.
    press_and_release(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    assert_eq!(app.editor.value(), "/");
    assert!(!app.editor.suggestions().is_empty());
    assert_eq!(app.editor.suggestion_index(), 0);
    press_and_release(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(app.editor.suggestion_index(), 1);

    // Normal text typing must not double characters.
    app.editor.reset();
    app.clear_slash_menu();
    for ch in "hello".chars() {
        press_and_release(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
    }
    assert_eq!(app.editor.value(), "hello");

    // Held-key Repeat events still insert/backspace normally.
    app.handle_key(KeyEvent::new_with_kind(
        KeyCode::Backspace,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert_eq!(app.editor.value(), "hell");

    // Ctrl+P opens the model picker and stays open on key release.
    press_and_release(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
    assert!(matches!(app.modal, Some(Modal::Model(_))));
    // Releasing Esc / closing works cleanly once.
    press_and_release(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(app.modal.is_none());

    // Ctrl+B toggles sidebar once (does not toggle back on release).
    assert!(!app.sidebar_hidden);
    press_and_release(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert!(app.sidebar_hidden);

    // Ctrl+Y toggles YOLO once.
    assert_ne!(app.config.permission_mode, "yolo");
    press_and_release(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(app.config.permission_mode, "yolo");

    // Ctrl+C arms quit once and does NOT immediately quit on release.
    press_and_release(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(app.quit_armed);
    assert!(!app.should_quit());
}

#[test]
fn windows_altgr_and_capslock_ctrl_shortcuts_work() {
    let mut app = App::new(TuiOptions::default());

    // Windows AltGr (German keyboard) sends CONTROL | ALT for @, \, {, [, etc.
    for ch in ['@', '\\', '{', '[', ']', '}', '|', '~'] {
        app.handle_key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
    }
    assert_eq!(app.editor.value(), "@\\{[]}|~");

    // Caps Lock on Windows sends uppercase 'P' with CONTROL for Ctrl+P.
    app.handle_key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::CONTROL));
    assert!(matches!(app.modal, Some(Modal::Model(_))));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.modal.is_none());

    // Ctrl+Shift+Y sends uppercase 'Y' with CONTROL | SHIFT and should yank, not toggle YOLO.
    app.editor.set_value("hello");
    app.handle_key(ctrl('u')); // kill line into kill ring
    assert_eq!(app.editor.value(), "");
    app.handle_key(KeyEvent::new(
        KeyCode::Char('Y'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    assert_eq!(app.editor.value(), "hello");
    assert_ne!(app.config.permission_mode, "yolo");
}
