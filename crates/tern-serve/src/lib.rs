//! `tern-serve` — the LAN-accessible web UI for tern.
//!
//! This crate ports Go's `internal/serve` to Rust. It exposes a small,
//! embeddable [`Server`] built on `axum`:
//!
//! * [`server`] — the HTTP router, SSE event stream, turn/queue/approval
//!   state machine, and the single-file UI.
//! * [`auth`] — cookie/bearer session authentication, constant-time password
//!   comparison, token generation, and login rate limiting.
//! * [`security`] — Host allow-list, Origin/CSRF checks, response hardening
//!   headers, and theme CSS sanitization.
//! * [`parity`] — v0.7.8 endpoints for checkpoints, rewind, session
//!   fork/delete, export, and MCP status.
//! * [`commands`] — slash-command discovery and expansion.
//! * [`integrations`] — git, GitHub, and Cloudflare endpoints.
//!
//! # Quick start
//!
//! ```no_run
//! # use tern_agent::{Agent, AgentOptions};
//! # use tern_serve::{Options, Server};
//! let server = Server::new(Options {
//!     version: "0.8.0".to_string(),
//!     ..Options::default()
//! });
//! let agent = Agent::new(server.wire_agent_options(AgentOptions::default()));
//! server.attach_agent(agent);
//! let app = server.router();
//! # let _ = app;
//! ```
//!
//! # Security model
//!
//! tern's web UI is intended for loopback and trusted LAN use. The server
//! therefore:
//!
//! * rejects unknown `Host` headers (DNS rebinding);
//! * rejects cross-site mutation requests and non-JSON bodies;
//! * requires a password when configured and rate-limits failed logins;
//! * marks session cookies `HttpOnly`/`SameSite=Strict`;
//! * sanitizes workspace-authored theme CSS before injecting it into the page;
//! * adds CSP, `X-Frame-Options: DENY`, and `nosniff` to every response.

#![forbid(unsafe_code)]

pub mod auth;
pub mod commands;
pub mod integrations;
pub mod parity;
pub mod security;
pub mod server;

pub use auth::{
    AuthError, AuthManager, LOGIN_BASE_LOCKOUT, LOGIN_MAX_FAILURES, LOGIN_MAX_LOCKOUT,
    LOGIN_WINDOW, PASSWORD_ALPHABET, SESSION_COOKIE_NAME, SESSION_TOKEN_TTL, clear_session_cookie,
    client_ip, generate_password, generate_token, lan_addresses, new_request_id, request_is_secure,
    session_token, set_session_cookie,
};
pub use commands::BUILTIN_COMMANDS;
pub use security::{
    CONTENT_SECURITY_POLICY, HostPolicy, add_security_headers, csrf_check, csrf_check_with_body,
    escape_style_text, host_only, is_local_ip, same_host, sanitize_theme_css, split_authority,
};
pub use server::{
    ConfigureProviderFn, JSON_BODY_LIMIT, Options, PROMPT_BODY_LIMIT, SSE_KEEP_ALIVE, Server,
    UI_HTML, cache_hit_rate, version_banner,
};
