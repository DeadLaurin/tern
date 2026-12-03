//! v0.7.8 parity endpoints: checkpoints, rewind, session fork/delete, export,
//! and MCP status.
//!
//! These routes mirror the TUI commands of the same release so the Web UI and
//! the terminal stay interchangeable.

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::server::{Server, error_response, json_response, query_params, read_json};

/// `GET /api/checkpoints`
pub async fn handle_checkpoints(State(server): State<Server>) -> Response {
    let Some(store) = server.checkpoints() else {
        return json_response(StatusCode::OK, &serde_json::json!({ "checkpoints": [] }));
    };
    json_response(
        StatusCode::OK,
        &serde_json::json!({ "checkpoints": store.list() }),
    )
}

#[derive(Debug, Default, serde::Deserialize)]
struct RewindRequest {
    #[serde(default)]
    turn_id: i64,
}

/// `POST /api/rewind`
pub async fn handle_rewind(State(server): State<Server>, request: Request) -> Response {
    let Some(store) = server.checkpoints() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "checkpoints are not available",
        );
    };
    let body: RewindRequest = match read_json(request, crate::server::JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.turn_id <= 0 {
        return error_response(
            StatusCode::BAD_REQUEST,
            "turn_id must be a positive integer",
        );
    }
    let Some(_busy) = server.begin_busy() else {
        return error_response(
            StatusCode::CONFLICT,
            "cannot rewind while a turn is running",
        );
    };
    match store.rewind_to(body.turn_id) {
        Ok(result) => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "restored": result.restored,
                "deleted": result.deleted,
                "turn_ids": result.turn_ids,
            }),
        ),
        Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

/// `POST /api/undo`
pub async fn handle_undo(State(server): State<Server>) -> Response {
    let Some(store) = server.checkpoints() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "checkpoints are not available",
        );
    };
    let Some(_busy) = server.begin_busy() else {
        return error_response(StatusCode::CONFLICT, "cannot undo while a turn is running");
    };
    match store.undo() {
        Ok(result) => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "restored": result.restored,
                "deleted": result.deleted,
                "turn_ids": result.turn_ids,
            }),
        ),
        Err(err) => error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    }
}

#[derive(Debug, Default, serde::Deserialize)]
struct ForkRequest {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
}

/// `POST /api/sessions/fork`
pub async fn handle_fork_session(State(server): State<Server>, request: Request) -> Response {
    let body: ForkRequest =
        match crate::server::read_optional_json(request, crate::server::JSON_BODY_LIMIT).await {
            Ok(body) => body,
            Err(response) => return response,
        };
    let id = (!body.id.trim().is_empty()).then_some(body.id.as_str());
    server.session_fork(id, &body.name).await
}

#[derive(Debug, Default, serde::Deserialize)]
struct DeleteRequest {
    #[serde(default)]
    id: String,
}

/// `POST /api/sessions/delete`
pub async fn handle_delete_session(State(server): State<Server>, request: Request) -> Response {
    let body: DeleteRequest = match read_json(request, crate::server::JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    server.session_delete(&body.id).await
}

/// `GET /api/export?format=md|html`
pub async fn handle_export(State(server): State<Server>, request: Request) -> Response {
    let Some(session) = server.session() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "no active session to export",
        );
    };
    let params = query_params(&request);
    let format = params
        .get("format")
        .map(|format| format.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let (body, content_type, extension) = if format == "html" {
        match session.export_html() {
            Ok(body) => (body, "text/html; charset=utf-8", "html"),
            Err(err) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
            }
        }
    } else {
        match session.export_markdown() {
            Ok(body) => (body, "text/markdown; charset=utf-8", "md"),
            Err(err) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
            }
        }
    };
    let filename = format!("tern-{}.{}", session.id(), extension);
    let mut response = Response::new(axum::body::Body::from(body));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type.parse().unwrap());
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{filename}\"")
            .parse()
            .unwrap(),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response.into_response()
}

/// `GET /api/mcp`
pub async fn handle_mcp(State(server): State<Server>) -> Response {
    let Some(manager) = server.mcp() else {
        return json_response(StatusCode::OK, &serde_json::json!({ "servers": [] }));
    };
    json_response(
        StatusCode::OK,
        &serde_json::json!({ "servers": manager.status() }),
    )
}
