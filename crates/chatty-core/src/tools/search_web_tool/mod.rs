use crate::services::budget_stop::endpoint_refusal;
use base64::Engine as _;
#[cfg(test)]
use rig_agent::tool::tool_definition;
use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::settings::models::search_settings::{SearchProvider, SearchSettingsModel};
use crate::tools::ToolError;
use crate::tools::html_entities::decode_html_entities;

/// Status and body of one backend HTTP exchange.
struct RawResponse {
    status: u16,
    body: String,
}

/// Request timeout for search API calls
const SEARCH_TIMEOUT_SECS: u64 = 15;

/// Wikimedia caps requests without a meaningful User-Agent (a URL or
/// contact) at 10/minute and compliant ones at 200/minute; the shared
/// `http_client::USER_AGENT` is shaped for SEC EDGAR and lands in the 10/minute
/// bucket (measured 2026-09-23: 467/596 requests answered 429).
/// <https://www.mediawiki.org/wiki/Wikimedia_APIs/Rate_limits>
const WIKIPEDIA_USER_AGENT: &str = concat!(
    "Chatty/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/boersmamarcel/chatty2) reqwest"
);

/// Wikipedia's search API caps `srsearch` length; stay well under it.
const MAX_WIKIPEDIA_QUERY_CHARS: usize = 250;

/// With a cross-encoder configured, each keyless backend is asked for this
/// many results and the reranked pool's top `max_results` are returned. A
/// BM25-only rerank of the same pool lost to no rerank on the eval (AGE-517
/// iteration 5), so without a reranker the pool is just `max_results`.
const RERANK_POOL: usize = 10;

/// Pages fetched for passage selection: the whole pool when reranking,
/// otherwise the top results only.
const MAX_PASSAGE_PAGES: usize = 5;

/// Time budget for fetching one page for passage selection; a page that
/// misses it keeps the engine's snippet.
const PAGE_FETCH_BUDGET_SECS: u64 = 6;

/// Page bodies above this are cut before extraction.
const MAX_PAGE_BYTES: usize = 2_000_000;

/// Redirect hops `page_text` follows (each one SSRF-checked) before giving up.
const MAX_PAGE_REDIRECTS: usize = 5;

/// Passages per page (the BM25 top ones) the cross-encoder judges.
const RERANK_PASSAGES_PER_PAGE: usize = 3;

/// Characters of best-passage text put in front of a result's snippet.
const PASSAGE_CHARS: usize = 600;

/// Maximum snippet length per result (characters)
const MAX_SNIPPET_LENGTH: usize = 1000;

// ── Tool Args / Output ──────────────────────────────────────────────────────

/// Arguments for the search_web tool
#[derive(Deserialize, Serialize)]
pub struct SearchWebToolArgs {
    /// The search query
    pub query: String,
    /// Maximum number of results to return (overrides default)
    #[serde(default)]
    pub max_results: Option<usize>,
}

/// A single search result
#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    /// Title of the search result
    pub title: String,
    /// URL of the search result
    pub url: String,
    /// Text snippet / description
    pub snippet: String,
    /// Backend that produced the result (`tavily`, `brave`, `bing`,
    /// `duckduckgo`), so the model and the retrieval eval can tell them apart.
    pub source: String,
}

/// Output from the search_web tool
#[derive(Debug, Serialize)]
pub struct SearchWebToolOutput {
    /// The original query
    pub query: String,
    /// Search results
    pub results: Vec<SearchResult>,
    /// Number of results returned
    pub result_count: usize,
    /// Every result the backends returned before merging and truncation,
    /// in merged order. Not shown to the model; the retrieval eval uses it
    /// to rescore a run as if one source (e.g. Wikipedia) did not exist.
    #[serde(skip)]
    pub candidates: Vec<SearchResult>,
}

// ── Tavily API types ────────────────────────────────────────────────────────

#[derive(Serialize)]
struct TavilySearchRequest {
    query: String,
    max_results: usize,
    search_depth: String,
}

#[derive(Deserialize)]
struct TavilySearchResponse {
    results: Vec<TavilyResult>,
}

#[derive(Deserialize)]
struct TavilyResult {
    title: String,
    url: String,
    content: String,
}

// ── Brave Search API types ──────────────────────────────────────────────────

#[derive(Deserialize)]
struct BraveSearchResponse {
    web: Option<BraveWebResults>,
}

#[derive(Deserialize)]
struct BraveWebResults {
    results: Vec<BraveResult>,
}

#[derive(Deserialize)]
struct BraveResult {
    title: String,
    url: String,
    description: String,
}

// ── Wikipedia API types ─────────────────────────────────────────────────────

#[derive(Deserialize)]
struct WikipediaSearchResponse {
    query: Option<WikipediaQuery>,
}

#[derive(Deserialize)]
struct WikipediaQuery {
    search: Vec<WikipediaHit>,
}

#[derive(Deserialize)]
struct WikipediaHit {
    title: String,
    #[serde(default)]
    snippet: String,
}

// ── Tool implementation ─────────────────────────────────────────────────────

/// Web search tool that queries Tavily or Brave Search APIs,
/// with a DuckDuckGo fetch-based fallback when no API key is configured.
#[derive(Clone)]
pub struct SearchWebTool {
    client: reqwest::Client,
    /// Client for public APIs (Wikipedia): not the browser-impersonating one
    /// used for scraping. Wikipedia requests also set `WIKIPEDIA_USER_AGENT`.
    api_client: reqwest::Client,
    /// Client for result pages (page_text): never follows redirects itself; page_text follows them hop by hop behind the SSRF guard (AGE-532).
    page_client: reqwest::Client,
    /// None means fallback mode (use DuckDuckGo lite HTML scraping)
    provider: Option<SearchProvider>,
    /// None means fallback mode (no API key configured)
    api_key: Option<String>,
    /// Base URL replacing the provider's public API (`None` = public URL).
    /// `api_key` is then the bearer token that endpoint takes.
    endpoint: Option<String>,
    default_max_results: usize,
    /// Record/replay of raw backend responses for the retrieval eval
    /// (AGE-515); `None` in the product.
    /// Optional cross-encoder behind a Cohere/Jina-style `/rerank` endpoint
    /// (vLLM, llama.cpp server, …) that orders the keyless candidate pool
    /// instead of BM25. `None` = BM25 order.
    reranker: Option<Reranker>,
}

#[derive(Clone)]
struct Reranker {
    url: String,
    model: String,
}

#[derive(Serialize)]
struct RerankRequest<'a> {
    model: &'a str,
    query: &'a str,
    documents: Vec<String>,
}

#[derive(Deserialize)]
struct RerankResponse {
    results: Vec<RerankHit>,
}

#[derive(Deserialize)]
struct RerankHit {
    index: usize,
    relevance_score: f64,
}

impl SearchWebTool {
    /// Create a search tool backed by a configured API provider (Tavily or Brave).
    pub fn new(provider: SearchProvider, api_key: String, default_max_results: usize) -> Self {
        let client = crate::services::http_client::default_client(SEARCH_TIMEOUT_SECS);
        Self {
            api_client: client.clone(),
            page_client: crate::services::http_client::open_web_client(SEARCH_TIMEOUT_SECS),
            client,
            provider: Some(provider),
            api_key: Some(api_key),
            endpoint: None,
            default_max_results,
            reranker: None,
        }
    }

    /// Create a search tool in fallback mode: uses DuckDuckGo lite HTML scraping.
    /// This requires no API key and provides basic web search capability.
    pub fn new_fallback(default_max_results: usize) -> Self {
        let client = crate::services::http_client::browser_client(SEARCH_TIMEOUT_SECS);
        Self {
            client,
            api_client: crate::services::http_client::default_client(SEARCH_TIMEOUT_SECS),
            page_client: crate::services::http_client::open_web_client(SEARCH_TIMEOUT_SECS),
            provider: None,
            api_key: None,
            endpoint: None,
            default_max_results,
            reranker: None,
        }
    }

    /// The backend a call uses, for logs and the result: the configured
    /// provider's name, or `keyless` when no provider and key are set.
    pub fn backend(&self) -> &'static str {
        match (&self.provider, &self.api_key) {
            (Some(SearchProvider::Tavily), Some(_)) => "tavily",
            (Some(SearchProvider::Brave), Some(_)) => "brave",
            _ => "keyless",
        }
    }

    /// The search tool the settings call for: the managed endpoint when the
    /// settings carry a usable one, else the active provider with its key,
    /// else the keyless fallback. The one place a host or a worker turns
    /// settings into a tool, so both pick the same backend.
    pub fn from_settings(settings: Option<&SearchSettingsModel>) -> Self {
        let max_results = settings.map(|s| s.max_results).unwrap_or(5);
        let api_tool = settings.and_then(|cfg| {
            if let Some((endpoint, token)) = cfg.managed.as_ref().and_then(|m| m.usable()) {
                let provider = cfg.managed.as_ref().map(|m| m.provider.clone())?;
                info!(%provider, "Search web tool enabled through a managed endpoint");
                return Some(
                    Self::new(provider, token.to_string(), max_results).with_endpoint(endpoint),
                );
            }
            let api_key = match cfg.active_provider {
                SearchProvider::Tavily => cfg.tavily_api_key.clone(),
                SearchProvider::Brave => cfg.brave_api_key.clone(),
            };
            api_key.filter(|k| !k.is_empty()).map(|key| {
                info!(provider = %cfg.active_provider, "Search web tool enabled with API provider");
                Self::new(cfg.active_provider.clone(), key, max_results)
            })
        });
        api_tool.unwrap_or_else(|| {
            let reason = if settings.is_none() {
                "search settings not loaded"
            } else {
                "no API key configured"
            };
            info!(reason, "Search web tool enabled with the keyless fallback");
            let tool = Self::new_fallback(max_results);
            // Keyless only: with a keyed provider the cross-encoder gave
            // +2.5 points hit@5 (n.s.) for ~2x p95 (AGE-517).
            match settings.and_then(|s| s.reranker()) {
                Some((url, model)) => {
                    info!(url, model, "Keyless search reranks with a cross-encoder");
                    tool.with_reranker(url, model)
                }
                None => tool,
            }
        })
    }

    /// Search through `endpoint` (a base URL) instead of the provider's
    /// public API; the key given to [`Self::new`] is sent as the token. The
    /// endpoint is checked before every call: link-local and cloud-metadata
    /// targets are always refused, private ranges are allowed because the
    /// hosted lease proxy lives on one.
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into().trim_end_matches('/').to_string());
        self
    }

    /// `base` + `path`, where `base` is the configured endpoint or `public`.
    async fn api_url(&self, public: &str, path: &str) -> Result<String, ToolError> {
        let Some(endpoint) = &self.endpoint else {
            return Ok(format!("{public}{path}"));
        };
        let check = endpoint.clone();
        tokio::task::spawn_blocking(move || {
            crate::services::ssrf_guard::check_public_host_with_bypass(&check, true)
        })
        .await
        .map_err(|e| ToolError::OperationFailed(format!("endpoint check failed: {e}")))?
        .map_err(|e| ToolError::OperationFailed(format!("Search endpoint refused: {e}")))?;
        Ok(format!("{endpoint}{path}"))
    }

    /// Order the keyless candidate pool with a cross-encoder served at `url`
    /// (a Cohere/Jina-style `/rerank` endpoint) instead of by BM25 score.
    pub fn with_reranker(mut self, url: impl Into<String>, model: impl Into<String>) -> Self {
        self.reranker = Some(Reranker {
            url: url.into(),
            model: model.into(),
        });
        self
    }
}

impl Tool for SearchWebTool {
    const NAME: &'static str = "search_web";
    type Error = ToolError;
    type Args = SearchWebToolArgs;
    type Output = SearchWebToolOutput;

    fn description(&self) -> String {
        "Search the web and return relevant results. \
                         Use this to find up-to-date information, research topics, find documentation, \
                         or answer questions that require current web data. \
                         If general results are thin, search the site itself through its own search \
                         page or API (e.g. MediaWiki `api.php?action=query&list=search`, PubMed \
                         Central `?term=`, the Wayback CDX API); never guess IDs or URLs."
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "The search query to look up on the web"
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum number of results to return. Defaults to the configured maximum."
                }
            },
            "required": ["query"]
        })
    }

    /// Keep the real failure text in front of the user and the model:
    /// rig's default `map_error` redacts it to "the tool failed" (AGE-187).
    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        crate::tools::map_tool_error(Self::NAME, error)
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let query = args.query.trim().to_string();
        if query.is_empty() {
            return Err(ToolError::OperationFailed(
                "Search query cannot be empty".to_string(),
            ));
        }

        let max_results = args
            .max_results
            .unwrap_or(self.default_max_results)
            .clamp(1, 20);

        let (results, candidates) = match (&self.provider, &self.api_key) {
            (Some(SearchProvider::Tavily), Some(key)) => {
                info!(query = %query, max_results, provider = "tavily", "Performing web search");
                let results = self.search_tavily(&query, max_results, key).await?;
                (results.clone(), results)
            }
            (Some(SearchProvider::Brave), Some(key)) => {
                info!(query = %query, max_results, provider = "brave", "Performing web search");
                let results = self.search_brave(&query, max_results, key).await?;
                (results.clone(), results)
            }
            _ => {
                info!(query = %query, max_results, provider = "keyless", "Performing web search");
                self.search_keyless(&query, max_results).await?
            }
        };
        let result_count = results.len();
        let backend = self.backend();
        info!(backend, result_count, "Web search finished");
        if result_count == 0 {
            warn!(query = %query, backend, "Web search returned no results");
        }

        Ok(SearchWebToolOutput {
            query,
            results,
            result_count,
            candidates,
        })
    }
}

mod backends;
mod helpers;
mod rerank;
#[cfg(test)]
mod tests;

use helpers::*;
