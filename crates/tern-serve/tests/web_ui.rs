//! Web UI parity and coastal-tern design tests.
//!
//! These tests pin the browser contract to the Axum router: every `/api/…`
//! path referenced by `ui.html` must exist, the served page must expose the
//! coastal-tern tokens, and custom `theme.css` files must still be injected.

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use tern_serve::{Options, Server, UI_HTML};
use tern_tools::JobManager;

use common::{header_value, json_body, new_env, new_plain_server, request, send, text_body};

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
            "/api/accounts",
            "/api/accounts/delete",
            "/api/accounts/failover",
            "/api/accounts/select",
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
            "/api/provider/logout",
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
            "/api/stats/full",
            "/api/status",
            "/api/steer",
            "/api/steps",
            "/api/subagents/cancel",
            "/api/subagents/steer",
            "/api/subagents/transcript",
            "/api/transcribe",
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
async fn subagent_steer_validates_inputs_and_handles_unknown_agents() {
    let dir = TempDir::new().unwrap();
    let app = new_plain_server(dir.path()).router();

    for body in [
        json!({}),
        json!({ "id": "sub_1" }),
        json!({ "id": "   ", "text": "keep going" }),
        json!({ "id": "sub_1", "text": "   " }),
    ] {
        let response = request(
            &app,
            Method::POST,
            "/api/subagents/steer",
            Some(body.clone()),
            &[],
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for body {body}"
        );
        assert!(json_body(response).await["error"].is_string());
    }

    // Unknown agent ids are not an error: steering simply did not happen.
    let response = request(
        &app,
        Method::POST,
        "/api/subagents/steer",
        Some(json!({ "id": "sub_404", "text": "focus on the router" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["steered"], json!(false));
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
        "renderColoredDiff",
        "/api/subagents/steer",
        "Edit & fork",
        "Steer this sub-agent… (Esc returns to Main)",
        "flashSubagentNotice",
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

#[tokio::test]
async fn stats_full_combines_session_environment_and_accounts() {
    let dir = TempDir::new().unwrap();
    let app = new_plain_server(dir.path()).router();

    let response = request(&app, Method::GET, "/api/stats/full", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;

    assert!(body["session"].is_object(), "session payload");
    assert!(body["environment"].is_object(), "environment payload");
    assert!(
        body["accounts"].as_array().is_some(),
        "accounts array missing"
    );
    assert!(
        body["auto_failover"].is_object(),
        "auto_failover object missing"
    );

    for key in ["cache_hit_rate", "tokens_per_sec", "model", "provider"] {
        assert!(
            body["session"].get(key).is_some(),
            "session.{key} missing from {:?}",
            body["session"]
        );
    }
    for key in [
        "session_count",
        "turn_count",
        "message_count",
        "total_subagents",
        "total_usage",
        "cache_hit_rate",
        "total_cost_usd",
        "estimated_cache_savings_usd",
        "avg_tokens_per_sec",
        "daily",
        "providers",
        "models",
        "top_tools",
        "sessions",
    ] {
        assert!(
            body["environment"].get(key).is_some(),
            "environment.{key} missing"
        );
    }
}

#[tokio::test]
async fn provider_endpoints_list_api_and_local_presets_without_cli_subscriptions() {
    let dir = TempDir::new().unwrap();
    let app = new_plain_server(dir.path()).router();

    let response = request(&app, Method::GET, "/api/providers", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let presets = body["providers"].as_array().expect("providers array");

    for name in [
        "deepseek",
        "openrouter",
        "openai",
        "claude",
        "gemini",
        "xai",
        "groq",
        "mistral",
        "together",
    ] {
        let provider = presets
            .iter()
            .find(|preset| preset["name"] == json!(name))
            .unwrap_or_else(|| panic!("missing API preset {name}"));
        assert_eq!(provider["kind"], json!("api"), "{name}");
        assert!(provider["docs_url"].as_str().unwrap().starts_with("http"));
        assert!(
            provider.get("cli_binary").is_none(),
            "{name} leaked CLI field"
        );
    }
    let ollama = presets
        .iter()
        .find(|preset| preset["name"] == json!("ollama"))
        .expect("ollama preset");
    assert_eq!(ollama["kind"], json!("local"));
    assert_eq!(ollama["local"], json!(true));
    assert!(
        presets
            .iter()
            .all(|preset| preset["kind"] != json!("cli_subscription"))
    );
}

#[tokio::test]
async fn switching_provider_with_callback_updates_status_and_models_list() {
    let dir = TempDir::new().unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = seen.clone();
    let server = Server::new(tern_serve::Options {
        work_dir: Some(dir.path().to_path_buf()),
        global_config_dir: Some(dir.path().to_path_buf()),
        on_configure_provider: Some(std::sync::Arc::new(move |provider, _url, _key, _model| {
            sink.lock().unwrap().push(provider.to_string());
            Ok(())
        })),
        ..tern_serve::Options::default()
    });
    let app = server.router();

    let response = request(
        &app,
        Method::POST,
        "/api/provider",
        Some(json!({
            "provider": "claude",
            "base_url": "https://api.anthropic.com/v1",
            "api_key": "sk-ant-test",
            "model": "claude-sonnet-4-5"
        })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let status = json_body(response).await;
    assert_eq!(status["provider"], json!("claude"));
    assert_eq!(status["model"], json!("claude-sonnet-4-5"));
    assert_eq!(seen.lock().unwrap().as_slice(), &["claude"]);

    // Subsequent /api/models must return Claude models, NOT DeepSeek.
    let response = request(&app, Method::GET, "/api/models", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["provider"], json!("claude"));
    let ids: Vec<&str> = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert!(!ids.is_empty(), "no models returned");
    assert!(!ids.contains(&"deepseek-flash"), "got {ids:?}");
}
#[tokio::test]
async fn provider_logout_deletes_the_saved_api_key() {
    let dir = TempDir::new().unwrap();
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    tern_config::save_api_key_for_provider(&config_dir, "openrouter", "sk-or-secret").unwrap();

    let server = Server::new(Options {
        config: Some(tern_config::Config {
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            api_key: "sk-or-secret".to_string(),
            model: "deepseek-flash".to_string(),
            ..tern_config::Config::default()
        }),
        global_config_dir: Some(config_dir.clone()),
        work_dir: Some(dir.path().to_path_buf()),
        version: "test-version".to_string(),
        ..Options::default()
    });
    let app = server.router();

    let response = request(
        &app,
        Method::POST,
        "/api/provider/logout",
        Some(json!({ "provider": "openrouter" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["provider"], json!("openrouter"));
    assert!(body["message"].is_string());
    assert!(body["status"].is_object());

    let saved = tern_config::load_api_key_for_provider(&config_dir, "openrouter").unwrap();
    assert!(saved.is_empty(), "saved key should be deleted: {saved:?}");

    // The live config must not keep the logged-out account's secret.
    let response = request(&app, Method::GET, "/api/config", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["api_key"], json!("[not set]"));
}

#[tokio::test]
async fn account_delete_clears_stale_live_api_key() {
    let dir = TempDir::new().unwrap();
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let server = Server::new(Options {
        config: Some(tern_config::Config {
            provider: "deepseek".to_string(),
            base_url: "https://api.deepseek.com".to_string(),
            api_key: "sk-stale-key".to_string(),
            model: "deepseek-flash".to_string(),
            ..tern_config::Config::default()
        }),
        global_config_dir: Some(config_dir),
        work_dir: Some(dir.path().to_path_buf()),
        version: "test-version".to_string(),
        ..Options::default()
    });
    let app = server.router();

    let response = request(
        &app,
        Method::POST,
        "/api/accounts",
        Some(json!({
            "provider": "deepseek",
            "label": "Only Key",
            "api_key": "sk-account-key",
            "base_url": "https://api.deepseek.com"
        })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let response = request(
        &app,
        Method::POST,
        "/api/accounts/delete",
        Some(json!({ "provider": "deepseek", "account_id": "only-key" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["removed"], json!(true));

    let response = request(&app, Method::GET, "/api/config", None, &[]).await;
    assert_eq!(json_body(response).await["api_key"], json!("[not set]"));
}

#[tokio::test]
async fn csrf_rejects_audio_content_type_outside_transcribe() {
    let dir = TempDir::new().unwrap();
    let app = new_plain_server(dir.path()).router();
    let response = send(
        &app,
        Method::POST,
        "/api/model",
        Some(Body::from(vec![1u8, 2, 3, 4])),
        false,
        &[("content-type", "audio/webm")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn transcribe_rejects_crlf_in_language_parameter() {
    let dir = TempDir::new().unwrap();
    let app = new_plain_server(dir.path()).router();
    let response = send(
        &app,
        Method::POST,
        "/api/transcribe?lang=en%0D%0Aevil",
        Some(Body::from(vec![1u8, 2, 3, 4])),
        false,
        &[("content-type", "audio/webm")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(response).await["error"],
        json!("invalid lang parameter")
    );
}

#[tokio::test]
async fn api_accounts_can_be_added_selected_failed_over_and_removed() {
    let dir = TempDir::new().unwrap();
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let server = Server::new(Options {
        config: Some(tern_config::Config {
            provider: "deepseek".to_string(),
            base_url: "https://api.deepseek.com".to_string(),
            model: "deepseek-flash".to_string(),
            ..tern_config::Config::default()
        }),
        global_config_dir: Some(config_dir.clone()),
        work_dir: Some(dir.path().to_path_buf()),
        version: "test-version".to_string(),
        ..Options::default()
    });
    let app = server.router();

    let response = request(
        &app,
        Method::POST,
        "/api/accounts",
        Some(json!({
            "provider": "deepseek",
            "label": "Work Key",
            "api_key": "sk-work-secret",
            "base_url": "https://api.deepseek.com"
        })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let created = json_body(response).await;
    assert_eq!(created["ok"], json!(true));
    let work_id = created["account"]["id"].as_str().unwrap().to_string();
    assert_eq!(work_id, "work-key");
    assert_eq!(created["account"]["provider"], json!("deepseek"));
    assert_eq!(created["account"]["has_key"], json!(true));
    assert_eq!(created["account"]["masked_key"], json!("••••cret"));
    assert!(
        !serde_json::to_string(&created)
            .unwrap()
            .contains("sk-work-secret")
    );

    let response = request(
        &app,
        Method::POST,
        "/api/accounts",
        Some(json!({
            "provider": "deepseek",
            "label": "Backup Key",
            "api_key": "sk-backup-secret",
            "base_url": "https://api.deepseek.com"
        })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let backup = json_body(response).await;
    let backup_id = backup["account"]["id"].as_str().unwrap().to_string();
    assert_eq!(backup_id, "backup-key");

    let response = request(
        &app,
        Method::GET,
        "/api/accounts?provider=deepseek",
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let listing = text_body(response).await;
    assert!(
        !listing.contains("sk-work-secret") && !listing.contains("sk-backup-secret"),
        "raw api_key leaked: {listing}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&listing).unwrap();
    assert_eq!(parsed["accounts"].as_array().unwrap().len(), 2);
    assert_eq!(parsed["active"]["deepseek"], json!(work_id));
    assert_eq!(parsed["auto_failover"]["deepseek"], json!(true));
    let wire = parsed["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["id"] == json!(backup_id))
        .unwrap();
    assert_eq!(wire["active"], json!(false));
    assert_eq!(wire["has_key"], json!(true));
    assert_eq!(wire["masked_key"], json!("••••cret"));

    let response = request(
        &app,
        Method::POST,
        "/api/accounts/select",
        Some(json!({ "provider": "deepseek", "account_id": backup_id })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["ok"], json!(true));
    let response = request(&app, Method::GET, "/api/accounts", None, &[]).await;
    let parsed = json_body(response).await;
    assert_eq!(parsed["active"]["deepseek"], json!(backup_id));

    let response = request(
        &app,
        Method::POST,
        "/api/accounts/failover",
        Some(json!({ "provider": "deepseek", "enabled": false })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["auto_failover"], json!(false));
    let response = request(&app, Method::GET, "/api/accounts", None, &[]).await;
    assert_eq!(
        json_body(response).await["auto_failover"]["deepseek"],
        json!(false)
    );

    for id in [&work_id, &backup_id] {
        let response = request(
            &app,
            Method::POST,
            "/api/accounts/delete",
            Some(json!({ "provider": "deepseek", "account_id": id })),
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await["ok"], json!(true));
    }
    let response = request(&app, Method::GET, "/api/accounts", None, &[]).await;
    assert_eq!(
        json_body(response).await["accounts"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn api_accounts_are_listed_without_raw_keys() {
    let dir = TempDir::new().unwrap();
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let server = Server::new(Options {
        config: Some(tern_config::Config {
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            model: "deepseek-flash".to_string(),
            ..tern_config::Config::default()
        }),
        global_config_dir: Some(config_dir),
        work_dir: Some(dir.path().to_path_buf()),
        version: "test-version".to_string(),
        ..Options::default()
    });
    let app = server.router();

    let response = request(
        &app,
        Method::POST,
        "/api/accounts",
        Some(json!({
            "provider": "openrouter",
            "label": "Backup Key",
            "api_key": "sk-or-very-secret-value",
            "base_url": "https://openrouter.ai/api/v1"
        })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let created = json_body(response).await;
    assert_eq!(created["account"]["masked_key"], json!("••••alue"));

    let response = request(&app, Method::GET, "/api/accounts", None, &[]).await;
    let listing = text_body(response).await;
    assert!(
        !listing.contains("sk-or-very-secret-value"),
        "raw api key leaked: {listing}"
    );
    assert!(
        !listing.contains("\"api_key\""),
        "api_key field leaked: {listing}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&listing).unwrap();
    assert_eq!(parsed["accounts"][0]["masked_key"], json!("••••alue"));
    assert_eq!(parsed["accounts"][0]["has_key"], json!(true));
}

#[tokio::test]
async fn transcribe_rejects_empty_body_and_uses_configured_whisper_endpoint() {
    // Keep this test hermetic even when the developer shell exports keys.
    unsafe {
        std::env::remove_var("TERN_STT_URL");
        std::env::remove_var("TERN_STT_API_KEY");
        std::env::remove_var("TERN_STT_MODEL");
        std::env::remove_var("GROQ_API_KEY");
        std::env::remove_var("OPENAI_API_KEY");
    }
    let dir = TempDir::new().unwrap();
    let app = new_plain_server(dir.path()).router();

    let response = send(
        &app,
        Method::POST,
        "/api/transcribe",
        Some(Body::empty()),
        false,
        &[("content-type", "audio/webm")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(json_body(response).await["error"].is_string());

    let response = send(
        &app,
        Method::POST,
        "/api/transcribe",
        Some(Body::from(vec![1u8, 2, 3, 4])),
        false,
        &[("content-type", "audio/webm")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        json_body(response).await["error"],
        json!("Voice transcription requires GROQ_API_KEY, OPENAI_API_KEY, or TERN_STT_URL.")
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mock = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_http_request(&mut socket).await;
        let payload = r#"{"text":"hello from whisper"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        request
    });

    // The test binary is single-purpose enough for this isolated endpoint.
    unsafe {
        std::env::set_var("TERN_STT_URL", format!("http://{address}/v1"));
        std::env::set_var("TERN_STT_API_KEY", "test-stt-key");
        std::env::set_var("TERN_STT_MODEL", "whisper-test");
    }

    let response = send(
        &app,
        Method::POST,
        "/api/transcribe?lang=en",
        Some(Body::from(vec![0u8, 1, 2, 3, 4, 5])),
        false,
        &[("content-type", "audio/webm")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["text"], json!("hello from whisper"));
    assert_eq!(body["provider"], json!("custom"));

    let captured = mock.await.unwrap();
    assert!(
        captured.starts_with("POST /v1/audio/transcriptions HTTP/1.1"),
        "{captured}"
    );
    assert!(
        captured
            .to_ascii_lowercase()
            .contains("authorization: bearer test-stt-key"),
        "{captured}"
    );
    assert!(captured.contains("filename=\"voice.webm\""), "{captured}");
    assert!(
        captured.contains("name=\"model\"\r\n\r\nwhisper-test"),
        "{captured}"
    );
    assert!(
        captured.contains("name=\"language\"\r\n\r\nen"),
        "{captured}"
    );

    unsafe {
        std::env::remove_var("TERN_STT_URL");
        std::env::remove_var("TERN_STT_API_KEY");
        std::env::remove_var("TERN_STT_MODEL");
    }
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = socket.read(&mut chunk).await.unwrap();
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buffer.len() >= end + 4 + length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

#[test]
fn ui_html_removes_cli_subscriptions_and_exposes_whisper_voice_input() {
    for needle in [
        "/api/providers/cli",
        "/api/accounts/login/start",
        "/api/accounts/login/status",
        "startOAuthLogin",
        "Install CLI",
        "Sign in (OAuth)",
        "cli_subscription",
    ] {
        assert!(
            !UI_HTML.contains(needle),
            "legacy CLI subscription affordance still present: {needle}"
        );
    }
    for needle in [
        "/api/transcribe",
        "voice_stt_available",
        "MediaRecorder",
        "toggleVoice",
        "Whisper",
        "Providers & Accounts",
        "Accounts & Failover",
        "Log out",
    ] {
        assert!(
            UI_HTML.contains(needle),
            "missing voice/accounts affordance {needle}"
        );
    }
}
