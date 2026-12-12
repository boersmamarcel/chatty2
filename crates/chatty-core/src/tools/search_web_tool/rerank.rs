use super::*;

impl SearchWebTool {
    /// Cross-encoder relevance of each document to `query`, in input order;
    /// `None` when the endpoint fails (callers keep the BM25 order).
    pub(super) async fn rerank_scores(
        &self,
        reranker: &Reranker,
        query: &str,
        documents: Vec<String>,
    ) -> Option<Vec<f64>> {
        let n = documents.len();
        let request = RerankRequest {
            model: &reranker.model,
            query,
            documents,
        };
        let body = serde_json::to_string(&request).ok()?;
        let builder = self
            .api_client
            .post(&reranker.url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        let response = self.send("Reranker", builder).await.ok()?;
        if !is_success(response.status) {
            warn!(
                status = response.status,
                "reranker returned an error; keeping BM25 order"
            );
            return None;
        }
        let parsed: RerankResponse = serde_json::from_str(&response.body).ok()?;
        let mut scores = vec![f64::NEG_INFINITY; n];
        for hit in parsed.results {
            if let Some(slot) = scores.get_mut(hit.index) {
                *slot = hit.relevance_score;
            }
        }
        Some(scores)
    }

    /// Send one two-document request to a `/rerank` endpoint, for the
    /// settings page's Test button. `Ok` names the round-trip time.
    pub async fn probe_reranker(url: &str, model: &str) -> anyhow::Result<String> {
        let started = std::time::Instant::now();
        let request = RerankRequest {
            model,
            query: "capital of France",
            documents: vec![
                "Paris is the capital of France.".to_string(),
                "Bananas are yellow.".to_string(),
            ],
        };
        let response = crate::services::http_client::default_client(SEARCH_TIMEOUT_SECS)
            .post(url)
            .json(&request)
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() {
                    anyhow::anyhow!("Nothing answers at {url}")
                } else if e.is_timeout() {
                    anyhow::anyhow!("No answer from {url} within {SEARCH_TIMEOUT_SECS} s")
                } else {
                    anyhow::anyhow!("Request to {url} failed: {e}")
                }
            })?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("reranker returned HTTP {status}");
        }
        let parsed: RerankResponse = response
            .json()
            .await
            .map_err(|e| anyhow::anyhow!("not a /rerank response: {e}"))?;
        if parsed.results.len() != 2 {
            anyhow::bail!("expected 2 scores, got {}", parsed.results.len());
        }
        Ok(format!(
            "Reranker answered in {} ms",
            started.elapsed().as_millis()
        ))
    }

    /// Passage stage (AGE-517), keyless only: Wikipedia and scrape snippets
    /// are ~150 chars and often miss the answer, while Tavily/Brave already
    /// return page chunks (there, passages added +2.5 points hit@5, n.s., for
    /// ~2x p95). Fetch the pool's top pages in parallel, split them into
    /// passages, BM25-rank the passages against the query over this query's
    /// passages, and prefix each result's snippet with its best page passage.
    /// With a cross-encoder configured, the pool is then reordered by its
    /// score on (title + best passage or snippet); otherwise, or if it fails,
    /// the engines' order stands. Best effort: a page that fails or times out
    /// keeps its snippet.
    pub(super) async fn rerank_by_passages(
        &self,
        query: &str,
        mut pool: Vec<SearchResult>,
    ) -> Vec<SearchResult> {
        let pages = if self.reranker.is_some() {
            RERANK_POOL
        } else {
            MAX_PASSAGE_PAGES
        };
        let n = pool.len().min(pages);
        let texts = futures::future::join_all(pool[..n].iter().map(|r| async {
            tokio::time::timeout(
                std::time::Duration::from_secs(PAGE_FETCH_BUDGET_SECS),
                self.page_text(r),
            )
            .await
            .ok()
            .flatten()
        }))
        .await;

        let query_terms: Vec<String> = crate::tools::passages::tokenize(query)
            .into_iter()
            .filter(|t| !QUERY_STOPWORDS.contains(&t.as_str()))
            .collect();
        // (owning result, passage text, from a fetched page?) over the pool.
        let mut owners = Vec::new();
        let mut passages: Vec<(String, bool)> = Vec::new();
        for (i, result) in pool.iter().enumerate() {
            // As measured (AGE-517 it6): with a reranker the snippets join the
            // BM25 statistics; without one this matches it4 exactly.
            if self.reranker.is_some() {
                owners.push(i);
                passages.push((format!("{} {}", result.title, result.snippet), false));
            }
            let Some(Some(text)) = texts.get(i) else {
                continue;
            };
            for p in crate::tools::passages::split_passages(
                text,
                crate::tools::passages::PASSAGE_WORDS,
                crate::tools::passages::PASSAGE_STRIDE,
            ) {
                owners.push(i);
                passages.push((p, true));
            }
        }
        let tokens: Vec<Vec<String>> = passages
            .iter()
            .map(|(p, _)| crate::tools::passages::tokenize(p))
            .collect();
        let scores = crate::tools::passages::score_passages(&query_terms, &tokens);

        let mut best_page_passage: Vec<Option<usize>> = vec![None; pool.len()];
        for j in 0..passages.len() {
            let i = owners[j];
            if passages[j].1
                && scores[j] > 0.0
                && best_page_passage[i].is_none_or(|k| scores[j] > scores[k])
            {
                best_page_passage[i] = Some(j);
            }
        }
        for (i, result) in pool.iter_mut().enumerate() {
            if let Some(j) = best_page_passage[i] {
                let passage: String = passages[j].0.chars().take(PASSAGE_CHARS).collect();
                result.snippet = truncate_snippet(&format!("{passage} … {}", result.snippet));
            }
        }
        // Cross-encoder over each candidate's top BM25 page passages (or its
        // snippet when the page failed): the best-scoring passage becomes the
        // snippet's lead and its score the candidate's rank.
        if let Some(reranker) = &self.reranker {
            let mut doc_owner = Vec::new();
            let mut documents = Vec::new();
            let mut doc_passage: Vec<Option<usize>> = Vec::new();
            for (i, r) in pool.iter().enumerate() {
                let mut mine: Vec<usize> = (0..passages.len())
                    .filter(|&j| owners[j] == i && passages[j].1 && scores[j] > 0.0)
                    .collect();
                mine.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]));
                mine.truncate(RERANK_PASSAGES_PER_PAGE);
                if mine.is_empty() {
                    doc_owner.push(i);
                    doc_passage.push(None);
                    documents.push(format!("{}\n{}", r.title, r.snippet));
                }
                for j in mine {
                    doc_owner.push(i);
                    doc_passage.push(Some(j));
                    let text: String = passages[j].0.chars().take(PASSAGE_CHARS).collect();
                    documents.push(format!("{}\n{text}", r.title));
                }
            }
            if let Some(ce) = self.rerank_scores(reranker, query, documents).await {
                let mut best: Vec<(f64, Option<usize>)> =
                    vec![(f64::NEG_INFINITY, None); pool.len()];
                for (d, &i) in doc_owner.iter().enumerate() {
                    if ce[d] > best[i].0 {
                        best[i] = (ce[d], doc_passage[d]);
                    }
                }
                for (i, result) in pool.iter_mut().enumerate() {
                    if let (Some(j), Some(bm25_best)) = (best[i].1, best_page_passage[i])
                        && j != bm25_best
                    {
                        // Swap the lead passage for the one the cross-encoder preferred.
                        let old: String =
                            passages[bm25_best].0.chars().take(PASSAGE_CHARS).collect();
                        let rest = result
                            .snippet
                            .strip_prefix(&format!("{old} … "))
                            .unwrap_or(&result.snippet)
                            .to_string();
                        let lead: String = passages[j].0.chars().take(PASSAGE_CHARS).collect();
                        result.snippet = truncate_snippet(&format!("{lead} … {rest}"));
                    }
                }
                let mut order: Vec<usize> = (0..pool.len()).collect();
                order.sort_by(|&a, &b| best[b].0.total_cmp(&best[a].0));
                let mut slots: Vec<Option<SearchResult>> = pool.into_iter().map(Some).collect();
                return order.into_iter().filter_map(|i| slots[i].take()).collect();
            }
        }
        // No reranker (or it failed): keep the engines' order.
        pool
    }

    /// Plain text of a result's page: Wikipedia articles through the API
    /// (clean text, compliant User-Agent), anything else as HTML fetched
    /// behind the SSRF guard and converted like `fetch` does.
    async fn page_text(&self, result: &SearchResult) -> Option<String> {
        if let Some(title) = result
            .url
            .strip_prefix("https://en.wikipedia.org/wiki/")
            .map(|t| t.replace('_', " "))
        {
            let builder = self
                .api_client
                .get("https://en.wikipedia.org/w/api.php")
                .header(reqwest::header::USER_AGENT, WIKIPEDIA_USER_AGENT)
                .query(&[
                    ("action", "query"),
                    ("prop", "extracts"),
                    ("explaintext", "1"),
                    ("redirects", "1"),
                    ("format", "json"),
                    ("formatversion", "2"),
                    ("titles", title.as_str()),
                ]);
            let response = self.send("Wikipedia", builder).await.ok()?;
            let v: serde_json::Value = serde_json::from_str(&response.body).ok()?;
            return v["query"]["pages"][0]["extract"]
                .as_str()
                .map(str::to_string);
        }

        let (final_url, response) = get_following_checked_redirects(
            &self.page_client,
            &result.url,
            crate::services::http_client::BROWSER_USER_AGENT,
            |hop| async move {
                tokio::task::spawn_blocking(move || {
                    crate::services::ssrf_guard::check_public_host(&hop).is_ok()
                })
                .await
                .unwrap_or(false)
            },
        )
        .await?;
        if !is_success(response.status) || response.body.starts_with("%PDF") {
            return None;
        }
        let mut body = response.body;
        if body.len() > MAX_PAGE_BYTES {
            body.truncate(body.floor_char_boundary(MAX_PAGE_BYTES));
        }
        let text = crate::tools::fetch_tool::html_to_text(&body, Some(&final_url), None);
        Some(crate::tools::passages::strip_link_targets(&text))
    }
}
