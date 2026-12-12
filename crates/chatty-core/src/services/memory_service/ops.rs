use super::*;

#[cfg(feature = "memory")]
pub(super) fn handle_search(
    memvid: &mut Memvid,
    query: &str,
    top_k: usize,
) -> Result<Vec<MemoryHit>> {
    let Some(any_word) = any_word_query(query) else {
        return Ok(Vec::new());
    };
    let request = make_search_request(&any_word, top_k, SNIPPET_CHARS);

    let response = match memvid.search(request) {
        Ok(resp) => resp,
        Err(e) => {
            warn!(error = ?e, query = %query, "Memory search returned error, treating as empty");
            return Ok(Vec::new());
        }
    };

    let hits: Vec<MemoryHit> = response
        .hits
        .into_iter()
        .map(|hit| MemoryHit {
            text: hit.text,
            title: hit.title,
            score: hit.score.unwrap_or(0.0),
            source: Some(MemoryHitSource::Memory),
            frame_id: Some(hit.frame_id),
        })
        .collect();

    info!(
        query = %query,
        top_k = top_k,
        hit_count = hits.len(),
        total_hits = response.total_hits,
        "Memory search completed"
    );

    Ok(hits)
}

/// List all memory entries without a search query by iterating frames directly.
///
/// Returns up to `limit` entries in reverse order (newest first).
/// Uses `frame_by_id` + `frame_text_by_id` to read title and content,
/// avoiding the Tantivy search path which rejects empty queries.
#[cfg(feature = "memory")]
pub(super) fn handle_list_all(memvid: &mut Memvid, limit: usize) -> Result<Vec<MemoryHit>> {
    let count = memvid.frame_count();
    if count == 0 {
        return Ok(Vec::new());
    }

    let mut hits = Vec::with_capacity(limit.min(count));

    // Iterate newest-first (highest frame ID first)
    for frame_id in (0..count as u64).rev().take(limit) {
        let frame = match memvid.frame_by_id(frame_id) {
            Ok(f) => f,
            Err(_) => continue,
        };

        // Prefer search_text (set explicitly by handle_remember), fall back to
        // frame_text_by_id, which reads the stored text back from the frame
        // (it does not run memvid's extraction pipeline).
        let text = if let Some(ref st) = frame.search_text {
            st.clone()
        } else {
            match memvid.frame_text_by_id(frame_id) {
                Ok(t) => t,
                Err(_) => continue,
            }
        };

        hits.push(MemoryHit {
            text,
            title: frame.title.clone(),
            score: 0.0,
            source: Some(MemoryHitSource::Memory),
            frame_id: Some(frame_id),
        });
    }

    info!(
        total_frames = count,
        returned = hits.len(),
        "Listed all memories"
    );

    Ok(hits)
}

/// Put options for a memory: the content is plain text and is stored as text,
/// never run through memvid's extraction pipeline.
///
/// memvid's `put_internal` runs its extractor when
/// `need_search_text || need_metadata || auto_tag`, and the extractor routes
/// the bytes by content sniffing: text that starts with `%PDF` goes to lopdf,
/// whose nested-array recursion (RUSTSEC-2026-0187) can overflow the stack and
/// abort the process (AGE-1080). Each of the three inputs is turned off here:
/// - `search_text` is the content itself (tantivy indexes it directly; the
///   extractor could also produce empty text for short entries), so
///   `need_search_text` is false for any content that is not blank;
/// - `metadata` names the content `text/plain`, so `need_metadata` is false;
/// - `auto_tag(false)`: memvid's derived keyword tags, labels and dates are
///   not added (the caller's own `tags` still are).
#[cfg(feature = "memory")]
pub(super) fn remember_put_options(
    content: &str,
    title: Option<&str>,
    tags: &[(String, String)],
) -> PutOptions {
    let mut builder = PutOptions::builder()
        .search_text(content)
        .metadata(DocMetadata {
            mime: Some("text/plain".to_string()),
            ..DocMetadata::default()
        })
        .auto_tag(false);
    if let Some(t) = title {
        builder = builder.title(t);
    }
    for (key, value) in tags {
        builder = builder.tag(key, value);
    }
    builder.build()
}

#[cfg(feature = "memory")]
pub(super) fn handle_remember(
    memvid: &mut Memvid,
    content: &str,
    title: Option<&str>,
    tags: &[(String, String)],
) -> Result<()> {
    let opts = remember_put_options(content, title, tags);

    memvid
        .put_bytes_with_options(content.as_bytes(), opts)
        .context("Failed to store memory")?;
    memvid.commit().context("Failed to commit memory")?;

    info!(
        title = title.unwrap_or("<untitled>"),
        content_len = content.len(),
        "Stored new memory"
    );

    Ok(())
}

#[cfg(feature = "memory")]
pub(super) fn handle_remember_with_embedding(
    memvid: &mut Memvid,
    content: &str,
    embedding: Vec<f32>,
    title: Option<&str>,
    tags: &[(String, String)],
) -> Result<()> {
    let opts = remember_put_options(content, title, tags);

    memvid
        .put_with_embedding_and_options(content.as_bytes(), embedding, opts)
        .context("Failed to store memory with embedding")?;
    memvid.commit().context("Failed to commit memory")?;

    info!(
        title = title.unwrap_or("<untitled>"),
        content_len = content.len(),
        "Stored new memory with embedding"
    );

    Ok(())
}

#[cfg(feature = "memory")]
pub(super) fn handle_search_vec(
    memvid: &mut Memvid,
    query_embedding: &[f32],
    limit: usize,
) -> Result<Vec<MemoryHit>> {
    let vec_hits = match memvid.search_vec(query_embedding, limit) {
        Ok(hits) => hits,
        Err(e) => {
            warn!(error = ?e, "Vector search returned error, treating as empty");
            return Ok(Vec::new());
        }
    };

    let mut results = Vec::with_capacity(vec_hits.len());
    for hit in vec_hits {
        // Get text content and title from the frame
        let text = match memvid.frame_text_by_id(hit.frame_id) {
            Ok(text) => text,
            Err(e) => {
                warn!(
                    frame_id = hit.frame_id,
                    error = ?e,
                    "Failed to read frame text for vec hit, skipping"
                );
                continue;
            }
        };

        let title = memvid
            .frame_by_id(hit.frame_id)
            .ok()
            .and_then(|f| f.title.clone());

        // Convert L2 distance to a similarity score (1 / (1 + distance)).
        // Lower distance = higher score, range (0, 1].
        let score = 1.0 / (1.0 + hit.distance);

        results.push(MemoryHit {
            text,
            title,
            score,
            source: Some(MemoryHitSource::Memory),
            frame_id: Some(hit.frame_id),
        });
    }

    info!(hit_count = results.len(), "Vector search completed");

    Ok(results)
}

/// Give an entry written before the `MemoryStore` trait (no `chatty.id` tag)
/// a new UUID id and the default `chatty.` tags of a new entry.
#[cfg(feature = "memory")]
pub(super) fn add_legacy_tags(frame: &mut MemoryFrame) {
    if frame.tags.iter().any(|(k, _)| k == ID_TAG) {
        return;
    }
    let created = chrono::DateTime::<chrono::Utc>::from_timestamp(frame.timestamp, 0)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339();
    frame.tags.extend([
        (ID_TAG.to_string(), uuid::Uuid::new_v4().to_string()),
        (SCOPE_TAG.to_string(), "user".to_string()),
        (AUTHOR_TAG.to_string(), "unknown".to_string()),
        (TAINTED_TAG.to_string(), "false".to_string()),
        (CREATED_TAG.to_string(), created),
    ]);
}

/// Read frame `frame_id` if it exists, is active and has readable text.
#[cfg(feature = "memory")]
pub(super) fn read_live_frame(memvid: &mut Memvid, frame_id: u64) -> Option<MemoryFrame> {
    let frame = memvid.frame_by_id(frame_id).ok()?;
    if frame.status != FrameStatus::Active {
        return None;
    }
    // The stored payload is the original text. `search_text` (and so
    // `frame_text_by_id`) is memvid's index text, decorated with title, tags
    // and metadata, so it is only the fallback for an empty payload.
    let payload = memvid.frame_canonical_payload(frame_id).unwrap_or_default();
    let text = if payload.is_empty() {
        frame.search_text.clone()?
    } else {
        String::from_utf8_lossy(&payload).into_owned()
    };
    // `PutOptions::tag(key, value)` fills `extra_metadata[key] = value` and
    // pushes only the key into `tags`, so the pairs live in `extra_metadata`.
    let tags = frame
        .extra_metadata
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Some(MemoryFrame {
        frame_id,
        timestamp: frame.timestamp,
        title: frame.title.clone(),
        text,
        tags,
    })
}

/// Live frames newest first, after skipping `offset`, at most `limit`.
#[cfg(feature = "memory")]
pub(super) fn handle_list_frames(
    memvid: &mut Memvid,
    offset: usize,
    limit: usize,
) -> Result<Vec<MemoryFrame>> {
    let count = memvid.frame_count() as u64;
    Ok((0..count)
        .rev()
        .filter_map(|id| read_live_frame(memvid, id))
        .skip(offset)
        .take(limit)
        .collect())
}

#[cfg(feature = "memory")]
pub(super) fn handle_find_by_tag(
    memvid: &mut Memvid,
    key: &str,
    value: &str,
) -> Result<Option<MemoryFrame>> {
    let count = memvid.frame_count() as u64;
    Ok((0..count)
        .rev()
        .filter_map(|id| read_live_frame(memvid, id))
        .find(|f| f.tags.iter().any(|(k, v)| k == key && v == value)))
}

#[cfg(feature = "memory")]
pub(super) fn handle_stats(memvid: &mut Memvid, path: &Path) -> Result<MemoryStats> {
    let file_size_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let entry_count = memvid.frame_count();

    Ok(MemoryStats {
        entry_count,
        file_size_bytes,
    })
}

/// Turn a free-text query into an OR query over its words.
///
/// memvid's parser joins plain words with AND, so one word missing from an
/// entry hides it. BM25 already ranks entries matching more words higher.
/// Words are runs of letters and digits; everything else (quotes, brackets,
/// `-`, `:` ...) is dropped, as are the operators `and`, `or`, `not`.
/// Returns `None` when no word is left.
#[cfg(feature = "memory")]
pub(super) fn any_word_query(query: &str) -> Option<String> {
    let words: Vec<&str> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .filter(|w| {
            !(w.eq_ignore_ascii_case("and")
                || w.eq_ignore_ascii_case("or")
                || w.eq_ignore_ascii_case("not"))
        })
        .collect();
    if words.is_empty() {
        None
    } else {
        Some(words.join(" OR "))
    }
}

/// Build a SearchRequest with sensible defaults for optional fields.
#[cfg(feature = "memory")]
fn make_search_request(query: &str, top_k: usize, snippet_chars: usize) -> SearchRequest {
    SearchRequest {
        query: query.to_string(),
        top_k,
        snippet_chars,
        uri: None,
        scope: None,
        cursor: None,
        temporal: None,
        as_of_frame: None,
        as_of_ts: None,
        // The sketch pre-filter (a 64-bit simhash within hamming distance 32)
        // narrows the candidates for the full-text index, and an entry it
        // leaves out is never found, even by a whole-word query. The index
        // alone is exact, and a memory file is small.
        no_sketch: true,
        acl_context: None,
        acl_enforcement_mode: Default::default(),
    }
}
