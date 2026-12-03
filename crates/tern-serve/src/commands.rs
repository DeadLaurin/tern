//! Slash-command discovery and execution.
//!
//! Custom commands are Markdown templates in `<workdir>/.tern/commands/` and
//! `<global-config>/commands/`; see [`tern_context::commands`]. The endpoints
//! expose them to the Web UI so the in-browser slash menu stays in sync with
//! the terminal.
//!
//! * `GET /api/commands` lists custom commands plus the built-in names.
//! * `GET /api/commands/{name}` expands one command with query arguments.
//! * `POST /api/commands` and `POST /api/commands/run` expand a command and
//!   optionally submit the result as the next prompt.

use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;

use tern_context::{load_command, load_commands};

use crate::server::{Server, error_response, json_response, query_params, read_json};

/// Built-in commands that are implemented by the UI itself rather than by a
/// Markdown template.
pub const BUILTIN_COMMANDS: &[(&str, &str)] = &[
    ("help", "Show keyboard shortcuts and command help"),
    ("clear", "Clear the conversation"),
    ("compact", "Compact the context window"),
    ("model", "Switch model or reasoning effort"),
    ("permission", "Change the permission mode"),
    ("sessions", "Browse, resume, fork, or delete sessions"),
    ("queue", "Inspect or run the message queue"),
    ("steer", "Interrupt the active turn with a new instruction"),
    ("rewind", "Restore a checkpointed turn"),
    ("export", "Export the conversation as Markdown or HTML"),
    ("mcp", "Inspect configured MCP servers"),
    ("agents", "Inspect sub-agents"),
    ("git", "Open the git sidebar"),
    ("gh", "Open the GitHub sidebar"),
    ("cf", "Deploy to Cloudflare"),
    ("theme", "Switch color theme (dark / light)"),
];

/// `GET /api/commands`
pub async fn handle_commands(State(server): State<Server>) -> Response {
    let custom = match load_commands(server.work_dir(), server.global_config_dir()) {
        Ok(commands) => commands,
        Err(err) => {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
        }
    };
    json_response(
        StatusCode::OK,
        &serde_json::json!({
            "commands": custom,
            "builtin": BUILTIN_COMMANDS
                .iter()
                .map(|(name, description)| serde_json::json!({
                    "name": name,
                    "description": description,
                }))
                .collect::<Vec<_>>(),
        }),
    )
}

/// `GET /api/commands/{name}?args=...`
pub async fn handle_command_get(
    State(server): State<Server>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let params = query_params(&request);
    let args = params.get("args").map(String::as_str).unwrap_or("");
    match expand(&server, &name, args) {
        Ok((command, prompt)) => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "name": command.name,
                "description": command.description,
                "scope": command.scope,
                "path": command.path,
                "args": args,
                "prompt": prompt,
            }),
        ),
        Err(response) => response,
    }
}

#[derive(Debug, Default, Deserialize)]
struct RunCommandRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    args: String,
    /// Submit the expanded prompt as the next turn.
    #[serde(default)]
    run: bool,
    /// Alias for `run` used by some clients.
    #[serde(default)]
    submit: bool,
}

/// `POST /api/commands` and `POST /api/commands/run`
pub async fn handle_command_run(State(server): State<Server>, request: Request) -> Response {
    let body: RunCommandRequest = match read_json(request, crate::server::JSON_BODY_LIMIT).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let name = body.name.trim();
    if name.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "name is required");
    }
    let (command, prompt) = match expand(&server, name, &body.args) {
        Ok(expanded) => expanded,
        Err(response) => return response,
    };
    if !body.run && !body.submit {
        return json_response(
            StatusCode::OK,
            &serde_json::json!({
                "name": command.name,
                "prompt": prompt,
                "submitted": false,
            }),
        );
    }
    let response = server.submit_prompt(prompt.clone(), Vec::new(), "queue");
    if response.status() != StatusCode::OK {
        return response;
    }
    json_response(
        StatusCode::OK,
        &serde_json::json!({
            "name": command.name,
            "prompt": prompt,
            "submitted": true,
        }),
    )
}

fn expand(
    server: &Server,
    name: &str,
    args: &str,
) -> Result<(tern_context::SlashCommand, String), Response> {
    match load_command(server.work_dir(), server.global_config_dir(), name) {
        Ok(command) => {
            let prompt = command.expand(args);
            Ok((command, prompt))
        }
        Err(err) => Err(error_response(StatusCode::NOT_FOUND, &err.to_string())),
    }
}
