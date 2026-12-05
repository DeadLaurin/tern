//! Web UI parity and coastal-tern design tests.
//!
//! These tests pin the browser contract to the Axum router: every `/api/…`
//! path referenced by `ui.html` must exist, the served page must expose the
//! coastal-tern tokens, and custom `theme.css` files must still be injected.

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::http::{Method, StatusCode};
use serde_json::json;
use tempfile::TempDir;

use tern_serve::{Options, Server, UI_HTML};
use tern_tools::JobManager;

use common::{header_value, json_body, new_env, new_plain_server, request, text_body};

/// Extracts every literal `/api/…` path used by the UI. Query strings are
/// dropped and the computed `/api/git/` prefix (used with a sub-command) is
/// ignored.
fn ui_api_paths() -> Vec<String> {
    let mut paths = BTreeSet::new();
    let bytes = UI_HTML.as_bytes();
    let mut index = 0;
    while index + 5 <= bytes.len() {
        if &bytes[index..index + 5] != b"/api/" {
            index += 1;
            continue;
        }
        let start = index;
        let mut end = index;
        while end < bytes.len() {
            let byte = bytes[end];
            if byte.is_ascii_alphanumeric() || byte == b'/' || byte == b'_' || byte == b'-' {
                end += 1;
            } else {
                break;
            }
        }
        index = end.max(start + 5);
        let path = &UI_HTML[start..end];
        if path != "/api/" && !path.ends_with('/') {
            paths.insert(path.to_string());
        }
    }
    paths.into_iter().collect()
}

#[test]
fn ui_html_uses_coastal_tern_tokens() {
    for token in [
        "--bg: #11151c;",
        "--surface: #171d27;",
        "--border: #2c3647;",
        "--text: #e6ecf5;",
        "--muted: #9eaabd;",
        "--dim: #6e7a8e;",
        "--accent: #7dcfff;",
        "--blue: #5ec2b7;",
        "--sage: #8bd59c;",
        "--amber: #f2c16b;",
        "--red: #f07a86;",
        "--reasoning: #a69bd4;",
    ] {
        assert!(UI_HTML.contains(token), "missing dark token {token}");
    }
    for token in [
        "--bg: #f8f9fb;",
        "--surface: #eef2f6;",
        "--border: #cfd7e3;",
        "--text: #16181d;",
        "--muted: #4a5260;",
        "--dim: #757e8c;",
        "--accent: #0e6599;",
        "--blue: #0f766e;",
        "--sage: #1e7a4c;",
        "--amber: #b4690e;",
        "--red: #c82829;",
        "--reasoning: #694ea3;",
    ] {
        assert!(UI_HTML.contains(token), "missing light token {token}");
    }
    // The soaring-tern emblem is filled by the vertical sky→ocean→seafoam
    // gradient and keeps the `theme.css` override layer intact.
    assert!(
        UI_HTML.contains(
            "linear-gradient(180deg, var(--accent) 0%, var(--blue) 60%, var(--sage) 100%)"
        )
    );
    assert!(UI_HTML.contains("-webkit-background-clip: text"));
    assert!(UI_HTML.contains("@layer tern-tokens"));
    assert!(UI_HTML.contains("[data-theme=\"light\"]"));
    assert!(UI_HTML.contains("data-copy"));
    assert!(UI_HTML.contains("requestAnimationFrame"));
    assert!(UI_HTML.contains("Alt+C"));
}

#[tokio::test]
async fn all_ui_api_paths_have_router_handlers() {
    let dir = TempDir::new().unwrap();
    let app = new_plain_server(dir.path()).router();
    let paths = ui_api_paths();
    assert_eq!(
        paths,
        vec![
            "/api/approve",
            "/api/ask",
            "/api/auth/status",
            "/api/balance",
            "/api/breakdown",
            "/api/cancel",
            "/api/changelog",
            "/api/checkpoints",
            "/api/cloudflare/deploy",
            "/api/commands",
            "/api/compact",
            "/api/config",
            "/api/events",
            "/api/export",
            "/api/git/commit",
            "/api/git/commit-message",
            "/api/git/diff",
            "/api/git/push",
            "/api/git/stage",
            "/api/git/status",
            "/api/git/unstage",
            "/api/github/action",
            "/api/github/pr",
            "/api/history",
            "/api/jobs",
            "/api/jobs/kill",
            "/api/login",
            "/api/logout",
            "/api/mcp",
            "/api/memory",
            "/api/memory/delete",
            "/api/mode",
            "/api/model",
            "/api/models",
            "/api/permission",
            "/api/plugins",
            "/api/prompt",
            "/api/provider",
            "/api/providers",
            "/api/queue",
            "/api/rewind",
            "/api/sessions",
            "/api/sessions/clear",
            "/api/sessions/delete",
            "/api/sessions/fork",
            "/api/sessions/new",
            "/api/sessions/rename",
            "/api/sessions/resume",
            "/api/sessions/search",
            "/api/skills",
            "/api/status",
            "/api/steer",
            "/api/steps",
            "/api/subagents/cancel",
            "/api/subagents/transcript",
            "/api/undo",
        ]
    );

    for path in paths {
        let response = request(&app, Method::GET, &path, None, &[]).await;
        assert_ne!(
            response.status(),
            StatusCode::NOT_FOUND,
            "UI fetch path {path} has no router entry"
        );
    }
}

#[tokio::test]
async fn parity_endpoints_used_by_the_ui_return_shapes() {
    let dir = TempDir::new().unwrap();
    let app = new_plain_server(dir.path()).router();

    // Balance is supported=false without a configured checker, but still a
    // successful JSON payload that the sidebar can render.
    let response = request(&app, Method::GET, "/api/balance", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let balance = json_body(response).await;
    assert_eq!(balance["supported"], json!(false));
    assert!(balance["note"].as_str().unwrap().contains("not supported"));

    for path in ["/api/checkpoints", "/api/mcp", "/api/queue"] {
        let response = request(&app, Method::GET, path, None, &[]).await;
        assert_eq!(response.status(), StatusCode::OK, "GET {path}");
    }
    let response = request(&app, Method::GET, "/api/checkpoints", None, &[]).await;
    assert!(json_body(response).await["checkpoints"].is_array());

    // /api/gh (GitHub status) and /api/cf (Cloudflare detection) respond
    // without a repository and without invoking deploy tooling.
    let response = request(
        &app,
        Method::GET,
        "/api/github/action?action=status",
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(json_body(response).await["github"].is_object());

    let response = request(&app, Method::GET, "/api/git/status?remote=0", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(json_body(response).await["cloudflare"].is_object());

    let response = request(
        &app,
        Method::POST,
        "/api/cloudflare/deploy",
        Some(json!({})),
        &[],
    )
    .await;
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
    assert!(json_body(response).await["error"].is_string());

    // Missing managers/sessions report a typed error, not a 404.
    let response = request(
        &app,
        Method::POST,
        "/api/rewind",
        Some(json!({ "turn_id": 1 })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let response = request(&app, Method::GET, "/api/export?format=md", None, &[]).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let response = request(
        &app,
        Method::POST,
        "/api/steer",
        Some(json!({ "text": "next" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let response = request(
        &app,
        Method::POST,
        "/api/queue",
        Some(json!({ "action": "clear" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["cleared"], json!(0));
}

#[tokio::test]
async fn served_ui_injects_custom_theme_and_keeps_coastal_defaults() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".tern")).unwrap();
    std::fs::write(
        dir.path().join(".tern/theme.css"),
        ":root { --bg: #010203; --accent: #aabbcc; }\n",
    )
    .unwrap();
    let app = new_plain_server(dir.path()).router();

    let response = request(&app, Method::GET, "/", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(header_value(&response, "content-type").starts_with("text/html"));
    let html = text_body(response).await;

    assert!(html.contains("id=\"tern-theme\""));
    assert!(html.contains("--bg: #010203"));
    assert!(html.contains("--accent: #aabbcc"));
    // Defaults remain present for tokens the custom theme does not override.
    assert!(html.contains("--bg: #11151c;"));
    assert!(html.contains("--reasoning: #a69bd4;"));
    assert!(html.contains("--reasoning: #694ea3;"));
}

#[test]
fn ui_html_has_smooth_streaming_and_copy_affordances() {
    for needle in [
        "flushStreamNow",
        "scheduleStream",
        "var raf = window.requestAnimationFrame",
        "state.stickToBottom",
        "updateJumpButton",
        "jumpToBottom",
        "copyCurrent",
        "showCtxMenu",
        "flashCopied",
        "setInterval(function () {",
        "120000",
        "function refreshBalance",
        "loadCustomCommands",
        "b.balances",
        "Low balance",
        "id=\"wIndex\"",
        "st.repo_summary",
        "handleSubagentEvent",
        "saBackBtn",
        "saPopoutBtn",
        "maybeOpenDeepLinkedAgent",
    ] {
        assert!(UI_HTML.contains(needle), "missing UI affordance {needle}");
    }
}

#[tokio::test]
async fn subagent_event_handler_broadcasts_sse_updates() {
    let dir = TempDir::new().unwrap();
    let server = new_plain_server(dir.path());
    let app = server.router();

    let response = request(&app, Method::GET, "/api/events", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut reader = common::SseReader::spawn(response);

    let sink = server.subagent_event_handler();
    sink(tern_subagent::Event {
        event_type: tern_subagent::EVENT_SUBAGENT_STEP.to_string(),
        agent_id: "sub_42".to_string(),
        agent_type: "explore".to_string(),
        description: "inspect auth flow".to_string(),
        status: tern_subagent::STATUS_RUNNING.to_string(),
        step: 3,
        current_tool: "grep".to_string(),
        ..tern_subagent::Event::default()
    });

    let event = reader.wait_for("subagent_event").await;
    let payload: serde_json::Value = serde_json::from_str(&event.data).unwrap();
    assert_eq!(payload["agent_id"], json!("sub_42"));
    assert_eq!(payload["agent_type"], json!("explore"));
    assert_eq!(payload["current_tool"], json!("grep"));
    assert_eq!(payload["step"], json!(3));
}

#[tokio::test]
async fn memory_endpoints_round_trip_project_notes() {
    let dir = TempDir::new().unwrap();
    let app = new_plain_server(dir.path()).router();

    let response = request(&app, Method::GET, "/api/memory", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["memories"], json!([]));

    let response = request(
        &app,
        Method::POST,
        "/api/memory",
        Some(json!({ "name": "notes", "content": "# hello\n", "scope": "project" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let saved = json_body(response).await;
    assert_eq!(saved["memory"]["name"], json!("notes"));
    assert_eq!(saved["memory"]["content"], json!("# hello\n"));
    assert_eq!(saved["memory"]["scope"], json!("project"));

    let response = request(&app, Method::GET, "/api/memory", None, &[]).await;
    let listed = json_body(response).await;
    assert_eq!(listed["memories"].as_array().unwrap().len(), 1);
    assert_eq!(listed["memories"][0]["name"], json!("notes"));

    let response = request(
        &app,
        Method::POST,
        "/api/memory/delete",
        Some(json!({ "name": "notes", "scope": "project" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["deleted"], json!(true));

    let response = request(&app, Method::GET, "/api/memory", None, &[]).await;
    assert_eq!(json_body(response).await["memories"], json!([]));
}

#[tokio::test]
async fn session_search_and_breakdown_use_the_active_store() {
    let env = new_env("");
    env.session
        .append_message(tern_provider::Message::user(
            "deploy the turquoise lighthouse",
        ))
        .unwrap();
    let app = env.app();

    let response = request(
        &app,
        Method::GET,
        "/api/sessions/search?q=turquoise",
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let hits = json_body(response).await;
    let hits = hits["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["session_id"], json!(env.session.id()));
    // The auto-derived session title also participates in full-text search.
    let role = hits[0]["role"].as_str().unwrap();
    assert!(matches!(role, "name" | "assistant"), "{role}");
    assert!(hits[0]["match_count"].as_u64().unwrap() >= 1);
    assert!(!hits[0]["snippet"].as_str().unwrap().is_empty());

    let response = request(&app, Method::GET, "/api/breakdown", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let breakdown = json_body(response).await;
    assert_eq!(breakdown["session_id"], json!(env.session.id()));
    assert_eq!(breakdown["turns"], json!(1));
    assert!(breakdown["tools"].is_array());
    assert!(breakdown["subagents"].is_array());
}

#[tokio::test]
async fn jobs_endpoints_report_snapshots_and_kill_unknown_ids() {
    let dir = TempDir::new().unwrap();
    let jobs = Arc::new(JobManager::new());
    let server = Server::new(Options {
        version: "test-version".to_string(),
        work_dir: Some(dir.path().to_path_buf()),
        jobs: Some(jobs),
        ..Options::default()
    });
    let app = server.router();

    let response = request(&app, Method::GET, "/api/jobs", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["jobs"], json!([]));

    let response = request(
        &app,
        Method::POST,
        "/api/jobs/kill",
        Some(json!({ "id": "job-404" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["killed"], json!(false));
}

#[tokio::test]
async fn mode_endpoint_supports_hidden_super_yolo_and_restores_sandbox() {
    let env = new_env("");
    let app = env.app();

    let response = request(
        &app,
        Method::POST,
        "/api/mode",
        Some(json!({ "mode": "super-yolo" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let status = json_body(response).await;
    assert_eq!(status["super_yolo"], json!(true));
    assert_eq!(status["permission"], json!("yolo"));
    assert_eq!(status["mode"], json!("yolo"));
    assert!(env.agent.is_super_yolo());
    assert!(!env.agent.sandbox().enabled);

    let response = request(
        &app,
        Method::POST,
        "/api/mode",
        Some(json!({ "mode": "ask" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let status = json_body(response).await;
    assert_eq!(status["super_yolo"], json!(false));
    assert_eq!(status["permission"], json!("ask"));
    assert!(!env.agent.is_super_yolo());
    assert!(env.agent.sandbox().enabled);
}
