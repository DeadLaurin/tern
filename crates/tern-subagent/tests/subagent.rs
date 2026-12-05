//! Behavioural tests ported from `internal/subagent/subagent_test.go`.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use tern_permission::Mode;
use tern_provider::{ChatRequest, Role, marshal_canonical_request, system_tools_hash};
use tern_session::{SessionMeta, Store, SubagentLink};
use tern_subagent::{
    AGENT_EXPLORE, AGENT_GENERAL, AGENT_RESEARCH, ApprovalQueue, ApprovalRequest,
    EVENT_SUBAGENT_APPROVAL, Event, FnApprover, HARD_MAX_DEPTH, STATUS_CANCELLED, STATUS_DONE,
    STATUS_FAILED, STATUS_LIMIT_REACHED, STATUS_QUEUED, Task, TaskTool, builtin_definitions,
    with_depth, with_parent_tool_call_id,
};
use tern_tools::{Registry, Tool, ToolContext, ToolError, ToolResult, WriteTool};

use common::{
    call, call_id, controlled, engine, manager_with, mock_manager, read_file, text_script,
    tool_script, usage, write_file,
};

// ---------------------------------------------------------------------------
// direct steering
// ---------------------------------------------------------------------------

/// A tool that parks until the test releases it, so steering can be queued
/// while the agent is still mid-run.
#[derive(Debug)]
struct WaitTool {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Tool for WaitTool {
    fn name(&self) -> &'static str {
        "wait"
    }

    fn description(&self) -> &'static str {
        "Wait until released."
    }

    fn parameters_schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolResult, ToolError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(ToolResult::new("released"))
    }
}

#[tokio::test]
async fn steer_delivers_a_user_message_to_a_running_agent() {
    let dir = tempfile::TempDir::new().unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let events = Arc::new(Mutex::new(Vec::new()));

    let scripts = vec![
        tool_script(&[call("wait", json!({}))], "waiting", usage(1, 1, 1)),
        text_script("done", usage(1, 1, 1)),
    ];
    let definition = tern_subagent::Definition {
        name: AGENT_GENERAL.to_string(),
        description: "steering test agent".to_string(),
        system_prompt: "You are a test agent.".to_string(),
        tools: vec!["wait".to_string()],
        ..tern_subagent::Definition::default()
    };
    let registry = Registry::empty();
    registry.register(Arc::new(WaitTool {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    }));
    let events_sink = Arc::clone(&events);
    let (manager, mock) = mock_manager(dir.path(), scripts, move |cfg| {
        cfg.definitions = vec![definition];
        cfg.registry = Some(registry);
        cfg.emit = Some(Arc::new(move |event: Event| {
            events_sink.lock().unwrap().push(event);
        }));
    });

    let run = common::spawn_run(
        &manager,
        CancellationToken::new(),
        Task::new("steer mid-run", "do the work", AGENT_GENERAL),
    );
    started.notified().await;
    assert!(manager.is_active("agent-1"));
    assert!(manager.steer("agent-1", "  focus on the parser  "));
    assert!(manager.send_message("agent-1", "and keep it small"));
    assert!(!manager.steer("agent-1", "   "));
    assert!(!manager.steer("missing", "nope"));
    release.notify_one();

    let report = run.await.unwrap();
    assert_eq!(report.status, STATUS_DONE, "{report:?}");
    assert!(!manager.is_active("agent-1"));

    let requests = mock.requests();
    assert!(requests.len() >= 2, "expected a second model step");
    let second = &requests[1];
    assert!(
        second.messages.iter().any(|message| {
            message.role == Role::User
                && message
                    .content
                    .contains("[User steering]: focus on the parser")
        }),
        "steering missing from the next request: {:?}",
        second.messages
    );
    assert!(
        second.messages.iter().any(|message| {
            message.role == Role::User
                && message
                    .content
                    .contains("[User steering]: and keep it small")
        }),
        "second steering missing from the next request"
    );

    let saw_event = events.lock().unwrap().iter().any(|event| {
        event.event_type == tern_subagent::EVENT_SUBAGENT_STEP
            && event.detail == "Steering: focus on the parser"
    });
    assert!(saw_event, "no steering step event was emitted");
    manager.shutdown().await;
}

// ---------------------------------------------------------------------------
// isolated agents and git worktrees
// ---------------------------------------------------------------------------

/// Runs `git -C dir args...`, returning stdout or panicking with stderr.
fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("failed to run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Creates a temporary git repository with one committed file.
fn init_repo(dir: &std::path::Path) {
    write_file(&dir.join("a.txt"), "old\n");
    git(dir, &["init"]);
    git(dir, &["add", "a.txt"]);
    git(
        dir,
        &[
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=Tern Test",
            "commit",
            "-m",
            "init",
        ],
    );
}

#[tokio::test]
async fn clean_worktree_is_removed_after_the_run() {
    let dir = tempfile::TempDir::new().unwrap();
    init_repo(dir.path());
    let scripts = vec![text_script("nothing to change", usage(1, 1, 1))];
    let (manager, _mock) = mock_manager(dir.path(), scripts, |_| {});

    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("clean", "look around", AGENT_GENERAL).with_isolation("worktree"),
        )
        .await;
    assert_eq!(report.status, STATUS_DONE, "{report:?}");
    assert!(report.worktree_path.is_empty(), "{report:?}");
    assert!(!report.summary.contains("[Worktree changes"));

    let worktrees = git(dir.path(), &["worktree", "list", "--porcelain"]);
    assert_eq!(
        worktrees.matches("worktree ").count(),
        1,
        "clean worktree was not removed:\n{worktrees}"
    );
    assert!(!worktrees.contains("tern-wt-"), "{worktrees}");
    assert_eq!(read_file(&dir.path().join("a.txt")), "old\n");
    manager.shutdown().await;
}

#[tokio::test]
async fn dirty_worktree_is_retained_and_isolated_from_the_checkout() {
    let dir = tempfile::TempDir::new().unwrap();
    init_repo(dir.path());
    let scripts = vec![
        tool_script(
            &[call(
                "write",
                json!({"path": "added.txt", "content": "added\n"}),
            )],
            "",
            usage(1, 1, 1),
        ),
        text_script("wrote a file", usage(1, 1, 1)),
    ];
    let (manager, _mock) = mock_manager(dir.path(), scripts, |_| {});

    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("dirty", "add a file", AGENT_GENERAL)
                .with_tools(["write"])
                .with_isolation("worktree"),
        )
        .await;
    assert_eq!(report.status, STATUS_DONE, "{report:?}");
    assert!(!report.worktree_path.is_empty(), "{report:?}");
    let worktree = std::path::PathBuf::from(&report.worktree_path);
    assert!(worktree.join("added.txt").exists());
    assert!(!dir.path().join("added.txt").exists());
    assert_eq!(read_file(&dir.path().join("a.txt")), "old\n");
    assert!(
        report.summary.contains("[Worktree changes in"),
        "{report:?}"
    );
    assert_eq!(report.files_changed, vec!["added.txt".to_string()]);

    // The main checkout is untouched, and the worktree is registered.
    let status = git(dir.path(), &["status", "--porcelain"]);
    assert!(status.is_empty(), "main checkout is dirty:\n{status}");
    let worktrees = git(dir.path(), &["worktree", "list", "--porcelain"]);
    assert!(worktrees.contains("tern-wt-agent-1"), "{worktrees}");

    let _ = std::process::Command::new("git")
        .arg("-C")
        .arg(dir.path())
        .args(["worktree", "remove", "--force"])
        .arg(&worktree)
        .status();
    let _ = std::fs::remove_dir_all(&worktree);
    manager.shutdown().await;
}

#[tokio::test]
async fn worktree_isolation_outside_git_fails_cleanly() {
    let dir = tempfile::TempDir::new().unwrap();
    let (manager, mock) = mock_manager(dir.path(), vec![], |_| {});
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("outside git", "edit", AGENT_GENERAL).with_isolation("worktree"),
        )
        .await;
    assert_eq!(report.status, STATUS_FAILED, "{report:?}");
    assert!(report.error.contains("git repository"), "{report:?}");
    assert_eq!(mock.calls(), 0, "agent ran despite failed isolation");
    manager.shutdown().await;
}

// ---------------------------------------------------------------------------
// definitions and loader (continued)
// ---------------------------------------------------------------------------

#[test]
fn builtin_definitions_are_deterministic() {
    let defs = builtin_definitions();
    assert_eq!(defs, builtin_definitions());
    let names: Vec<&str> = defs.iter().map(|def| def.name.as_str()).collect();
    assert_eq!(names, vec!["explore", "general", "research", "review"]);

    let explore = &defs[0];
    for forbidden in ["write", "edit", "multi_edit"] {
        assert!(!explore.tools.iter().any(|tool| tool == forbidden));
    }
    let general = &defs[1];
    assert!(!general.tools.iter().any(|tool| tool == "task"));
    assert!(!general.tools.iter().any(|tool| tool == "ask_user"));
    let research = &defs[2];
    assert_eq!(research.name, AGENT_RESEARCH);
    assert!(research.tools.contains(&"web_search".to_string()));
    assert!(research.tools.contains(&"web_fetch".to_string()));
    assert!(research.system_prompt.contains("Sources"));
}

#[test]
fn loader_custom_and_project_override() {
    let global = tempfile::TempDir::new().unwrap();
    let work = tempfile::TempDir::new().unwrap();
    write_file(
        &global.path().join("agents/docs.md"),
        "---\nname: docs\ndescription: Global docs agent\ntools: [read, grep]\nmodel: deepseek-flash\nmax_steps: 7\npermission: plan\n---\nYou are the global docs agent.\n",
    );
    write_file(
        &work.path().join(".tern/agents/docs.md"),
        "---\nname: docs\ndescription: Project docs agent\ntools: write, read\npermission: ask\n---\nYou are the project docs agent.\n",
    );
    write_file(
        &work.path().join(".tern/agents/audit.md"),
        "Audit the code.\n",
    );

    let defs = tern_subagent::Loader::new(global.path(), work.path())
        .with_trust_check(Arc::new(|_path| Ok(true)))
        .load()
        .unwrap();

    let docs = defs.iter().find(|def| def.name == "docs").unwrap();
    let audit = defs.iter().find(|def| def.name == "audit").unwrap();
    assert_eq!(docs.description, "Project docs agent");
    assert_eq!(docs.system_prompt, "You are the project docs agent.");
    assert_eq!(docs.tools, vec!["read", "write"]);
    assert_eq!(docs.permission, "ask");
    assert!(!docs.builtin);
    assert_eq!(audit.description, "Audit the code.");
}

#[test]
fn loader_missing_dirs_only_return_builtins() {
    let missing = tempfile::TempDir::new().unwrap();
    let nope = tempfile::TempDir::new().unwrap();
    let defs =
        tern_subagent::load_definitions(missing.path().join("missing"), nope.path().join("nope"))
            .unwrap();
    assert_eq!(defs.len(), 4);
}

// ---------------------------------------------------------------------------
// locks and isolated workcopy
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_locker_blocks_then_releases() {
    let locker = tern_subagent::PathLocker::new();
    let cancel = CancellationToken::new();
    let release = locker.acquire(&cancel, "a.txt").await.unwrap();
    let err = locker.try_acquire("a.txt").unwrap_err();
    assert!(err.to_string().contains("already being edited"), "{err}");
    assert!(locker.is_locked("a.txt"));

    let waiting = {
        let locker = locker.clone();
        tokio::spawn(async move {
            let release = locker.acquire(&CancellationToken::new(), "a.txt").await;
            release.is_ok()
        })
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !waiting.is_finished(),
        "second acquire succeeded while locked"
    );

    drop(release);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap()
    );
    assert!(!locker.is_locked("a.txt"));

    let held = locker.try_acquire("b.txt").unwrap();
    let cancelled = CancellationToken::new();
    let limited = locker.acquire(&cancelled, "b.txt");
    tokio::pin!(limited);
    // Cancel from a timer so the acquire path is exercised.
    let timer = {
        let cancelled = cancelled.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancelled.cancel();
        })
    };
    let err = limited.await.unwrap_err();
    assert!(matches!(
        err,
        tern_subagent::PathLockError::Cancelled { .. }
    ));
    timer.await.unwrap();
    drop(held);
}

#[test]
fn workcopy_patch_reports_added_deleted_and_edited() {
    let dir = tempfile::TempDir::new().unwrap();
    write_file(&dir.path().join("keep.txt"), "same\n");
    write_file(&dir.path().join("edit.txt"), "old\n");
    write_file(&dir.path().join("delete.txt"), "gone\n");
    write_file(&dir.path().join("node_modules/skip.js"), "ignored\n");

    let workcopy = tern_subagent::Workcopy::prepare(dir.path()).unwrap();
    assert!(!workcopy.dir().join("node_modules").exists());

    write_file(&workcopy.dir().join("edit.txt"), "new\n");
    write_file(&workcopy.dir().join("added.txt"), "added\n");
    std::fs::remove_file(workcopy.dir().join("delete.txt")).unwrap();

    let (patch, changed) = workcopy.patch().unwrap();
    assert_eq!(changed, vec!["added.txt", "delete.txt", "edit.txt"]);
    for want in [
        "--- a/added.txt",
        "+added",
        "--- a/delete.txt",
        "-gone",
        "--- a/edit.txt",
        "-old",
        "+new",
    ] {
        assert!(patch.contains(want), "patch missing {want:?}:\n{patch}");
    }
    assert!(!patch.contains("keep.txt"));
}

// ---------------------------------------------------------------------------
// approvals
// ---------------------------------------------------------------------------

#[tokio::test]
async fn approval_queue_serializes_prompts() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&active);
    let peak_seen = Arc::clone(&peak);
    let queue = ApprovalQueue::with_approver(Arc::new(FnApprover::new(move |request, _| {
        assert!(!request.diff_preview.is_empty(), "missing diff preview");
        let seen = Arc::clone(&seen);
        let peak_seen = Arc::clone(&peak_seen);
        Box::pin(async move {
            let current = seen.fetch_add(1, Ordering::SeqCst) + 1;
            peak_seen.fetch_max(current, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
            seen.fetch_sub(1, Ordering::SeqCst);
            Ok(true)
        })
    })));

    let mut handles = Vec::new();
    for index in 0..6 {
        let queue = queue.clone();
        handles.push(tokio::spawn(async move {
            queue
                .ask(
                    &CancellationToken::new(),
                    ApprovalRequest {
                        agent_id: format!("agent-{index}"),
                        agent_type: AGENT_GENERAL.to_string(),
                        task_description: "edit files".to_string(),
                        tool_name: "write".to_string(),
                        detail: "a.txt".to_string(),
                        diff_preview: "--- a/a.txt\n+++ b/a.txt\n".to_string(),
                        reason: "ask".to_string(),
                    },
                )
                .await
        }));
    }
    for handle in handles {
        assert!(handle.await.unwrap().unwrap());
    }
    assert_eq!(peak.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn approval_queue_without_approver_denies() {
    let queue = ApprovalQueue::new();
    let err = queue
        .ask(&CancellationToken::new(), ApprovalRequest::default())
        .await
        .unwrap_err();
    assert_eq!(err, tern_subagent::ApprovalError::NoApprover);

    let queue = ApprovalQueue::with_approver(Arc::new(FnApprover::new(|_, cancel| {
        Box::pin(async move {
            cancel.cancelled().await;
            Err(tern_subagent::ApprovalError::Cancelled)
        })
    })));
    let cancel = CancellationToken::new();
    let ask = {
        let queue = queue.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { queue.ask(&cancel, ApprovalRequest::default()).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancel.cancel();
    let err = ask.await.unwrap().unwrap_err();
    assert_eq!(err, tern_subagent::ApprovalError::Cancelled);
}

// ---------------------------------------------------------------------------
// manager and runner
// ---------------------------------------------------------------------------

#[tokio::test]
async fn parallel_runs_respect_the_concurrency_limit() {
    let dir = tempfile::TempDir::new().unwrap();
    let (provider, _started) = controlled(false, Duration::from_millis(40));

    let running = Arc::new(AtomicUsize::new(0));
    let max_running = Arc::new(AtomicUsize::new(0));
    let saw_queued = Arc::new(AtomicBool::new(false));
    let running_sink = Arc::clone(&running);
    let max_sink = Arc::clone(&max_running);
    let queued_sink = Arc::clone(&saw_queued);

    let manager = manager_with(dir.path(), provider, move |cfg| {
        cfg.max_agents = 2;
        cfg.emit = Some(Arc::new(move |event: Event| {
            match event.event_type.as_str() {
                tern_subagent::EVENT_SUBAGENT_START => {
                    if event.status == STATUS_QUEUED {
                        queued_sink.store(true, Ordering::SeqCst);
                    } else if event.status == tern_subagent::STATUS_RUNNING {
                        let current = running_sink.fetch_add(1, Ordering::SeqCst) + 1;
                        max_sink.fetch_max(current, Ordering::SeqCst);
                    }
                }
                tern_subagent::EVENT_SUBAGENT_END => {
                    running_sink.fetch_sub(1, Ordering::SeqCst);
                }
                _ => {}
            }
        }));
    });

    let mut handles = Vec::new();
    for index in 0..3 {
        let cancel = CancellationToken::new();
        handles.push(common::spawn_run(
            &manager,
            cancel,
            Task::new(format!("task {index}"), "do work", AGENT_EXPLORE),
        ));
    }
    for handle in handles {
        let report = handle.await.unwrap();
        assert_eq!(report.status, STATUS_DONE, "{report:?}");
    }
    assert_eq!(max_running.load(Ordering::SeqCst), 2);
    assert!(
        saw_queued.load(Ordering::SeqCst),
        "never observed queued status"
    );
    manager.shutdown().await;
}

#[tokio::test]
async fn queueing_at_limit_and_cancel_one() {
    let dir = tempfile::TempDir::new().unwrap();
    let (provider, mut started) = controlled(true, Duration::ZERO);
    let provider_ref = Arc::clone(&provider);
    let manager = manager_with(dir.path(), provider, |cfg| cfg.max_agents = 1);

    let first = common::spawn_run(
        &manager,
        CancellationToken::new(),
        Task::new("blocked", "wait", AGENT_EXPLORE),
    );
    started.recv().await.expect("first agent never started");

    let second = common::spawn_run(
        &manager,
        CancellationToken::new(),
        Task::new("queued", "wait", AGENT_EXPLORE),
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let list = manager.list();
        if list.len() == 2 && list[1].status == STATUS_QUEUED {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "second agent never queued: {list:?}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let list = manager.list();
    assert_eq!(list.len(), 2);
    assert_eq!(list[1].status, STATUS_QUEUED);
    assert!(manager.cancel_one(&list[0].id));

    let report = tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .expect("cancelled agent did not return")
        .unwrap();
    assert_eq!(report.status, STATUS_CANCELLED, "{report:?}");

    provider_ref.release();
    let report = tokio::time::timeout(Duration::from_secs(2), second)
        .await
        .expect("queued agent did not finish")
        .unwrap();
    assert_eq!(report.status, STATUS_DONE, "{report:?}");
    manager.shutdown().await;
}

#[tokio::test]
async fn cancel_all_stops_everything_and_refuses_new_work() {
    let dir = tempfile::TempDir::new().unwrap();
    let (provider, mut started) = controlled(true, Duration::ZERO);
    let manager = manager_with(dir.path(), provider, |cfg| cfg.max_agents = 2);

    let mut handles = Vec::new();
    for index in 0..2 {
        handles.push(common::spawn_run(
            &manager,
            CancellationToken::new(),
            Task::new(format!("task {index}"), "wait", AGENT_EXPLORE),
        ));
    }
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(1), started.recv())
            .await
            .expect("agent did not start")
            .expect("start channel closed");
    }
    assert_eq!(manager.cancel_all(), 2);
    for handle in handles {
        let report = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("cancelled agent did not return")
            .unwrap();
        assert_eq!(report.status, STATUS_CANCELLED, "{report:?}");
    }
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("late", "x", AGENT_EXPLORE),
        )
        .await;
    assert_eq!(report.status, STATUS_CANCELLED);
    manager.wait().await;
}

#[tokio::test]
async fn timeout_returns_a_limit_report() {
    let dir = tempfile::TempDir::new().unwrap();
    let (provider, _started) = controlled(true, Duration::ZERO);
    let manager = manager_with(dir.path(), provider, |_| {});
    let started_at = std::time::Instant::now();
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("slow", "wait", AGENT_EXPLORE).with_timeout(Duration::from_millis(50)),
        )
        .await;
    assert_eq!(report.status, STATUS_LIMIT_REACHED, "{report:?}");
    assert!(report.error.contains("timed out"), "{}", report.error);
    assert!(started_at.elapsed() < Duration::from_secs(2));
    manager.shutdown().await;
}

#[tokio::test]
async fn step_limit_returns_a_partial_report() {
    let dir = tempfile::TempDir::new().unwrap();
    write_file(&dir.path().join("a.txt"), "hello\n");
    let scripts = vec![tool_script(
        &[call("read", json!({"path": "a.txt"}))],
        "starting work",
        usage(10, 5, 5),
    )];
    let (manager, _mock) = mock_manager(dir.path(), scripts, |_| {});
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("limited", "read", AGENT_EXPLORE).with_max_steps(1),
        )
        .await;
    assert_eq!(report.status, STATUS_LIMIT_REACHED, "{report:?}");
    assert!(
        report.summary.contains("starting work"),
        "{}",
        report.summary
    );
    assert!(report.error.contains("step limit"), "{}", report.error);
    assert_eq!(report.steps, 1);
    assert_eq!(report.files_read, vec!["a.txt"]);
    manager.shutdown().await;
}

#[tokio::test]
async fn budget_limit_stops_the_run() {
    let dir = tempfile::TempDir::new().unwrap();
    let scripts = vec![text_script("expensive", usage(10, 10, 10))];
    let (manager, _mock) = mock_manager(dir.path(), scripts, |cfg| {
        cfg.max_cost_usd = 0.000001;
        cfg.cost_fn = Some(Arc::new(|_model, _usage| 1.0));
    });
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("cost", "go", AGENT_EXPLORE),
        )
        .await;
    assert_eq!(report.status, STATUS_LIMIT_REACHED, "{report:?}");
    assert!(report.error.contains("budget"), "{}", report.error);
    assert_eq!(report.cost_usd, 1.0);
    manager.shutdown().await;
}

struct PanicTool;

#[async_trait]
impl Tool for PanicTool {
    fn name(&self) -> &'static str {
        "read"
    }

    fn description(&self) -> &'static str {
        "panics"
    }

    fn parameters_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolResult, ToolError> {
        panic!("tool exploded");
    }
}

#[tokio::test]
async fn panicking_tools_are_recovered() {
    let dir = tempfile::TempDir::new().unwrap();
    let registry = common::test_registry();
    registry.register(Arc::new(PanicTool));
    let scripts = vec![tool_script(
        &[call("read", json!({"path": "x"}))],
        "",
        usage(1, 1, 1),
    )];
    let (manager, _mock) = mock_manager(dir.path(), scripts, move |cfg| {
        cfg.registry = Some(registry);
    });
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("panic", "trigger", AGENT_EXPLORE).with_tools(["read"]),
        )
        .await;
    assert_eq!(report.status, STATUS_FAILED, "{report:?}");
    assert!(report.error.contains("panic"), "{}", report.error);
    manager.shutdown().await;
}

#[tokio::test]
async fn depth_is_capped() {
    let dir = tempfile::TempDir::new().unwrap();
    let (manager, _mock) = mock_manager(dir.path(), Vec::new(), |cfg| cfg.max_depth = 1);
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("nested", "x", AGENT_EXPLORE).with_depth(1),
        )
        .await;
    assert_eq!(report.status, STATUS_FAILED);
    assert!(report.error.contains("depth"), "{}", report.error);

    let (hard, _mock) = mock_manager(dir.path(), Vec::new(), |cfg| cfg.max_depth = 99);
    assert_eq!(hard.config().max_depth, HARD_MAX_DEPTH);
    hard.shutdown().await;
    manager.shutdown().await;
}

// ---------------------------------------------------------------------------
// prefix stability and transcripts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn same_type_agents_share_a_prefix() {
    let dir = tempfile::TempDir::new().unwrap();
    let scripts = vec![
        text_script("result one", usage(5, 5, 5)),
        text_script("result two", usage(5, 5, 5)),
    ];
    let (manager, mock) = mock_manager(dir.path(), scripts, |_| {});
    let cancel = CancellationToken::new();
    let first = manager
        .run(&cancel, Task::new("one", "find auth", AGENT_EXPLORE))
        .await;
    let second = manager
        .run(&cancel, Task::new("two", "find sessions", AGENT_EXPLORE))
        .await;
    assert_eq!(first.status, STATUS_DONE);
    assert_eq!(second.status, STATUS_DONE);

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let hash_a = system_tools_hash(&requests[0]).unwrap();
    let hash_b = system_tools_hash(&requests[1]).unwrap();
    assert_eq!(hash_a, hash_b, "same-type prefixes differ");
    assert_eq!(
        requests[0].messages[0].content,
        requests[1].messages[0].content
    );
    assert_ne!(
        requests[0].messages[1].content,
        requests[1].messages[1].content
    );
    assert!(!requests[0].messages[0].content.contains("find auth"));
    manager.shutdown().await;
}

#[tokio::test]
async fn parent_canonical_request_is_unchanged() {
    let dir = tempfile::TempDir::new().unwrap();
    let request = ChatRequest {
        model: "deepseek-flash".to_string(),
        messages: vec![
            tern_provider::Message::system("parent system"),
            tern_provider::Message::user("parent task"),
        ],
        tools: common::test_registry().definitions(),
        ..ChatRequest::default()
    };
    let before = marshal_canonical_request(&request).unwrap();

    let scripts = vec![text_script("child", usage(1, 1, 1))];
    let (manager, _mock) = mock_manager(dir.path(), scripts, |_| {});
    let _ = manager
        .run(
            &CancellationToken::new(),
            Task::new("child", "x", AGENT_EXPLORE),
        )
        .await;

    let after = marshal_canonical_request(&request).unwrap();
    assert_eq!(before, after);
    manager.shutdown().await;
}

#[tokio::test]
async fn child_transcripts_are_persisted_and_reopenable() {
    let dir = tempfile::TempDir::new().unwrap();
    let store_dir = tempfile::TempDir::new().unwrap();
    let store = Store::new(store_dir.path()).unwrap();
    let parent = store
        .create(SessionMeta {
            id: "parent".to_string(),
            work_dir: dir.path().display().to_string(),
            model: "deepseek-flash".to_string(),
            name: "p".to_string(),
            ..SessionMeta::default()
        })
        .unwrap();
    for message in [
        tern_provider::Message::system("parent system"),
        tern_provider::Message::user("parent user"),
        tern_provider::Message::assistant("parent answer"),
    ] {
        parent.append_message(message).unwrap();
    }
    let parent_before = parent.replay_messages();

    let scripts = vec![text_script("child answer", usage(1, 2, 3))];
    let (manager, _mock) = mock_manager(dir.path(), scripts, |cfg| {
        cfg.session = Some(Arc::new(parent));
    });
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("child", "child prompt", AGENT_EXPLORE).with_parent_tool_call_id("call-1"),
        )
        .await;
    assert_eq!(report.status, STATUS_DONE, "{report:?}");

    let session = manager.config().session.clone().unwrap();
    let children = session.list_children().unwrap();
    assert_eq!(children.len(), 1);
    let child = &children[0];
    assert_eq!(child.meta().parent_tool_call_id, "call-1");
    assert_eq!(child.meta().parent_session_id, "parent");

    let child_messages = child.replay_messages();
    assert_eq!(child_messages.len(), 3);
    assert_eq!(
        child_messages[0].content,
        builtin_definitions()[0].system_prompt
    );
    assert_eq!(child_messages[1].content, "child prompt");
    assert_eq!(child_messages[2].content, "child answer");

    let (total, cost) = session.total_usage();
    assert_eq!(total.total_tokens, 6);
    assert!(cost > 0.0, "rolled-up cost was {cost}");

    let reopened = store.open("parent").unwrap();
    assert_eq!(reopened.replay_messages(), parent_before);
    let reopened_children = reopened.list_children().unwrap();
    assert_eq!(reopened_children.len(), 1);
    assert_eq!(reopened_children[0].replay_messages(), child_messages);
    let links: Vec<SubagentLink> = reopened.subagents();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].status, STATUS_DONE);
    assert_eq!(links[0].agent_id, report.agent_id);

    // The manager can hand the child transcript back to the UI/CLI.
    let transcript = manager.transcript(&report.agent_id).expect("transcript");
    assert_eq!(
        transcript.id(),
        format!("parent.sub.{}", report.agent_id),
        "unexpected child transcript id"
    );
    // Status and report accessors agree with the finished run.
    let status = manager.get(&report.agent_id).expect("agent status");
    assert_eq!(status.status, STATUS_DONE);
    assert_eq!(status.summary, report.summary);
    assert_eq!(manager.list_statuses().len(), 1);
    assert_eq!(manager.get_report(&report.agent_id).as_ref(), Some(&report));
    assert!(manager.report(&report.agent_id).is_some());
    assert_eq!(manager.reports(), vec![report.clone()]);
    manager.close().await;
}

// ---------------------------------------------------------------------------
// file locks, isolation and permissions
// ---------------------------------------------------------------------------

struct SlowWriteTool {
    delay: Duration,
}

#[async_trait]
impl Tool for SlowWriteTool {
    fn name(&self) -> &'static str {
        "write"
    }

    fn description(&self) -> &'static str {
        "slow write"
    }

    fn parameters_schema(&self) -> Value {
        WriteTool::new().parameters_schema()
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        tokio::time::sleep(self.delay).await;
        WriteTool::new().execute(ctx, args).await
    }
}

#[tokio::test]
async fn concurrent_write_agents_take_the_path_lock() {
    let dir = tempfile::TempDir::new().unwrap();
    let registry = common::test_registry();
    registry.register(Arc::new(SlowWriteTool {
        delay: Duration::from_millis(60),
    }));
    let scripts = vec![
        tool_script(
            &[call_id(
                "a",
                "write",
                json!({"path": "same.txt", "content": "A\n"}),
            )],
            "",
            usage(1, 1, 1),
        ),
        tool_script(
            &[call_id(
                "b",
                "write",
                json!({"path": "same.txt", "content": "B\n"}),
            )],
            "",
            usage(1, 1, 1),
        ),
        text_script("A done", usage(1, 1, 1)),
        text_script("B done", usage(1, 1, 1)),
    ];
    let (manager, mock) = mock_manager(dir.path(), scripts, move |cfg| {
        cfg.registry = Some(registry);
        cfg.max_agents = 2;
    });

    let mut handles = Vec::new();
    for _ in 0..2 {
        handles.push(common::spawn_run(
            &manager,
            CancellationToken::new(),
            Task::new("write", "write", AGENT_GENERAL).with_tools(["write"]),
        ));
    }
    for handle in handles {
        let report = handle.await.unwrap();
        assert_eq!(report.status, STATUS_DONE, "{report:?}");
    }
    let content = read_file(&dir.path().join("same.txt"));
    assert!(
        content == "A\n" || content == "B\n",
        "unexpected content {content:?}"
    );
    assert!(
        common::tool_messages(&mock)
            .iter()
            .any(|message| message.contains("already being edited")),
        "expected a concurrent write to be rejected by the path lock"
    );
    assert!(!manager.locker().is_locked(dir.path().join("same.txt")));
    manager.shutdown().await;
}

#[tokio::test]
async fn isolated_agents_return_a_patch() {
    let dir = tempfile::TempDir::new().unwrap();
    write_file(&dir.path().join("edit.txt"), "old\n");
    let scripts = vec![
        tool_script(
            &[
                call("write", json!({"path": "added.txt", "content": "added\n"})),
                call(
                    "edit",
                    json!({"path": "edit.txt", "old_string": "old", "new_string": "new"}),
                ),
            ],
            "",
            usage(2, 2, 2),
        ),
        text_script("done", usage(1, 1, 1)),
    ];
    let (manager, _mock) = mock_manager(dir.path(), scripts, |_| {});
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("isolated", "edit", AGENT_GENERAL)
                .with_tools(["write", "edit"])
                .with_isolated(true),
        )
        .await;
    assert_eq!(report.status, STATUS_DONE, "{report:?}");
    assert!(!dir.path().join("added.txt").exists());
    assert_eq!(read_file(&dir.path().join("edit.txt")), "old\n");
    for want in [
        "--- a/added.txt",
        "+added",
        "--- a/edit.txt",
        "-old",
        "+new",
    ] {
        assert!(
            report.patch.contains(want),
            "patch missing {want:?}:\n{}",
            report.patch
        );
    }
    assert!(report.files_changed.contains(&"added.txt".to_string()));
    assert!(report.files_changed.contains(&"edit.txt".to_string()));
    manager.shutdown().await;
}

#[tokio::test]
async fn approvals_are_routed_with_a_diff_preview() {
    let dir = tempfile::TempDir::new().unwrap();
    write_file(&dir.path().join("a.txt"), "old\n");
    let seen: Arc<Mutex<Option<ApprovalRequest>>> = Arc::new(Mutex::new(None));
    let capture = Arc::clone(&seen);
    let approvals = Arc::new(ApprovalQueue::with_approver(Arc::new(FnApprover::new(
        move |request, _| {
            *capture.lock().unwrap() = Some(request);
            Box::pin(async move { Ok(true) })
        },
    ))));

    let labels_ok = Arc::new(AtomicBool::new(false));
    let labels = Arc::clone(&labels_ok);
    let scripts = vec![
        tool_script(
            &[call("write", json!({"path": "a.txt", "content": "new\n"}))],
            "",
            usage(1, 1, 1),
        ),
        text_script("written", usage(1, 1, 1)),
    ];
    let work = dir.path().to_path_buf();
    let closure_work = work.clone();
    let (manager, _mock) = mock_manager(&work, scripts, move |cfg| {
        cfg.approvals = Some(approvals);
        cfg.permission = Some(engine(&closure_work, Mode::Ask));
        cfg.emit = Some(Arc::new(move |event: Event| {
            if event.event_type == EVENT_SUBAGENT_APPROVAL {
                assert!(!event.agent_id.is_empty(), "missing agent id");
                assert_eq!(event.agent_type, AGENT_GENERAL);
                assert_eq!(event.current_tool, "write");
                labels.store(true, Ordering::SeqCst);
            }
        }));
    });
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("approval task", "write", AGENT_GENERAL).with_tools(["write"]),
        )
        .await;
    assert_eq!(report.status, STATUS_DONE, "{report:?}");
    assert!(labels_ok.load(Ordering::SeqCst));
    let request = seen
        .lock()
        .unwrap()
        .clone()
        .expect("approver was not called");
    assert!(!request.agent_id.is_empty());
    assert_eq!(request.agent_type, AGENT_GENERAL);
    assert_eq!(request.task_description, "approval task");
    assert_eq!(request.tool_name, "write");
    assert!(
        request.diff_preview.contains("-old"),
        "{}",
        request.diff_preview
    );
    assert!(
        request.diff_preview.contains("+new"),
        "{}",
        request.diff_preview
    );
    assert_eq!(read_file(&dir.path().join("a.txt")), "new\n");
    manager.shutdown().await;
}

#[tokio::test]
async fn permissions_never_escalate_and_plan_mode_is_read_only() {
    let dir = tempfile::TempDir::new().unwrap();
    write_file(&dir.path().join("a.txt"), "old\n");

    // A child cannot escalate ask -> yolo.
    let approvals = Arc::new(ApprovalQueue::with_approver(Arc::new(
        FnApprover::always_deny(),
    )));
    let scripts = vec![
        tool_script(
            &[call(
                "write",
                json!({"path": "a.txt", "content": "escalated\n"}),
            )],
            "",
            usage(1, 1, 1),
        ),
        text_script("denied", usage(1, 1, 1)),
    ];
    let work = dir.path().to_path_buf();
    let closure_work = work.clone();
    let (manager, _mock) = mock_manager(&work, scripts, move |cfg| {
        cfg.approvals = Some(approvals);
        cfg.permission = Some(engine(&closure_work, Mode::Ask));
    });
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("no escalation", "write", AGENT_GENERAL)
                .with_tools(["write"])
                .with_approval_mode("yolo"),
        )
        .await;
    assert_eq!(report.status, STATUS_DONE, "{report:?}");
    assert_eq!(read_file(&dir.path().join("a.txt")), "old\n");
    manager.shutdown().await;

    // Plan mode forces read-only even when the parent is in yolo mode.
    let scripts = vec![
        tool_script(
            &[call("write", json!({"path": "a.txt", "content": "plan\n"}))],
            "",
            usage(1, 1, 1),
        ),
        text_script("blocked", usage(1, 1, 1)),
    ];
    let (manager, _mock) = mock_manager(dir.path(), scripts, |cfg| {
        cfg.plan_mode = true;
        cfg.permission = Some(engine(dir.path(), Mode::Yolo));
    });
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("plan", "write", AGENT_GENERAL).with_tools(["write"]),
        )
        .await;
    assert_eq!(report.status, STATUS_DONE, "{report:?}");
    assert_eq!(read_file(&dir.path().join("a.txt")), "old\n");
    manager.shutdown().await;
}

#[tokio::test]
async fn read_only_agents_cannot_run_mutating_bash() {
    let dir = tempfile::TempDir::new().unwrap();
    let scripts = vec![
        tool_script(
            &[call("bash", json!({"command": "touch should-not-exist"}))],
            "",
            usage(1, 1, 1),
        ),
        text_script("blocked", usage(1, 1, 1)),
    ];
    let (manager, _mock) = mock_manager(dir.path(), scripts, |_| {});
    let report = manager
        .run(
            &CancellationToken::new(),
            Task::new("bash", "touch", AGENT_EXPLORE).with_tools(["bash"]),
        )
        .await;
    assert_eq!(report.status, STATUS_DONE, "{report:?}");
    assert!(!dir.path().join("should-not-exist").exists());
    manager.shutdown().await;
}

// ---------------------------------------------------------------------------
// task tool
// ---------------------------------------------------------------------------

#[tokio::test]
async fn task_tool_delegates_and_truncates_once() {
    let dir = tempfile::TempDir::new().unwrap();
    let scripts = vec![
        text_script("delegated answer", usage(3, 3, 3)),
        text_script("delegated answer", usage(3, 3, 3)),
    ];
    let (manager, _mock) = mock_manager(dir.path(), scripts, |_| {});
    let tool = TaskTool::new(Arc::clone(&manager));
    assert_eq!(tool.name(), "task");
    assert!(tool.is_parallel_safe());

    let description = tool.description();
    for want in [
        "explore",
        "general",
        "research",
        "review",
        "self-contained",
        "Do NOT delegate",
    ] {
        assert!(description.contains(want), "description missing {want:?}");
    }

    let ctx = ToolContext::new(dir.path());
    let args = json!({
        "description": "delegated task",
        "prompt": "answer this",
        "agent": AGENT_EXPLORE,
    });
    let result = with_parent_tool_call_id(
        "call-7",
        with_depth(0, async { tool.execute(&ctx, args.clone()).await }),
    )
    .await
    .unwrap();
    assert!(
        result.output.contains("delegated answer"),
        "{}",
        result.output
    );
    assert_eq!(result.metadata["status"], json!(STATUS_DONE));
    assert!(!result.metadata["agent_id"].as_str().unwrap().is_empty());

    // Truncation happens exactly once, at append time.
    let capped = ToolContext::new(dir.path()).with_output_cap(40);
    let result = tool.execute(&capped, args).await.unwrap();
    assert_eq!(result.output.matches("truncated: showing").count(), 1);
    manager.shutdown().await;
}
