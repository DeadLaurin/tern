//! `tern-web` — SSRF-safe web fetching, HTML → Markdown conversion, and web
//! search for tern.
//!
//! This crate is the Rust port of the Go `internal/web` package:
//!
//! - [`ssrf`]: URL and resolved-IP validation so untrusted URLs cannot reach
//!   loopback, private, link-local, or cloud-metadata addresses.
//! - [`html2md`]: an HTML → Markdown converter built on `scraper`.
//! - [`fetch`]: [`fetch::WebFetcher`] / [`fetch::fetch_url`] with response size
//!   caps, timeouts, content-type handling, and per-hop redirect validation.
//! - [`search`]: [`search::WebSearcher`] / [`search::search`] for Brave,
//!   Tavily, SearXNG, DuckDuckGo (HTML/lite), and custom JSON endpoints.
//!
//! ```no_run
//! # async fn run() -> Result<(), tern_web::WebError> {
//! use tern_web::{FetchOptions, fetch_url};
//!
//! let page = fetch_url("https://example.com/", FetchOptions::default()).await?;
//! println!("{} ({} chars)", page.title, page.markdown.len());
//! # Ok(())
//! # }
//! ```

mod error;
pub mod fetch;
pub mod html2md;
mod net;
pub mod search;
pub mod ssrf;

#[cfg(test)]
#[allow(dead_code)]
mod test_support;

pub use error::WebError;
pub use fetch::{FetchOptions, FetchResult, WebFetcher, fetch_url};
pub use html2md::{html_to_markdown, html_to_markdown_base};
pub use search::{SearchConfig, SearchResult, WebSearcher};
pub use ssrf::{check_dial_addr, check_public_ip, check_safe_url, resolve_public_addrs};

/// Default `User-Agent` sent with web requests.
pub const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (compatible; tern/1.0; +https://github.com/tern-agent/tern)";
