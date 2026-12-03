//! Errors shared by URL validation, fetching, and searching.

use thiserror::Error;

/// Errors returned by the web helpers.
#[derive(Debug, Error)]
pub enum WebError {
    /// The input is not a syntactically valid absolute http(s) URL.
    #[error("web: invalid URL {url:?}: {reason}")]
    InvalidUrl {
        /// The URL that was rejected.
        url: String,
        /// Why the URL is invalid.
        reason: String,
    },

    /// The URL or a resolved address is not a safe request target.
    #[error("web: unsafe URL {url:?}: {reason}")]
    UnsafeUrl {
        /// The URL or dial address that was rejected.
        url: String,
        /// Why the target is unsafe.
        reason: String,
    },

    /// The redirect budget was exhausted.
    #[error("web: stopped after {limit} redirects")]
    RedirectLimit {
        /// Maximum number of redirects that were allowed.
        limit: usize,
    },

    /// The request failed or returned an unusable response.
    #[error("web: fetch {url}: {reason}")]
    Fetch {
        /// The URL the failure belongs to.
        url: String,
        /// Human-readable failure description.
        reason: String,
    },

    /// A search backend failed.
    #[error("web: {backend} search: {reason}")]
    Search {
        /// Backend identifier such as `brave` or `duckduckgo`.
        backend: &'static str,
        /// Human-readable failure description.
        reason: String,
    },

    /// The requested operation is not configured correctly.
    #[error("web: {0}")]
    Config(String),
}

/// Canonical reason phrase for a status code.
///
/// `reqwest` does not expose reason phrases, so the common ones are mapped
/// here for error messages.
pub(crate) fn status_text(code: u16) -> &'static str {
    match code {
        100 => "Continue",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        418 => "I'm a teapot",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_messages_carry_context() {
        let err = WebError::UnsafeUrl {
            url: "http://127.0.0.1/".into(),
            reason: "loopback address 127.0.0.1 is not allowed".into(),
        };
        let message = err.to_string();
        assert!(message.contains("loopback"), "{message}");
        assert!(message.contains("not allowed"), "{message}");

        let err = WebError::RedirectLimit { limit: 3 };
        assert!(err.to_string().contains("redirect"), "{err}");

        let err = WebError::Search {
            backend: "brave",
            reason: "HTTP 401 Unauthorized: bad token".into(),
        };
        assert!(err.to_string().contains("401"), "{err}");
    }

    #[test]
    fn status_text_maps_common_codes() {
        assert_eq!(status_text(200), "OK");
        assert_eq!(status_text(401), "Unauthorized");
        assert_eq!(status_text(404), "Not Found");
        assert_eq!(status_text(599), "");
    }
}
