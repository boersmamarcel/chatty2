use super::*;

impl SearchWebTool {
    /// Send `request` and return status + body. Transport failures become
    /// `"<label> request failed: …"`.
    pub(super) async fn send(
        &self,
        label: &str,
        request: reqwest::RequestBuilder,
    ) -> Result<RawResponse, ToolError> {
        let result = async {
            let response = request.send().await?;
            let status = response.status().as_u16();
            let body = response.text().await?;
            Ok::<_, reqwest::Error>(RawResponse { status, body })
        }
        .await;
        result.map_err(|e| ToolError::OperationFailed(format!("{label} request failed: {e}")))
    }

    pub(super) async fn search_tavily(
        &self,
        query: &str,
        max_results: usize,
        api_key: &str,
    ) -> Result<Vec<SearchResult>, ToolError> {
        let request = TavilySearchRequest {
            query: query.to_string(),
            max_results,
            search_depth: "basic".to_string(),
        };

        let url = self.api_url("https://api.tavily.com", "/search").await?;
        let builder = self
            .client
            .post(url)
            .header("Authorization", format!("Bearer {}", api_key))
            .json(&request);
        let response = self.send("Tavily", builder).await?;

        if !is_success(response.status) {
            if let Some(refusal) = endpoint_refusal(response.status, &response.body) {
                return Err(ToolError::OperationFailed(refusal));
            }
            return Err(ToolError::OperationFailed(format!(
                "Tavily API returned {}: {}",
                status_text(response.status),
                response.body
            )));
        }

        let tavily_response: TavilySearchResponse =
            serde_json::from_str(&response.body).map_err(|e| {
                ToolError::OperationFailed(format!("Failed to parse Tavily response: {}", e))
            })?;

        Ok(tavily_response
            .results
            .into_iter()
            .map(|r| SearchResult {
                title: r.title,
                url: r.url,
                snippet: truncate_snippet(&r.content),
                source: "tavily".to_string(),
            })
            .collect())
    }

    pub(super) async fn search_brave(
        &self,
        query: &str,
        max_results: usize,
        api_key: &str,
    ) -> Result<Vec<SearchResult>, ToolError> {
        let url = self
            .api_url("https://api.search.brave.com", "/res/v1/web/search")
            .await?;
        let builder = self
            .client
            .get(url)
            .header("X-Subscription-Token", api_key)
            .header("Accept", "application/json")
            .query(&[("q", query), ("count", &max_results.to_string() as &str)]);
        let response = self.send("Brave", builder).await?;

        if !is_success(response.status) {
            if let Some(refusal) = endpoint_refusal(response.status, &response.body) {
                return Err(ToolError::OperationFailed(refusal));
            }
            return Err(ToolError::OperationFailed(format!(
                "Brave Search API returned {}: {}",
                status_text(response.status),
                response.body
            )));
        }

        let brave_response: BraveSearchResponse =
            serde_json::from_str(&response.body).map_err(|e| {
                ToolError::OperationFailed(format!("Failed to parse Brave response: {}", e))
            })?;

        let results = brave_response
            .web
            .map(|w| {
                w.results
                    .into_iter()
                    .map(|r| SearchResult {
                        title: r.title,
                        url: r.url,
                        snippet: truncate_snippet(&r.description),
                        source: "brave".to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(results)
    }

    /// Keyless tier (AGE-517): the Wikipedia search API and the web scrape
    /// run in parallel; results are interleaved Wikipedia-first. Either side
    /// failing is survivable; both failing (or one failing and the other
    /// finding nothing) is an error, never a silent empty list.
    ///
    /// Returns `(merged, candidates)`: the list shown to the model, truncated
    /// to `max_results`, and every backend result in merged order.
    pub(super) async fn search_keyless(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<(Vec<SearchResult>, Vec<SearchResult>), ToolError> {
        let pool = if self.reranker.is_some() {
            max_results.max(RERANK_POOL)
        } else {
            max_results
        };
        let (wiki, web) = tokio::join!(
            self.search_wikipedia(query, pool),
            self.search_web_fallback(query, pool)
        );
        let lists = match (wiki, web) {
            (Ok(wiki), Ok(web)) => vec![wiki, web],
            (Ok(wiki), Err(web_error)) if !wiki.is_empty() => {
                warn!(query = %query, error = %web_error, "Web scrape failed; using Wikipedia only");
                vec![wiki]
            }
            (Ok(_), Err(web_error)) => {
                return Err(ToolError::OperationFailed(format!(
                    "{web_error}; Wikipedia found no matching article"
                )));
            }
            (Err(wiki_error), Ok(web)) => {
                warn!(query = %query, error = %wiki_error, "Wikipedia search failed; using web results only");
                vec![web]
            }
            (Err(wiki_error), Err(web_error)) => {
                return Err(ToolError::OperationFailed(format!(
                    "{web_error}; Wikipedia search also failed ({wiki_error})"
                )));
            }
        };
        let candidates = self.rerank_by_passages(query, interleave(&lists)).await;
        let merged = candidates.iter().take(max_results).cloned().collect();
        Ok((merged, candidates))
    }

    /// Wikipedia full-text search (`list=search`), which needs no key and
    /// does not bot-block. CirrusSearch ANDs every term, so a whole question
    /// usually matches nothing; the query is reduced to its content words
    /// joined with `OR`, which lets the rare, specific terms drive ranking.
    async fn search_wikipedia(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResult>, ToolError> {
        let search = wikipedia_query(query);
        let limit = max_results.to_string();
        let builder = self
            .api_client
            .get("https://en.wikipedia.org/w/api.php")
            .header(reqwest::header::USER_AGENT, WIKIPEDIA_USER_AGENT)
            .query(&[
                ("action", "query"),
                ("list", "search"),
                ("format", "json"),
                ("formatversion", "2"),
                ("srprop", "snippet"),
                ("srsearch", search.as_str()),
                ("srlimit", limit.as_str()),
            ]);
        let response = self.send("Wikipedia", builder).await?;
        if !is_success(response.status) {
            return Err(ToolError::OperationFailed(format!(
                "Wikipedia API returned {}",
                status_text(response.status)
            )));
        }
        let parsed: WikipediaSearchResponse =
            serde_json::from_str(&response.body).map_err(|e| {
                ToolError::OperationFailed(format!("Failed to parse Wikipedia response: {e}"))
            })?;
        Ok(parsed
            .query
            .map(|q| q.search)
            .unwrap_or_default()
            .into_iter()
            .map(|hit| SearchResult {
                url: format!(
                    "https://en.wikipedia.org/wiki/{}",
                    hit.title.replace(' ', "_")
                ),
                snippet: truncate_snippet(strip_html_tags(&hit.snippet).trim()),
                title: hit.title,
                source: "wikipedia".to_string(),
            })
            .collect())
    }

    /// Fallback search with no API key: tries Bing HTML first (works from
    /// this network as of 2026-09-21), then DuckDuckGo lite. DuckDuckGo now
    /// answers most queries with a 202 "anomaly" challenge page instead of
    /// real results (AGE-495), so it is kept only as a second attempt.
    async fn search_web_fallback(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResult>, ToolError> {
        match self.search_bing_fallback(query, max_results).await {
            Ok(results) => Ok(results),
            Err(bing_error) => {
                warn!(query = %query, error = %bing_error, "Bing fallback failed; trying DuckDuckGo lite");
                self.search_duckduckgo_fallback(query, max_results)
                    .await
                    .map_err(|ddg_error| {
                        ToolError::OperationFailed(format!(
                            "web search is unavailable: Bing failed ({bing_error}); \
                             DuckDuckGo failed ({ddg_error})"
                        ))
                    })
            }
        }
    }

    /// Fetches `https://www.bing.com/search?q=<query>` and parses `b_algo` result blocks.
    async fn search_bing_fallback(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResult>, ToolError> {
        let builder = self
            .client
            .get("https://www.bing.com/search")
            .query(&bing_query_params(query));
        let response = self.send("Bing", builder).await?;

        if response.status != 200 {
            return Err(ToolError::OperationFailed(format!(
                "Bing returned HTTP {}",
                status_text(response.status)
            )));
        }

        let results = parse_bing_results(&response.body, max_results);
        // Bing answers some clients with decoy results — well-formed `b_algo`
        // blocks about something else entirely, re-rolled on every request
        // (AGE-506). Like the DDG challenge page below, that is an
        // unavailable backend, not an answer, so say so instead of handing
        // the model a confident-looking list of unrelated links.
        if !results.is_empty() && !results_match_query(query, &results) {
            return Err(ToolError::OperationFailed(
                "Bing returned results unrelated to the query (anti-scraping decoy page); \
                 web search is unavailable"
                    .to_string(),
            ));
        }
        Ok(results)
    }

    /// Fallback search using DuckDuckGo lite (no API key required).
    /// Fetches `https://lite.duckduckgo.com/lite/?q=<query>` and parses the HTML results.
    async fn search_duckduckgo_fallback(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResult>, ToolError> {
        let builder = self
            .client
            .get("https://lite.duckduckgo.com/lite/")
            .query(&[("q", query)]);
        let response = self.send("DuckDuckGo", builder).await?;

        // DDG now answers most queries with a 202 "anomaly" bot-challenge
        // page rather than the 200 the lite HTML scraper expects; treat
        // anything but a plain 200 as unavailable rather than parsing it as
        // an (empty) result page (AGE-495).
        if response.status != 200 {
            return Err(ToolError::OperationFailed(format!(
                "DuckDuckGo returned HTTP {} (bot challenge or block); web search is unavailable",
                status_text(response.status)
            )));
        }
        let html = response.body;

        let results = parse_ddg_lite_results(&html, max_results);
        if results.is_empty() && looks_like_ddg_challenge_page(&html) {
            return Err(ToolError::OperationFailed(
                "DuckDuckGo served a bot challenge page; web search is unavailable".to_string(),
            ));
        }
        Ok(results)
    }
}
