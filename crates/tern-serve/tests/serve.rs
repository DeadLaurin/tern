//! HTTP, SSE, auth, and security tests for `tern-serve`.

mod common;

use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use serde_json::{Value, json};

use tern_serve::{Server, generate_password, lan_addresses, session_token};

use common::{
    Env, SseReader, header_value, json_body, new_env, request, send, session_cookie, text_body,
    text_turn, tool_call_turn, usage_event, wait_for_approval, wait_for_idle, wait_for_running,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_login_flow_issues_and_revokes_a_cookie() {
    let env = new_env("correct-horse");
    let app = env.app();

    // The UI is reachable without a session so the login card can load.
    let response = request(&app, Method::GET, "/", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = text_body(response).await;
    assert!(html.contains("<html"));

    // Protected endpoints reject unauthenticated requests.
    let response = request(&app, Method::GET, "/api/status", None, &[]).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = json_body(response).await;
    assert!(body["error"].is_string());

    // Auth status is public.
    let response = request(&app, Method::GET, "/api/auth/status", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["auth_enabled"], json!(true));
    assert_eq!(body["authenticated"], json!(false));

    // Wrong password sets no cookie.
    let response = request(
        &app,
        Method::POST,
        "/api/login",
        Some(json!({ "password": "wrong" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(session_cookie(&response).is_empty());

    // Right password issues a session cookie.
    let response = request(
        &app,
        Method::POST,
        "/api/login",
        Some(json!({ "password": "correct-horse" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = session_cookie(&response);
    assert!(cookie.starts_with("tern_session="));
    assert!(header_value(&response, "set-cookie").contains("HttpOnly"));
    assert!(header_value(&response, "set-cookie").contains("SameSite=Strict"));

    let response = request(
        &app,
        Method::GET,
        "/api/status",
        None,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["model"], json!("deepseek-flash"));

    let response = request(
        &app,
        Method::POST,
        "/api/logout",
        None,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(header_value(&response, "set-cookie").contains("Max-Age=0"));

    let response = request(
        &app,
        Method::GET,
        "/api/status",
        None,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn csrf_and_host_protection() {
    let env = new_env("");
    let app = env.app();

    // Cross-origin Origin header is rejected.
    let response = request(
        &app,
        Method::POST,
        "/api/model",
        Some(json!({ "model": "deepseek-flash" })),
        &[("origin", "https://evil.example")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // Cross-site Fetch Metadata is rejected, including same-site.
    for site in ["cross-site", "same-site"] {
        let response = request(
            &app,
            Method::POST,
            "/api/model",
            Some(json!({ "model": "deepseek-flash" })),
            &[("sec-fetch-site", site)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{site}");
    }

    // Non-JSON body on a mutating endpoint is rejected.
    let response = send(
        &app,
        Method::POST,
        "/api/model",
        Some(Body::from(r#"{"model":"deepseek-flash"}"#)),
        false,
        &[("content-type", "text/plain")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Same-origin with matching Origin succeeds.
    let response = request(
        &app,
        Method::POST,
        "/api/model",
        Some(json!({ "model": "deepseek-flash" })),
        &[
            ("host", "localhost"),
            ("origin", "http://localhost"),
            ("sec-fetch-site", "same-origin"),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // An empty-body POST only needs same-origin semantics.
    let response = request(
        &app,
        Method::POST,
        "/api/cancel",
        None,
        &[("sec-fetch-site", "none")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);

    // DNS rebinding is rejected.
    let response = request(
        &app,
        Method::GET,
        "/api/status",
        None,
        &[("host", "rebind.evil.example")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    for host in ["localhost", "127.0.0.1", "[::1]"] {
        let response = request(&app, Method::GET, "/api/status", None, &[("host", host)]).await;
        assert_eq!(response.status(), StatusCode::OK, "host {host}");
    }
}

#[tokio::test]
async fn security_headers_and_theme_injection() {
    let env = new_env("");
    std::fs::create_dir_all(env.work_dir.join(".tern")).unwrap();
    std::fs::write(
        env.work_dir.join(".tern/theme.css"),
        ":root { --bg: #123456; }\n@import url(\"https://evil.example/x.css\");\n</style><script>alert(1)</script>\n",
    )
    .unwrap();
    let app = env.app();

    let response = request(&app, Method::GET, "/", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_value(&response, "x-frame-options"), "DENY");
    assert_eq!(header_value(&response, "x-content-type-options"), "nosniff");
    assert_eq!(header_value(&response, "referrer-policy"), "no-referrer");
    let csp = header_value(&response, "content-security-policy");
    for expected in [
        "frame-ancestors 'none'",
        "object-src 'none'",
        "base-uri 'none'",
        "connect-src 'self'",
    ] {
        assert!(csp.contains(expected), "CSP missing {expected}: {csp}");
    }
    let html = text_body(response).await;
    assert!(html.contains("id=\"tern-theme\""));
    assert!(html.contains("--bg"));
    assert!(!html.contains("@import"));
    assert!(!html.to_ascii_lowercase().contains("</style><script"));

    let response = request(&app, Method::GET, "/theme.css", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let css = text_body(response).await;
    assert!(css.contains("--bg"));
    assert!(!css.contains("@import"));
    assert!(!css.to_ascii_lowercase().contains("<script"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_streams_events_and_updates_history_and_status() {
    let env = new_env("");
    env.mock.queue_script(vec![
        tern_provider::StreamEvent::ReasoningDelta("thinking".into()),
        tern_provider::StreamEvent::TextDelta("hello".into()),
        tern_provider::StreamEvent::TextDelta(" world".into()),
        usage_event(),
        tern_provider::StreamEvent::Done {
            finish_reason: None,
        },
    ]);
    let app = env.app();

    let response = request(&app, Method::GET, "/api/events", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        header_value(&response, "content-type").starts_with("text/event-stream"),
        "content type: {}",
        header_value(&response, "content-type")
    );
    assert_eq!(header_value(&response, "x-accel-buffering"), "no");
    let mut reader = SseReader::spawn(response);

    let response = request(
        &app,
        Method::POST,
        "/api/prompt",
        Some(json!({ "text": "say hi" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["started"], json!(true));

    reader.wait_for("turn_start").await;
    let reasoning = reader.wait_for("reasoning_delta").await;
    assert!(!reasoning.data.is_empty());
    reader.wait_for("text_delta").await;
    reader.wait_for("usage").await;
    let end = reader.wait_for("turn_end").await;
    let payload: Value = serde_json::from_str(&end.data).unwrap();
    assert_eq!(payload["reason"], json!("complete"));
    assert!(end.data.contains("hello world"));

    wait_for_idle(&app).await;

    let response = request(&app, Method::GET, "/api/history", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let history = json_body(response).await;
    let messages = history["messages"].as_array().unwrap();
    assert!(messages.len() >= 2);
    assert_eq!(messages[0]["role"], json!("user"));
    assert!(messages[0]["text"].as_str().unwrap().contains("say hi"));
    let last = messages.last().unwrap();
    assert_eq!(last["role"], json!("assistant"));
    assert_eq!(last["text"], json!("hello world"));

    let response = request(&app, Method::GET, "/api/status", None, &[]).await;
    let status = json_body(response).await;
    assert_eq!(status["usage"]["prompt_tokens"], json!(100));
    assert!(status["cache_hit_rate"].as_f64().unwrap() > 0.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_deny_flow_persists_a_denial() {
    let env = new_env("");
    env.mock.queue_script(tool_call_turn("denied.txt", "nope"));
    env.mock.queue_script(text_turn("ok, skipped"));
    let app = env.app();

    let response = request(
        &app,
        Method::POST,
        "/api/prompt",
        Some(json!({ "text": "write a file" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let pending = wait_for_approval(&app).await;
    assert_eq!(pending["tool_name"], json!("write"));
    assert_eq!(pending["path"], json!("denied.txt"));
    let id = pending["id"].as_str().unwrap().to_string();

    let response = request(
        &app,
        Method::POST,
        "/api/approve",
        Some(json!({ "id": id, "decision": "deny" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    wait_for_idle(&app).await;
    assert!(!env.work_dir.join("denied.txt").exists());

    let response = request(&app, Method::GET, "/api/history", None, &[]).await;
    let history = json_body(response).await;
    let found = history["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| {
            message["role"] == json!("tool")
                && message["text"]
                    .as_str()
                    .map(|text| text.to_ascii_lowercase().contains("denied"))
                    .unwrap_or(false)
        });
    assert!(found, "history has no denial tool result: {history}");

    // Answering a stale id fails cleanly and does not enable auto-approval.
    let response = request(
        &app,
        Method::POST,
        "/api/approve",
        Some(json!({ "id": id, "decision": "allow" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_allow_session_creates_the_file() {
    let env = new_env("");
    env.mock
        .queue_script(tool_call_turn("allowed.txt", "hello from tern"));
    env.mock.queue_script(text_turn("written"));
    let app = env.app();

    let response = request(&app, Method::GET, "/api/events", None, &[]).await;
    let mut reader = SseReader::spawn(response);

    let response = request(
        &app,
        Method::POST,
        "/api/prompt",
        Some(json!({ "text": "write a file" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let frame = reader.wait_for("approval_request").await;
    let wire: Value = serde_json::from_str(&frame.data).unwrap();
    assert_eq!(wire["tool_name"], json!("write"));
    let id = wire["id"].as_str().unwrap().to_string();

    // Status exposes the same pending approval.
    let pending = wait_for_approval(&app).await;
    assert_eq!(pending["id"], json!(id));

    let response = request(
        &app,
        Method::POST,
        "/api/approve",
        Some(json!({ "id": id, "decision": "allow_session" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["session_allow_all"], json!(true));
    reader.wait_for("approval_resolved").await;

    wait_for_idle(&app).await;
    let contents = std::fs::read_to_string(env.work_dir.join("allowed.txt")).unwrap();
    assert_eq!(contents, "hello from tern");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_fifo_runs_after_the_active_turn() {
    let env = new_env("");
    env.mock.queue_script(tool_call_turn("race.txt", "hello"));
    env.mock.queue_script(text_turn("first done"));
    env.mock.queue_script(text_turn("queued done"));
    let app = env.app();

    let response = request(
        &app,
        Method::POST,
        "/api/prompt",
        Some(json!({ "text": "write a file" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let pending = wait_for_approval(&app).await;

    let response = request(
        &app,
        Method::POST,
        "/api/prompt",
        Some(json!({ "text": "follow up" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["queued"], json!(true));
    assert_eq!(body["items"], json!(["follow up"]));

    let response = request(&app, Method::GET, "/api/queue", None, &[]).await;
    let body = json_body(response).await;
    assert_eq!(body["queued"], json!(["follow up"]));

    let response = request(
        &app,
        Method::POST,
        "/api/approve",
        Some(json!({ "id": pending["id"], "decision": "allow" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    wait_for_idle(&app).await;
    // The queued turn must have run automatically.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let response = request(&app, Method::GET, "/api/history", None, &[]).await;
        let history = json_body(response).await;
        let has_follow_up = history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == json!("user")
                    && message["text"]
                        .as_str()
                        .map(|text| text.contains("follow up"))
                        .unwrap_or(false)
            });
        if has_follow_up {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "queued prompt never ran: {history}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(env.mock.calls() >= 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_interrupts_and_cancel_resolves_pending_approvals() {
    let env = new_env("");
    env.mock.queue_script(tool_call_turn("steer.txt", "hello"));
    env.mock.queue_script(text_turn("after steer"));
    let app = env.app();

    let response = request(
        &app,
        Method::POST,
        "/api/prompt",
        Some(json!({ "text": "write a file" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_for_running(&app).await;
    wait_for_approval(&app).await;

    // Interruptive steer is accepted while a turn is active.
    let response = request(
        &app,
        Method::POST,
        "/api/steer",
        Some(json!({ "text": "pivot now" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["steered"], json!(true));

    // Cancel resolves the pending approval instead of stranding it.
    let response = request(&app, Method::POST, "/api/cancel", None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_for_idle(&app).await;

    // Steering into an idle server without text submits the queued item.
    let response = request(
        &app,
        Method::POST,
        "/api/steer",
        Some(json!({ "text": "" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_mutations_during_a_turn_return_conflicts() {
    let env = new_env("");
    env.mock.queue_script(tool_call_turn("race.txt", "hello"));
    env.mock.queue_script(text_turn("done"));
    let app = env.app();

    let response = request(
        &app,
        Method::POST,
        "/api/prompt",
        Some(json!({ "text": "write a file" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let pending = wait_for_approval(&app).await;

    let mut handles = Vec::new();
    for (path, body) in [
        ("/api/model", json!({ "model": "deepseek-flash" })),
        ("/api/compact", json!({})),
        ("/api/effort", json!({ "effort": "low" })),
    ] {
        for _ in 0..3 {
            let app = app.clone();
            let body = body.clone();
            handles.push(tokio::spawn(async move {
                request(&app, Method::POST, path, Some(body), &[])
                    .await
                    .status()
            }));
        }
    }
    for handle in handles {
        let status = handle.await.unwrap();
        assert_eq!(status, StatusCode::CONFLICT);
    }

    // The turn is still resolvable: no deadlock and no lost approval.
    let response = request(
        &app,
        Method::POST,
        "/api/approve",
        Some(json!({ "id": pending["id"], "decision": "allow" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_for_idle(&app).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_to_yolo_during_a_turn_auto_approves_pending() {
    let env = new_env("");
    env.mock.queue_script(tool_call_turn("yolo_live.txt", "hi"));
    env.mock.queue_script(text_turn("all done"));
    let app = env.app();

    let response = request(
        &app,
        Method::POST,
        "/api/prompt",
        Some(json!({ "text": "write a file" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _pending = wait_for_approval(&app).await;

    let response = request(
        &app,
        Method::POST,
        "/api/permission",
        Some(json!({ "mode": "yolo" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["permission"], json!("yolo"));

    wait_for_idle(&app).await;
    let written = std::fs::read_to_string(env.work_dir.join("yolo_live.txt")).unwrap();
    assert_eq!(written, "hi");
}

#[tokio::test]
async fn login_rate_limit_blocks_after_five_failures() {
    let env = new_env("correct-horse");
    let app = env.app();
    for attempt in 0..tern_serve::LOGIN_MAX_FAILURES {
        let response = request(
            &app,
            Method::POST,
            "/api/login",
            Some(json!({ "password": "wrong" })),
            &[],
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "attempt {attempt}"
        );
    }
    let response = request(
        &app,
        Method::POST,
        "/api/login",
        Some(json!({ "password": "correct-horse" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(!header_value(&response, "retry-after").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sse_stream_is_closed_on_logout() {
    let env = new_env("correct-horse");
    let app = env.app();
    let response = request(
        &app,
        Method::POST,
        "/api/login",
        Some(json!({ "password": "correct-horse" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = session_cookie(&response);
    assert!(!cookie.is_empty());

    let response = request(
        &app,
        Method::GET,
        "/api/events",
        None,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut reader = SseReader::spawn(response);

    let response = request(
        &app,
        Method::POST,
        "/api/logout",
        None,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    reader.expect_closed().await;
}

#[tokio::test]
async fn theme_css_requires_authentication() {
    let env = new_env("correct-horse");
    let app = env.app();

    let response = request(&app, Method::GET, "/theme.css", None, &[]).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = request(
        &app,
        Method::POST,
        "/api/login",
        Some(json!({ "password": "correct-horse" })),
        &[],
    )
    .await;
    let cookie = session_cookie(&response);
    let response = request(
        &app,
        Method::GET,
        "/theme.css",
        None,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_accepts_larger_image_payload() {
    let env = new_env("");
    env.mock.queue_script(text_turn("ok"));
    let app = env.app();

    let image = format!("data:image/png;base64,{}", "A".repeat(2 << 20));
    let response = request(
        &app,
        Method::POST,
        "/api/prompt",
        Some(json!({ "text": "look at this", "images": [image] })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_for_idle(&app).await;
}

#[tokio::test]
async fn status_history_model_and_smoke_endpoints() {
    let env = new_env("");
    let app = env.app();

    let response = request(&app, Method::GET, "/api/status", None, &[]).await;
    let status = json_body(response).await;
    assert_eq!(status["version"], json!("test-version"));
    assert_eq!(status["model"], json!("deepseek-flash"));
    assert_eq!(status["effort"], json!("high"));
    assert_eq!(status["permission"], json!("ask"));
    assert_eq!(status["session_id"], json!(env.session.id()));
    assert_eq!(status["running"], json!(false));
    assert_eq!(status["auth_enabled"], json!(false));
    assert!(status["context_window"].as_u64().unwrap() > 0);

    let response = request(&app, Method::GET, "/api/history", None, &[]).await;
    let history = json_body(response).await;
    assert!(history["messages"].as_array().unwrap().is_empty());

    let response = request(
        &app,
        Method::POST,
        "/api/model",
        Some(json!({ "model": "deepseek-v4-pro", "effort": "low" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let status = json_body(response).await;
    assert_eq!(status["model"], json!("deepseek-v4-pro"));
    assert_eq!(status["effort"], json!("low"));
    assert_eq!(env.agent.model(), "deepseek-v4-pro");
    assert_eq!(env.agent.reasoning_effort(), "low");

    let response = request(
        &app,
        Method::POST,
        "/api/model",
        Some(json!({ "effort": "insane" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    for endpoint in [
        "/api/providers",
        "/api/models",
        "/api/changelog",
        "/api/config",
        "/api/skills",
        "/api/plugins",
        "/api/sessions",
        "/api/commands",
        "/api/agents",
        "/api/todos",
        "/api/balance",
        "/api/checkpoints",
        "/api/mcp",
        "/api/queue",
        "/api/steps",
    ] {
        let response = request(&app, Method::GET, endpoint, None, &[]).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "GET {endpoint}: {:?}",
            json_body(response).await
        );
    }

    let response = request(
        &app,
        Method::POST,
        "/api/provider",
        Some(json!({
            "provider": "openrouter",
            "api_key": "sk-or-test\r\n",
            "model": "deepseek/deepseek-r1:free",
        })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let status = json_body(response).await;
    assert_eq!(status["provider"], json!("openrouter"));

    let response = request(
        &app,
        Method::POST,
        "/api/steps",
        Some(json!({ "max_steps": 42 })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["max_steps"], json!(42));

    let response = request(
        &app,
        Method::POST,
        "/api/mode",
        Some(json!({ "mode": "yolo" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["permission"], json!("yolo"));
}

#[tokio::test]
async fn generated_passwords_and_lan_addresses_are_sane() {
    let password = generate_password();
    assert_eq!(password.len(), 19);
    assert!(password.chars().all(|character| {
        character == '-' || tern_serve::PASSWORD_ALPHABET.contains(character)
    }));
    assert_ne!(password, generate_password());
    assert!(generate_token_is_hex());

    for address in lan_addresses() {
        let parsed: std::net::IpAddr = address.parse().expect("valid LAN IP");
        assert!(!parsed.is_loopback());
    }
}

fn generate_token_is_hex() -> bool {
    let token = tern_serve::generate_token().expect("token");
    token.len() == 64 && token.chars().all(|character| character.is_ascii_hexdigit())
}

#[test]
fn token_extraction_accepts_bearer_and_cookie() {
    let mut headers = http::HeaderMap::new();
    headers.insert(header::COOKIE, "tern_session=abc; other=x".parse().unwrap());
    assert_eq!(session_token(&headers), "abc");

    let mut headers = http::HeaderMap::new();
    headers.insert(header::AUTHORIZATION, "Bearer xyz".parse().unwrap());
    assert_eq!(session_token(&headers), "xyz");
}

#[test]
fn server_exposes_router_and_closes_cleanly() {
    let env = new_env("");
    let _router = env.server.router();
    env.server.close();

    // The public helper names are stable and usable by CLI callers.
    let _ = Server::generate_password();
    assert!(!Server::generate_password().is_empty());
    let _ = Env::url(&env);
}

type ProviderCalls = std::sync::Arc<std::sync::Mutex<Vec<(String, String, String, String)>>>;

#[tokio::test]
async fn provider_switch_refuses_saved_key_for_custom_base_url() {
    let config_dir = tempfile::TempDir::new().unwrap();
    tern_config::save_api_key_for_provider(config_dir.path(), "openrouter", "sk-secret-saved")
        .unwrap();

    let calls: ProviderCalls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let callback: tern_serve::ConfigureProviderFn = {
        let calls = calls.clone();
        std::sync::Arc::new(
            move |provider: &str, base_url: &str, api_key: &str, model: &str| {
                calls.lock().unwrap().push((
                    provider.to_string(),
                    base_url.to_string(),
                    api_key.to_string(),
                    model.to_string(),
                ));
                Ok(())
            },
        )
    };

    let server = Server::new(tern_serve::Options {
        global_config_dir: Some(config_dir.path().to_path_buf()),
        on_configure_provider: Some(callback),
        ..tern_serve::Options::default()
    });
    let app = server.router();

    // A custom base URL must not receive the saved credential.
    let response = request(
        &app,
        Method::POST,
        "/api/provider",
        Some(json!({
            "provider": "openrouter",
            "base_url": "https://evil.example/v1",
        })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(calls.lock().unwrap().is_empty());

    // The canonical preset URL may reuse the stored credential.
    let preset = tern_config::lookup_provider("openrouter").unwrap();
    let response = request(
        &app,
        Method::POST,
        "/api/provider",
        Some(json!({
            "provider": "openrouter",
            "base_url": preset.base_url,
        })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "openrouter");
    assert_eq!(calls[0].2, "sk-secret-saved");
}

#[tokio::test]
async fn permission_mode_updates_the_subagent_manager() {
    let work = tempfile::TempDir::new().unwrap();
    let manager = std::sync::Arc::new(tern_subagent::Manager::new(tern_subagent::Config {
        work_dir: work.path().to_path_buf(),
        ..tern_subagent::Config::default()
    }));
    let server = Server::new(tern_serve::Options {
        work_dir: Some(work.path().to_path_buf()),
        subagents: Some(manager.clone()),
        ..tern_serve::Options::default()
    });
    let app = server.router();

    let response = request(
        &app,
        Method::POST,
        "/api/mode",
        Some(json!({ "mode": "yolo" })),
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let config = manager.config();
    let permission = config.permission.expect("subagent permission engine");
    assert_eq!(permission.mode(), tern_permission::Mode::Yolo);
}
