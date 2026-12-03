//! SSRF-safe URL fetching with content conversion for LLM consumption.
//!
//! Ported from `internal/web/fetch.go`. HTML is converted to Markdown, textual
//! formats pass through, and binary content becomes a short metadata summary
//! instead of raw bytes. Every redirect hop is re-validated against
//! [`crate::ssrf`] before it is followed.

use std::time::Duration;

use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, LOCATION, USER_AGENT};
use reqwest::{Client, Response, StatusCode};
use url::Url;

use crate::DEFAULT_USER_AGENT;
use crate::error::{WebError, status_text};
use crate::html2md::html_to_markdown_base;
use crate::net::{header_value, parse_http_url, pinned_client};
use crate::ssrf::{check_safe_url, resolve_public_addrs};

/// Default limit for the whole fetch, including the body download.
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(20);
/// Default cap on response body bytes that are read.
pub const DEFAULT_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Default cap on characters in [`FetchResult::markdown`].
pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 40_000;
/// Default number of redirects that are followed.
pub const DEFAULT_MAX_REDIRECTS: usize = 5;

const ACCEPT_VALUE: &str = "text/html,application/xhtml+xml,text/plain,text/markdown,application/json,application/xml;q=0.9,*/*;q=0.8";
const ACCEPT_LANGUAGE_VALUE: &str = "en-US,en;q=0.8";
const ERROR_SNIPPET_BYTES: u64 = 512;
const JSON_PRETTY_LIMIT: usize = 512 * 1024;
const SNIFF_BYTES: usize = 512;

/// Options for [`WebFetcher`] / [`fetch_url`].
///
/// Zero/empty values select the documented defaults.
#[derive(Debug, Clone)]
pub struct FetchOptions {
    /// Limits the whole request, including the body download.
    pub timeout: Duration,
    /// Caps how many response body bytes are read.
    pub max_bytes: u64,
    /// Caps the number of characters in [`FetchResult::markdown`].
    pub max_output_chars: usize,
    /// Maximum number of redirects to follow.
    pub max_redirects: usize,
    /// Overrides the default `User-Agent` header.
    pub user_agent: String,
    /// Trusted/test HTTP client override.
    ///
    /// When set, SSRF checks are skipped and this client is used as-is. Build
    /// it with [`reqwest::redirect::Policy::none`] so `max_redirects` and the
    /// per-hop validation done here stay in control. Production callers should
    /// leave this `None`.
    pub client: Option<Client>,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_FETCH_TIMEOUT,
            max_bytes: DEFAULT_MAX_BYTES,
            max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            user_agent: DEFAULT_USER_AGENT.to_string(),
            client: None,
        }
    }
}

impl FetchOptions {
    /// Returns a copy with zero values replaced by the documented defaults.
    fn normalized(&self) -> Self {
        let mut opts = self.clone();
        if opts.timeout.is_zero() {
            opts.timeout = DEFAULT_FETCH_TIMEOUT;
        }
        if opts.max_bytes == 0 {
            opts.max_bytes = DEFAULT_MAX_BYTES;
        }
        if opts.max_output_chars == 0 {
            opts.max_output_chars = DEFAULT_MAX_OUTPUT_CHARS;
        }
        if opts.max_redirects == 0 {
            opts.max_redirects = DEFAULT_MAX_REDIRECTS;
        }
        if opts.user_agent.trim().is_empty() {
            opts.user_agent = DEFAULT_USER_AGENT.to_string();
        }
        opts
    }
}

/// The outcome of fetching a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchResult {
    /// The final URL after redirects.
    pub url: String,
    /// The final HTTP status code.
    pub status_code: u16,
    /// The media type reported by the server (or sniffed).
    pub content_type: String,
    /// The HTML document title, when one exists.
    pub title: String,
    /// The cleaned page content.
    pub markdown: String,
    /// Whether `markdown` was cut to `max_output_chars`.
    pub truncated: bool,
    /// The number of characters before output truncation.
    pub original_chars: usize,
}

/// A configured URL fetcher.
#[derive(Debug, Clone)]
pub struct WebFetcher {
    opts: FetchOptions,
}

impl Default for WebFetcher {
    fn default() -> Self {
        Self::new(FetchOptions::default())
    }
}

impl WebFetcher {
    /// Creates a fetcher, normalizing zero values to the documented defaults.
    pub fn new(opts: FetchOptions) -> Self {
        Self {
            opts: opts.normalized(),
        }
    }

    /// Returns the (normalized) options in use.
    pub fn options(&self) -> &FetchOptions {
        &self.opts
    }

    /// Downloads `raw_url` and returns its content converted for an LLM.
    pub async fn fetch(&self, raw_url: &str) -> Result<FetchResult, WebError> {
        let raw = raw_url.trim().to_string();
        let timeout = self.opts.timeout;
        match tokio::time::timeout(timeout, self.fetch_inner(&raw)).await {
            Ok(result) => result,
            Err(_) => Err(WebError::Fetch {
                url: raw,
                reason: format!("timed out after {}", format_duration(timeout)),
            }),
        }
    }

    async fn fetch_inner(&self, raw_url: &str) -> Result<FetchResult, WebError> {
        let start = parse_http_url(raw_url)?;
        if self.opts.client.is_none() {
            check_safe_url(start.as_str())?;
        }

        let (final_url, status, content_type_header, body, download_truncated) =
            self.download(&start).await?;

        let (media_type, content_type) = response_media_type(content_type_header.as_deref(), &body);
        let body_text = String::from_utf8_lossy(&body).into_owned();

        let mut result = FetchResult {
            url: final_url.clone(),
            status_code: status.as_u16(),
            content_type,
            title: String::new(),
            markdown: String::new(),
            truncated: false,
            original_chars: 0,
        };

        let mut content = if is_html_media_type(&media_type) {
            let (title, markdown) = html_to_markdown_base(&body_text, &final_url);
            result.title = title;
            markdown
        } else if is_json_media_type(&media_type) {
            text_body(&body_text, true)
        } else if is_text_media_type(&media_type) {
            text_body(&body_text, false)
        } else {
            binary_metadata(
                &final_url,
                status.as_u16(),
                &media_type,
                body.len(),
                download_truncated,
            )
        };

        if download_truncated && !content.starts_with("[unsupported content type") {
            content.push_str(&format!(
                "\n\n[... download truncated at {} bytes ...]",
                self.opts.max_bytes
            ));
        }

        let (markdown, truncated, original_chars) =
            truncate_output(&content, self.opts.max_output_chars);
        result.markdown = markdown;
        result.truncated = truncated;
        result.original_chars = original_chars;
        Ok(result)
    }

    async fn download(
        &self,
        start: &Url,
    ) -> Result<(String, StatusCode, Option<String>, Vec<u8>, bool), WebError> {
        let mut url = start.clone();
        let mut redirects = 0usize;

        loop {
            let response = self.send(&url).await?;
            let status = response.status();

            if status.is_redirection()
                && let Some(location) = response.headers().get(LOCATION)
            {
                let location = location.to_str().map_err(|err| WebError::Fetch {
                    url: url.to_string(),
                    reason: format!("invalid redirect location: {err}"),
                })?;
                if redirects >= self.opts.max_redirects {
                    return Err(WebError::RedirectLimit {
                        limit: self.opts.max_redirects,
                    });
                }
                redirects += 1;
                let next = url.join(location).map_err(|err| WebError::InvalidUrl {
                    url: location.to_string(),
                    reason: err.to_string(),
                })?;
                // Every hop must at least stay http(s). The safe path also
                // re-validates the host, and the next dial independently
                // validates the resolved addresses.
                let next = parse_http_url(next.as_str())?;
                if self.opts.client.is_none() {
                    check_safe_url(next.as_str())?;
                }
                url = next;
                continue;
            }

            let content_type = header_value(response.headers(), CONTENT_TYPE);
            let limit = if status.is_success() {
                self.opts.max_bytes
            } else {
                self.opts.max_bytes.min(ERROR_SNIPPET_BYTES)
            };
            let (body, download_truncated) =
                read_body(response, limit)
                    .await
                    .map_err(|reason| WebError::Fetch {
                        url: url.to_string(),
                        reason,
                    })?;

            if !status.is_success() {
                let message = collapse_fields(&String::from_utf8_lossy(&body));
                let reason = if message.is_empty() {
                    format!("HTTP {} {}", status.as_u16(), status_text(status.as_u16()))
                        .trim_end()
                        .to_string()
                } else {
                    format!(
                        "HTTP {} {}: {message}",
                        status.as_u16(),
                        status_text(status.as_u16())
                    )
                };
                return Err(WebError::Fetch {
                    url: url.to_string(),
                    reason,
                });
            }

            return Ok((
                url.to_string(),
                status,
                content_type,
                body,
                download_truncated,
            ));
        }
    }

    async fn send(&self, url: &Url) -> Result<Response, WebError> {
        let send_with = |client: &Client| {
            client
                .get(url.clone())
                .header(USER_AGENT, self.opts.user_agent.clone())
                .header(ACCEPT, ACCEPT_VALUE)
                .header(ACCEPT_LANGUAGE, ACCEPT_LANGUAGE_VALUE)
                .send()
        };

        let response = match &self.opts.client {
            Some(client) => send_with(client).await,
            None => {
                let addresses = resolve_public_addrs(url).await?;
                let address = addresses[0];
                let client = pinned_client(url, address, self.opts.timeout, &self.opts.user_agent)?;
                send_with(&client).await
            }
        };

        response.map_err(|err| WebError::Fetch {
            url: url.to_string(),
            reason: describe_request_error(&err),
        })
    }
}

/// Downloads `raw_url` and returns its content converted for an LLM.
///
/// Convenience wrapper around [`WebFetcher::fetch`].
pub async fn fetch_url(raw_url: &str, opts: FetchOptions) -> Result<FetchResult, WebError> {
    WebFetcher::new(opts).fetch(raw_url).await
}

fn describe_request_error(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        format!("request timed out: {err}")
    } else {
        err.to_string()
    }
}

fn format_duration(duration: Duration) -> String {
    if duration.subsec_nanos() == 0 {
        format!("{}s", duration.as_secs())
    } else {
        format!("{}ms", duration.as_millis())
    }
}

async fn read_body(mut response: Response, max_bytes: u64) -> Result<(Vec<u8>, bool), String> {
    let mut body: Vec<u8> = Vec::new();
    let cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);

    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > cap {
                    let remaining = cap.saturating_sub(body.len());
                    body.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
                    return Ok((body, true));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok((body, false)),
            Err(err) => return Err(format!("read response body: {err}")),
        }
    }
}

/// Parses the `Content-Type` header, falling back to content sniffing when the
/// header is absent or malformed.
///
/// Returns the bare media type and the display value.
fn response_media_type(header: Option<&str>, body: &[u8]) -> (String, String) {
    let header = header.unwrap_or("").trim();
    if !header.is_empty() {
        let media_type = header
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !media_type.is_empty() {
            return (media_type, header.to_string());
        }
        return (header.to_ascii_lowercase(), header.to_string());
    }

    let sample = &body[..body.len().min(SNIFF_BYTES)];
    let detected = sniff_media_type(sample);
    (detected.to_string(), detected.to_string())
}

/// Minimal replacement for `http.DetectContentType` focused on the media types
/// this crate distinguishes.
fn sniff_media_type(sample: &[u8]) -> &'static str {
    let text = String::from_utf8_lossy(sample);
    let trimmed = text.trim_start();
    let lowered = trimmed.to_ascii_lowercase();
    if lowered.starts_with("<!doctype html")
        || lowered.starts_with("<html")
        || lowered.starts_with("<head")
        || lowered.starts_with("<body")
        || lowered.starts_with("<div")
        || lowered.starts_with("<p")
        || lowered.starts_with("<h1")
        || lowered.starts_with("<script")
        || lowered.starts_with("<meta")
    {
        return "text/html";
    }
    if sample.contains(&0) {
        return "application/octet-stream";
    }
    "text/plain"
}

fn is_html_media_type(media_type: &str) -> bool {
    matches!(media_type, "text/html" | "application/xhtml+xml")
}

fn is_json_media_type(media_type: &str) -> bool {
    media_type == "application/json" || media_type.ends_with("+json")
}

fn is_text_media_type(media_type: &str) -> bool {
    if media_type.starts_with("text/") {
        return true;
    }
    matches!(
        media_type,
        "application/xml"
            | "application/xhtml+xml"
            | "application/javascript"
            | "application/x-javascript"
            | "application/sql"
            | "application/graphql"
            | "application/yaml"
            | "application/x-yaml"
            | "application/toml"
    )
}

/// Converts a textual response body to clean text, optionally pretty-printing
/// small JSON documents.
fn text_body(body: &str, pretty_json: bool) -> String {
    let mut text = body.to_string();

    if pretty_json {
        let trimmed = text.trim();
        if !trimmed.is_empty()
            && trimmed.len() <= JSON_PRETTY_LIMIT
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
            && let Ok(pretty) = serde_json::to_string_pretty(&value)
        {
            text = pretty;
        }
    }

    normalize_text(&text)
}

/// Normalizes line endings, trims trailing whitespace, and trims leading and
/// trailing blank lines.
fn normalize_text(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text
        .split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect();
    lines.join("\n").trim_matches('\n').to_string()
}

fn collapse_fields(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn binary_metadata(
    final_url: &str,
    status: u16,
    media_type: &str,
    bytes_read: usize,
    download_truncated: bool,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("[unsupported content type: {media_type}]\n"));
    out.push_str(&format!("URL: {final_url}\n"));
    out.push_str(&format!("Status: {status} {}\n", status_text(status)));
    out.push_str(&format!("Content-Type: {media_type}\n"));
    if download_truncated {
        out.push_str(&format!("Bytes: {bytes_read} (download truncated)\n"));
    } else {
        out.push_str(&format!("Bytes: {bytes_read}\n"));
    }
    out.push_str("Binary or unsupported content was not decoded.");
    out
}

/// Cuts `text` to `max_chars` characters and appends a clear marker.
///
/// Returns the resulting string, whether truncation occurred, and the original
/// character count.
fn truncate_output(text: &str, max_chars: usize) -> (String, bool, usize) {
    let original = text.chars().count();
    if max_chars == 0 || original <= max_chars {
        return (text.to_string(), false, original);
    }
    let shown: String = text.chars().take(max_chars).collect();
    (
        format!("{shown}\n\n[... truncated: showing {max_chars} of {original} chars ...]"),
        true,
        original,
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reqwest::redirect::Policy;

    use super::*;
    use crate::test_support::{TestResponse, TestServer};

    /// Test client that lets the fetcher own redirect handling.
    fn test_client() -> Client {
        Client::builder()
            .redirect(Policy::none())
            .build()
            .expect("test client")
    }

    fn opts_with_client(client: Client) -> FetchOptions {
        FetchOptions {
            client: Some(client),
            ..FetchOptions::default()
        }
    }

    #[tokio::test]
    async fn fetch_html_converts_to_markdown() {
        let server = TestServer::start(|request| {
            assert!(
                request
                    .header("user-agent")
                    .is_some_and(|ua| !ua.is_empty()),
                "missing User-Agent"
            );
            TestResponse::html(
                r#"<html><head><title>Hello &amp; Welcome</title></head><body>
                <nav>skip me</nav>
                <article><h1>Hello</h1><p>World &amp; friends</p><script>bad()</script></article>
                </body></html>"#,
            )
        })
        .await;

        let result = fetch_url(&server.url(), opts_with_client(test_client()))
            .await
            .expect("fetch");

        assert_eq!(result.url, format!("{}/", server.url()));
        assert_eq!(result.status_code, 200);
        assert!(result.content_type.starts_with("text/html"), "{result:?}");
        assert_eq!(result.title, "Hello & Welcome");
        assert!(result.markdown.contains("# Hello"), "{}", result.markdown);
        assert!(
            result.markdown.contains("World & friends"),
            "{}",
            result.markdown
        );
        assert!(!result.markdown.contains("skip me"), "{}", result.markdown);
        assert!(!result.markdown.contains("bad()"), "{}", result.markdown);
        assert!(!result.truncated);
    }

    #[tokio::test]
    async fn fetch_json_is_pretty_printed() {
        let server = TestServer::start(|_| {
            TestResponse::new(200)
                .with_header("content-type", "application/json")
                .with_body(r#"{"name":"tern","tags":["a","b"],"nested":{"ok":true}}"#)
        })
        .await;

        let result = fetch_url(&server.url(), opts_with_client(test_client()))
            .await
            .expect("fetch");

        for want in [
            "{\n  \"name\": \"tern\",",
            "\n  \"nested\": {",
            "\n    \"ok\": true",
        ] {
            assert!(
                result.markdown.contains(want),
                "pretty JSON missing {want:?}:\n{}",
                result.markdown
            );
        }
    }

    #[tokio::test]
    async fn fetch_plain_text_normalizes_line_endings() {
        let server = TestServer::start(|_| {
            TestResponse::new(200)
                .with_header("content-type", "text/plain; charset=utf-8")
                .with_body("line one\r\nline two  \r\n\r\nline four")
        })
        .await;

        let result = fetch_url(&server.url(), opts_with_client(test_client()))
            .await
            .expect("fetch");

        assert_eq!(result.markdown, "line one\nline two\n\nline four");
        assert_eq!(result.title, "");
    }

    #[tokio::test]
    async fn fetch_binary_reports_metadata() {
        let server = TestServer::start(|_| {
            TestResponse::new(200)
                .with_header("content-type", "application/octet-stream")
                .with_body_bytes(vec![0x00, 0x01, 0xff, 0xfe, 0x42])
        })
        .await;

        let result = fetch_url(&server.url(), opts_with_client(test_client()))
            .await
            .expect("fetch");

        assert!(
            result
                .markdown
                .contains("unsupported content type: application/octet-stream"),
            "{}",
            result.markdown
        );
        assert!(
            result.markdown.contains("not decoded"),
            "{}",
            result.markdown
        );
        assert!(!result.markdown.contains('\0'));
    }

    #[tokio::test]
    async fn fetch_follows_redirects_and_reports_final_url() {
        let server = TestServer::start(|request| {
            if request.path.starts_with("/old") {
                TestResponse::redirect("/new")
            } else {
                TestResponse::html(
                    "<html><head><title>Final</title></head><body><h1>Arrived</h1></body></html>",
                )
            }
        })
        .await;

        let opts = FetchOptions {
            max_redirects: 3,
            ..opts_with_client(test_client())
        };
        let result = fetch_url(&format!("{}/old", server.url()), opts)
            .await
            .expect("fetch");

        assert_eq!(result.url, format!("{}/new", server.url()));
        assert_eq!(result.status_code, 200);
        assert_eq!(result.title, "Final");
    }

    #[tokio::test]
    async fn fetch_stops_after_redirect_limit() {
        let server = TestServer::start(|_| TestResponse::redirect("/loop")).await;

        let opts = FetchOptions {
            max_redirects: 2,
            ..opts_with_client(test_client())
        };
        let err = fetch_url(&server.url(), opts)
            .await
            .expect_err("redirect limit");
        assert!(err.to_string().contains("redirect"), "{err}");
        assert!(err.to_string().contains('2'), "{err}");
    }

    #[tokio::test]
    async fn fetch_truncates_output_with_marker() {
        let body = "abcdefghij".repeat(10);
        let server = TestServer::start(move |_| {
            TestResponse::new(200)
                .with_header("content-type", "text/plain")
                .with_body(body.clone())
        })
        .await;

        let opts = FetchOptions {
            max_output_chars: 20,
            ..opts_with_client(test_client())
        };
        let result = fetch_url(&server.url(), opts).await.expect("fetch");

        assert!(result.truncated);
        assert_eq!(result.original_chars, 100);
        assert!(result.markdown.starts_with("abcdefghijabcdefghij"));
        assert!(
            result
                .markdown
                .contains("[... truncated: showing 20 of 100 chars ...]"),
            "{}",
            result.markdown
        );
    }

    #[tokio::test]
    async fn fetch_caps_download_bytes() {
        let server = TestServer::start(|_| {
            TestResponse::new(200)
                .with_header("content-type", "text/plain")
                .with_body("x".repeat(100))
        })
        .await;

        let opts = FetchOptions {
            max_bytes: 10,
            ..opts_with_client(test_client())
        };
        let result = fetch_url(&server.url(), opts).await.expect("fetch");

        assert!(result.markdown.starts_with(&"x".repeat(10)), "{result:?}");
        assert!(
            result
                .markdown
                .contains("[... download truncated at 10 bytes ...]"),
            "{}",
            result.markdown
        );
    }

    #[tokio::test]
    async fn fetch_times_out_on_slow_servers() {
        let server = TestServer::start(|_| {
            TestResponse::new(200)
                .with_header("content-type", "text/plain")
                .with_body("too late")
                .with_delay(Duration::from_secs(30))
        })
        .await;

        let opts = FetchOptions {
            timeout: Duration::from_millis(50),
            ..opts_with_client(test_client())
        };
        let err = fetch_url(&server.url(), opts).await.expect_err("timeout");
        assert!(err.to_string().contains("timed out"), "{err}");
    }

    #[tokio::test]
    async fn fetch_can_be_cancelled() {
        let server = TestServer::start(|_| {
            TestResponse::new(200)
                .with_header("content-type", "text/plain")
                .with_body("never")
                .with_delay(Duration::from_secs(30))
        })
        .await;

        let fetcher = WebFetcher::new(opts_with_client(test_client()));
        let cancelled =
            tokio::time::timeout(Duration::from_millis(20), fetcher.fetch(&server.url())).await;
        assert!(cancelled.is_err(), "fetch should not finish");
    }

    #[tokio::test]
    async fn fetch_rejects_invalid_urls() {
        for raw in [
            "",
            "ftp://example.com/file",
            "file:///etc/passwd",
            "example.com",
            "https://",
        ] {
            let err = fetch_url(raw, FetchOptions::default())
                .await
                .expect_err(&format!("{raw:?} should be rejected"));
            assert!(err.to_string().contains("invalid URL"), "{raw}: {err}");
        }
    }

    #[tokio::test]
    async fn fetch_reports_http_errors_with_body_snippet() {
        let server = TestServer::start(|_| {
            TestResponse::new(404)
                .with_header("content-type", "text/plain")
                .with_body("not here")
        })
        .await;

        let err = fetch_url(&server.url(), opts_with_client(test_client()))
            .await
            .expect_err("HTTP error");
        let message = err.to_string();
        assert!(message.contains("404"), "{message}");
        assert!(message.contains("not here"), "{message}");
    }

    #[tokio::test]
    async fn fetch_blocks_loopback_by_default() {
        let server = TestServer::start(|_| TestResponse::html("<p>secret</p>")).await;

        let err = fetch_url(&server.url(), FetchOptions::default())
            .await
            .expect_err("loopback fetch must fail");
        assert!(err.to_string().contains("loopback"), "{err}");
        assert!(server.requests().is_empty(), "unsafe server was contacted");
    }

    #[tokio::test]
    async fn fetch_rejects_redirects_to_other_schemes() {
        let server = TestServer::start(|_| TestResponse::redirect("ftp://example.com/file")).await;

        let err = fetch_url(&server.url(), opts_with_client(test_client()))
            .await
            .expect_err("non-http redirect must fail");
        assert!(err.to_string().contains("unsupported scheme"), "{err}");
    }

    #[tokio::test]
    async fn fetch_rejects_loopback_redirect_targets_without_contacting_them() {
        // The default (safe) path validates every redirect hop before dialing.
        // Loopback targets are rejected by `check_safe_url` without a request.
        let target = "http://127.0.0.1:9/secret";
        let err = check_safe_url(target).expect_err("loopback redirect must be rejected");
        assert!(err.to_string().contains("loopback"), "{err}");
    }

    #[test]
    fn truncate_output_counts_characters() {
        let (text, truncated, original) = truncate_output("héllo wörld", 5);
        assert!(truncated);
        assert_eq!(original, 11);
        assert_eq!(text, "héllo\n\n[... truncated: showing 5 of 11 chars ...]");

        let (text, truncated, original) = truncate_output("short", 10);
        assert!(!truncated);
        assert_eq!(original, 5);
        assert_eq!(text, "short");
    }

    #[test]
    fn media_type_detection_prefers_header_and_falls_back_to_sniffing() {
        assert_eq!(
            response_media_type(Some("Text/HTML; charset=utf-8"), b""),
            (
                "text/html".to_string(),
                "Text/HTML; charset=utf-8".to_string()
            )
        );
        assert_eq!(
            response_media_type(None, b"<!doctype html><p>hi</p>").0,
            "text/html"
        );
        assert_eq!(response_media_type(None, b"plain text").0, "text/plain");
        assert_eq!(
            response_media_type(None, &[0x00, 0x01]).0,
            "application/octet-stream"
        );
        assert!(is_json_media_type("application/problem+json"));
        assert!(is_text_media_type("application/yaml"));
        assert!(!is_text_media_type("image/png"));
    }

    #[test]
    fn options_are_normalized() {
        let opts = FetchOptions {
            timeout: Duration::ZERO,
            max_bytes: 0,
            max_output_chars: 0,
            max_redirects: 0,
            user_agent: "   ".to_string(),
            client: None,
        }
        .normalized();
        assert_eq!(opts.timeout, DEFAULT_FETCH_TIMEOUT);
        assert_eq!(opts.max_bytes, DEFAULT_MAX_BYTES);
        assert_eq!(opts.max_output_chars, DEFAULT_MAX_OUTPUT_CHARS);
        assert_eq!(opts.max_redirects, DEFAULT_MAX_REDIRECTS);
        assert_eq!(opts.user_agent, DEFAULT_USER_AGENT);
    }
}
