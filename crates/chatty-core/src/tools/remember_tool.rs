use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tracing::warn;

use crate::memory::{MemoryStore, NewMemory, Scope};
use crate::services::embedding_service::EmbeddingService;
use crate::tools::ToolError;
use crate::tools::search_memory_tool::memory_error_to_tool_error;

/// Deserialize tags from either a JSON string, a JSON object, or null/missing.
fn deserialize_tags<'de, D>(deserializer: D) -> Result<Option<HashMap<String, String>>, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de::Error;

    let value: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) if s.is_empty() => Ok(None),
        Some(serde_json::Value::String(s)) => {
            let map: HashMap<String, String> =
                serde_json::from_str(&s).map_err(D::Error::custom)?;
            Ok(Some(map))
        }
        Some(serde_json::Value::Object(obj)) => {
            let map = obj
                .into_iter()
                .map(|(k, v)| (k, v.as_str().unwrap_or_default().to_string()))
                .collect();
            Ok(Some(map))
        }
        Some(other) => Err(D::Error::custom(format!(
            "expected string or object for tags, got: {}",
            other
        ))),
    }
}

/// Arguments for the remember tool
#[derive(Deserialize, Serialize)]
pub struct RememberToolArgs {
    /// The information to remember
    pub content: String,
    /// Short title or label for the memory
    #[serde(default)]
    pub title: Option<String>,
    /// Key-value tags for categorization
    #[serde(default, deserialize_with = "deserialize_tags")]
    pub tags: Option<HashMap<String, String>>,
}

/// Tool that allows the agent to store important information in persistent memory.
///
/// Memories persist across conversations and can be recalled later via `search_memory`.
/// The agent decides what is worth remembering — user preferences, project context,
/// key decisions, or any fact that may be useful in future conversations.
#[derive(Clone)]
pub struct RememberTool {
    store: Arc<dyn MemoryStore>,
    embedding_service: Option<EmbeddingService>,
    /// Conversation the entries are written from, if known.
    source_conversation: Option<String>,
    /// Who the entries are attributed to.
    author: String,
}

impl RememberTool {
    pub fn new(
        store: Arc<dyn MemoryStore>,
        embedding_service: Option<EmbeddingService>,
        source_conversation: Option<String>,
        author: String,
    ) -> Self {
        Self {
            store,
            embedding_service,
            source_conversation,
            author,
        }
    }
}

impl Tool for RememberTool {
    const NAME: &'static str = "remember";
    type Error = ToolError;
    type Args = RememberToolArgs;
    type Output = String;

    fn description(&self) -> String {
        "Store important information in persistent memory for future conversations. \
                         Use this to save key facts, decisions, user preferences, project context, \
                         or anything the user might want you to recall later. Be selective — only \
                         store genuinely useful information that would be hard to re-derive."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        let content_description = if self.embedding_service.is_some() {
            "The information to remember. Write naturally — semantic search \
             handles conceptual matching automatically. No need to add extra \
             keywords or categories."
        } else {
            "The information to remember. IMPORTANT: Memory search uses keyword matching, \
             so include synonyms, related terms, and category words to ensure future recall. \
             Example: instead of just 'I like bananas', write 'User likes bananas. \
             Categories: fruit, food preference, taste.' This ensures searching for \
             'fruit' or 'food' will find this memory."
        };

        serde_json::json!({
            "type": "object",
            "properties": {
                "content": {
                    "type": "string",
                    "description": content_description
                },
                "title": {
                    "type": "string",
                    "description": "Short title or label for this memory (e.g., 'User prefers dark mode', 'Project uses PostgreSQL')."
                },
                "tags": {
                    "type": "string",
                    "description": "Optional JSON object of key-value tags for categorization, as a string (e.g., \"{\\\"project\\\": \\\"chatty\\\", \\\"topic\\\": \\\"architecture\\\"}\"). Pass an empty string or omit if not needed."
                }
            },
            "required": ["content", "title", "tags"]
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
        let tags: BTreeMap<String, String> = args.tags.unwrap_or_default().into_iter().collect();

        // With an embedding service the entry is stored with its vector; if
        // embedding fails, fall back to keyword-only storage.
        let embedding = if let Some(ref embed_svc) = self.embedding_service {
            match embed_svc.embed(&args.content).await {
                Ok(embedding) => Some(embedding),
                Err(e) => {
                    warn!(error = ?e, "Embedding failed, falling back to BM25-only storage");
                    None
                }
            }
        } else {
            None
        };

        self.store
            .remember(NewMemory {
                text: args.content.clone(),
                title: args.title.clone(),
                tags,
                scope: Scope::User,
                source_conversation: self.source_conversation.clone(),
                author: Some(self.author.clone()),
                tainted: false,
                embedding,
            })
            .await
            .map_err(memory_error_to_tool_error)?;

        Ok(confirmation(args.title.as_deref(), &args.content))
    }
}

/// Confirmation text for a stored memory: the title, or the first 80 bytes of
/// the content cut on a char boundary.
fn confirmation(title: Option<&str>, content: &str) -> String {
    format!(
        "Stored in memory: \"{}\"",
        title.unwrap_or(&content[..content.floor_char_boundary(80)])
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{MemoryEntry, MemoryError, MemoryId, Page, ScoredMemory, SearchQuery};
    use crate::settings::models::providers_store::ProviderType;
    use std::sync::Mutex;

    /// Records what it is asked to store, or refuses everything.
    #[derive(Default)]
    struct TestStore {
        stored: Mutex<Vec<NewMemory>>,
        refuse_with: Option<String>,
    }

    #[async_trait::async_trait]
    impl MemoryStore for TestStore {
        async fn remember(&self, memory: NewMemory) -> Result<MemoryId, MemoryError> {
            if let Some(reason) = &self.refuse_with {
                return Err(MemoryError::Refused {
                    reason: reason.clone(),
                });
            }
            self.stored.lock().unwrap().push(memory);
            Ok(MemoryId("id".to_string()))
        }
        async fn search(&self, _: &SearchQuery) -> Result<Vec<ScoredMemory>, MemoryError> {
            Ok(Vec::new())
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

    fn args(content: &str) -> RememberToolArgs {
        RememberToolArgs {
            content: content.to_string(),
            title: Some("T".to_string()),
            tags: Some(HashMap::from([("k".to_string(), "v".to_string())])),
        }
    }

    fn json_of(literal: &str) -> serde_json::Value {
        serde_json::from_str(literal).unwrap()
    }

    /// Copied from the tool as it was before it took `Arc<dyn MemoryStore>`.
    #[test]
    fn parameter_schema_is_unchanged() {
        let store: Arc<dyn MemoryStore> = Arc::new(TestStore::default());
        let plain = RememberTool::new(store.clone(), None, None, "a".into());
        assert_eq!(plain.parameters(), json_of(PLAIN_SCHEMA));
        let embedding = EmbeddingService::new(&ProviderType::Ollama, "m", None, None).unwrap();
        let semantic = RememberTool::new(store, Some(embedding), None, "a".into());
        assert_eq!(semantic.parameters(), json_of(EMBEDDING_SCHEMA));
    }

    const PLAIN_SCHEMA: &str = r####"{"properties":{"content":{"description":"The information to remember. IMPORTANT: Memory search uses keyword matching, so include synonyms, related terms, and category words to ensure future recall. Example: instead of just 'I like bananas', write 'User likes bananas. Categories: fruit, food preference, taste.' This ensures searching for 'fruit' or 'food' will find this memory.","type":"string"},"tags":{"description":"Optional JSON object of key-value tags for categorization, as a string (e.g., \"{\\\"project\\\": \\\"chatty\\\", \\\"topic\\\": \\\"architecture\\\"}\"). Pass an empty string or omit if not needed.","type":"string"},"title":{"description":"Short title or label for this memory (e.g., 'User prefers dark mode', 'Project uses PostgreSQL').","type":"string"}},"required":["content","title","tags"],"type":"object"}"####;
    const EMBEDDING_SCHEMA: &str = r####"{"properties":{"content":{"description":"The information to remember. Write naturally — semantic search handles conceptual matching automatically. No need to add extra keywords or categories.","type":"string"},"tags":{"description":"Optional JSON object of key-value tags for categorization, as a string (e.g., \"{\\\"project\\\": \\\"chatty\\\", \\\"topic\\\": \\\"architecture\\\"}\"). Pass an empty string or omit if not needed.","type":"string"},"title":{"description":"Short title or label for this memory (e.g., 'User prefers dark mode', 'Project uses PostgreSQL').","type":"string"}},"required":["content","title","tags"],"type":"object"}"####;

    #[tokio::test]
    async fn remember_writes_author_source_and_user_scope() {
        let store = Arc::new(TestStore::default());
        let tool = RememberTool::new(
            store.clone(),
            None,
            Some("conv-1".to_string()),
            "agent-x".to_string(),
        );
        let out = tool
            .call(&mut ToolContext::new(), args("likes tea"))
            .await
            .unwrap();
        assert_eq!(out, "Stored in memory: \"T\"");
        let stored = store.stored.lock().unwrap();
        assert_eq!(stored.len(), 1);
        let m = &stored[0];
        assert_eq!(m.text, "likes tea");
        assert_eq!(m.title.as_deref(), Some("T"));
        assert_eq!(m.tags.get("k").map(String::as_str), Some("v"));
        assert_eq!(m.author.as_deref(), Some("agent-x"));
        assert_eq!(m.source_conversation.as_deref(), Some("conv-1"));
        assert_eq!(m.scope, Scope::User);
        assert!(!m.tainted);
        assert!(m.embedding.is_none());
    }

    #[tokio::test]
    async fn remember_through_in_memory_store_keeps_author_and_source() {
        use crate::memory::InMemoryStore;
        let store = Arc::new(InMemoryStore::new());
        let tool = RememberTool::new(
            store.clone(),
            None,
            Some("conv-9".to_string()),
            "lead".to_string(),
        );
        tool.call(&mut ToolContext::new(), args("likes tea"))
            .await
            .unwrap();
        let entries = store.export().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].provenance.author, "lead");
        assert_eq!(
            entries[0].provenance.source_conversation.as_deref(),
            Some("conv-9")
        );
    }

    #[tokio::test]
    async fn a_refusal_reaches_the_model_unchanged() {
        let store = Arc::new(TestStore {
            refuse_with: Some("x".to_string()),
            ..Default::default()
        });
        let tool = RememberTool::new(store, None, None, "a".into());
        let err = tool
            .call(&mut ToolContext::new(), args("c"))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "x");
    }

    #[tokio::test]
    async fn a_secret_is_refused_with_a_reason_for_the_model() {
        use crate::memory::InMemoryStore;
        let store = Arc::new(InMemoryStore::new());
        let tool = RememberTool::new(store.clone(), None, None, "a".into());
        let key = format!("AKIA{}", "Q7ZX".repeat(4));
        let err = tool
            .call(&mut ToolContext::new(), args(&format!("key {key}")))
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("Not stored:"), "{err}");
        assert!(!err.to_string().contains(&key));
        assert!(store.export().await.unwrap().is_empty());
    }

    #[test]
    fn a_title_is_echoed_as_given() {
        assert_eq!(
            confirmation(Some("Dark mode"), "anything"),
            "Stored in memory: \"Dark mode\""
        );
    }

    #[test]
    fn a_long_multibyte_content_without_a_title_is_cut_on_a_char_boundary() {
        let content = format!("{}{}", "a".repeat(79), "é".repeat(5));
        assert_eq!(
            confirmation(None, &content),
            format!("Stored in memory: \"{}\"", "a".repeat(79))
        );
    }
}
