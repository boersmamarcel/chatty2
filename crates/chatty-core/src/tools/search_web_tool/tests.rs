use super::*;

#[test]
fn test_truncate_snippet_short() {
    let s = "Hello world";
    assert_eq!(truncate_snippet(s), "Hello world");
}

#[test]
fn test_truncate_snippet_long() {
    let long = "a ".repeat(600); // 1200 chars
    let result = truncate_snippet(&long);
    assert!(result.len() <= MAX_SNIPPET_LENGTH + 5); // +5 for "..."
    assert!(result.ends_with("..."));
}

#[test]
fn test_truncate_snippet_multibyte_boundary() {
    let long = format!("{}📈 trailing text", "a".repeat(MAX_SNIPPET_LENGTH - 1));
    let result = truncate_snippet(&long);
    assert!(result.ends_with("..."));
    assert!(result.contains('📈'));
    assert!(result.chars().count() <= MAX_SNIPPET_LENGTH + 3);
}

#[tokio::test]
async fn test_search_web_tool_definition() {
    let tool = SearchWebTool::new(SearchProvider::Tavily, "test-key".into(), 5);
    let def = tool_definition(&tool);
    assert_eq!(def.name, "search_web");
    assert!(def.description.contains("Search the web"));
    assert!(def.description.contains("never guess IDs or URLs"));
}

#[tokio::test]
async fn test_search_web_tool_empty_query() {
    let tool = SearchWebTool::new(SearchProvider::Tavily, "test-key".into(), 5);
    let args = SearchWebToolArgs {
        query: "  ".to_string(),
        max_results: None,
    };
    let result = tool.call(&mut ToolContext::new(), args).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn test_fallback_tool_definition() {
    let tool = SearchWebTool::new_fallback(5);
    let def = tool_definition(&tool);
    assert_eq!(def.name, "search_web");
}

/// Serve one HTTP request on loopback, answer `body`, and hand the raw
/// request text back through the channel.
async fn capturing_server(body: &'static str) -> (String, tokio::sync::oneshot::Receiver<String>) {
    capturing_server_with_status("200 OK", body).await
}

/// [`capturing_server`] answering with `status` (`"402 Payment Required"`).
async fn capturing_server_with_status(
    status: &'static str,
    body: &'static str,
) -> (String, tokio::sync::oneshot::Receiver<String>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 16384];
        let n = socket.read(&mut buf).await.unwrap();
        let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    });
    (format!("http://{addr}/api/egress/managed/x/"), rx)
}

#[tokio::test]
async fn search_web_uses_configured_endpoint_and_token() {
    let (base, rx) =
        capturing_server(r#"{"results":[{"title":"T","url":"https://e.com","content":"c"}]}"#)
            .await;
    let tool =
        SearchWebTool::new(SearchProvider::Tavily, "lease-token".into(), 5).with_endpoint(base);
    let results = tool.search_tavily("q", 5, "lease-token").await.unwrap();
    assert_eq!(results[0].title, "T");
    let request = rx.await.unwrap().to_lowercase();
    assert!(
        request.starts_with("post /api/egress/managed/x/search "),
        "{request}"
    );
    assert!(
        request.contains("authorization: bearer lease-token"),
        "{request}"
    );

    let (base, rx) = capturing_server(
        r#"{"web":{"results":[{"title":"B","url":"https://b.com","description":"d"}]}}"#,
    )
    .await;
    let tool =
        SearchWebTool::new(SearchProvider::Brave, "lease-token".into(), 5).with_endpoint(base);
    let results = tool.search_brave("q", 5, "lease-token").await.unwrap();
    assert_eq!(results[0].title, "B");
    let request = rx.await.unwrap().to_lowercase();
    assert!(
        request.starts_with("get /api/egress/managed/x/res/v1/web/search?"),
        "{request}"
    );
    assert!(
        request.contains("x-subscription-token: lease-token"),
        "{request}"
    );
}

#[test]
fn settings_pick_the_configured_provider_and_keyless_only_without_one() {
    use crate::settings::models::search_settings::ManagedSearch;

    // No settings loaded, or none configured: keyless.
    assert_eq!(SearchWebTool::from_settings(None).backend(), "keyless");
    let blank = SearchSettingsModel::default();
    assert_eq!(
        SearchWebTool::from_settings(Some(&blank)).backend(),
        "keyless"
    );
    let empty_key = SearchSettingsModel {
        tavily_api_key: Some(String::new()),
        ..SearchSettingsModel::default()
    };
    assert_eq!(
        SearchWebTool::from_settings(Some(&empty_key)).backend(),
        "keyless"
    );

    // A key for the active provider: that provider, never keyless.
    let tavily = SearchSettingsModel {
        active_provider: SearchProvider::Tavily,
        tavily_api_key: Some("tvly-test".into()),
        ..SearchSettingsModel::default()
    };
    assert_eq!(
        SearchWebTool::from_settings(Some(&tavily)).backend(),
        "tavily"
    );
    let brave = SearchSettingsModel {
        active_provider: SearchProvider::Brave,
        brave_api_key: Some("brave-test".into()),
        ..SearchSettingsModel::default()
    };
    assert_eq!(
        SearchWebTool::from_settings(Some(&brave)).backend(),
        "brave"
    );

    // The other provider's key does not count for the active one.
    let wrong = SearchSettingsModel {
        active_provider: SearchProvider::Brave,
        tavily_api_key: Some("tvly-test".into()),
        ..SearchSettingsModel::default()
    };
    assert_eq!(
        SearchWebTool::from_settings(Some(&wrong)).backend(),
        "keyless"
    );

    // A managed endpoint wins over the user's key and names its provider.
    let managed = SearchSettingsModel {
        tavily_api_key: Some("tvly-test".into()),
        managed: Some(ManagedSearch {
            provider: SearchProvider::Brave,
            endpoint: "http://172.16.0.1:8080/x".into(),
            token: "t".into(),
        }),
        ..SearchSettingsModel::default()
    };
    assert_eq!(
        SearchWebTool::from_settings(Some(&managed)).backend(),
        "brave"
    );
}

#[tokio::test]
async fn each_result_names_its_source() {
    let (base, _rx) =
        capturing_server(r#"{"results":[{"title":"T","url":"https://e.com","content":"c"}]}"#)
            .await;
    let tool =
        SearchWebTool::new(SearchProvider::Tavily, "tvly-test".into(), 5).with_endpoint(base);
    let mut context = ToolContext::new();
    let out = tool
        .call(
            &mut context,
            SearchWebToolArgs {
                query: "q".into(),
                max_results: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(out.results[0].source, "tavily");
}

/// The typed stop text of a managed `402` is the one a model endpoint's
/// refusal gets, and a non-budget `402` stays the plain tool error
/// (AGE-1439).
#[tokio::test]
async fn a_managed_402_budget_or_credit_refusal_is_the_typed_stop() {
    use crate::services::budget_stop::find_budget_exhausted;
    for body in [
        r#"{"error":{"code":"budget_exceeded","message":"spent"},"budget_usd":2.5}"#,
        r#"{"error":"credit_required"}"#,
        r#"{"error":"cap_exceeded","cap_usd":10.0}"#,
    ] {
        let (base, _rx) = capturing_server_with_status("402 Payment Required", body).await;
        let tool = SearchWebTool::new(SearchProvider::Tavily, "t".into(), 5).with_endpoint(base);
        let err = tool
            .search_tavily("q", 5, "t")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("budget_exhausted: "), "{body}: {err}");
        let wrapped = format!("Error: search_web: {err}");
        assert!(find_budget_exhausted(&wrapped).is_some(), "{wrapped}");
    }
    let (base, _rx) =
        capturing_server_with_status("402 Payment Required", r#"{"error":"other"}"#).await;
    let tool = SearchWebTool::new(SearchProvider::Tavily, "t".into(), 5).with_endpoint(base);
    let err = tool
        .search_tavily("q", 5, "t")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with("Tavily API returned 402 Payment Required: "),
        "{err}"
    );
}

#[tokio::test]
async fn search_web_without_endpoint_is_unchanged() {
    let tool = SearchWebTool::new(SearchProvider::Tavily, "k".into(), 5);
    assert_eq!(
        tool.api_url("https://api.tavily.com", "/search")
            .await
            .unwrap(),
        "https://api.tavily.com/search"
    );
    assert_eq!(
        tool.api_url("https://api.search.brave.com", "/res/v1/web/search")
            .await
            .unwrap(),
        "https://api.search.brave.com/res/v1/web/search"
    );
}

#[tokio::test]
async fn search_endpoint_still_passes_the_ssrf_guard() {
    for endpoint in [
        "http://169.254.169.254/latest",
        "http://metadata.google.internal/x",
        "http://localhost:1/x",
    ] {
        let tool =
            SearchWebTool::new(SearchProvider::Tavily, "t".into(), 5).with_endpoint(endpoint);
        let err = tool
            .search_tavily("q", 5, "t")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Search endpoint refused"), "{endpoint}: {err}");
    }
}

/// Serve one HTTP request on a loopback port with `body` as a 200 JSON
/// response; returns the endpoint URL.
async fn one_shot_rerank_server(body: &'static str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        let _ = socket.read(&mut buf).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    });
    format!("http://{addr}/rerank")
}

/// A loopback URL nothing listens on.
async fn dead_rerank_url() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}/rerank")
}

#[tokio::test]
async fn probe_reranker_accepts_a_rerank_response() {
    let url = one_shot_rerank_server(
        r#"{"results":[{"index":0,"relevance_score":0.9},{"index":1,"relevance_score":0.01}]}"#,
    )
    .await;
    let msg = SearchWebTool::probe_reranker(&url, "bge").await.unwrap();
    assert!(msg.starts_with("Reranker answered"), "{msg}");
}

#[tokio::test]
async fn probe_reranker_rejects_a_non_rerank_response() {
    let url = one_shot_rerank_server(r#"{"object":"list","data":[]}"#).await;
    assert!(SearchWebTool::probe_reranker(&url, "bge").await.is_err());
}

#[tokio::test]
async fn probe_reranker_reports_a_dead_endpoint() {
    let url = dead_rerank_url().await;
    let err = SearchWebTool::probe_reranker(&url, "bge")
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(err, format!("Nothing answers at {url}"));
}

/// With the endpoint down, rerank_scores yields `None` and the caller
/// keeps the engines' order instead of failing the search (AGE-521).
#[tokio::test]
async fn dead_reranker_falls_back_without_error() {
    let url = dead_rerank_url().await;
    let tool = SearchWebTool::new_fallback(5).with_reranker(url.clone(), "bge");
    let reranker = tool.reranker.clone().unwrap();
    let scores = tool
        .rerank_scores(&reranker, "q", vec!["a".to_string(), "b".to_string()])
        .await;
    assert!(scores.is_none());
}

#[tokio::test]
async fn rerank_scores_map_back_to_input_order() {
    let url = one_shot_rerank_server(
        r#"{"results":[{"index":1,"relevance_score":0.8},{"index":0,"relevance_score":0.2}]}"#,
    )
    .await;
    let tool = SearchWebTool::new_fallback(5).with_reranker(url, "bge");
    let reranker = tool.reranker.clone().unwrap();
    let scores = tool
        .rerank_scores(&reranker, "q", vec!["a".to_string(), "b".to_string()])
        .await
        .unwrap();
    assert_eq!(scores, vec![0.2, 0.8]);
}

#[test]
fn test_strip_html_tags() {
    assert_eq!(strip_html_tags("<b>Hello</b> &amp; world"), "Hello & world");
    assert_eq!(strip_html_tags("plain text"), "plain text");
}

#[test]
fn test_parse_ddg_lite_no_results() {
    let results = parse_ddg_lite_results("<html><body>No results</body></html>", 5);
    assert!(results.is_empty());
}

#[test]
fn test_parse_ddg_lite_basic() {
    let html = r#"<html><body>
            <a class="result-link" href="https://example.com">Example Title</a>
            <td class="result-snippet">Some snippet text here</td>
        </body></html>"#;
    let results = parse_ddg_lite_results(html, 5);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].url, "https://example.com");
    assert_eq!(results[0].title, "Example Title");
    assert_eq!(results[0].snippet, "Some snippet text here");
}

/// DDG lite markup as served 2026-09-23: single-quoted classes and
/// `//duckduckgo.com/l/?uddg=` redirect hrefs; ads use `y.js` and are dropped.
#[test]
fn test_parse_ddg_lite_single_quoted_redirect_markup() {
    let html = r#"<a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fen.wikipedia.org%2Fwiki%2FKenny_Ball&amp;rut=d653" class='result-link'>Kenny Ball - Wikipedia</a>
            <td class='result-snippet'>English jazz <b>trumpeter</b>.</td>
            <a rel="nofollow" href="//duckduckgo.com/y.js?ad_domain=x.com&amp;u3=abc" class='result-link'>Sponsored</a>
            <td class='result-snippet'>Buy now</td>"#;
    let results = parse_ddg_lite_results(html, 5);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].url, "https://en.wikipedia.org/wiki/Kenny_Ball");
    assert_eq!(results[0].title, "Kenny Ball - Wikipedia");
    assert_eq!(results[0].snippet, "English jazz trumpeter.");
    assert_eq!(results[0].source, "duckduckgo");
}

#[test]
fn test_wikipedia_query_keeps_content_words_joined_with_or() {
    assert_eq!(
        wikipedia_query("Which district in Kashmir was originally known as Panwangam?"),
        "district OR Kashmir OR originally OR known OR Panwangam"
    );
    assert_eq!(
        wikipedia_query("Who received the IEEE Frank Rosenblatt Award in 2010?"),
        "received OR IEEE OR Frank OR Rosenblatt OR Award OR 2010"
    );
    // Nothing left after stopword removal: pass the query through.
    assert_eq!(wikipedia_query("who was it"), "who was it");
    // Long prompts are capped, never cut mid-word.
    let long = "alpha ".repeat(10) + &"word".repeat(3) + &" beta".repeat(200);
    assert!(wikipedia_query(&long).len() <= MAX_WIKIPEDIA_QUERY_CHARS);
}

#[test]
fn test_interleave_round_robin_dedupes_urls() {
    let r = |u: &str, s: &str| SearchResult {
        title: u.into(),
        url: u.into(),
        snippet: String::new(),
        source: s.into(),
    };
    let merged = interleave(&[
        vec![r("w1", "wikipedia"), r("w2", "wikipedia")],
        vec![r("b1", "bing"), r("w1", "bing"), r("b3", "bing")],
    ]);
    let urls: Vec<_> = merged.iter().map(|m| m.url.as_str()).collect();
    assert_eq!(urls, ["w1", "b1", "w2", "b3"]);
    assert_eq!(merged[0].source, "wikipedia");
}

/// AGE-495: DDG's 202 bot-check page has no `result-link` anchors, so it
/// parses to zero results just like a genuine empty search — the
/// "anomaly"/"challenge" markers are what tell the two apart.
#[test]
fn test_ddg_challenge_page_is_detected() {
    let challenge_page = r#"<html><body>
            <div id="anomaly-modal">
                Unfortunately, bots use DuckDuckGo too. Please complete the challenge below.
            </div>
        </body></html>"#;
    assert!(parse_ddg_lite_results(challenge_page, 5).is_empty());
    assert!(looks_like_ddg_challenge_page(challenge_page));
}

#[test]
fn test_ddg_genuine_no_results_is_not_a_challenge_page() {
    let no_results_page = "<html><body>No results.</body></html>";
    assert!(parse_ddg_lite_results(no_results_page, 5).is_empty());
    assert!(!looks_like_ddg_challenge_page(no_results_page));
}

/// AGE-508: the Bing request asks for English results / US ranking
/// (`setlang`/`cc`) instead of letting Bing guess locale from IP, and
/// still carries the query text — checked on the actual built request
/// URL, not just the parameter tuple, since `RequestBuilder::query`
/// could in principle be wired up wrong.
#[test]
fn test_bing_request_includes_setlang_and_cc() {
    assert_eq!(
        bing_query_params("rust lang"),
        [("q", "rust lang"), ("setlang", "en"), ("cc", "US")]
    );

    let client = crate::services::http_client::browser_client(1);
    let request = client
        .get("https://www.bing.com/search")
        .query(&bing_query_params("rust lang"))
        .build()
        .unwrap();
    let query = request.url().query().unwrap_or("");
    assert!(
        query.contains("q=rust+lang") || query.contains("q=rust%20lang"),
        "got {query}"
    );
    assert!(query.contains("setlang=en"), "got {query}");
    assert!(query.contains("cc=US"), "got {query}");
}

/// AGE-495: Bing HTML fallback, kept working when DDG serves a challenge.
#[test]
fn test_parse_bing_results_basic() {
    let html = r#"<html><body>
            <ol id="b_results">
                <li class="b_algo">
                    <h2><a href="https://example.com/one">First Result</a></h2>
                    <div class="b_caption"><p>First snippet text.</p></div>
                </li>
                <li class="b_algo">
                    <h2><a href="https://example.com/two">Second Result</a></h2>
                    <div class="b_caption"><p>Second snippet text.</p></div>
                </li>
            </ol>
        </body></html>"#;
    let results = parse_bing_results(html, 5);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].url, "https://example.com/one");
    assert_eq!(results[0].title, "First Result");
    assert_eq!(results[0].snippet, "First snippet text.");
    assert_eq!(results[1].url, "https://example.com/two");
    assert_eq!(results[1].title, "Second Result");
}

/// AGE-506 (1): every real Bing href is an HTML-escaped `ck/a` tracking
/// redirect; the model needs the destination, not the redirect.
#[test]
fn test_parse_bing_results_decodes_redirect_href() {
    let html = r#"<li class="b_algo"><h2><a href="https://www.bing.com/ck/a?!&amp;&amp;p=abc123&amp;u=a1aHR0cHM6Ly93d3cuYnJpdGlzaG11c2V1bS5vcmcvY29sbGVjdGlvbg&amp;ntb=1">The British Museum</a></h2>
            <div class="b_caption"><p>Collection of the British Museum.</p></div></li>"#;
    let results = parse_bing_results(html, 5);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].url, "https://www.britishmuseum.org/collection");
}

/// The exact payload shape observed in the wild (AGE-506 evidence).
#[test]
fn test_decode_bing_redirect_matches_observed_payload() {
    let href = "https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9lbi53aWtpcGVkaWEub3JnL3dpa2kvVGhl&ntb=1";
    assert_eq!(
        decode_bing_redirect(href),
        "https://en.wikipedia.org/wiki/The"
    );
}

#[test]
fn test_decode_bing_redirect_leaves_direct_links_alone() {
    let href = "https://example.com/one";
    assert_eq!(decode_bing_redirect(href), href);
}

/// Best effort: a redirect we can't decode must degrade to the raw href,
/// never fail the whole search.
#[test]
fn test_decode_bing_redirect_falls_back_on_malformed_payload() {
    for href in [
        "https://www.bing.com/ck/a?p=abc&ntb=1", // no u= at all
        "https://www.bing.com/ck/a?u=a1!!!not-base64!!!", // undecodable
        "https://www.bing.com/ck/a?u=a1bm90IGEgdXJs", // decodes to "not a url"
        "https://www.bing.com/ck/a",             // no query string
    ] {
        assert_eq!(decode_bing_redirect(href), href, "href: {href}");
    }
}

/// AGE-506 (2): decoy results parse perfectly but have nothing to do with
/// the query, the same way the DDG challenge page parses to nothing.
#[test]
fn test_bing_decoy_results_are_detected() {
    let decoys = vec![
        SearchResult {
            title: "British Airways | Book flights".to_string(),
            url: "https://www.britishairways.com/".to_string(),
            snippet: "Find cheap flights and book online.".to_string(),
            source: "bing".to_string(),
        },
        SearchResult {
            title: "Quiz Widget".to_string(),
            url: "https://quizwidget.example/".to_string(),
            snippet: "Add a quiz to your page.".to_string(),
            source: "bing".to_string(),
        },
    ];
    assert!(!results_match_query("Virtue restaurant Chicago", &decoys));
}

#[test]
fn test_bing_relevant_results_pass_the_guard() {
    let real = vec![SearchResult {
        title: "The British Museum".to_string(),
        url: "https://www.britishmuseum.org/collection".to_string(),
        snippet: "Explore the collection.".to_string(),
        source: "bing".to_string(),
    }];
    assert!(results_match_query("British Museum opening hours", &real));
    // A term may match through the decoded URL or the snippet alone.
    assert!(results_match_query("britishmuseum collection", &real));
}

#[test]
fn test_query_without_content_terms_is_not_judged() {
    let results = vec![SearchResult {
        title: "Quiz Widget".to_string(),
        url: "https://quizwidget.example/".to_string(),
        snippet: "Add a quiz to your page.".to_string(),
        source: "bing".to_string(),
    }];
    assert!(results_match_query("who won", &results));
}

/// AGE-511: a decoy page that happens to contain the stopword "what"
/// (which is 4+ characters and previously counted as a content term)
/// must not be waved through — "what" carries no search-relevance
/// signal, unlike "capital" or "france".
#[test]
fn test_stopword_only_overlap_is_rejected_as_decoy() {
    let decoys = vec![SearchResult {
        title: "BTS World Tour Tickets".to_string(),
        url: "https://tickets.example/bts".to_string(),
        snippet: "See what fans are saying about the tour.".to_string(),
        source: "bing".to_string(),
    }];
    assert!(!results_match_query(
        "what is the capital of France",
        &decoys
    ));
}

/// Same query as above, but a result that actually shares a real
/// content term ("france"/"capital") with the query must still pass.
#[test]
fn test_real_content_term_still_passes_alongside_stopwords() {
    let real = vec![SearchResult {
        title: "Paris - Wikipedia".to_string(),
        url: "https://en.wikipedia.org/wiki/Paris".to_string(),
        snippet: "Paris is the capital and most populous city of France.".to_string(),
        source: "bing".to_string(),
    }];
    assert!(results_match_query("what is the capital of France", &real));
}

/// A query built entirely from stopwords has no content terms left,
/// so it can't be judged and passes unjudged, same as a too-short query.
#[test]
fn test_query_of_only_stopwords_is_not_judged() {
    let results = vec![SearchResult {
        title: "Quiz Widget".to_string(),
        url: "https://quizwidget.example/".to_string(),
        snippet: "Add a quiz to your page.".to_string(),
        source: "bing".to_string(),
    }];
    assert!(results_match_query("what should this have been", &results));
}

/// AGE-506 (3): real Bing output carries numeric references and accented
/// Latin entities the old six-entry table passed through unrendered.
#[test]
fn test_strip_html_tags_decodes_numeric_and_named_entities() {
    assert_eq!(
        strip_html_tags("caf&#233; &#0183; r&eacute;sum&eacute;"),
        "café · résumé"
    );
    assert_eq!(strip_html_tags("&#x27;quoted&#x27;"), "'quoted'");
    assert_eq!(
        strip_html_tags("2024 &ndash; 2025 &hellip;"),
        "2024 – 2025 …"
    );
    assert_eq!(
        strip_html_tags("&copy; M&uuml;ller &amp; S&oslash;n"),
        "© Müller & Søn"
    );
    assert_eq!(strip_html_tags("a&nbsp;b"), "a b");
}

#[test]
fn test_decode_html_entities_leaves_unknown_and_bare_ampersands() {
    assert_eq!(decode_html_entities("AT&T and Q&A"), "AT&T and Q&A");
    assert_eq!(decode_html_entities("&notareal;"), "&notareal;");
    // Single pass: an escaped entity stays escaped text.
    assert_eq!(decode_html_entities("&amp;lt;"), "&lt;");
}

#[test]
fn test_parse_bing_results_respects_max_results() {
    let html = r#"<li class="b_algo"><h2><a href="https://a.com">A</a></h2><div class="b_caption"><p>a</p></div></li>
            <li class="b_algo"><h2><a href="https://b.com">B</a></h2><div class="b_caption"><p>b</p></div></li>"#;
    let results = parse_bing_results(html, 1);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].url, "https://a.com");
}

/// Serve `responses` on loopback, one raw HTTP response per accepted
/// connection (`connection: close`); with `repeat` the last one is
/// served for every further connection.
async fn scripted_server(responses: Vec<String>, repeat: bool) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut served = 0;
        loop {
            let index = if repeat {
                served.min(responses.len() - 1)
            } else if served < responses.len() {
                served
            } else {
                break;
            };
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 16384];
            let _ = socket.read(&mut buf).await;
            let _ = socket.write_all(responses[index].as_bytes()).await;
            let _ = socket.shutdown().await;
            served += 1;
        }
    });
    format!("http://{addr}/start")
}

fn redirect_to(location: &str) -> String {
    format!(
        "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
    )
}

#[tokio::test]
async fn page_fetch_refuses_a_redirect_to_a_refused_address() {
    let server_url = scripted_server(
        vec![redirect_to("http://169.254.169.254/latest/meta-data/")],
        false,
    )
    .await;
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorder = asked.clone();
    let result = get_following_checked_redirects(
        &crate::services::http_client::no_redirect_client(5),
        &server_url,
        "test",
        move |hop| {
            let recorder = recorder.clone();
            async move {
                recorder.lock().unwrap().push(hop.clone());
                !hop.contains("169.254.169.254")
            }
        },
    )
    .await;
    assert!(result.is_none());
    assert_eq!(
        *asked.lock().unwrap(),
        vec![
            server_url,
            "http://169.254.169.254/latest/meta-data/".to_string()
        ]
    );
}

#[tokio::test]
async fn page_fetch_follows_an_allowed_redirect() {
    let server_url = scripted_server(
        vec![
            redirect_to("/next"),
            "HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello".to_string(),
        ],
        false,
    )
    .await;
    let (final_url, response) = get_following_checked_redirects(
        &crate::services::http_client::no_redirect_client(5),
        &server_url,
        "test",
        |_| async { true },
    )
    .await
    .expect("redirect is followed");
    assert!(final_url.ends_with("/next"), "{final_url}");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, "hello");
}

#[tokio::test]
async fn page_fetch_gives_up_after_too_many_redirects() {
    let server_url = scripted_server(vec![redirect_to("/again")], true).await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        get_following_checked_redirects(
            &crate::services::http_client::no_redirect_client(5),
            &server_url,
            "test",
            |_| async { true },
        ),
    )
    .await;
    assert!(matches!(result, Ok(None)));
}

/// AGE-1095: a page that never ends is read only up to MAX_PAGE_BYTES,
/// and the read returns without waiting for the server to close.
#[tokio::test]
async fn page_fetch_stops_reading_at_the_page_cap() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 16384];
        let _ = socket.read(&mut buf).await;
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nconnection: close\r\n\r\n")
            .await;
        let _ = socket.write_all(&vec![b'a'; MAX_PAGE_BYTES + 4096]).await;
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    });
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        get_following_checked_redirects(
            &crate::services::http_client::no_redirect_client(5),
            &format!("http://{addr}/page"),
            "test",
            |_| async { true },
        ),
    )
    .await
    .expect("the read does not wait for the server to close");
    let (_, response) = result.expect("the page is read up to the cap");
    assert_eq!(response.status, 200);
    assert_eq!(response.body.len(), MAX_PAGE_BYTES);
}
