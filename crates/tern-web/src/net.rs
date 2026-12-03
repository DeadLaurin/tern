//! HTTP plumbing shared by fetching and searching.
//!
//! The important property here is that requests are sent through a client that
//! is pinned to a previously validated IP address (`ClientBuilder::resolve`),
//! and that environment proxies are disabled so a proxy cannot re-resolve the
//! hostname and reach an internal service.

use std::net::SocketAddr;
use std::time::Duration;

use reqwest::Client;
use reqwest::redirect::Policy;
use url::{Host, Url};

use crate::error::WebError;

/// Parses and validates the scheme/host shape of an http(s) URL.
pub(crate) fn parse_http_url(raw: &str) -> Result<Url, WebError> {
    let url = Url::parse(raw.trim()).map_err(|err| WebError::InvalidUrl {
        url: raw.to_string(),
        reason: err.to_string(),
    })?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        other => Err(WebError::InvalidUrl {
            url: raw.to_string(),
            reason: format!("unsupported scheme {other:?} (want http or https)"),
        }),
    }
}

/// Builds a client that always dials `addr` for `url`'s host.
///
/// For domain hosts the client is pinned with [`reqwest::ClientBuilder::resolve`],
/// which keeps the original hostname for the `Host` header and TLS SNI while
/// connecting to the already validated address. Redirects are disabled so the
/// caller can validate every hop itself.
pub(crate) fn pinned_client(
    url: &Url,
    addr: SocketAddr,
    timeout: Duration,
    user_agent: &str,
) -> Result<Client, WebError> {
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(10))
        .user_agent(user_agent);

    if let Some(Host::Domain(domain)) = url.host() {
        builder = builder.resolve(domain.trim_end_matches('.'), addr);
    }

    builder
        .build()
        .map_err(|err| WebError::Config(format!("build HTTP client: {err}")))
}

/// Extracts a response header as an owned `String`, ignoring non-ASCII values.
pub(crate) fn header_value(
    headers: &reqwest::header::HeaderMap,
    name: reqwest::header::HeaderName,
) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// Collapses runs of whitespace and trims the result.
pub(crate) fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_http_url_rejects_non_http_schemes() {
        assert!(parse_http_url("https://example.com/").is_ok());
        assert!(parse_http_url("  http://example.com/  ").is_ok());
        assert!(parse_http_url("ftp://example.com/").is_err());
        assert!(parse_http_url("file:///etc/passwd").is_err());
        assert!(parse_http_url("example.com").is_err());
    }

    #[test]
    fn collapse_whitespace_trims_and_joins() {
        assert_eq!(collapse_whitespace("  a \n\t b  "), "a b");
        assert_eq!(collapse_whitespace(""), "");
    }
}
