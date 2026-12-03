//! Git, GitHub, and Cloudflare integration endpoints.
//!
//! Ported from Go's `internal/serve/integrations.go`. The handlers are thin
//! wrappers around [`tern_integrations`]; every security decision (path
//! confinement, ref validation, non-interactive child processes) lives in that
//! crate.

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use serde::Deserialize;

use tern_integrations::{
    CloudflareStatus, GitHubStatus, create_pr, deploy_cloudflare, detect_cloudflare, diff,
    draft_commit_message, format_github_summary, get_github_status, list_issues, list_prs,
    list_releases, push, stage, status, unstage,
};

use crate::server::{Server, error_response, json_response, query_params, read_json};

/// `GET /api/git/status[?remote=0]`
pub async fn handle_git_status(State(server): State<Server>, request: Request) -> Response {
    let params = query_params(&request);
    let include_remote = params.get("remote").map(String::as_str) != Some("0");
    let work_dir = server.work_dir().to_path_buf();
    let git_status = status(&work_dir).await;

    let (github, cloudflare) = if include_remote {
        let (github, cloudflare) = tokio::join!(
            get_github_status(&work_dir, &git_status.repo_slug),
            detect_cloudflare(&work_dir)
        );
        (github, cloudflare)
    } else {
        (
            GitHubStatus {
                repo: git_status.repo_slug.clone(),
                ..GitHubStatus::default()
            },
            detect_cloudflare(&work_dir).await,
        )
    };

    json_response(
        StatusCode::OK,
        &serde_json::json!({
            "git": git_status,
            "github": github,
            "cloudflare": cloudflare,
        }),
    )
}

/// `GET /api/git/diff?path=...&staged=1`
pub async fn handle_git_diff(State(server): State<Server>, request: Request) -> Response {
    let params = query_params(&request);
    let path = params.get("path").cloned().unwrap_or_default();
    let staged = matches!(
        params.get("staged").map(String::as_str),
        Some("1") | Some("true")
    );
    let path_option = (!path.trim().is_empty()).then_some(path.as_str());
    match diff(server.work_dir(), path_option, staged).await {
        Ok(diff) => json_response(
            StatusCode::OK,
            &serde_json::json!({ "path": path, "staged": staged, "diff": diff }),
        ),
        Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
struct StageRequest {
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    all: bool,
}

/// `POST /api/git/stage`
pub async fn handle_git_stage(State(server): State<Server>, request: Request) -> Response {
    let body: StageRequest = match read_json(request, crate::server::JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let result = if body.all || body.paths.is_empty() {
        stage(server.work_dir(), &[] as &[String]).await
    } else {
        stage(server.work_dir(), &body.paths).await
    };
    match result {
        Ok(()) => json_response(
            StatusCode::OK,
            &serde_json::json!({ "git": status(server.work_dir()).await }),
        ),
        Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

/// `POST /api/git/unstage`
pub async fn handle_git_unstage(State(server): State<Server>, request: Request) -> Response {
    let body: StageRequest = match read_json(request, crate::server::JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let result = if body.all || body.paths.is_empty() {
        unstage(server.work_dir(), &[] as &[String]).await
    } else {
        unstage(server.work_dir(), &body.paths).await
    };
    match result {
        Ok(()) => json_response(
            StatusCode::OK,
            &serde_json::json!({ "git": status(server.work_dir()).await }),
        ),
        Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
struct CommitRequest {
    #[serde(default)]
    message: String,
    #[serde(default)]
    stage_all: bool,
    #[serde(default)]
    push: bool,
}

/// `POST /api/git/commit`
pub async fn handle_git_commit(State(server): State<Server>, request: Request) -> Response {
    let body: CommitRequest = match read_json(request, crate::server::JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let work_dir = server.work_dir().to_path_buf();
    let mut stage_all = body.stage_all;
    if !stage_all {
        let snapshot = status(&work_dir).await;
        if snapshot.staged_count == 0 && !snapshot.files.is_empty() {
            stage_all = true;
        }
    }
    let result = if body.push {
        tern_integrations::commit_and_push(&work_dir, &body.message, stage_all).await
    } else {
        tern_integrations::commit(&work_dir, &body.message, stage_all).await
    };
    match result {
        Ok(result) => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "result": result,
                "git": status(&work_dir).await,
            }),
        ),
        Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

/// `POST /api/git/push`
pub async fn handle_git_push(State(server): State<Server>) -> Response {
    let work_dir = server.work_dir().to_path_buf();
    match push(&work_dir).await {
        Ok(output) => json_response(
            StatusCode::OK,
            &serde_json::json!({ "output": output, "git": status(&work_dir).await }),
        ),
        Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

/// `POST /api/git/commit-message`
pub async fn handle_git_commit_message(State(server): State<Server>) -> Response {
    let model = {
        let config = server.config();
        let state_model = server.status().model;
        if state_model.trim().is_empty() {
            config.model
        } else {
            state_model
        }
    };
    let provider = server.provider();
    match draft_commit_message(server.work_dir(), provider.as_deref(), &model).await {
        Ok(message) => json_response(StatusCode::OK, &serde_json::json!({ "message": message })),
        Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
struct PrRequest {
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    base: String,
    #[serde(default)]
    draft: bool,
}

/// `POST /api/github/pr`
pub async fn handle_github_pr(State(server): State<Server>, request: Request) -> Response {
    let body: PrRequest = match read_json(request, crate::server::JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    match create_pr(
        server.work_dir(),
        &body.title,
        &body.body,
        &body.base,
        body.draft,
    )
    .await
    {
        Ok(url) => json_response(StatusCode::OK, &serde_json::json!({ "url": url })),
        Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
struct ActionRequest {
    #[serde(default)]
    action: String,
}

/// `GET|POST /api/github/action?action=status|prs|issues|releases`
pub async fn handle_github_action(State(server): State<Server>, request: Request) -> Response {
    let params = query_params(&request);
    let method = request.method().clone();
    let mut action = params
        .get("action")
        .map(|action| action.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if action.is_empty() && method == Method::POST {
        match crate::server::read_optional_json::<ActionRequest>(
            request,
            crate::server::JSON_BODY_LIMIT,
        )
        .await
        {
            Ok(body) => action = body.action.trim().to_ascii_lowercase(),
            Err(response) => return response,
        }
    }
    let work_dir = server.work_dir().to_path_buf();
    match action.as_str() {
        "prs" | "pr" => match list_prs(&work_dir, 12).await {
            Ok(items) => json_response(StatusCode::OK, &serde_json::json!({ "prs": items })),
            Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
        },
        "issues" | "issue" => match list_issues(&work_dir, 12).await {
            Ok(items) => json_response(StatusCode::OK, &serde_json::json!({ "issues": items })),
            Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
        },
        "releases" | "release" => match list_releases(&work_dir, 10).await {
            Ok(items) => json_response(StatusCode::OK, &serde_json::json!({ "releases": items })),
            Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
        },
        _ => {
            let git_status = status(&work_dir).await;
            let github = get_github_status(&work_dir, &git_status.repo_slug).await;
            let summary = format_github_summary(&github);
            json_response(
                StatusCode::OK,
                &serde_json::json!({ "github": github, "summary": summary }),
            )
        }
    }
}

/// `POST /api/cloudflare/deploy`
pub async fn handle_cloudflare_deploy(State(server): State<Server>) -> Response {
    let work_dir = server.work_dir().to_path_buf();
    match deploy_cloudflare(&work_dir).await {
        Ok(output) => {
            let cloudflare: CloudflareStatus = detect_cloudflare(&work_dir).await;
            json_response(
                StatusCode::OK,
                &serde_json::json!({ "output": output, "cloudflare": cloudflare }),
            )
        }
        Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}
