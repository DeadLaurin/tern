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

/// Canonicalises a domain host by stripping trailing dots so DNS pinning and
/// the actual request always use the same host key. `http://example.com./`
/// resolves exactly like `example.com`, but reqwest's pinned resolver matches
/// on the literal URL host, so leaving the dot in place bypassed the pin.
pub(crate) fn canonicalize_host(url: &mut Url) -> Result<(), WebError> {
    let domain = match url.host() {
        Some(Host::Domain(domain)) => domain.to_string(),
        _ => return Ok(()),
    };
    let normalized = domain.trim_end_matches('.').to_string();
    if normalized.is_empty() {
        return Err(WebError::InvalidUrl {
            url: url.to_string(),
            reason: "empty host after trimming trailing dots".to_string(),
        });
    }
    if normalized != domain {
        url.set_host(Some(&normalized))
            .map_err(|err| WebError::InvalidUrl {
                url: url.to_string(),
                reason: format!("canonicalize host: {err}"),
            })?;
    }
    Ok(())
}

/// Parses and validates the scheme/host shape of an http(s) URL.
pub(crate) fn parse_http_url(raw: &str) -> Result<Url, WebError> {
    let mut url = Url::parse(raw.trim()).map_err(|err| WebError::InvalidUrl {
        url: raw.to_string(),
        reason: err.to_string(),
    })?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(WebError::InvalidUrl {
                url: raw.to_string(),
                reason: format!("unsupported scheme {other:?} (want http or https)"),
            });
        }
    }
    canonicalize_host(&mut url)?;
    Ok(url)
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
        // Pin the canonical (dot-stripped) key and the raw key when they
        // differ, so a trailing-dot hostname can never miss the resolver pin.
        let canonical = domain.trim_end_matches('.');
        builder = builder.resolve(canonical, addr);
        if canonical != domain {
            builder = builder.resolve(domain, addr);
        }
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
    fn parse_http_url_canonicalizes_trailing_dot_hosts() {
        let url = parse_http_url("http://example.com./").unwrap();
        assert_eq!(url.host_str(), Some("example.com"));
        assert!(!url.as_str().contains("example.com."), "{url}");

        let url = parse_http_url("https://example.com.../path").unwrap();
        assert_eq!(url.host_str(), Some("example.com"));
    }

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
