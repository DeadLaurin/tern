//! Pluggable web search backends.
//!
//! Ported from `internal/web/search.go`. Four backends are supported:
//!
//! - `brave`: the Brave Search API (requires an API key).
//! - `tavily`: the Tavily Search API (requires an API key).
//! - `searxng`: a SearXNG instance's JSON API (`/search?format=json`).
//! - `duckduckgo` (alias `ddg`): the DuckDuckGo HTML/lite endpoints, scraped.
//! - `json`: any custom endpoint returning a `{"results": [...]}` document.
//!
//! Backends that need credentials consult `BRAVE_API_KEY` / `TAVILY_API_KEY`
//! when no explicit key is supplied. A key taken from the environment is only
//! ever attached to the backend's canonical host, never to a custom endpoint.

use std::time::Duration;

use reqwest::header::{ACCEPT, CONTENT_TYPE, USER_AGENT};
use reqwest::{Client, Method};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::DEFAULT_USER_AGENT;
use crate::error::{WebError, status_text};
use crate::html2md::strip_html;
use crate::net::{collapse_whitespace, pinned_client};
use crate::ssrf::{check_safe_url, resolve_public_addrs};

/// Brave Search backend identifier.
pub const BACKEND_BRAVE: &str = "brave";
/// Tavily Search backend identifier.
pub const BACKEND_TAVILY: &str = "tavily";
/// SearXNG backend identifier.
pub const BACKEND_SEARXNG: &str = "searxng";
/// DuckDuckGo backend identifier.
pub const BACKEND_DUCKDUCKGO: &str = "duckduckgo";
/// Generic custom JSON backend identifier.
pub const BACKEND_JSON: &str = "json";

/// Default Brave Search API endpoint.
pub const DEFAULT_BRAVE_ENDPOINT: &str = "https://api.search.brave.com/res/v1/web/search";
/// Default Tavily Search API endpoint.
pub const DEFAULT_TAVILY_ENDPOINT: &str = "https://api.tavily.com/search";
/// Default DuckDuckGo HTML endpoint.
pub const DEFAULT_DUCKDUCKGO_ENDPOINT: &str = "https://html.duckduckgo.com/html/";
/// Default DuckDuckGo lite endpoint (also supported by the scraper).
pub const DEFAULT_DUCKDUCKGO_LITE_ENDPOINT: &str = "https://lite.duckduckgo.com/lite/";

/// Environment variable consulted for the Brave API key.
pub const ENV_BRAVE_API_KEY: &str = "BRAVE_API_KEY";
/// Environment variable consulted for the Tavily API key.
pub const ENV_TAVILY_API_KEY: &str = "TAVILY_API_KEY";

const DEFAULT_SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_RESULTS: usize = 10;
const MAX_SEARCH_BODY_BYTES: u64 = 8 * 1024 * 1024;
const SEARCH_ACCEPT: &str = "application/json, text/html;q=0.9, */*;q=0.8";
const DDG_SELECTOR: &str = "a.result__a, a.result-link, .result__snippet, .result-snippet";

/// One web search hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    /// Result title with markup removed.
    pub title: String,
    /// Result URL.
    pub url: String,
    /// Result snippet with markup removed.
    pub snippet: String,
}

/// Configuration for [`WebSearcher`].
#[derive(Debug, Clone, Default)]
pub struct SearchConfig {
    /// Backend identifier (see the module documentation).
    pub backend: String,
    /// Optional endpoint override for the backend.
    pub endpoint: String,
    /// Optional API key for backends that need credentials.
    pub api_key: String,
    /// Trusted/test HTTP client override; when set, SSRF checks are skipped.
    pub client: Option<Client>,
}

impl SearchConfig {
    /// Creates a configuration for `backend`.
    pub fn new(backend: impl Into<String>) -> Self {
        Self {
            backend: backend.into(),
            ..Self::default()
        }
    }

    /// Overrides the backend endpoint.
    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    /// Supplies an explicit API key.
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = api_key.into();
        self
    }

    /// Uses a trusted/test HTTP client instead of the SSRF-safe default.
    pub fn client(mut self, client: Client) -> Self {
        self.client = Some(client);
        self
    }
}

/// A configured search backend.
#[derive(Debug, Clone)]
pub enum WebSearcher {
    /// Brave Search API.
    Brave(BraveSearcher),
    /// Tavily Search API.
    Tavily(TavilySearcher),
    /// SearXNG JSON API.
    Searxng(SearxngSearcher),
    /// DuckDuckGo HTML/lite scraping.
    DuckDuckGo(DuckDuckGoSearcher),
    /// Generic custom JSON endpoint.
    Json(JsonSearcher),
}

impl WebSearcher {
    /// Builds a searcher for the configured backend.
    pub fn new(config: SearchConfig) -> Result<Self, WebError> {
        let SearchConfig {
            backend,
            endpoint,
            api_key,
            client,
        } = config;
        let backend = backend.trim().to_ascii_lowercase();
        let endpoint = endpoint.trim().to_string();
        let api_key = api_key.trim().to_string();

        match backend.as_str() {
            BACKEND_BRAVE => {
                let (api_key, from_env) = resolve_api_key(api_key, ENV_BRAVE_API_KEY);
                if api_key.is_empty() {
                    return Err(search_error(
                        BACKEND_BRAVE,
                        format!(
                            "requires an API key (set {ENV_BRAVE_API_KEY} or pass one explicitly)"
                        ),
                    ));
                }
                let endpoint = if endpoint.is_empty() {
                    DEFAULT_BRAVE_ENDPOINT.to_string()
                } else {
                    endpoint
                };
                validate_endpoint(BACKEND_BRAVE, &endpoint, client.is_some())?;
                // An environment key belongs to the canonical API host. Never
                // leak it to a user-supplied custom endpoint.
                let api_key =
                    if from_env && !has_canonical_search_host(&endpoint, DEFAULT_BRAVE_ENDPOINT) {
                        String::new()
                    } else {
                        api_key
                    };
                let mut searcher = BraveSearcher::new(api_key).with_endpoint(endpoint);
                if let Some(client) = client {
                    searcher = searcher.with_client(client);
                }
                Ok(Self::Brave(searcher))
            }
            BACKEND_TAVILY => {
                let (api_key, from_env) = resolve_api_key(api_key, ENV_TAVILY_API_KEY);
                if api_key.is_empty() {
                    return Err(search_error(
                        BACKEND_TAVILY,
                        format!(
                            "requires an API key (set {ENV_TAVILY_API_KEY} or pass one explicitly)"
                        ),
                    ));
                }
                let endpoint = if endpoint.is_empty() {
                    DEFAULT_TAVILY_ENDPOINT.to_string()
                } else {
                    endpoint
                };
                validate_endpoint(BACKEND_TAVILY, &endpoint, client.is_some())?;
                let api_key =
                    if from_env && !has_canonical_search_host(&endpoint, DEFAULT_TAVILY_ENDPOINT) {
                        String::new()
                    } else {
                        api_key
                    };
                let mut searcher = TavilySearcher::new(api_key).with_endpoint(endpoint);
                if let Some(client) = client {
                    searcher = searcher.with_client(client);
                }
                Ok(Self::Tavily(searcher))
            }
            BACKEND_SEARXNG => {
                if endpoint.is_empty() {
                    return Err(search_error(BACKEND_SEARXNG, "requires an endpoint URL"));
                }
                validate_endpoint(BACKEND_SEARXNG, &endpoint, client.is_some())?;
                let mut searcher = SearxngSearcher::new(endpoint);
                if let Some(client) = client {
                    searcher = searcher.with_client(client);
                }
                Ok(Self::Searxng(searcher))
            }
            BACKEND_DUCKDUCKGO | "ddg" => {
                let endpoint = if endpoint.is_empty() {
                    DEFAULT_DUCKDUCKGO_ENDPOINT.to_string()
                } else {
                    endpoint
                };
                validate_endpoint(BACKEND_DUCKDUCKGO, &endpoint, client.is_some())?;
                let mut searcher = DuckDuckGoSearcher::new().with_endpoint(endpoint);
                if let Some(client) = client {
                    searcher = searcher.with_client(client);
                }
                Ok(Self::DuckDuckGo(searcher))
            }
            BACKEND_JSON => {
                if endpoint.is_empty() {
                    return Err(search_error(BACKEND_JSON, "requires an endpoint URL"));
                }
                validate_endpoint(BACKEND_JSON, &endpoint, client.is_some())?;
                let mut searcher = JsonSearcher::new(endpoint);
                if let Some(client) = client {
                    searcher = searcher.with_client(client);
                }
                Ok(Self::Json(searcher))
            }
            "" => Err(WebError::Config(format!(
                "search backend is required (one of {BACKEND_BRAVE}, {BACKEND_TAVILY}, \
                 {BACKEND_SEARXNG}, {BACKEND_DUCKDUCKGO}, {BACKEND_JSON})"
            ))),
            other => Err(WebError::Config(format!(
                "unknown search backend {other:?} (want {BACKEND_BRAVE}, {BACKEND_TAVILY}, \
                 {BACKEND_SEARXNG}, {BACKEND_DUCKDUCKGO}, or {BACKEND_JSON})"
            ))),
        }
    }

    /// The backend identifier of this searcher.
    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Brave(_) => BACKEND_BRAVE,
            Self::Tavily(_) => BACKEND_TAVILY,
            Self::Searxng(_) => BACKEND_SEARXNG,
            Self::DuckDuckGo(_) => BACKEND_DUCKDUCKGO,
            Self::Json(_) => BACKEND_JSON,
        }
    }

    /// Runs a search and returns up to `max_results` hits.
    pub async fn search(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResult>, WebError> {
        match self {
            Self::Brave(searcher) => searcher.search(query, max_results).await,
            Self::Tavily(searcher) => searcher.search(query, max_results).await,
            Self::Searxng(searcher) => searcher.search(query, max_results).await,
            Self::DuckDuckGo(searcher) => searcher.search(query, max_results).await,
            Self::Json(searcher) => searcher.search(query, max_results).await,
        }
    }
}

/// Runs one search with a fresh [`WebSearcher`].
pub async fn search(
    config: SearchConfig,
    query: &str,
    max_results: usize,
) -> Result<Vec<SearchResult>, WebError> {
    WebSearcher::new(config)?.search(query, max_results).await
}

// ---------------------------------------------------------------------------
// Brave
// ---------------------------------------------------------------------------

/// Brave Search API backend.
#[derive(Debug, Clone)]
pub struct BraveSearcher {
    /// API key sent as `X-Subscription-Token`.
    pub api_key: String,
    /// API endpoint.
    pub endpoint: String,
    /// Optional trusted/test HTTP client.
    pub client: Option<Client>,
}

impl BraveSearcher {
    /// Creates a searcher for the canonical Brave endpoint.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            endpoint: DEFAULT_BRAVE_ENDPOINT.to_string(),
            client: None,
        }
    }

    /// Overrides the API endpoint.
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    /// Uses a trusted/test HTTP client.
    pub fn with_client(mut self, client: Client) -> Self {
        self.client = Some(client);
        self
    }

    /// Runs a search.
    pub async fn search(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResult>, WebError> {
        ensure_query(BACKEND_BRAVE, query)?;
        let endpoint = default_endpoint(&self.endpoint, DEFAULT_BRAVE_ENDPOINT);
        let mut url = parse_endpoint(BACKEND_BRAVE, &endpoint)?;
        let limit = normalized_max_results(max_results).min(20);
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("count", &limit.to_string());

        let body = execute(
            &self.client,
            Method::GET,
            &url,
            &[
                ("X-Subscription-Token", self.api_key.as_str()),
                ("Accept", "application/json"),
            ],
            None,
            BACKEND_BRAVE,
        )
        .await?;

        let decoded: BraveResponse = decode(BACKEND_BRAVE, &body)?;
        if let Some(error) = decoded.error
            && !error.detail.is_empty()
        {
            return Err(search_error(BACKEND_BRAVE, error.detail));
        }
        let results = decoded
            .web
            .results
            .into_iter()
            .map(|item| SearchResult {
                title: strip_html(&item.title),
                url: item.url,
                snippet: strip_html(&item.description),
            })
            .collect();
        Ok(limit_results(results, max_results))
    }
}

// ---------------------------------------------------------------------------
// Tavily
// ---------------------------------------------------------------------------

/// Tavily Search API backend.
#[derive(Debug, Clone)]
pub struct TavilySearcher {
    /// API key sent as a bearer token and in the JSON payload.
    pub api_key: String,
    /// API endpoint.
    pub endpoint: String,
    /// Optional trusted/test HTTP client.
    pub client: Option<Client>,
}

impl TavilySearcher {
    /// Creates a searcher for the canonical Tavily endpoint.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            endpoint: DEFAULT_TAVILY_ENDPOINT.to_string(),
            client: None,
        }
    }

    /// Overrides the API endpoint.
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    /// Uses a trusted/test HTTP client.
    pub fn with_client(mut self, client: Client) -> Self {
        self.client = Some(client);
        self
    }

    /// Runs a search.
    pub async fn search(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResult>, WebError> {
        ensure_query(BACKEND_TAVILY, query)?;
        let endpoint = default_endpoint(&self.endpoint, DEFAULT_TAVILY_ENDPOINT);
        let url = parse_endpoint(BACKEND_TAVILY, &endpoint)?;
        let limit = normalized_max_results(max_results).min(20);

        let mut payload = serde_json::json!({
            "query": query,
            "max_results": limit,
            "search_depth": "basic",
            "include_answer": false,
            "include_images": false,
        });
        if !self.api_key.is_empty() {
            payload["api_key"] = serde_json::Value::String(self.api_key.clone());
        }
        let encoded = serde_json::to_vec(&payload)
            .map_err(|err| search_error(BACKEND_TAVILY, format!("encode request: {err}")))?;

        let authorization = format!("Bearer {}", self.api_key);
        let mut headers = vec![("Accept", "application/json")];
        if !self.api_key.is_empty() {
            headers.push(("Authorization", authorization.as_str()));
        }

        let body = execute(
            &self.client,
            Method::POST,
            &url,
            &headers,
            Some(encoded),
            BACKEND_TAVILY,
        )
        .await?;

        let decoded: TavilyResponse = decode(BACKEND_TAVILY, &body)?;
        if !decoded.error.is_empty() {
            return Err(search_error(BACKEND_TAVILY, decoded.error));
        }
        if !decoded.detail.is_empty() {
            return Err(search_error(BACKEND_TAVILY, decoded.detail));
        }
        if !decoded.message.is_empty() && decoded.results.is_empty() {
            return Err(search_error(BACKEND_TAVILY, decoded.message));
        }

        let results = decoded
            .results
            .into_iter()
            .map(|item| SearchResult {
                title: strip_html(&item.title),
                url: item.url,
                snippet: strip_html(&item.content),
            })
            .collect();
        Ok(limit_results(results, max_results))
    }
}

// ---------------------------------------------------------------------------
// SearXNG
// ---------------------------------------------------------------------------

/// SearXNG JSON API backend.
#[derive(Debug, Clone)]
pub struct SearxngSearcher {
    /// Instance base URL.
    pub endpoint: String,
    /// Optional trusted/test HTTP client.
    pub client: Option<Client>,
}

impl SearxngSearcher {
    /// Creates a searcher for a SearXNG instance.
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            client: None,
        }
    }

    /// Uses a trusted/test HTTP client.
    pub fn with_client(mut self, client: Client) -> Self {
        self.client = Some(client);
        self
    }

    /// Runs a search.
    pub async fn search(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResult>, WebError> {
        ensure_query(BACKEND_SEARXNG, query)?;
        let base = self.endpoint.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(search_error(BACKEND_SEARXNG, "endpoint is required"));
        }
        let mut url = parse_endpoint(BACKEND_SEARXNG, &format!("{base}/search"))?;
        url.query_pairs_mut()
            .append_pair("format", "json")
            .append_pair("q", query);

        let body = execute(&self.client, Method::GET, &url, &[], None, BACKEND_SEARXNG).await?;

        let decoded: SearxResponse = decode(BACKEND_SEARXNG, &body)?;
        if !decoded.error.is_empty() {
            return Err(search_error(BACKEND_SEARXNG, decoded.error));
        }

        let results = decoded
            .results
            .into_iter()
            .map(|item| SearchResult {
                title: strip_html(&item.title),
                url: item.url,
                snippet: strip_html(&item.content),
            })
            .collect();
        Ok(limit_results(results, max_results))
    }
}

// ---------------------------------------------------------------------------
// DuckDuckGo
// ---------------------------------------------------------------------------

/// DuckDuckGo HTML/lite scraper.
#[derive(Debug, Clone)]
pub struct DuckDuckGoSearcher {
    /// HTML endpoint.
    pub endpoint: String,
    /// Optional trusted/test HTTP client.
    pub client: Option<Client>,
}

impl Default for DuckDuckGoSearcher {
    fn default() -> Self {
        Self::new()
    }
}

impl DuckDuckGoSearcher {
    /// Creates a searcher for the canonical DuckDuckGo HTML endpoint.
    pub fn new() -> Self {
        Self {
            endpoint: DEFAULT_DUCKDUCKGO_ENDPOINT.to_string(),
            client: None,
        }
    }

    /// Overrides the endpoint (for example the lite endpoint).
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    /// Uses a trusted/test HTTP client.
    pub fn with_client(mut self, client: Client) -> Self {
        self.client = Some(client);
        self
    }

    /// Runs a search.
    pub async fn search(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResult>, WebError> {
        ensure_query(BACKEND_DUCKDUCKGO, query)?;
        let endpoint = default_endpoint(&self.endpoint, DEFAULT_DUCKDUCKGO_ENDPOINT);
        let mut url = parse_endpoint(BACKEND_DUCKDUCKGO, &endpoint)?;
        url.query_pairs_mut().append_pair("q", query);

        let body = execute(
            &self.client,
            Method::GET,
            &url,
            &[("Accept", "text/html,application/xhtml+xml")],
            None,
            BACKEND_DUCKDUCKGO,
        )
        .await?;

        let document = String::from_utf8_lossy(&body);
        let results = parse_duckduckgo_html(&document, &url);
        Ok(limit_results(results, max_results))
    }
}

/// Extracts result titles, URLs, and snippets from DuckDuckGo HTML (or lite)
/// markup.
fn parse_duckduckgo_html(document: &str, base: &Url) -> Vec<SearchResult> {
    let html = Html::parse_document(document);
    let selector = Selector::parse(DDG_SELECTOR).expect("static DuckDuckGo selector");

    let mut results: Vec<SearchResult> = Vec::new();
    let mut current: Option<SearchResult> = None;

    for element in html.select(&selector) {
        let classes = element.value().attr("class").unwrap_or("");
        let is_title = element.value().name() == "a"
            && (has_class(classes, "result__a") || has_class(classes, "result-link"));

        if is_title {
            if let Some(result) = current.take()
                && !result.url.is_empty()
            {
                results.push(result);
            }
            let href = element.value().attr("href").unwrap_or("");
            let text: String = element.text().collect();
            current = Some(SearchResult {
                title: collapse_whitespace(&text),
                url: unwrap_duckduckgo_url(href, base),
                snippet: String::new(),
            });
        } else if let Some(result) = current.as_mut() {
            let text: String = element.text().collect();
            result.snippet = collapse_whitespace(&text);
        }
    }

    if let Some(result) = current.take()
        && !result.url.is_empty()
    {
        results.push(result);
    }

    results
}

fn has_class(classes: &str, want: &str) -> bool {
    classes.split_whitespace().any(|class| class == want)
}

/// Resolves DuckDuckGo redirect URLs of the form `/l/?uddg=<encoded target>`
/// and protocol-relative links.
fn unwrap_duckduckgo_url(href: &str, base: &Url) -> String {
    let href = href.trim();
    if href.is_empty() {
        return String::new();
    }

    let absolute = if href.starts_with("//") {
        format!("https:{href}")
    } else {
        match Url::parse(href) {
            Ok(parsed) if !parsed.scheme().is_empty() => parsed.to_string(),
            _ => base
                .join(href)
                .map(|url| url.to_string())
                .unwrap_or_else(|_| href.to_string()),
        }
    };

    let Ok(parsed) = Url::parse(&absolute) else {
        return href.to_string();
    };
    if let Some((_, target)) = parsed.query_pairs().find(|(key, _)| key.as_ref() == "uddg") {
        return target.into_owned();
    }
    absolute
}

// ---------------------------------------------------------------------------
// Generic JSON endpoint
// ---------------------------------------------------------------------------

/// Generic JSON search endpoint backend.
///
/// The endpoint must accept `?q=<query>` and answer with a JSON document of the
/// form `{"results": [{"title": ..., "url": ..., "snippet"|"content": ...}]}`.
#[derive(Debug, Clone)]
pub struct JsonSearcher {
    /// Endpoint URL.
    pub endpoint: String,
    /// Optional trusted/test HTTP client.
    pub client: Option<Client>,
}

impl JsonSearcher {
    /// Creates a searcher for `endpoint`.
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            client: None,
        }
    }

    /// Uses a trusted/test HTTP client.
    pub fn with_client(mut self, client: Client) -> Self {
        self.client = Some(client);
        self
    }

    /// Runs a search.
    pub async fn search(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResult>, WebError> {
        ensure_query(BACKEND_JSON, query)?;
        if self.endpoint.trim().is_empty() {
            return Err(search_error(BACKEND_JSON, "endpoint is required"));
        }
        let mut url = parse_endpoint(BACKEND_JSON, self.endpoint.trim())?;
        url.query_pairs_mut().append_pair("q", query);

        let body = execute(&self.client, Method::GET, &url, &[], None, BACKEND_JSON).await?;

        let decoded: JsonResponse = decode(BACKEND_JSON, &body)?;
        if let Some(error) = decoded.error
            && !error.is_empty()
        {
            return Err(search_error(BACKEND_JSON, error));
        }

        let results = decoded
            .results
            .into_iter()
            .map(|item| SearchResult {
                title: strip_html(&item.title),
                url: item.url,
                snippet: strip_html(&item.snippet.or(item.content).unwrap_or_default()),
            })
            .collect();
        Ok(limit_results(results, max_results))
    }
}

// ---------------------------------------------------------------------------
// Response shapes
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct BraveResponse {
    #[serde(default)]
    web: BraveWeb,
    #[serde(default)]
    error: Option<BraveError>,
}

#[derive(Debug, Default, Deserialize)]
struct BraveWeb {
    #[serde(default)]
    results: Vec<BraveResult>,
}

#[derive(Debug, Deserialize)]
struct BraveError {
    #[serde(default)]
    detail: String,
}

#[derive(Debug, Deserialize)]
struct BraveResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    description: String,
}

#[derive(Debug, Deserialize)]
struct TavilyResponse {
    #[serde(default)]
    results: Vec<TavilyResult>,
    #[serde(default)]
    error: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Deserialize)]
struct TavilyResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
}

#[derive(Debug, Deserialize)]
struct SearxResponse {
    #[serde(default)]
    results: Vec<SearxResult>,
    #[serde(default)]
    error: String,
}

#[derive(Debug, Deserialize)]
struct SearxResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
}

#[derive(Debug, Deserialize)]
struct JsonResponse {
    #[serde(default)]
    results: Vec<JsonResult>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JsonResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    snippet: Option<String>,
    #[serde(default)]
    content: Option<String>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn search_error(backend: &'static str, reason: impl Into<String>) -> WebError {
    WebError::Search {
        backend,
        reason: reason.into(),
    }
}

fn ensure_query(backend: &'static str, query: &str) -> Result<(), WebError> {
    if query.trim().is_empty() {
        return Err(search_error(backend, "query is empty"));
    }
    Ok(())
}

fn normalized_max_results(max_results: usize) -> usize {
    if max_results == 0 {
        DEFAULT_MAX_RESULTS
    } else {
        max_results
    }
}

fn limit_results(mut results: Vec<SearchResult>, max_results: usize) -> Vec<SearchResult> {
    if max_results > 0 && results.len() > max_results {
        results.truncate(max_results);
    }
    results
}

fn default_endpoint(endpoint: &str, fallback: &str) -> String {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        fallback.to_string()
    } else {
        endpoint.to_string()
    }
}

fn parse_endpoint(backend: &'static str, endpoint: &str) -> Result<Url, WebError> {
    Url::parse(endpoint).map_err(|err| search_error(backend, format!("invalid endpoint: {err}")))
}

fn decode<'de, T: Deserialize<'de>>(backend: &'static str, body: &'de [u8]) -> Result<T, WebError> {
    serde_json::from_slice(body)
        .map_err(|err| search_error(backend, format!("decode response: {err}")))
}

fn resolve_api_key(explicit: String, env_name: &str) -> (String, bool) {
    if !explicit.is_empty() {
        return (explicit, false);
    }
    let from_env = std::env::var(env_name)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let from_env = if from_env.is_empty() {
        String::new()
    } else {
        from_env
    };
    let used_env = !from_env.is_empty();
    (from_env, used_env)
}

/// Applies SSRF checks unless the caller supplied a trusted client.
fn validate_endpoint(
    backend: &'static str,
    endpoint: &str,
    client_provided: bool,
) -> Result<(), WebError> {
    if client_provided {
        return Ok(());
    }
    check_safe_url(endpoint).map_err(|err| search_error(backend, err.to_string()))?;
    Ok(())
}

/// Reports whether `endpoint` points at the same API host as `canonical` over
/// HTTPS. Used to decide whether an environment API key may be attached.
fn has_canonical_search_host(endpoint: &str, canonical: &str) -> bool {
    let Ok(endpoint) = Url::parse(endpoint.trim()) else {
        return false;
    };
    let Ok(canonical) = Url::parse(canonical) else {
        return false;
    };
    let (Some(endpoint_host), Some(canonical_host)) = (endpoint.host_str(), canonical.host_str())
    else {
        return false;
    };
    endpoint.scheme() == "https" && endpoint_host.eq_ignore_ascii_case(canonical_host)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push_str("...");
    truncated
}

/// Sends one HTTP request, enforcing the body cap, the timeout, and SSRF
/// validation for the default client.
async fn execute(
    client: &Option<Client>,
    method: Method,
    url: &Url,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
    backend: &'static str,
) -> Result<Vec<u8>, WebError> {
    let http = match client {
        Some(client) => client.clone(),
        None => {
            check_safe_url(url.as_str()).map_err(|err| search_error(backend, err.to_string()))?;
            let addresses = resolve_public_addrs(url)
                .await
                .map_err(|err| search_error(backend, err.to_string()))?;
            pinned_client(
                url,
                addresses[0],
                DEFAULT_SEARCH_TIMEOUT,
                DEFAULT_USER_AGENT,
            )
            .map_err(|err| search_error(backend, err.to_string()))?
        }
    };

    let mut request = http
        .request(method, url.clone())
        .header(USER_AGENT, DEFAULT_USER_AGENT)
        .header(ACCEPT, SEARCH_ACCEPT);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    if body.is_some() {
        request = request.header(CONTENT_TYPE, "application/json");
    }
    if let Some(body) = body {
        request = request.body(body);
    }

    let response = match tokio::time::timeout(DEFAULT_SEARCH_TIMEOUT, request.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => {
            return Err(search_error(backend, format!("request failed: {err}")));
        }
        Err(_) => {
            return Err(search_error(
                backend,
                format!("timed out after {}s", DEFAULT_SEARCH_TIMEOUT.as_secs()),
            ));
        }
    };
    let status = response.status();
    let mut response = response;

    let mut payload: Vec<u8> = Vec::new();
    loop {
        let chunk = match tokio::time::timeout(DEFAULT_SEARCH_TIMEOUT, response.chunk()).await {
            Ok(Ok(chunk)) => chunk,
            Ok(Err(err)) => {
                return Err(search_error(backend, format!("read response: {err}")));
            }
            Err(_) => {
                return Err(search_error(
                    backend,
                    format!("timed out after {}s", DEFAULT_SEARCH_TIMEOUT.as_secs()),
                ));
            }
        };
        match chunk {
            Some(chunk) => {
                if payload.len() as u64 + chunk.len() as u64 > MAX_SEARCH_BODY_BYTES {
                    return Err(search_error(
                        backend,
                        format!("response exceeds {MAX_SEARCH_BODY_BYTES} bytes"),
                    ));
                }
                payload.extend_from_slice(&chunk);
            }
            None => break,
        }
    }

    if !status.is_success() {
        let snippet = collapse_whitespace(&String::from_utf8_lossy(&payload));
        let snippet = truncate_chars(&snippet, 300);
        let reason = if snippet.is_empty() {
            format!("HTTP {} {}", status.as_u16(), status_text(status.as_u16()))
                .trim_end()
                .to_string()
        } else {
            format!(
                "HTTP {} {}: {snippet}",
                status.as_u16(),
                status_text(status.as_u16())
            )
        };
        return Err(search_error(backend, reason));
    }

    Ok(payload)
}

#[cfg(test)]
mod tests {
    use tokio::sync::Mutex;

    use super::*;
    use crate::test_support::{TestRequest, TestResponse, TestServer};

    /// Serializes tests that read or write process environment variables.
    static ENV_LOCK: Mutex<()> = Mutex::const_new(());

    async fn env_guard() -> tokio::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().await
    }

    fn test_client() -> Client {
        Client::new()
    }

    fn configured(backend: &str, endpoint: &str) -> SearchConfig {
        SearchConfig::new(backend)
            .endpoint(endpoint)
            .client(test_client())
    }

    #[tokio::test]
    async fn config_validation() {
        let _guard = env_guard().await;
        unsafe {
            std::env::remove_var(ENV_BRAVE_API_KEY);
            std::env::remove_var(ENV_TAVILY_API_KEY);
        }

        let err = WebSearcher::new(SearchConfig::new("brave").client(test_client()))
            .expect_err("brave needs a key");
        assert!(err.to_string().contains("API key"), "{err}");

        unsafe {
            std::env::set_var(ENV_BRAVE_API_KEY, "env-key");
        }
        let searcher = WebSearcher::new(SearchConfig::new("brave").client(test_client()))
            .expect("brave env key");
        match searcher {
            WebSearcher::Brave(brave) => {
                assert_eq!(brave.api_key, "env-key");
                assert_eq!(brave.endpoint, DEFAULT_BRAVE_ENDPOINT);
            }
            other => panic!("unexpected backend: {other:?}"),
        }
        unsafe {
            std::env::remove_var(ENV_BRAVE_API_KEY);
        }

        let err = WebSearcher::new(SearchConfig::new("tavily").client(test_client()))
            .expect_err("tavily needs a key");
        assert!(err.to_string().contains("API key"), "{err}");

        unsafe {
            std::env::set_var(ENV_TAVILY_API_KEY, "tvly-env");
        }
        let searcher = WebSearcher::new(SearchConfig::new("Tavily").client(test_client()))
            .expect("tavily env key");
        match searcher {
            WebSearcher::Tavily(tavily) => assert_eq!(tavily.api_key, "tvly-env"),
            other => panic!("unexpected backend: {other:?}"),
        }
        unsafe {
            std::env::remove_var(ENV_TAVILY_API_KEY);
        }

        let err = WebSearcher::new(SearchConfig::new("searxng").client(test_client()))
            .expect_err("searxng needs an endpoint");
        assert!(err.to_string().contains("endpoint"), "{err}");

        let searcher =
            WebSearcher::new(configured("searxng", "https://searx.example/")).expect("searxng");
        match searcher {
            WebSearcher::Searxng(searxng) => {
                assert_eq!(searxng.endpoint, "https://searx.example/");
            }
            other => panic!("unexpected backend: {other:?}"),
        }

        let searcher =
            WebSearcher::new(SearchConfig::new("ddg").client(test_client())).expect("ddg alias");
        match searcher {
            WebSearcher::DuckDuckGo(ddg) => {
                assert_eq!(ddg.endpoint, DEFAULT_DUCKDUCKGO_ENDPOINT);
            }
            other => panic!("unexpected backend: {other:?}"),
        }

        let err = WebSearcher::new(SearchConfig::new("google").client(test_client()))
            .expect_err("unknown backend");
        assert!(err.to_string().contains("unknown search backend"), "{err}");

        let err = WebSearcher::new(SearchConfig::new("").client(test_client()))
            .expect_err("empty backend");
        assert!(
            err.to_string().contains("search backend is required"),
            "{err}"
        );

        let err = WebSearcher::new(SearchConfig::new(BACKEND_JSON).client(test_client()))
            .expect_err("json backend needs an endpoint");
        assert!(err.to_string().contains("endpoint"), "{err}");
    }

    #[tokio::test]
    async fn brave_search_parses_results() {
        let server = TestServer::start(|request: &TestRequest| {
            assert_eq!(
                request.query_value("q").as_deref(),
                Some("golang"),
                "query"
            );
            assert_eq!(request.query_value("count").as_deref(), Some("5"), "count");
            assert_eq!(
                request.header("x-subscription-token"),
                Some("secret"),
                "token"
            );
            assert!(
                request
                    .header("accept")
                    .is_some_and(|accept| accept.contains("application/json")),
                "accept"
            );
            TestResponse::json(
                r#"{"web":{"results":[
                    {"title":"Go <b>docs</b>","url":"https://go.dev/doc/","description":"The <b>Go</b> language &amp; docs."},
                    {"title":"Second","url":"https://example.com/2","description":"Two"}
                ]}}"#,
            )
        })
        .await;

        let searcher = WebSearcher::new(
            SearchConfig::new("brave")
                .endpoint(server.url())
                .api_key("secret")
                .client(test_client()),
        )
        .expect("brave searcher");

        let results = searcher.search("golang", 5).await.expect("search");
        assert_eq!(
            results,
            vec![
                SearchResult {
                    title: "Go docs".to_string(),
                    url: "https://go.dev/doc/".to_string(),
                    snippet: "The Go language & docs.".to_string(),
                },
                SearchResult {
                    title: "Second".to_string(),
                    url: "https://example.com/2".to_string(),
                    snippet: "Two".to_string(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn brave_reports_http_errors() {
        let server = TestServer::start(|_| {
            TestResponse::new(401)
                .with_header("content-type", "text/plain")
                .with_body("bad token")
        })
        .await;

        let searcher = BraveSearcher::new("bad")
            .with_endpoint(server.url())
            .with_client(test_client());
        let err = searcher.search("x", 1).await.expect_err("HTTP 401");
        assert!(err.to_string().contains("401"), "{err}");
        assert!(err.to_string().contains("bad token"), "{err}");
    }

    #[tokio::test]
    async fn tavily_search_sends_payload_and_limits_results() {
        let server = TestServer::start(|request| {
            assert_eq!(request.method, "POST");
            assert_eq!(request.header("authorization"), Some("Bearer tvly-key"));
            let payload: serde_json::Value =
                serde_json::from_slice(&request.body).expect("json payload");
            assert_eq!(payload["query"], "tern agent");
            assert_eq!(payload["max_results"], 1);
            assert_eq!(payload["api_key"], "tvly-key");
            TestResponse::json(
                r#"{"results":[
                    {"title":"Tern","url":"https://tern.example","content":"An <b>agent</b> &amp; tools."},
                    {"title":"Other","url":"https://other.example","content":"More"}
                ]}"#,
            )
        })
        .await;

        let searcher = TavilySearcher::new("tvly-key")
            .with_endpoint(server.url())
            .with_client(test_client());
        let results = searcher.search("tern agent", 1).await.expect("search");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].snippet, "An agent & tools.");
    }

    #[tokio::test]
    async fn searxng_search_uses_json_api() {
        let server = TestServer::start(|request| {
            assert_eq!(request.path.split('?').next(), Some("/search"));
            assert_eq!(request.query_value("q").as_deref(), Some("hello world"));
            assert_eq!(request.query_value("format").as_deref(), Some("json"));
            TestResponse::json(
                r#"{"results":[
                    {"title":"First <i>hit</i>","url":"https://one.example","content":"Snippet &amp; one"},
                    {"title":"Second","url":"https://two.example","content":"Snippet two"}
                ]}"#,
            )
        })
        .await;

        let searcher = WebSearcher::new(configured("searxng", &format!("{}/", server.url())))
            .expect("searxng searcher");
        let results = searcher.search("hello world", 10).await.expect("search");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "First hit");
        assert_eq!(results[0].snippet, "Snippet & one");
    }

    #[tokio::test]
    async fn json_backend_parses_custom_endpoints() {
        let server = TestServer::start(|request| {
            assert_eq!(request.query_value("q").as_deref(), Some("rust"));
            TestResponse::json(
                r#"{"results":[
                    {"title":"Rust","url":"https://rust-lang.org","snippet":"A language"},
                    {"title":"Docs","url":"https://doc.rust-lang.org","content":"The <b>book</b>"}
                ]}"#,
            )
        })
        .await;

        let searcher =
            WebSearcher::new(configured(BACKEND_JSON, &server.url())).expect("json searcher");
        let results = searcher.search("rust", 10).await.expect("search");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].snippet, "A language");
        assert_eq!(results[1].snippet, "The book");
    }

    #[tokio::test]
    async fn duckduckgo_html_parsing() {
        let server = TestServer::start(|request| {
            assert_eq!(request.query_value("q").as_deref(), Some("golang docs"));
            TestResponse::html(
                r##"<html><body>
                <div class="result results_links">
                    <h2><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fgo.dev%2Fdoc%2F&amp;rut=abc">Go <b>Documentation</b></a></h2>
                    <a class="result__snippet" href="#">The <b>Go</b> programming language &amp; docs.</a>
                </div>
                <div class="result results_links">
                    <h2><a class="result__a" href="https://example.com/direct">Direct &amp; Simple</a></h2>
                    <div class="result__snippet">A direct result with <span>markup</span>.</div>
                </div>
                </body></html>"##,
            )
        })
        .await;

        let searcher =
            WebSearcher::new(configured("duckduckgo", &server.url())).expect("ddg searcher");
        let results = searcher.search("golang docs", 10).await.expect("search");
        assert_eq!(
            results,
            vec![
                SearchResult {
                    title: "Go Documentation".to_string(),
                    url: "https://go.dev/doc/".to_string(),
                    snippet: "The Go programming language & docs.".to_string(),
                },
                SearchResult {
                    title: "Direct & Simple".to_string(),
                    url: "https://example.com/direct".to_string(),
                    snippet: "A direct result with markup.".to_string(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn duckduckgo_lite_parsing() {
        let server = TestServer::start(|_| {
            TestResponse::html(
                r#"<html><body><table>
                <tr><td><a class="result-link" href="https://lite.example/one">One &amp; only</a></td></tr>
                <tr><td class="result-snippet">First <b>snippet</b></td></tr>
                <tr><td><a class="result-link" href="//lite.example/two">Two</a></td></tr>
                <tr><td class="result-snippet">Second snippet</td></tr>
                </table></body></html>"#,
            )
        })
        .await;

        let searcher = DuckDuckGoSearcher::new()
            .with_endpoint(server.url())
            .with_client(test_client());
        let results = searcher.search("x", 10).await.expect("search");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "One & only");
        assert_eq!(results[0].url, "https://lite.example/one");
        assert_eq!(results[0].snippet, "First snippet");
        assert_eq!(results[1].url, "https://lite.example/two");
    }

    #[tokio::test]
    async fn duckduckgo_respects_result_limit() {
        let server = TestServer::start(|_| {
            let mut html = String::from("<html><body>");
            for index in 0..5 {
                html.push_str(&format!(
                    r#"<a class="result__a" href="https://example.com/{index}">Result {index}</a>
                       <div class="result__snippet">Snippet {index}</div>"#
                ));
            }
            html.push_str("</body></html>");
            TestResponse::html(html)
        })
        .await;

        let searcher = DuckDuckGoSearcher::new()
            .with_endpoint(server.url())
            .with_client(test_client());
        let results = searcher.search("x", 3).await.expect("search");
        assert_eq!(results.len(), 3);
    }

    #[tokio::test]
    async fn empty_query_is_rejected_without_network_access() {
        let server = TestServer::start(|_| TestResponse::json(r#"{"results":[]}"#)).await;
        let client = test_client();

        let searchers = [
            WebSearcher::Brave(
                BraveSearcher::new("k")
                    .with_endpoint(server.url())
                    .with_client(client.clone()),
            ),
            WebSearcher::Tavily(
                TavilySearcher::new("k")
                    .with_endpoint(server.url())
                    .with_client(client.clone()),
            ),
            WebSearcher::Searxng(SearxngSearcher::new(server.url()).with_client(client.clone())),
            WebSearcher::DuckDuckGo(
                DuckDuckGoSearcher::new()
                    .with_endpoint(server.url())
                    .with_client(client.clone()),
            ),
            WebSearcher::Json(JsonSearcher::new(server.url()).with_client(client.clone())),
        ];

        for searcher in searchers {
            let err = searcher.search("   ", 5).await.expect_err("empty query");
            assert!(err.to_string().contains("query is empty"), "{err}");
        }
        assert!(server.requests().is_empty(), "server should not be called");
    }

    #[tokio::test]
    async fn unsafe_endpoints_are_rejected_without_a_trusted_client() {
        for (backend, endpoint) in [
            (BACKEND_SEARXNG, "http://127.0.0.1:8080"),
            (BACKEND_SEARXNG, "http://169.254.169.254/"),
            (BACKEND_BRAVE, "http://10.0.0.1/search"),
            (BACKEND_TAVILY, "http://192.168.1.2/search"),
            (BACKEND_DUCKDUCKGO, "http://[::ffff:127.0.0.1]/"),
            (BACKEND_JSON, "http://127.0.0.1:9/"),
        ] {
            let config = SearchConfig::new(backend)
                .endpoint(endpoint)
                .api_key("explicit");
            assert!(
                WebSearcher::new(config).is_err(),
                "{backend} allowed unsafe endpoint {endpoint}"
            );
        }

        let direct = DuckDuckGoSearcher::new().with_endpoint("http://127.0.0.1:9/");
        let err = direct.search("query", 1).await.expect_err("loopback");
        assert!(err.to_string().contains("loopback"), "{err}");
    }

    #[tokio::test]
    async fn env_keys_are_not_sent_to_custom_endpoints() {
        let _guard = env_guard().await;
        unsafe {
            std::env::set_var(ENV_BRAVE_API_KEY, "brave-env-secret");
            std::env::set_var(ENV_TAVILY_API_KEY, "tavily-env-secret");
        }

        let server = TestServer::start(|request| match request.path.split('?').next() {
            Some("/brave") => TestResponse::json(r#"{"web":{"results":[]}}"#),
            Some("/tavily") => TestResponse::json(r#"{"results":[]}"#),
            _ => TestResponse::new(404).with_body("not found"),
        })
        .await;

        let brave = WebSearcher::new(
            SearchConfig::new(BACKEND_BRAVE)
                .endpoint(format!("{}/brave", server.url()))
                .client(test_client()),
        )
        .expect("brave searcher");
        brave.search("q", 1).await.expect("brave search");

        let tavily = WebSearcher::new(
            SearchConfig::new(BACKEND_TAVILY)
                .endpoint(format!("{}/tavily", server.url()))
                .client(test_client()),
        )
        .expect("tavily searcher");
        tavily.search("q", 1).await.expect("tavily search");

        let requests = server.requests();
        let brave_request = requests
            .iter()
            .find(|request| request.path.starts_with("/brave"))
            .expect("brave request");
        assert_eq!(brave_request.header("x-subscription-token"), Some(""));

        let tavily_request = requests
            .iter()
            .find(|request| request.path.starts_with("/tavily"))
            .expect("tavily request");
        assert_eq!(tavily_request.header("authorization"), None);
        let payload: serde_json::Value =
            serde_json::from_slice(&tavily_request.body).expect("tavily payload");
        assert!(payload.get("api_key").is_none(), "{payload}");

        unsafe {
            std::env::remove_var(ENV_BRAVE_API_KEY);
            std::env::remove_var(ENV_TAVILY_API_KEY);
        }
    }

    #[test]
    fn canonical_host_check_is_strict() {
        assert!(has_canonical_search_host(
            DEFAULT_BRAVE_ENDPOINT,
            DEFAULT_BRAVE_ENDPOINT
        ));
        assert!(has_canonical_search_host(
            "https://api.search.brave.com/other",
            DEFAULT_BRAVE_ENDPOINT
        ));
        assert!(!has_canonical_search_host(
            "http://api.search.brave.com/res/v1/web/search",
            DEFAULT_BRAVE_ENDPOINT
        ));
        assert!(!has_canonical_search_host(
            "https://evil.example/res/v1/web/search",
            DEFAULT_BRAVE_ENDPOINT
        ));
    }

    #[test]
    fn duckduckgo_url_unwrapping() {
        let base = Url::parse("https://html.duckduckgo.com/html/").unwrap();
        assert_eq!(
            unwrap_duckduckgo_url(
                "//duckduckgo.com/l/?uddg=https%3A%2F%2Fgo.dev%2F&amp;rut=1",
                &base
            ),
            "https://go.dev/"
        );
        assert_eq!(
            unwrap_duckduckgo_url("/l/?uddg=https%3A%2F%2Fexample.com%2Fa%3Fb%3D1", &base),
            "https://example.com/a?b=1"
        );
        assert_eq!(
            unwrap_duckduckgo_url("https://example.com/direct", &base),
            "https://example.com/direct"
        );
        assert_eq!(unwrap_duckduckgo_url("", &base), "");
    }
}
