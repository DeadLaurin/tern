//! `tern-acp` — Agent Client Protocol (ACP) server for tern.
//!
//! Rust port of Go's `internal/acp`. ACP is JSON-RPC 2.0 carried as
//! newline-delimited JSON over stdio: an ACP host performs an `initialize`
//! handshake, creates or loads a session, and then drives the agent with
//! `session/prompt` requests while streaming `session/update` notifications.
//!
//! The crate deliberately depends only on the agent, permission, provider and
//! session crates so it can be embedded by any front end.
//!
//! # Modules
//!
//! * [`protocol`] — the ACP wire types, mirroring Go field-for-field.
//! * [`server`] — the async JSON-RPC server, event streaming and approval
//!   plumbing.
//!
//! # Example
//!
//! ```no_run
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::Arc;
//! use tern_acp::{Options, Server};
//! use tern_agent::{Agent, AgentOptions};
//! use tern_provider::MockProvider;
//! use tokio_util::sync::CancellationToken;
//!
//! let provider = Arc::new(MockProvider::new());
//! let server = Server::new(Options::new().with_version("0.1.0").with_provider(provider.clone()));
//! let agent = Agent::new(
//!     AgentOptions::default()
//!         .with_provider(provider)
//!         .with_on_event(server.event_handler())
//!         .with_on_approve(server.approval_handler()),
//! );
//! server.attach_agent(agent);
//!
//! let stdin = tokio::io::BufReader::new(tokio::io::stdin());
//! server
//!     .serve(CancellationToken::new(), stdin, tokio::io::stdout())
//!     .await?;
//! # Ok(())
//! # }
//! ```

pub mod protocol;
pub mod server;

pub use protocol::*;
pub use server::{
    ModeError, Options, Server, ServerError, available_catalogs, available_catalogs_with,
    available_models, available_modes, build_prompt, is_reasoning_effort, parse_mode_id,
    permission_options, stop_reason, tool_kind, tool_title,
};
