//! Parity, slash-command, and integration endpoint tests.

mod common;

use std::process::Command;
use std::sync::Arc;

use axum::http::{Method, StatusCode};
use serde_json::json;
use tempfile::TempDir;

use tern_checkpoint::Store as CheckpointStore;
use tern_ext::Manager as McpManager;
use tern_provider::Message;
use tern_serve::Server;

use common::{
    Env, header_value, json_body, new_env, new_plain_server, request, text_body, text_turn,
    wait_for_idle,
};

#[tokio::test]
async fn git_status_diff_and_commit_endpoints() {
    let repo = init_git_repo();
    std::fs::write(repo.path().join("hello.txt"), "hello\nworld\n").unwrap();
    std::fs::write(
        repo.path().join("wrangler.toml"),
        "name = \"demo\"\npages_build_output_dir = \"dist\"\n",
    )
    .unwrap();

    let server = new_plain_server(repo.path());
    let app = server.router();

    let response = request(&app, Method::GET, "/api/git/status?remote=0", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["git"]["is_repo"], json!(true));
    assert_eq!(body["git"]["branch"], json!("main"));
    assert_eq!(body["git"]["files"].as_array().unwrap().len(), 2);
    assert_eq!(body["cloudflare"]["detected"], json!(true));
    assert_eq!(body["cloudflare"]["kind"], json!("pages"));
    assert_eq!(body["cloudflare"]["project_name"], json!("demo"));

    let response = request(&app, Method::GET, "/api/git/diff?path=hello.txt", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let diff = text_body(response).await;
    assert!(diff.contains("+world"), "diff: {diff}");

    let response = request(
        &app,
        Method::POST,
        "/api/git/commit",
        Some(json!({ "message": "test: update hello", "stage_all": true })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["git"]["files"].as_array().unwrap().len(), 0);
    assert!(!body["result"]["sha"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn parity_smoke_endpoints_without_optional_managers() {
    let dir = TempDir::new().unwrap();
    let server = new_plain_server(dir.path());
    let app = server.router();

    for endpoint in [
        "/api/checkpoints",
        "/api/mcp",
        "/api/queue",
        "/api/commands",
    ] {
        let response = request(&app, Method::GET, endpoint, None, &[]).await;
        assert_eq!(response.status(), StatusCode::OK, "GET {endpoint}");
    }

    let response = request(
        &app,
        Method::POST,
        "/api/queue",
        Some(json!({ "action": "clear" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["cleared"], json!(0));

    // No checkpoint store: rewind and undo are unavailable.
    for endpoint in ["/api/rewind", "/api/undo"] {
        let response = request(
            &app,
            Method::POST,
            endpoint,
            Some(json!({ "turn_id": 1 })),
            &[],
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{endpoint}"
        );
    }

    // No session: export is unavailable.
    let response = request(&app, Method::GET, "/api/export?format=md", None, &[]).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn checkpoint_listing_and_rewind() {
    let base = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    let file = work.path().join("note.txt");
    std::fs::write(&file, "before\n").unwrap();

    let store = CheckpointStore::new(base.path(), "session-one").unwrap();
    let turn = store.begin_turn(1, "first");
    store.record_before(&turn, &file).unwrap();
    std::fs::write(&file, "after\n").unwrap();
    store.commit_turn(&turn).unwrap();

    let server = Server::new(tern_serve::Options {
        work_dir: Some(work.path().to_path_buf()),
        checkpoints: Some(store),
        version: "test-version".to_string(),
        ..tern_serve::Options::default()
    });
    let app = server.router();

    let response = request(&app, Method::GET, "/api/checkpoints", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["checkpoints"].as_array().unwrap().len(), 1);
    assert_eq!(body["checkpoints"][0]["turn_id"], json!(1));

    let response = request(
        &app,
        Method::POST,
        "/api/rewind",
        Some(json!({ "turn_id": 1 })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert!(body["restored"].as_array().is_some());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "before\n");
}

#[tokio::test]
async fn session_list_fork_rename_export_and_delete() {
    let env = new_env("");
    env.session
        .append_message(Message::user("hello from the test"))
        .unwrap();
    env.session
        .append_message(Message::assistant("hello back"))
        .unwrap();
    let app = env.app();

    let response = request(&app, Method::GET, "/api/sessions", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["current"], json!(env.session.id()));
    assert_eq!(body["sessions"].as_array().unwrap().len(), 1);

    let response = request(
        &app,
        Method::POST,
        "/api/sessions/fork",
        Some(json!({ "name": "forked" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let fork_id = body["id"].as_str().unwrap().to_string();
    assert_ne!(fork_id, env.session.id());
    assert_eq!(body["name"], json!("forked"));
    assert_eq!(body["status"]["session_id"], json!(fork_id));

    // The active session cannot be deleted.
    let response = request(
        &app,
        Method::POST,
        "/api/sessions/delete",
        Some(json!({ "id": fork_id })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);

    // The original (now inactive) session can be deleted.
    let response = request(
        &app,
        Method::POST,
        "/api/sessions/delete",
        Some(json!({ "id": env.session.id() })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // Rename the active session.
    let response = request(
        &app,
        Method::POST,
        "/api/sessions/rename",
        Some(json!({ "name": "renamed" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(request(&app, Method::GET, "/api/sessions", None, &[]).await).await["sessions"]
            [0]["name"],
        json!("renamed")
    );

    // Export both formats.
    for (format, content_type) in [
        ("md", "text/markdown; charset=utf-8"),
        ("html", "text/html; charset=utf-8"),
    ] {
        let response = request(
            &app,
            Method::GET,
            &format!("/api/export?format={format}"),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header_value(&response, "content-type"), content_type);
        assert!(header_value(&response, "content-disposition").contains("attachment; filename="));
        let text = text_body(response).await;
        assert!(
            text.contains("hello from the test"),
            "{format} export: {text}"
        );
    }

    // New session, then resume the fork.
    let response = request(&app, Method::POST, "/api/sessions/new", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let new_id = json_body(response).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(new_id, fork_id);

    let response = request(
        &app,
        Method::POST,
        "/api/sessions/resume",
        Some(json!({ "id": fork_id })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["session_id"], json!(fork_id));

    // Clear removes every session except the active one.
    let response = request(&app, Method::POST, "/api/sessions/clear", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["deleted"], json!(1));
}

#[tokio::test]
async fn slash_commands_are_discovered_and_expanded() {
    let env = new_env("");
    let commands_dir = env.work_dir.join(".tern/commands");
    std::fs::create_dir_all(&commands_dir).unwrap();
    std::fs::write(
        commands_dir.join("hello.md"),
        "---\ndescription: Greet someone\n---\nHello $1 and $ARGUMENTS\n",
    )
    .unwrap();
    let app = env.app();

    let response = request(&app, Method::GET, "/api/commands", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let commands = body["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0]["name"], json!("hello"));
    assert_eq!(commands[0]["description"], json!("Greet someone"));
    assert!(
        body["builtin"]
            .as_array()
            .unwrap()
            .iter()
            .any(|command| { command["name"] == json!("help") })
    );

    let response = request(
        &app,
        Method::GET,
        "/api/commands/hello?args=world",
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["prompt"], json!("Hello world and world"));

    let response = request(
        &app,
        Method::POST,
        "/api/commands/run",
        Some(json!({ "name": "hello", "args": "tern" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["submitted"], json!(false));
    assert!(body["prompt"].as_str().unwrap().contains("tern"));

    env.mock.queue_script(text_turn("command ran"));
    let response = request(
        &app,
        Method::POST,
        "/api/commands/run",
        Some(json!({ "name": "hello", "args": "tern", "run": true })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["submitted"], json!(true));
    wait_for_idle(&app).await;

    let response = request(
        &app,
        Method::POST,
        "/api/commands/run",
        Some(json!({ "name": "missing" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn mcp_status_lists_configured_servers() {
    let dir = TempDir::new().unwrap();
    let manager = Arc::new(McpManager::new(Vec::new()));
    let server = Server::new(tern_serve::Options {
        work_dir: Some(dir.path().to_path_buf()),
        mcp: Some(manager),
        version: "test-version".to_string(),
        ..tern_serve::Options::default()
    });
    let app = server.router();
    let response = request(&app, Method::GET, "/api/mcp", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["servers"], json!([]));
}

#[test]
fn env_helper_is_usable() {
    // Keep the shared helper exercised in the parity test binary too.
    let env: Env = new_env("");
    assert!(env.session.id().len() > 4);
    assert_eq!(env.agent.model(), "deepseek-flash");
}

fn init_git_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    let run = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap_or_else(|err| panic!("git {args:?}: {err}"));
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@tern.local"]);
    run(&["config", "user.name", "Tern Test"]);
    std::fs::write(dir.path().join("hello.txt"), "hello\n").unwrap();
    run(&["add", "hello.txt"]);
    run(&["commit", "-m", "initial"]);
    dir
}
