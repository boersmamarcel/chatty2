use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::warn;

use super::save_skill_tool::SKILL_TITLE_PREFIX;
use crate::memory::{MemoryError, MemoryStore, ScoredMemory, SearchQuery};
use crate::services::embedding_service::EmbeddingService;
use crate::services::memory_service::{MemoryHit, MemoryHitSource};
use crate::services::skill_service::SkillService;
use crate::tools::ToolError;

/// Arguments for the search_memory tool
#[derive(Deserialize, Serialize)]
pub struct SearchMemoryToolArgs {
    /// Natural language search query
    pub query: String,
    /// Maximum number of results to return (default: 5)
    #[serde(default)]
    pub top_k: Option<usize>,
}

/// Output from the search_memory tool
#[derive(Debug, Serialize)]
pub struct SearchMemoryToolOutput {
    pub results: Vec<MemoryHit>,
}

/// Tool that allows the agent to search its persistent memory and filesystem skills.
///
/// Searches across all previously stored memories using full-text keyword search
/// (BM25 ranking) and optionally scans workspace/global SKILL.md files. Queries match
/// on exact words, so use specific keywords.
#[derive(Clone)]
pub struct SearchMemoryTool {
    store: Arc<dyn MemoryStore>,
    embedding_service: Option<EmbeddingService>,
    /// Optional skill service for filesystem skill discovery.
    skill_service: Option<SkillService>,
    workspace_dir: Option<PathBuf>,
}

impl SearchMemoryTool {
    pub fn new(
        store: Arc<dyn MemoryStore>,
        embedding_service: Option<EmbeddingService>,
        skill_service: Option<SkillService>,
        workspace_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            store,
            embedding_service,
            skill_service,
            workspace_dir,
        }
    }
}

impl Tool for SearchMemoryTool {
    const NAME: &'static str = "search_memory";
    type Error = ToolError;
    type Args = SearchMemoryToolArgs;
    type Output = SearchMemoryToolOutput;

    fn description(&self) -> String {
        if self.embedding_service.is_some() {
            "Search persistent memory and available skills for previously stored information. \
                 Uses hybrid search: keyword matching (BM25) + semantic similarity. \
                 Also scans filesystem SKILL.md files so you can discover workspace/global skills. \
                 You can use natural language queries — searching 'fruits' will find \
                 memories about bananas, apples, etc."
                .to_string()
        } else {
            "Search persistent memory and available skills for previously stored information. \
                 Use this when you need to recall facts, decisions, user preferences, \
                 or context from past conversations, or when you want to discover if a \
                 reusable procedure (skill) exists for a task. Uses keyword matching (BM25), \
                 so include specific words that are likely in the stored memory."
                .to_string()
        }
    }

    fn parameters(&self) -> serde_json::Value {
        let query_description = if self.embedding_service.is_some() {
            "Natural language query describing what you want to recall or discover. \
                 Both specific keywords and conceptual descriptions work. \
                 Example: 'food preferences' will find memories about specific foods. \
                     Example: 'deployment' may surface a saved skill."
        } else {
            "Keyword query describing what you want to recall or discover. \
                 Use concrete nouns and terms likely present in stored memories. \
                 Example: 'bananas fruit preference' rather than 'what foods does the user like'."
        };

        serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": query_description
                },
                "top_k": {
                    "type": "integer",
                    "description": "Maximum number of results to return (1-20). Defaults to 5."
                }
            },
            "required": ["query", "top_k"]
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
        let top_k = args.top_k.unwrap_or(5);

        // With an embedding service the query carries its vector; if embedding
        // fails the store searches by keywords only.
        let query_embedding: Option<Vec<f32>> = if let Some(ref embed_svc) = self.embedding_service
        {
            match embed_svc.embed(&args.query).await {
                Ok(embedding) => Some(embedding),
                Err(e) => {
                    warn!(error = ?e, "Query embedding failed, using BM25 only");
                    None
                }
            }
        } else {
            None
        };

        let scored = self
            .store
            .search(&SearchQuery {
                text: args.query.clone(),
                embedding: query_embedding.clone(),
                limit: top_k,
            })
            .await
            .map_err(memory_error_to_tool_error)?;
        let memory_results: Vec<MemoryHit> = scored.into_iter().map(hit_from_scored).collect();

        // Scan filesystem skills (if skill service is available)
        let skill_results: Vec<MemoryHit> = if let Some(ref skill_svc) = self.skill_service {
            skill_svc
                .load_hits(
                    &args.query,
                    query_embedding.as_deref(),
                    self.workspace_dir.as_deref(),
                )
                .await
        } else {
            Vec::new()
        };

        let results = select_context_hits(memory_results, skill_results, top_k);

        Ok(SearchMemoryToolOutput { results })
    }
}

/// The tool error for a failed memory operation. A refusal keeps the store's
/// reason as the whole text; other failures read as their cause.
pub(crate) fn memory_error_to_tool_error(error: MemoryError) -> ToolError {
    match error {
        MemoryError::Refused { reason } => ToolError::OperationFailed(reason),
        MemoryError::Backend(e) => ToolError::OperationFailed(e.to_string()),
        e @ MemoryError::NotFound(_) => ToolError::OperationFailed(e.to_string()),
    }
}

/// Convert a store result into the hit shape the model sees.
fn hit_from_scored(scored: ScoredMemory) -> MemoryHit {
    MemoryHit {
        text: scored.entry.text,
        title: scored.entry.title,
        score: scored.score,
        source: Some(MemoryHitSource::Memory),
        frame_id: None,
    }
}

/// Build a context block string from memory hits, partitioned into facts and skills.
///
/// Hits whose title starts with `SKILL_TITLE_PREFIX` are formatted in a separate
/// "skills" block showing only a short description per skill. Filesystem skills
/// can be expanded with `read_skill`; memory-backed skills should be revisited
/// with `search_memory`.
/// Returns `None` when there are no hits to display.
pub fn build_memory_context_block(hits: Vec<MemoryHit>) -> Option<String> {
    if hits.is_empty() {
        return None;
    }

    let (skill_hits, fact_hits): (Vec<_>, Vec<_>) = hits.into_iter().partition(|h| {
        h.title
            .as_deref()
            .map(|t| t.starts_with(SKILL_TITLE_PREFIX))
            .unwrap_or(false)
    });

    let mut block = String::new();

    if !fact_hits.is_empty() {
        block.push_str("[Relevant memories from past conversations]\n");
        for hit in &fact_hits {
            if let Some(ref title) = hit.title {
                block.push_str(&format!("- {}: {}\n", title, hit.text));
            } else {
                block.push_str(&format!("- {}\n", hit.text));
            }
        }
        block.push_str("[End of memories]\n\n");
    }

    if !skill_hits.is_empty() {
        block.push_str("[Relevant skills available]\n");
        block.push_str(
            "For filesystem skills, call `read_skill` with the skill name to get full instructions. For memory-backed skills, use `search_memory` to recall the saved procedure.\n",
        );
        block.push_str(
            "For Python-oriented skills, prefer `uv` for shell package management, or use `execute_code` when you want isolated sandbox execution.\n",
        );
        for hit in &skill_hits {
            let display_name = hit
                .title
                .as_deref()
                .map(|t| t.trim_start_matches(SKILL_TITLE_PREFIX))
                .unwrap_or("unnamed skill");
            let source_hint = match hit.source {
                Some(MemoryHitSource::Memory) => "memory-backed; use `search_memory`",
                Some(MemoryHitSource::WorkspaceSkillFile) => {
                    "workspace skill file; call `read_skill`"
                }
                Some(MemoryHitSource::GlobalSkillFile) => "global skill file; call `read_skill`",
                None => "source unknown",
            };
            let description = skill_description_line(&hit.text);
            block.push_str(&format!(
                "- \"{}\" [{}]: {}\n",
                display_name, source_hint, description
            ));
        }
        block.push_str("[End of skills]\n\n");
    }

    Some(block)
}

/// Extract a single-line description from a skill's stored text.
///
/// For filesystem skills the text is already just the description string.
/// For memory-stored skills (created via `save_skill`) the format is:
/// `Description: <desc>\n1. first step\n…` — strip the prefix and take the first line.
fn skill_description_line(text: &str) -> &str {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("Description:") {
        // Take only the first line of the description value
        rest.trim().lines().next().unwrap_or("")
    } else {
        // Already a plain description (filesystem skill)
        text.lines().next().unwrap_or(text)
    }
}

/// Reciprocal rank fusion constant: a hit at rank `r` adds `1 / (RRF_K + r)`.
const RRF_K: f64 = 60.0;

/// One fused entry: the hit from each list plus its 1-based rank there.
struct Fused {
    lex: Option<(usize, MemoryHit)>,
    vec: Option<(usize, MemoryHit)>,
}

fn dedup_key(hit: &MemoryHit) -> String {
    // First 200 chars avoid an expensive full-text comparison.
    hit.text.chars().take(200).collect()
}

fn same_entry(a: &MemoryHit, b: &MemoryHit) -> bool {
    matches!((a.frame_id, b.frame_id), (Some(x), Some(y)) if x == y) || dedup_key(a) == dedup_key(b)
}

impl Fused {
    fn score(&self) -> f64 {
        let part = |r: &Option<(usize, MemoryHit)>| {
            r.as_ref()
                .map_or(0.0, |(rank, _)| 1.0 / (RRF_K + *rank as f64))
        };
        part(&self.lex) + part(&self.vec)
    }

    fn any_hit(&self) -> &MemoryHit {
        match (&self.lex, &self.vec) {
            (Some((_, h)), _) | (None, Some((_, h))) => h,
            (None, None) => unreachable!("a fused entry has at least one hit"),
        }
    }
}

/// Merge keyword (BM25) and vector search results by reciprocal rank fusion.
///
/// Raw scores of the two lists are not comparable, so only the position in
/// each list counts: an entry's fused score is the sum over the lists it
/// appears in of `1 / (60 + rank)`, rank being 1-based. The same entry is
/// recognised by equal frame id or equal first 200 chars of text. Ties go to
/// the better keyword rank (entries without one come after), then the better
/// vector rank. Returns up to `limit` hits whose `score` is the fused score.
pub fn merge_search_results(
    lex_results: Vec<MemoryHit>,
    vec_results: Vec<MemoryHit>,
    limit: usize,
) -> Vec<MemoryHit> {
    if vec_results.is_empty() {
        return lex_results;
    }
    if lex_results.is_empty() {
        return vec_results.into_iter().take(limit).collect();
    }

    let mut fused: Vec<Fused> = Vec::with_capacity(lex_results.len() + vec_results.len());
    for (i, hit) in lex_results.into_iter().enumerate() {
        let known = fused.iter().any(|f| same_entry(f.any_hit(), &hit));
        if !known {
            fused.push(Fused {
                lex: Some((i + 1, hit)),
                vec: None,
            });
        }
    }
    for (i, hit) in vec_results.into_iter().enumerate() {
        match fused.iter_mut().find(|f| same_entry(f.any_hit(), &hit)) {
            Some(f) => {
                if f.vec.is_none() {
                    f.vec = Some((i + 1, hit));
                }
            }
            None => fused.push(Fused {
                lex: None,
                vec: Some((i + 1, hit)),
            }),
        }
    }

    fused.sort_by(|a, b| {
        let (sa, sb) = (a.score(), b.score());
        if (sa - sb).abs() > 1e-12 {
            return sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal);
        }
        let rank = |r: &Option<(usize, MemoryHit)>| r.as_ref().map_or(usize::MAX, |(n, _)| *n);
        rank(&a.lex)
            .cmp(&rank(&b.lex))
            .then(rank(&a.vec).cmp(&rank(&b.vec)))
    });

    fused
        .into_iter()
        .take(limit)
        .map(|f| {
            let score = f.score() as f32;
            let source = [&f.lex, &f.vec]
                .into_iter()
                .flatten()
                .find_map(|(_, h)| h.source);
            let (_, mut hit) = f.lex.or(f.vec).expect("a fused entry has at least one hit");
            hit.score = score;
            hit.source = source;
            hit
        })
        .collect()
}

fn is_skill_hit(hit: &MemoryHit) -> bool {
    hit.title
        .as_deref()
        .map(|t| t.starts_with(SKILL_TITLE_PREFIX))
        .unwrap_or(false)
}

fn sort_by_score_desc(hits: &mut [MemoryHit]) {
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

pub fn select_context_hits(
    merged_memory_hits: Vec<MemoryHit>,
    filesystem_skill_hits: Vec<MemoryHit>,
    limit: usize,
) -> Vec<MemoryHit> {
    let (mut skill_hits, mut fact_hits): (Vec<_>, Vec<_>) =
        merged_memory_hits.into_iter().partition(is_skill_hit);
    skill_hits.extend(filesystem_skill_hits);

    sort_by_score_desc(&mut fact_hits);
    sort_by_score_desc(&mut skill_hits);

    let mut selected = Vec::with_capacity(limit);
    let prioritized_fact_count = fact_hits.len().min(limit.min(3));
    let prioritized_skill_count = if fact_hits.is_empty() {
        limit.min(skill_hits.len())
    } else {
        (limit - prioritized_fact_count).min(skill_hits.len().min(2))
    };

    let mut remaining_facts = fact_hits.into_iter();
    let mut remaining_skills = skill_hits.into_iter();

    selected.extend(remaining_facts.by_ref().take(prioritized_fact_count));
    selected.extend(remaining_skills.by_ref().take(prioritized_skill_count));

    if selected.len() < limit {
        selected.extend(remaining_facts.by_ref().take(limit - selected.len()));
    }
    if selected.len() < limit {
        selected.extend(remaining_skills.by_ref().take(limit - selected.len()));
    }

    selected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{MemoryEntry, MemoryId, NewMemory, Page, Provenance};
    use crate::services::memory_service::MemoryHit;
    use crate::settings::models::providers_store::ProviderType;
    use std::sync::Mutex;

    /// Answers every search with canned results and records the query.
    #[derive(Default)]
    struct TestStore {
        results: Vec<ScoredMemory>,
        queries: Mutex<Vec<SearchQuery>>,
        fail_with: Option<String>,
    }

    #[async_trait::async_trait]
    impl MemoryStore for TestStore {
        async fn remember(&self, _: NewMemory) -> Result<MemoryId, MemoryError> {
            Ok(MemoryId("id".to_string()))
        }
        async fn search(&self, q: &SearchQuery) -> Result<Vec<ScoredMemory>, MemoryError> {
            self.queries.lock().unwrap().push(q.clone());
            match &self.fail_with {
                Some(reason) => Err(MemoryError::Refused {
                    reason: reason.clone(),
                }),
                None => Ok(self.results.clone()),
            }
        }
        async fn list(&self, _: Page) -> Result<Vec<MemoryEntry>, MemoryError> {
            Ok(Vec::new())
        }
        async fn delete(&self, _: &MemoryId) -> Result<(), MemoryError> {
            Ok(())
        }
        async fn purge(&self) -> Result<(), MemoryError> {
            Ok(())
        }
        async fn export(&self) -> Result<Vec<MemoryEntry>, MemoryError> {
            Ok(Vec::new())
        }
    }

    fn scored(text: &str, title: Option<&str>, score: f32) -> ScoredMemory {
        ScoredMemory {
            entry: MemoryEntry {
                id: MemoryId("1".to_string()),
                text: text.to_string(),
                title: title.map(str::to_string),
                tags: Default::default(),
                provenance: Provenance::default(),
            },
            score,
        }
    }

    fn json_of(literal: &str) -> serde_json::Value {
        serde_json::from_str(literal).unwrap()
    }

    const PLAIN_SCHEMA: &str = r####"{"properties":{"query":{"description":"Keyword query describing what you want to recall or discover. Use concrete nouns and terms likely present in stored memories. Example: 'bananas fruit preference' rather than 'what foods does the user like'.","type":"string"},"top_k":{"description":"Maximum number of results to return (1-20). Defaults to 5.","type":"integer"}},"required":["query","top_k"],"type":"object"}"####;
    const EMBEDDING_SCHEMA: &str = r####"{"properties":{"query":{"description":"Natural language query describing what you want to recall or discover. Both specific keywords and conceptual descriptions work. Example: 'food preferences' will find memories about specific foods. Example: 'deployment' may surface a saved skill.","type":"string"},"top_k":{"description":"Maximum number of results to return (1-20). Defaults to 5.","type":"integer"}},"required":["query","top_k"],"type":"object"}"####;

    /// Copied from the tool as it was before it took `Arc<dyn MemoryStore>`.
    #[test]
    fn parameter_schema_is_unchanged() {
        let store: Arc<dyn MemoryStore> = Arc::new(TestStore::default());
        let plain = SearchMemoryTool::new(store.clone(), None, None, None);
        assert_eq!(plain.parameters(), json_of(PLAIN_SCHEMA));
        let embedding = EmbeddingService::new(&ProviderType::Ollama, "m", None, None).unwrap();
        let semantic = SearchMemoryTool::new(store, Some(embedding), None, None);
        assert_eq!(semantic.parameters(), json_of(EMBEDDING_SCHEMA));
    }

    #[tokio::test]
    async fn search_returns_the_stores_ranking_in_the_model_shape() {
        let store = Arc::new(TestStore {
            results: vec![
                scored("likes tea", Some("Tea"), 0.75),
                scored("likes cake", None, 0.5),
            ],
            ..Default::default()
        });
        let tool = SearchMemoryTool::new(store.clone(), None, None, None);
        let out = tool
            .call(
                &mut ToolContext::new(),
                SearchMemoryToolArgs {
                    query: "tea".to_string(),
                    top_k: Some(4),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&out).unwrap(),
            serde_json::json!({"results": [
                {"text": "likes tea", "title": "Tea", "relevance_score": 0.75, "source": "memory"},
                {"text": "likes cake", "relevance_score": 0.5, "source": "memory"},
            ]})
        );
        let queries = store.queries.lock().unwrap();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].text, "tea");
        assert_eq!(queries[0].limit, 4);
        assert!(queries[0].embedding.is_none());
    }

    #[tokio::test]
    async fn a_refused_search_surfaces_the_reason() {
        let store = Arc::new(TestStore {
            fail_with: Some("x".to_string()),
            ..Default::default()
        });
        let tool = SearchMemoryTool::new(store, None, None, None);
        let err = tool
            .call(
                &mut ToolContext::new(),
                SearchMemoryToolArgs {
                    query: "q".to_string(),
                    top_k: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "x");
    }

    fn fact(title: &str, score: f32) -> MemoryHit {
        MemoryHit {
            text: format!("fact:{title}"),
            title: Some(title.to_string()),
            score,
            source: Some(MemoryHitSource::Memory),
            frame_id: None,
        }
    }

    fn saved_skill(name: &str, score: f32) -> MemoryHit {
        MemoryHit {
            text: format!("Description: {name}"),
            title: Some(format!("{SKILL_TITLE_PREFIX}{name}")),
            score,
            source: Some(MemoryHitSource::Memory),
            frame_id: None,
        }
    }

    fn file_skill(name: &str, score: f32) -> MemoryHit {
        MemoryHit {
            text: format!("# {name}"),
            title: Some(format!("{SKILL_TITLE_PREFIX}{name}")),
            score,
            source: Some(MemoryHitSource::WorkspaceSkillFile),
            frame_id: None,
        }
    }

    #[test]
    fn select_context_hits_prioritizes_facts_before_extra_skills() {
        let selected = select_context_hits(
            vec![
                fact("Fact A", 0.91),
                fact("Fact B", 0.87),
                fact("Fact C", 0.81),
                fact("Fact D", 0.75),
                saved_skill("Saved skill", 0.99),
            ],
            vec![
                file_skill("File skill", 0.95),
                file_skill("File skill 2", 0.93),
            ],
            5,
        );

        let titles: Vec<_> = selected
            .iter()
            .map(|hit| hit.title.clone().unwrap_or_default())
            .collect();
        assert_eq!(
            titles,
            vec![
                "Fact A",
                "Fact B",
                "Fact C",
                "[SKILL] Saved skill",
                "[SKILL] File skill"
            ]
        );
    }

    #[test]
    fn build_memory_context_block_includes_skill_source_hints() {
        let block =
            build_memory_context_block(vec![saved_skill("deploy", 0.9), file_skill("lint", 0.8)])
                .expect("context block");

        assert!(block.contains("memory-backed; use `search_memory`"));
        assert!(block.contains("workspace skill file; call `read_skill`"));
        assert!(block.contains("prefer `uv` for shell package management"));
    }

    #[test]
    fn context_block_extracts_description_from_memory_skill() {
        // Memory-stored skills have "Description: <desc>\n1. step…" format
        let hits = vec![saved_skill("deploy", 0.9)];
        let block = build_memory_context_block(hits).unwrap();
        assert!(block.contains("\"deploy\" [memory-backed; use `search_memory`]: deploy"));
        // Steps should not appear in the context block
        assert!(!block.contains("1. Build."));
    }

    #[test]
    fn context_block_still_shows_facts() {
        let hits = vec![fact("user pref", 0.8)];
        let block = build_memory_context_block(hits).unwrap();
        assert!(block.contains("[Relevant memories from past conversations]"));
        assert!(block.contains("fact:user pref"));
    }

    #[test]
    fn skill_description_line_strips_prefix_from_memory_format() {
        let text = "Description: Short desc.\n1. Step one.\n2. Step two.";
        assert_eq!(skill_description_line(text), "Short desc.");
    }

    #[test]
    fn skill_description_line_passthrough_for_plain_text() {
        // Filesystem skill already has just a description
        let text = "Runs the full build pipeline.";
        assert_eq!(
            skill_description_line(text),
            "Runs the full build pipeline."
        );
    }

    fn mh(text: &str, score: f32) -> MemoryHit {
        MemoryHit {
            text: text.to_string(),
            title: None,
            score,
            source: Some(MemoryHitSource::Memory),
            frame_id: None,
        }
    }

    fn texts(hits: &[MemoryHit]) -> Vec<&str> {
        hits.iter().map(|h| h.text.as_str()).collect()
    }

    fn rrf_case_one(limit: usize) -> Vec<MemoryHit> {
        merge_search_results(
            vec![mh("A", 12.0), mh("B", 9.0), mh("C", 2.0)],
            vec![mh("C", 0.99), mh("D", 0.95), mh("A", 0.90)],
            limit,
        )
    }

    #[test]
    fn rrf_orders_by_fused_rank_not_raw_score() {
        assert_eq!(texts(&rrf_case_one(3)), vec!["A", "C", "B"]);
    }

    #[test]
    fn rrf_ties_prefer_keyword_rank_then_entries_without_one() {
        let out = merge_search_results(
            vec![mh("A", 0.4), mh("B", 0.3)],
            vec![mh("B", 0.95), mh("C", 0.90)],
            3,
        );
        assert_eq!(texts(&out), vec!["B", "A", "C"]);
    }

    #[test]
    fn rrf_score_is_the_sum_of_reciprocal_ranks() {
        let out = merge_search_results(
            vec![mh("A", 0.4), mh("B", 0.3)],
            vec![mh("B", 0.95), mh("C", 0.90)],
            3,
        );
        let expected = 1.0 / 62.0 + 1.0 / 61.0;
        assert!((out[0].score as f64 - expected).abs() < 1e-6);
    }

    #[test]
    fn rrf_empty_vector_list_returns_keyword_list_untouched() {
        let lex = vec![mh("A", 12.0), mh("B", 9.0), mh("C", 2.0)];
        let out = merge_search_results(lex.clone(), Vec::new(), 2);
        assert_eq!(out.len(), lex.len());
        for (o, l) in out.iter().zip(&lex) {
            assert_eq!(o.text, l.text);
            assert_eq!(o.score, l.score);
        }
    }

    #[test]
    fn rrf_respects_limit() {
        assert_eq!(texts(&rrf_case_one(1)), vec!["A"]);
    }

    #[test]
    fn rrf_same_frame_id_is_the_same_entry() {
        let mut k = mh("keyword text", 1.0);
        k.frame_id = Some(7);
        let mut v = mh("different vector text", 0.9);
        v.frame_id = Some(7);
        let out = merge_search_results(vec![k], vec![v], 5);
        assert_eq!(texts(&out), vec!["keyword text"]);
    }
}
