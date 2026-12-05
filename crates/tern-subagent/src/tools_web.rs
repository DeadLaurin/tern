//! Web fetch and search tools exposed to sub-agents.
//!
//! Ported from `internal/subagent/tools_web.go`. The heavy lifting lives in
//! [`tern_web`]; this module adapts it to the [`tern_tools::Tool`] interface so
//! a sub-agent can research public pages.
//!
//! Both tools are marked read-only and web-enabled, so the permission engine
//! evaluates them against the parent's [`WebPolicy`](tern_permission::WebPolicy)
//! instead of the file rules.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use tern_tools::{Tool, ToolContext, ToolError, ToolResult};
use tern_web::{
    FetchOptions, SearchConfig, SearchResult, WebError, WebFetcher, WebSearcher,
    fetch::DEFAULT_MAX_OUTPUT_CHARS,
};

/// Tool name of the web search tool.
pub const TOOL_WEB_SEARCH: &str = "web_search";
/// Tool name of the web fetch tool.
pub const TOOL_WEB_FETCH: &str = "web_fetch";
/// Default number of search results returned.
pub const DEFAULT_SEARCH_RESULTS: usize = 8;
/// Maximum number of search results a caller may ask for.
pub const MAX_SEARCH_RESULTS: usize = 20;
/// Default backend when none is configured.
pub const DEFAULT_SEARCH_BACKEND: &str = tern_web::search::BACKEND_DUCKDUCKGO;
/// Hard ceiling for a model-supplied `max_chars` value.
///
/// A prompt-injected page must not be able to make the fetcher allocate
/// gigabytes by asking for a huge output buffer.
pub const MAX_OUTPUT_CHARS_CAP: usize = DEFAULT_MAX_OUTPUT_CHARS * 4;

/// Resolves a requested output size to a safe, bounded value.
fn clamp_max_chars(requested: usize) -> usize {
    if requested == 0 {
        DEFAULT_MAX_OUTPUT_CHARS
    } else {
        requested.min(MAX_OUTPUT_CHARS_CAP)
    }
}

const WEB_SEARCH_DESCRIPTION: &str = "Search the public web and return titles, URLs and snippets. Use focused queries; follow up with web_fetch on the most relevant URLs.";
const WEB_FETCH_DESCRIPTION: &str = "Fetch a public URL and return its content converted to Markdown, together with the final URL, status and title.";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WebSearchArgs {
    query: String,
    #[serde(default)]
    max_results: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WebFetchArgs {
    url: String,
    #[serde(default)]
    max_chars: usize,
}

fn invalid_arguments(tool: &str, err: impl std::fmt::Display) -> ToolError {
    ToolError::new(tool, format!("invalid arguments: {err}"))
}

/// A [`WebSearcher`] shared by every call of one tool instance.
pub type SharedSearcher = Arc<WebSearcher>;

/// Exposes [`tern_web`]'s pluggable searcher to a sub-agent.
#[derive(Clone)]
pub struct WebSearchTool {
    searcher: Option<SharedSearcher>,
    backend: String,
    endpoint: String,
}

impl std::fmt::Debug for WebSearchTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSearchTool")
            .field("has_searcher", &self.searcher.is_some())
            .field("backend", &self.backend)
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

impl Default for WebSearchTool {
    fn default() -> Self {
        Self::new(None, "", "")
    }
}

impl WebSearchTool {
    /// Returns a search tool.
    ///
    /// A `None` searcher is constructed lazily from `backend`/`endpoint` on
    /// first use.
    pub fn new(searcher: Option<SharedSearcher>, backend: &str, endpoint: &str) -> Self {
        Self {
            searcher,
            backend: backend.trim().to_string(),
            endpoint: endpoint.trim().to_string(),
        }
    }

    /// Returns a tool with an explicit searcher (used by tests).
    pub fn with_searcher(searcher: SharedSearcher) -> Self {
        Self::new(Some(searcher), "", "")
    }

    fn searcher(&self) -> Result<SharedSearcher, WebError> {
        if let Some(searcher) = &self.searcher {
            return Ok(Arc::clone(searcher));
        }
        let backend = if self.backend.is_empty() {
            DEFAULT_SEARCH_BACKEND.to_string()
        } else {
            self.backend.clone()
        };
        let config = SearchConfig::new(backend).endpoint(self.endpoint.clone());
        WebSearcher::new(config).map(Arc::new)
    }
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &'static str {
        TOOL_WEB_SEARCH
    }

    fn description(&self) -> &'static str {
        WEB_SEARCH_DESCRIPTION
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Search query."},
                "max_results": {
                    "type": "integer",
                    "description": "Maximum number of results (default 8).",
                    "minimum": 1,
                    "maximum": MAX_SEARCH_RESULTS
                }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_web(&self) -> bool {
        true
    }

    fn is_parallel_safe(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let parsed: WebSearchArgs =
            serde_json::from_value(args).map_err(|err| invalid_arguments(TOOL_WEB_SEARCH, err))?;
        let query = parsed.query.trim().to_string();
        if query.is_empty() {
            return Err(ToolError::new(
                TOOL_WEB_SEARCH,
                "missing required argument \"query\"",
            ));
        }
        ctx.check_cancelled(TOOL_WEB_SEARCH)?;

        let searcher = self
            .searcher()
            .map_err(|err| ToolError::new(TOOL_WEB_SEARCH, err))?;
        let max_results = if parsed.max_results == 0 {
            DEFAULT_SEARCH_RESULTS
        } else {
            parsed.max_results.min(MAX_SEARCH_RESULTS)
        };
        let results = searcher
            .search(&query, max_results)
            .await
            .map_err(|err| ToolError::new(TOOL_WEB_SEARCH, err))?;

        if results.is_empty() {
            return Ok(ToolResult::new(format!("no results for {query:?}"))
                .with_metadata("query", json!(query))
                .with_metadata("results", json!(0)));
        }

        let output = format_search_results(&query, &results);
        Ok(ToolResult::new(output)
            .with_metadata("query", json!(query))
            .with_metadata("results", json!(results.len())))
    }
}

fn format_search_results(query: &str, results: &[SearchResult]) -> String {
    let mut out = format!("Search results for {query:?}:\n");
    for (index, result) in results.iter().enumerate() {
        out.push_str(&format!(
            "\n{}. {}\n   {}\n",
            index + 1,
            result.title.trim(),
            result.url
        ));
        let snippet = result.snippet.trim();
        if !snippet.is_empty() {
            out.push_str(&format!("   {snippet}\n"));
        }
    }
    out
}

/// Fetches a URL and converts it to Markdown.
#[derive(Debug, Clone, Default)]
pub struct WebFetchTool {
    options: FetchOptions,
}

impl WebFetchTool {
    /// Returns a fetch tool with default options.
    pub fn new() -> Self {
        Self {
            options: FetchOptions::default(),
        }
    }

    /// Returns a fetch tool with explicit options.
    pub fn with_options(options: FetchOptions) -> Self {
        Self { options }
    }
}

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &'static str {
        TOOL_WEB_FETCH
    }

    fn description(&self) -> &'static str {
        WEB_FETCH_DESCRIPTION
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "Absolute http(s) URL to fetch."},
                "max_chars": {
                    "type": "integer",
                    "description": "Maximum characters of Markdown to return (default 40000).",
                    "minimum": 1
                }
            },
            "required": ["url"],
            "additionalProperties": false
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_web(&self) -> bool {
        true
    }

    fn is_parallel_safe(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let parsed: WebFetchArgs =
            serde_json::from_value(args).map_err(|err| invalid_arguments(TOOL_WEB_FETCH, err))?;
        let url = parsed.url.trim().to_string();
        if url.is_empty() {
            return Err(ToolError::new(
                TOOL_WEB_FETCH,
                "missing required argument \"url\"",
            ));
        }
        ctx.check_cancelled(TOOL_WEB_FETCH)?;

        let mut options = self.options.clone();
        if parsed.max_chars > 0 {
            options.max_output_chars = clamp_max_chars(parsed.max_chars);
        }
        if options.max_output_chars == 0 {
            options.max_output_chars = DEFAULT_MAX_OUTPUT_CHARS;
        }
        let result = WebFetcher::new(options)
            .fetch(&url)
            .await
            .map_err(|err| ToolError::new(TOOL_WEB_FETCH, err))?;

        let mut output = format!("URL: {}\nStatus: {}\n", result.url, result.status_code);
        if !result.title.is_empty() {
            output.push_str(&format!("Title: {}\n", result.title));
        }
        if result.truncated {
            output.push_str(&format!(
                "Truncated: yes ({} chars before truncation)\n",
                result.original_chars
            ));
        }
        output.push('\n');
        output.push_str(&result.markdown);

        Ok(ToolResult::new(output)
            .with_metadata("url", json!(result.url))
            .with_metadata("status", json!(result.status_code))
            .with_metadata("title", json!(result.title))
            .with_metadata("content_type", json!(result.content_type)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn search_schema_is_strict_and_requires_query() {
        let tool = WebSearchTool::default();
        assert_eq!(tool.name(), "web_search");
        assert!(tool.is_read_only());
        assert!(tool.is_web());
        assert!(tool.is_parallel_safe());
        let schema = tool.parameters_schema();
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(schema["required"], json!(["query"]));

        let ctx = ToolContext::new(".");
        let err = tool
            .execute(&ctx, json!({"query": "  "}))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("missing required argument"),
            "{err}"
        );

        let err = tool
            .execute(&ctx, json!({"query": "x", "extra": 1}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid arguments"), "{err}");
    }

    #[tokio::test]
    async fn fetch_requires_url_and_rejects_unknown_fields() {
        let tool = WebFetchTool::new();
        assert_eq!(tool.name(), "web_fetch");
        assert!(tool.is_read_only());
        let ctx = ToolContext::new(".");
        let err = tool.execute(&ctx, json!({})).await.unwrap_err();
        assert!(err.to_string().contains("invalid arguments"), "{err}");
        let err = tool
            .execute(&ctx, json!({"url": "https://example.com", "nope": true}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid arguments"), "{err}");
    }

    #[test]
    fn max_chars_is_clamped_to_a_safe_ceiling() {
        assert_eq!(clamp_max_chars(0), DEFAULT_MAX_OUTPUT_CHARS);
        assert_eq!(clamp_max_chars(1_000), 1_000);
        assert_eq!(clamp_max_chars(MAX_OUTPUT_CHARS_CAP), MAX_OUTPUT_CHARS_CAP);
        assert_eq!(
            clamp_max_chars(usize::MAX),
            MAX_OUTPUT_CHARS_CAP,
            "prompt-supplied sizes must never reach the allocator unbounded"
        );
    }

    #[tokio::test]
    async fn fetch_rejects_non_http_urls_before_network_access() {
        let tool = WebFetchTool::new();
        let ctx = ToolContext::new(".");
        let err = tool
            .execute(&ctx, json!({"url": "file:///etc/passwd"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("web_fetch"), "{err}");
    }
}
