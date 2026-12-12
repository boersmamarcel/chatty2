use super::*;

/// Round-robin merge (first of each list, then second of each, …), keeping
/// the first occurrence of each URL.
pub(super) fn interleave(lists: &[Vec<SearchResult>]) -> Vec<SearchResult> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let longest = lists.iter().map(Vec::len).max().unwrap_or(0);
    for i in 0..longest {
        for list in lists {
            if let Some(r) = list.get(i)
                && seen.insert(r.url.clone())
            {
                out.push(r.clone());
            }
        }
    }
    out
}

/// Function words that carry no search signal in a question. Unlike
/// `STOPWORDS` (decoy detection) this includes short words, because here
/// they are removed from the query, not merely ignored in a match.
pub(super) const QUERY_STOPWORDS: &[&str] = &[
    "a", "an", "the", "of", "in", "on", "at", "to", "for", "by", "with", "from", "as", "and", "or",
    "is", "was", "are", "were", "be", "been", "did", "do", "does", "has", "have", "had", "who",
    "whom", "whose", "what", "which", "when", "where", "why", "how", "that", "this", "these",
    "those", "it", "its", "his", "her", "their", "they", "he", "she", "i", "my", "me", "you",
    "your", "we", "our", "name", "named", "first", "last", "year", "month", "day", "exact",
    "exactly", "specific", "many", "much", "number", "during", "after", "before", "into", "about",
    "than", "then", "there", "also", "only", "same", "other", "one",
];

/// Reduce a natural-language question to Wikipedia search syntax: content
/// words (order kept, duplicates dropped) joined with ` OR `, capped at
/// [`MAX_WIKIPEDIA_QUERY_CHARS`]. A query with no content words is passed
/// through unchanged.
pub(super) fn wikipedia_query(query: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out = String::new();
    for word in query.split_whitespace() {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric());
        let lower = word.to_lowercase();
        if word.is_empty() || QUERY_STOPWORDS.contains(&lower.as_str()) || !seen.insert(lower) {
            continue;
        }
        let sep = if out.is_empty() { "" } else { " OR " };
        if out.len() + sep.len() + word.len() > MAX_WIKIPEDIA_QUERY_CHARS {
            break;
        }
        out.push_str(sep);
        out.push_str(word);
    }
    if out.is_empty() {
        query.to_string()
    } else {
        out
    }
}

/// Parse search results from DuckDuckGo lite HTML.
///
/// DDG lite returns a simple table-based HTML page. Each result has:
/// - A `<a class="result-link">` anchor with href and title text
/// - A `<td class="result-snippet">` cell with the snippet text
pub(super) fn parse_ddg_lite_results(html: &str, max_results: usize) -> Vec<SearchResult> {
    // DDG lite now single-quotes these class attributes (seen 2026-09-23);
    // accept both styles rather than silently parsing a real page to nothing.
    let html = &html
        .replace("class='result-link'", "class=\"result-link\"")
        .replace("class='result-snippet'", "class=\"result-snippet\"");
    let mut results = Vec::new();

    // Extract all result links: <a class="result-link" href="...">Title</a>
    let mut pos = 0;
    while results.len() < max_results {
        // Find next result-link anchor
        let link_marker = "class=\"result-link\"";
        let Some(link_start) = html[pos..].find(link_marker) else {
            break;
        };
        let link_start = pos + link_start;

        // Find the href attribute within this anchor tag regardless of
        // attribute ordering, e.g. either `class=... href=...` or `href=... class=...`.
        let tag_start = html[..link_start].rfind('<').unwrap_or(link_start);
        let Some(_tag_end_offset) = html[link_start..].find('>') else {
            pos = link_start + link_marker.len();
            continue;
        };

        // Search for href in the full anchor tag (up to >) so attribute order doesn't matter
        let tag_end = html[tag_start..]
            .find('>')
            .map(|p| tag_start + p)
            .unwrap_or(link_start + link_marker.len());

        // Extract href value
        let href_marker = "href=\"";
        let url = if let Some(href_pos) = html[tag_start..tag_end].find(href_marker) {
            let href_value_start = tag_start + href_pos + href_marker.len();
            if let Some(href_end) = html[href_value_start..].find('"') {
                html[href_value_start..href_value_start + href_end].to_string()
            } else {
                pos = link_start + link_marker.len();
                continue;
            }
        } else {
            pos = link_start + link_marker.len();
            continue;
        };

        // Result hrefs are `//duckduckgo.com/l/?uddg=<real url>` redirects;
        // ads go through `y.js` and stay non-http, so they are skipped below.
        let url = decode_ddg_redirect(&url);

        // Skip non-http URLs (DDG internal links)
        if !url.starts_with("http") {
            pos = link_start + link_marker.len();
            continue;
        }

        // Extract anchor text (title) — between > and </a>
        let anchor_close = html[link_start..].find('>');
        let title = if let Some(close_pos) = anchor_close {
            let text_start = link_start + close_pos + 1;
            if let Some(end_anchor) = html[text_start..].find("</a>") {
                strip_html_tags(&html[text_start..text_start + end_anchor])
                    .trim()
                    .to_string()
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        // Find the next result-snippet after this link
        let snippet_marker = "class=\"result-snippet\"";
        let snippet = if let Some(snip_start) = html[link_start..].find(snippet_marker) {
            let snip_start = link_start + snip_start;
            if let Some(td_close) = html[snip_start..].find('>') {
                let text_start = snip_start + td_close + 1;
                if let Some(td_end) = html[text_start..].find("</td>") {
                    let raw = strip_html_tags(&html[text_start..text_start + td_end]);
                    truncate_snippet(raw.trim())
                } else {
                    String::new()
                }
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        if !url.is_empty() && !title.is_empty() {
            results.push(SearchResult {
                title,
                url,
                snippet,
                source: "duckduckgo".to_string(),
            });
        }

        pos = link_start + link_marker.len();
    }

    results
}

/// Resolve a DDG lite result href (`//duckduckgo.com/l/?uddg=<pct-encoded
/// url>&amp;rut=…`) to its destination; anything else is returned as found.
fn decode_ddg_redirect(href: &str) -> String {
    let href = decode_html_entities(href);
    if !href.contains("duckduckgo.com/l/?") {
        return href;
    }
    let absolute = if href.starts_with("//") {
        format!("https:{href}")
    } else {
        href.clone()
    };
    reqwest::Url::parse(&absolute)
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "uddg")
                .map(|(_, v)| v.into_owned())
        })
        .filter(|u| u.starts_with("http"))
        .unwrap_or(href)
}

/// Whether a DuckDuckGo lite response with no parsed results looks like the
/// JS "anomaly"/"challenge" bot-check page rather than a genuine zero-result
/// search (AGE-495).
pub(super) fn looks_like_ddg_challenge_page(html: &str) -> bool {
    let lower = html.to_lowercase();
    lower.contains("anomaly") || lower.contains("challenge")
}

/// Query parameters for a Bing search request.
///
/// `setlang`/`cc` ask Bing for English results/UI and US ranking instead of
/// guessing locale from the requester's IP (AGE-508); complementary to the
/// `Accept-Language` header the shared HTTP client builders now send
/// (`services::http_client`).
pub(super) fn bing_query_params(query: &str) -> [(&str, &str); 3] {
    [("q", query), ("setlang", "en"), ("cc", "US")]
}

/// Parse search results from a Bing HTML results page.
///
/// Each organic result is a `<li class="b_algo">` block containing a
/// `<h2><a href="...">Title</a></h2>` and a `<div class="b_caption"><p>snippet</p>`.
pub(super) fn parse_bing_results(html: &str, max_results: usize) -> Vec<SearchResult> {
    let mut results = Vec::new();
    let mut pos = 0;

    while results.len() < max_results {
        let block_marker = "class=\"b_algo\"";
        let Some(block_start) = html[pos..].find(block_marker) else {
            break;
        };
        let block_start = pos + block_start;
        // Bound this block by the start of the next one (or end of document)
        // so title/snippet extraction doesn't bleed into later results.
        let block_end = html[block_start + block_marker.len()..]
            .find(block_marker)
            .map(|p| block_start + block_marker.len() + p)
            .unwrap_or(html.len());
        let block = &html[block_start..block_end];
        pos = block_end;

        let Some(h2_start) = block.find("<h2") else {
            continue;
        };
        let after_h2 = &block[h2_start..];

        let href_marker = "href=\"";
        let Some(href_pos) = after_h2.find(href_marker) else {
            continue;
        };
        let href_value_start = href_pos + href_marker.len();
        let Some(href_end) = after_h2[href_value_start..].find('"') else {
            continue;
        };
        let url = decode_bing_redirect(&after_h2[href_value_start..href_value_start + href_end]);
        if !url.starts_with("http") {
            continue;
        }

        let title = extract_anchor_title(after_h2).unwrap_or_default();
        let snippet = extract_bing_caption_snippet(block).unwrap_or_default();

        if !url.is_empty() && !title.is_empty() {
            results.push(SearchResult {
                title,
                url,
                snippet,
                source: "bing".to_string(),
            });
        }
    }

    results
}

/// Resolve a Bing result href to the page it actually points at.
///
/// Bing wraps every organic result in a tracking redirect shaped
/// `https://www.bing.com/ck/a?...&u=a1<base64url of the real URL>&ntb=1`, and
/// the source page carries it HTML-escaped (`&amp;`). Without this the model
/// only ever sees the redirect and has to guess URLs from titles (AGE-506).
///
/// Best effort: anything that is not that exact shape — a direct link, a
/// changed redirect format, a payload that is not base64url of a URL — falls
/// back to the href as found rather than failing the search.
pub(super) fn decode_bing_redirect(href: &str) -> String {
    decode_bing_redirect_inner(href).unwrap_or_else(|| href.to_string())
}

fn decode_bing_redirect_inner(href: &str) -> Option<String> {
    let unescaped = decode_html_entities(href);
    if !unescaped.contains("bing.com/ck/a") {
        return None;
    }
    let query = unescaped.split_once('?')?.1;
    let u = query
        .split('&')
        .find_map(|param| param.strip_prefix("u="))?;
    // Bing prefixes the base64url payload with a two-character scheme tag.
    let payload = u.strip_prefix("a1").unwrap_or(u);
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let url = String::from_utf8(bytes).ok()?;
    url.starts_with("http").then_some(url)
}

/// Common English stopwords long enough (4+ characters) to otherwise pass
/// the length filter in `results_match_query` despite carrying no real
/// search-relevance signal (AGE-511). A Bing decoy page's boilerplate is
/// likely to contain one of these purely by chance, which is how "what is
/// the capital of France" got waved through on the word "what" alone.
const STOPWORDS: &[&str] = &[
    "this", "that", "these", "those", "what", "which", "when", "where", "while", "have", "will",
    "does", "were", "from", "with", "into", "about", "your", "their", "they", "them", "then",
    "than", "also", "been", "being", "would", "could", "should", "there", "here", "some", "such",
    "only", "just", "very", "much", "many", "most", "more", "over", "under", "between", "during",
    "after", "before", "through", "both", "each",
];

/// Whether any parsed result plausibly belongs to `query`: one content term
/// (a word of 4+ characters, excluding common stopwords) of the query
/// occurring in some result's title, snippet or URL is enough. A query with
/// no such term left (e.g. "who won", or a query that is entirely stopwords)
/// can't be judged this way and passes.
pub(super) fn results_match_query(query: &str, results: &[SearchResult]) -> bool {
    let terms: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|word| word.chars().count() >= 4 && !STOPWORDS.contains(&word.as_str()))
        .collect();
    if terms.is_empty() {
        return true;
    }
    results.iter().any(|result| {
        let haystack = format!("{} {} {}", result.title, result.snippet, result.url).to_lowercase();
        terms.iter().any(|term| haystack.contains(term))
    })
}

/// Extract the anchor text of the first `<a ...>...</a>` in `html`, with
/// tags stripped and whitespace trimmed.
fn extract_anchor_title(html: &str) -> Option<String> {
    let tag_close = html.find('>')?;
    let text_start = tag_close + 1;
    let end_anchor = html[text_start..].find("</a>")?;
    Some(
        strip_html_tags(&html[text_start..text_start + end_anchor])
            .trim()
            .to_string(),
    )
}

/// Extract the snippet text from a Bing result block's `<div class="b_caption"><p>...</p>`.
fn extract_bing_caption_snippet(block: &str) -> Option<String> {
    let caption_start = block.find("b_caption")?;
    let p_start = caption_start + block[caption_start..].find("<p")?;
    let text_start = p_start + block[p_start..].find('>')? + 1;
    let p_end = block[text_start..].find("</p>")?;
    Some(truncate_snippet(
        strip_html_tags(&block[text_start..text_start + p_end]).trim(),
    ))
}

/// Lightweight HTML tag stripper that decodes common entities.
/// Used for short search-result snippets where script/style blocks and
/// block-level whitespace handling are unnecessary. For full HTML-to-text
/// conversion see `fetch_tool::html_to_text`.
pub(super) fn strip_html_tags(html: &str) -> String {
    let mut result = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => result.push(ch),
            _ => {}
        }
    }
    decode_html_entities(&result)
}

/// GET `url` with a client that does not follow redirects, following up to
/// MAX_PAGE_REDIRECTS of them here. Every URL, the first and each
/// redirect target, must pass `allowed` before it is requested; `None` if
/// one does not, on a transport error, or after too many hops (AGE-532).
/// The final body is read at most to [`MAX_PAGE_BYTES`].
pub(super) async fn get_following_checked_redirects<F, Fut>(
    client: &reqwest::Client,
    url: &str,
    user_agent: &str,
    allowed: F,
) -> Option<(String, RawResponse)>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut current = url.to_string();
    for _ in 0..=MAX_PAGE_REDIRECTS {
        if !allowed(current.clone()).await {
            return None;
        }
        let response = client
            .get(&current)
            .header(reqwest::header::USER_AGENT, user_agent)
            .send()
            .await
            .ok()?;
        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(location) = response.headers().get(reqwest::header::LOCATION)
        {
            let location = location.to_str().ok()?;
            current = reqwest::Url::parse(&current)
                .ok()?
                .join(location)
                .ok()?
                .to_string();
            continue;
        }
        // At most MAX_PAGE_BYTES of the body is read; the rest is never
        // buffered (AGE-548, AGE-1095).
        let (body, _cut) = crate::tools::fetch_tool::read_text_capped(response, MAX_PAGE_BYTES)
            .await
            .ok()?;
        return Some((current, RawResponse { status, body }));
    }
    None
}

pub(super) fn is_success(status: u16) -> bool {
    (200..300).contains(&status)
}

/// `429 Too Many Requests`, as `reqwest::StatusCode` displays it.
pub(super) fn status_text(status: u16) -> String {
    reqwest::StatusCode::from_u16(status)
        .map(|s| s.to_string())
        .unwrap_or_else(|_| status.to_string())
}

/// Truncate a snippet to a maximum length at a word boundary
pub(super) fn truncate_snippet(s: &str) -> String {
    if s.chars().count() <= MAX_SNIPPET_LENGTH {
        return s.to_string();
    }

    let truncated = s.chars().take(MAX_SNIPPET_LENGTH).collect::<String>();
    if let Some(last_space) = truncated.rfind(' ') {
        format!("{}...", &truncated[..last_space])
    } else {
        format!("{}...", truncated)
    }
}
