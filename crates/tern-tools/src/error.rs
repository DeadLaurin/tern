//! Error type shared by every built-in tool.
//!
//! Ported from the `error` values returned by `internal/tools`. Go wraps tool
//! failures as `fmt.Errorf("read: %w", err)`, so the Rust port keeps the same
//! shape: every message already carries the stable tool-name prefix and
//! cancellation is a distinct variant so callers can tell an aborted
//! invocation from a genuine failure.

use std::fmt::Display;

use thiserror::Error;

/// Errors returned by tool invocations.
#[derive(Debug, Error)]
pub enum ToolError {
    /// The tool failed. The message already carries the tool-name prefix,
    /// for example `read: missing required argument "path"`.
    #[error("{0}")]
    Failed(String),
    /// The invocation was cancelled through its
    /// [`CancellationToken`](tokio_util::sync::CancellationToken) before it
    /// completed.
    #[error("{0}: cancelled")]
    Cancelled(String),
}

impl ToolError {
    /// Builds a failure message prefixed with `tool`.
    pub fn new(tool: &str, message: impl Display) -> Self {
        Self::Failed(format!("{tool}: {message}"))
    }

    /// Builds a strict-argument-decoding failure.
    pub fn invalid_arguments(tool: &str, err: impl Display) -> Self {
        Self::new(tool, format!("invalid arguments: {err}"))
    }

    /// Reports that the invocation was cancelled.
    pub fn cancelled(tool: &str) -> Self {
        Self::Cancelled(tool.to_string())
    }

    /// Wraps an I/O failure with a human-readable context string.
    pub fn io(tool: &str, context: impl Display, err: std::io::Error) -> Self {
        Self::new(tool, format!("{context}: {err}"))
    }

    /// Converts a [`SafePathError`](tern_safepath::SafePathError), keeping the
    /// offending path in the message for I/O failures.
    pub fn from_safepath(
        tool: &str,
        path: &std::path::Path,
        err: tern_safepath::SafePathError,
    ) -> Self {
        match err {
            tern_safepath::SafePathError::Io(io) => {
                Self::new(tool, format!("{}: {io}", path.display()))
            }
            other => Self::new(tool, other),
        }
    }

    /// Reports whether this error is a cancellation.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled(_))
    }
}
