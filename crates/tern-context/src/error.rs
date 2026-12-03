//! Error type shared by every context loader.

use std::io;

use tern_safepath::SafePathError;
use thiserror::Error;

/// Errors returned by the context loaders.
///
/// Path-safety failures keep their [`SafePathError`] source so callers can
/// distinguish containment problems from plain I/O, mirroring the Go
/// implementation's `errors.Is` checks.
#[derive(Debug, Error)]
pub enum ContextError {
    /// A safe-path operation failed: containment, regular-file, or size check.
    #[error("context: {context}: {source}")]
    SafePath {
        /// Human readable operation description.
        context: String,
        /// Underlying safe-path failure.
        #[source]
        source: SafePathError,
    },

    /// A plain filesystem or process failure.
    #[error("context: {context}: {source}")]
    Io {
        /// Human readable operation description.
        context: String,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },

    /// A JSON serialization failure.
    #[error("context: {context}: {source}")]
    Json {
        /// Human readable operation description.
        context: String,
        /// Underlying serialization failure.
        #[source]
        source: serde_json::Error,
    },

    /// Invalid or missing input.
    #[error("context: {0}")]
    Invalid(String),

    /// No custom command with the requested name exists.
    #[error("context: command not found: {0:?}")]
    CommandNotFound(String),

    /// No skill with the requested name exists.
    #[error("context: skill not found: {0:?}")]
    SkillNotFound(String),
}

impl ContextError {
    pub(crate) fn safepath(context: impl Into<String>, source: SafePathError) -> Self {
        Self::SafePath {
            context: context.into(),
            source,
        }
    }

    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    pub(crate) fn json(context: impl Into<String>, source: serde_json::Error) -> Self {
        Self::Json {
            context: context.into(),
            source,
        }
    }

    /// The underlying safe-path error, when this error came from path
    /// containment, regular-file, or size validation.
    pub fn safe_path_error(&self) -> Option<&SafePathError> {
        match self {
            Self::SafePath { source, .. } => Some(source),
            _ => None,
        }
    }

    /// Reports whether this error was caused by a path escaping its root
    /// (including escaping symlinks).
    pub fn is_containment_error(&self) -> bool {
        matches!(
            self.safe_path_error(),
            Some(SafePathError::OutsideWorkspace(_) | SafePathError::SymlinkEscape(_))
        )
    }
}

/// Reports whether a safe-path failure should silently skip a discovery entry:
/// missing files, escaping symlinks, non-regular files, and oversized files are
/// all ignored instead of failing the whole scan.
pub(crate) fn is_ignorable_read_error(err: &SafePathError) -> bool {
    match err {
        SafePathError::Io(io) => io.kind() == std::io::ErrorKind::NotFound,
        SafePathError::OutsideWorkspace(_)
        | SafePathError::SymlinkEscape(_)
        | SafePathError::NotRegularFile(_)
        | SafePathError::FileTooLarge(_) => true,
        SafePathError::InvalidPath(_) => false,
    }
}
