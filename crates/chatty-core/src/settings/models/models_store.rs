use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use super::providers_store::ProviderType;
use crate::models::token_usage::{ModelRef, PriceBook, TokenPricing};

/// Default API version for Azure OpenAI
pub const AZURE_DEFAULT_API_VERSION: &str = "2025-03-01-preview";

/// Who put a model in the roster.
///
/// Provider sync services prune the models they manage so retired entries
/// don't linger, and this field is what keeps that pruning off everything
/// else. Anything the user added by hand is [`ModelSource::User`] and is
/// never removed by a sync.
///
/// Entries written before this field existed deserialize as `User` — the
/// safe direction, since treating a sync-managed model as user-owned only
/// leaves a stale row behind, while the reverse silently deletes the
/// user's own models.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSource {
    /// Added by the user, by hand or from a catalogue pick.
    #[default]
    User,
    /// Created by a provider sync service, and owned by it.
    Sync,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelConfig {
    pub id: String,
    pub name: String,
    pub provider_type: ProviderType,
    pub model_identifier: String,
    #[serde(default = "default_temperature")]
    pub temperature: f32,
    #[serde(default)]
    pub preamble: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub extra_params: HashMap<String, String>,
    /// Cost per million input tokens in USD (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_per_million_input_tokens: Option<f64>,
    /// Cost per million output tokens in USD (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_per_million_output_tokens: Option<f64>,
    /// Cost per million prompt tokens served from the provider's cache (optional).
    /// When unset, cache reads are priced at the input rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_million_cache_read_tokens: Option<f64>,
    /// Cost per million prompt tokens written to the provider's cache (optional).
    /// When unset, cache writes are priced at the input rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_million_cache_write_tokens: Option<f64>,
    /// Whether this model supports image inputs
    #[serde(default)]
    pub supports_images: bool,
    /// Whether this model supports PDF document inputs
    #[serde(default)]
    pub supports_pdf: bool,
    /// Whether this model supports the temperature parameter
    /// Some models (like OpenAI reasoning models) don't support temperature
    #[serde(default = "default_supports_temperature")]
    pub supports_temperature: bool,
    /// Max context window in tokens (used for the footer fill indicator)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_context_window: Option<i32>,
    /// Who owns this entry — see [`ModelSource`]
    #[serde(default)]
    pub source: ModelSource,
    /// Pinned to the top of the roster and the chat-input picker
    #[serde(default)]
    pub is_favorite: bool,
    /// The model new conversations start with. At most one model carries
    /// this; `models_controller::set_default_model` clears the others.
    #[serde(default)]
    pub is_default: bool,
}

fn default_temperature() -> f32 {
    1.0
}

fn default_supports_temperature() -> bool {
    true // Most models support temperature
}

impl ModelConfig {
    /// Older versions stored OpenRouter's per-token price in the per-million
    /// fields (Claude Opus 4 as 0.000015 rather than 15): it showed as
    /// \"$0.00\", and every conversation on it cost nothing (AGE-2129). No
    /// model costs less than $0.001 per million tokens, so a smaller positive
    /// price is a per-token one, and is converted.
    pub fn with_prices_per_million(mut self) -> Self {
        const PER_TOKEN_BELOW: f64 = 0.001;
        for price in [
            &mut self.cost_per_million_input_tokens,
            &mut self.cost_per_million_output_tokens,
        ] {
            if let Some(value) = price
                && *value > 0.0
                && *value < PER_TOKEN_BELOW
            {
                *value *= 1_000_000.0;
            }
        }
        self
    }

    pub fn new(
        id: String,
        name: String,
        provider_type: ProviderType,
        model_identifier: String,
    ) -> Self {
        Self {
            id,
            name,
            provider_type,
            model_identifier,
            temperature: default_temperature(),
            preamble: String::new(),
            max_tokens: None,
            top_p: None,
            extra_params: HashMap::new(),
            cost_per_million_input_tokens: None,
            cost_per_million_output_tokens: None,
            cost_per_million_cache_read_tokens: None,
            cost_per_million_cache_write_tokens: None,
            supports_images: false,
            supports_pdf: false,
            supports_temperature: true,
            max_context_window: None,
            source: ModelSource::User,
            is_favorite: false,
            is_default: false,
        }
    }

    /// Mark this config as owned by a provider sync service.
    pub fn synced(mut self) -> Self {
        self.source = ModelSource::Sync;
        self
    }

    /// The per-million prices a turn on this model is costed at, or `None`
    /// when the model has no input *and* output price — a turn on such a
    /// model carries no cost rather than a made-up one (AGE-351). The cache
    /// rates are optional and fall back to the input rate inside
    /// [`price`](crate::models::token_usage::price).
    pub fn token_pricing(&self) -> Option<TokenPricing> {
        match (
            self.cost_per_million_input_tokens,
            self.cost_per_million_output_tokens,
        ) {
            (Some(input_per_million), Some(output_per_million)) => Some(TokenPricing {
                input_per_million,
                output_per_million,
                cache_read_per_million: self.cost_per_million_cache_read_tokens,
                cache_write_per_million: self.cost_per_million_cache_write_tokens,
            }),
            _ => None,
        }
    }

    /// The model as a usage line names it (AGE-682): the provider plus the
    /// model id sent to it.
    pub fn model_ref(&self) -> ModelRef {
        ModelRef {
            provider: self.provider_type.clone(),
            model_id: self.model_identifier.clone(),
        }
    }
}

#[derive(Clone)]
pub struct ModelsModel {
    models: Vec<ModelConfig>,
    /// Set once the roster has been read from disk, so "no models" can be
    /// told apart from "not loaded yet".
    loaded: bool,
}

impl ModelsModel {
    pub fn new() -> Self {
        Self {
            models: Vec::new(),
            loaded: false,
        }
    }

    /// Whether the saved roster has been loaded. Before then an empty list
    /// means nothing.
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// The local price book (AGE-682): every model in the roster that has
    /// prices, at its current prices.
    pub fn price_book(&self) -> PriceBook {
        let mut book = PriceBook::default();
        for model in &self.models {
            if let Some(pricing) = model.token_pricing() {
                book.insert(model.model_ref(), pricing);
            }
        }
        book
    }

    pub fn add_model(&mut self, config: ModelConfig) {
        self.models.push(config);
    }

    pub fn update_model(&mut self, updated_config: ModelConfig) -> bool {
        if let Some(model) = self.models.iter_mut().find(|m| m.id == updated_config.id) {
            *model = updated_config;
            true
        } else {
            false
        }
    }

    /// Merge a provider-synced config into the store. A new id is added as is;
    /// for an existing entry only the provider-owned fields (capabilities,
    /// context window, costs) are refreshed, so the user's edits survive.
    pub fn upsert_synced(&mut self, fresh: ModelConfig) {
        match self.models.iter_mut().find(|m| m.id == fresh.id) {
            Some(existing) => {
                existing.supports_images = fresh.supports_images;
                existing.supports_pdf = fresh.supports_pdf;
                existing.supports_temperature = fresh.supports_temperature;
                existing.max_context_window = fresh.max_context_window;
                existing.cost_per_million_input_tokens = fresh.cost_per_million_input_tokens;
                existing.cost_per_million_output_tokens = fresh.cost_per_million_output_tokens;
                existing.cost_per_million_cache_read_tokens =
                    fresh.cost_per_million_cache_read_tokens;
                existing.cost_per_million_cache_write_tokens =
                    fresh.cost_per_million_cache_write_tokens;
            }
            None => self.models.push(fresh),
        }
    }

    pub fn delete_model(&mut self, id: &str) -> bool {
        let initial_len = self.models.len();
        self.models.retain(|m| m.id != id);
        self.models.len() < initial_len
    }

    pub fn get_model(&self, id: &str) -> Option<&ModelConfig> {
        self.models.iter().find(|m| m.id == id)
    }

    pub fn models(&self) -> &[ModelConfig] {
        &self.models
    }

    pub fn models_by_provider(&self, provider_type: &ProviderType) -> Vec<&ModelConfig> {
        self.models
            .iter()
            .filter(|m| &m.provider_type == provider_type)
            .collect()
    }

    /// Replace all models (used when loading from disk). A price saved per
    /// token by an older version is read as per million (AGE-2129).
    pub fn replace_all(&mut self, models: Vec<ModelConfig>) {
        self.models = models
            .into_iter()
            .map(ModelConfig::with_prices_per_million)
            .collect();
        self.loaded = true;
    }

    /// IDs a provider sync should drop: its own [`ModelSource::Sync`] entries
    /// for `provider_type` that the provider no longer advertises.
    ///
    /// `keep` holds the IDs the sync just built. Everything absent from it is
    /// stale — but only if the sync created it. A model the user added by
    /// hand is never in `keep` (it isn't in the provider's curated list), so
    /// without the source check this is exactly the query that deletes the
    /// user's own models on every startup.
    pub fn stale_sync_ids(
        &self,
        provider_type: &ProviderType,
        keep: &std::collections::HashSet<&str>,
    ) -> Vec<String> {
        self.models
            .iter()
            .filter(|m| &m.provider_type == provider_type)
            .filter(|m| m.source == ModelSource::Sync)
            .filter(|m| !keep.contains(m.id.as_str()))
            .map(|m| m.id.clone())
            .collect()
    }

    /// Flip a model's favourite flag. Returns the new value, or `None` if no
    /// such model.
    pub fn toggle_favorite(&mut self, id: &str) -> Option<bool> {
        let model = self.models.iter_mut().find(|m| m.id == id)?;
        model.is_favorite = !model.is_favorite;
        Some(model.is_favorite)
    }

    /// Make `id` the default model, clearing the flag everywhere else so at
    /// most one model ever carries it. Returns false if no such model.
    pub fn set_default(&mut self, id: &str) -> bool {
        if !self.models.iter().any(|m| m.id == id) {
            return false;
        }
        for model in &mut self.models {
            model.is_default = model.id == id;
        }
        true
    }

    /// The model new conversations start with, if one is marked.
    pub fn default_model(&self) -> Option<&ModelConfig> {
        self.models.iter().find(|m| m.is_default)
    }
}

impl Default for ModelsModel {
    fn default() -> Self {
        Self::new()
    }
}

/// The model a `chatty-tui` process runs for `query`, which is what its
/// `--model` flag carries: an exact id, then a case-insensitive name, then an
/// exact model identifier, then a substring of the model identifier. An empty
/// or whitespace-only query matches nothing. Without a query, the model marked
/// default, else the roster's first. `None` only when the query matches
/// nothing (or the roster is empty).
///
/// One definition, because the broker meters a worker on the endpoint of
/// the model that worker will actually run (ADR-0011 C6/C10), and that is
/// decided by the child's own `--model` resolution.
pub fn resolve_model_query<'a>(
    models: &'a [ModelConfig],
    query: Option<&str>,
) -> Option<&'a ModelConfig> {
    match query {
        Some(query) if query.trim().is_empty() => None,
        Some(query) => models
            .iter()
            .find(|m| m.id == query)
            .or_else(|| {
                models
                    .iter()
                    .find(|m| m.name.to_lowercase() == query.to_lowercase())
            })
            .or_else(|| models.iter().find(|m| m.model_identifier == query))
            .or_else(|| models.iter().find(|m| m.model_identifier.contains(query))),
        None => models.iter().find(|m| m.is_default).or(models.first()),
    }
}

/// Ollama's per-request `think` switch, from the model's `extra_params.think`
/// (`"true"` / `"false"`). rig forwards it as the request's top-level `think`
/// field. A thinking model such as qwen3 sometimes writes its tool call inside
/// the thinking channel, which Ollama never surfaces as a tool call, so the
/// turn ends with empty content; `think=false` on a leader or reviewer roster
/// entry avoids that. Absent or unparsable: the request carries no `think`
/// key and Ollama's model default applies.
pub fn ollama_think(model_config: &ModelConfig) -> Option<bool> {
    model_config
        .extra_params
        .get("think")
        .and_then(|v| v.trim().parse::<bool>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_synced_keeps_user_edits_and_refreshes_provider_fields() {
        let mut store = ModelsModel::new();
        let mut old =
            ModelConfig::new("m".into(), "M".into(), ProviderType::Ollama, "m".into()).synced();
        old.preamble = "be brief".into();
        old.temperature = 0.2;
        old.max_tokens = Some(512);
        old.is_favorite = true;
        old.is_default = true;
        store.add_model(old);
        let mut fresh =
            ModelConfig::new("m".into(), "M".into(), ProviderType::Ollama, "m".into()).synced();
        fresh.supports_images = true;
        fresh.max_context_window = Some(128000);
        store.upsert_synced(fresh);
        let m = store.get_model("m").unwrap();
        assert_eq!(m.preamble, "be brief");
        assert_eq!(m.temperature, 0.2);
        assert_eq!(m.max_tokens, Some(512));
        assert!(m.is_favorite && m.is_default);
        assert!(m.supports_images);
        assert_eq!(m.max_context_window, Some(128000));
    }

    #[test]
    fn upsert_synced_adds_unknown_id() {
        let mut store = ModelsModel::new();
        let fresh =
            ModelConfig::new("n".into(), "N".into(), ProviderType::Ollama, "n".into()).synced();
        store.upsert_synced(fresh);
        assert!(store.get_model("n").is_some());
    }
    use std::collections::HashSet;

    #[test]
    fn an_empty_roster_counts_as_loaded_only_after_replace_all() {
        let mut store = ModelsModel::new();
        assert!(!store.is_loaded(), "not read from disk yet");
        store.replace_all(Vec::new());
        assert!(store.is_loaded(), "read from disk, and empty");
    }

    fn model(id: &str, provider: ProviderType, source: ModelSource) -> ModelConfig {
        let mut config = ModelConfig::new(
            id.to_string(),
            id.to_string(),
            provider,
            format!("vendor/{id}"),
        );
        config.source = source;
        config
    }

    fn store(models: Vec<ModelConfig>) -> ModelsModel {
        let mut store = ModelsModel::new();
        store.replace_all(models);
        store
    }

    /// The regression this whole field exists for: a hand-added model is
    /// never in the curated list, so the old "delete everything not in
    /// `keep`" query removed it on every startup and then saved the
    /// pruned roster over the user's file.
    #[test]
    fn user_added_models_survive_a_sync_that_does_not_list_them() {
        let store = store(vec![
            model("curated-a", ProviderType::OpenRouter, ModelSource::Sync),
            model("retired-b", ProviderType::OpenRouter, ModelSource::Sync),
            model("my-own", ProviderType::OpenRouter, ModelSource::User),
        ]);

        let keep = HashSet::from(["curated-a"]);
        let stale = store.stale_sync_ids(&ProviderType::OpenRouter, &keep);

        assert_eq!(stale, vec!["retired-b".to_string()]);
    }

    #[test]
    fn pruning_is_scoped_to_one_provider() {
        let store = store(vec![
            model("or-gone", ProviderType::OpenRouter, ModelSource::Sync),
            model("ollama-gone", ProviderType::Ollama, ModelSource::Sync),
        ]);

        let keep = HashSet::new();

        assert_eq!(
            store.stale_sync_ids(&ProviderType::Ollama, &keep),
            vec!["ollama-gone".to_string()]
        );
    }

    /// Entries written before `source` existed must read back as `User`,
    /// so the first launch after upgrading doesn't delete them.
    #[test]
    fn configs_without_a_source_field_deserialize_as_user_owned() {
        let json = r#"{
            "id": "legacy",
            "name": "Legacy",
            "provider_type": "open_router",
            "model_identifier": "vendor/legacy"
        }"#;

        let config: ModelConfig = serde_json::from_str(json).expect("legacy config parses");

        assert_eq!(config.source, ModelSource::User);
        assert!(!config.is_favorite);
        assert!(!config.is_default);
    }

    #[test]
    fn set_default_is_exclusive() {
        let mut store = store(vec![
            model("a", ProviderType::OpenRouter, ModelSource::User),
            model("b", ProviderType::OpenRouter, ModelSource::User),
        ]);

        assert!(store.set_default("a"));
        assert!(store.set_default("b"));

        assert_eq!(store.default_model().map(|m| m.id.as_str()), Some("b"));
        assert_eq!(store.models().iter().filter(|m| m.is_default).count(), 1);
    }

    #[test]
    fn set_default_rejects_an_unknown_id() {
        let mut store = store(vec![model(
            "a",
            ProviderType::OpenRouter,
            ModelSource::User,
        )]);

        assert!(!store.set_default("nope"));
        assert!(store.default_model().is_none());
    }

    #[test]
    fn toggle_favorite_flips_and_reports() {
        let mut store = store(vec![model(
            "a",
            ProviderType::OpenRouter,
            ModelSource::User,
        )]);

        assert_eq!(store.toggle_favorite("a"), Some(true));
        assert_eq!(store.toggle_favorite("a"), Some(false));
        assert_eq!(store.toggle_favorite("missing"), None);
    }

    /// AGE-351: the rule chatty-gpui's `price_usage` applied before pricing
    /// moved into the session — both an input and an output price, or no
    /// price at all. Cache rates are passed through as-is.
    #[test]
    fn token_pricing_needs_both_input_and_output_prices() {
        let mut model = model("a", ProviderType::OpenRouter, ModelSource::User);
        assert_eq!(model.token_pricing(), None, "no prices, no pricing");

        model.cost_per_million_input_tokens = Some(3.0);
        assert_eq!(
            model.token_pricing(),
            None,
            "an input price alone is not a price"
        );

        model.cost_per_million_input_tokens = None;
        model.cost_per_million_output_tokens = Some(15.0);
        assert_eq!(
            model.token_pricing(),
            None,
            "an output price alone is not a price"
        );

        model.cost_per_million_input_tokens = Some(3.0);
        assert_eq!(
            model.token_pricing(),
            Some(TokenPricing {
                input_per_million: 3.0,
                output_per_million: 15.0,
                cache_read_per_million: None,
                cache_write_per_million: None,
            })
        );

        model.cost_per_million_cache_read_tokens = Some(0.3);
        model.cost_per_million_cache_write_tokens = Some(3.75);
        assert_eq!(
            model.token_pricing(),
            Some(TokenPricing {
                input_per_million: 3.0,
                output_per_million: 15.0,
                cache_read_per_million: Some(0.3),
                cache_write_per_million: Some(3.75),
            })
        );
    }

    /// AGE-2129: a per-token price an older version saved is read per
    /// million; a real per-million price, a zero and an unknown one are kept.
    #[test]
    fn a_per_token_price_on_disk_is_read_per_million() {
        let mut model = ModelConfig::new(
            "opus".into(),
            "Claude Opus 4".into(),
            ProviderType::OpenRouter,
            "anthropic/claude-opus-4".into(),
        );
        model.cost_per_million_input_tokens = Some(0.000015);
        model.cost_per_million_output_tokens = Some(0.000075);
        let fixed = model.clone().with_prices_per_million();
        assert!((fixed.cost_per_million_input_tokens.unwrap() - 15.0).abs() < 1e-9);
        assert!((fixed.cost_per_million_output_tokens.unwrap() - 75.0).abs() < 1e-9);

        model.cost_per_million_input_tokens = Some(3.0);
        model.cost_per_million_output_tokens = Some(0.0);
        let kept = model.clone().with_prices_per_million();
        assert_eq!(kept.cost_per_million_input_tokens, Some(3.0));
        assert_eq!(kept.cost_per_million_output_tokens, Some(0.0));
        model.cost_per_million_input_tokens = None;
        assert_eq!(
            model
                .with_prices_per_million()
                .cost_per_million_input_tokens,
            None
        );
    }

    #[test]
    fn resolve_model_query_prefers_exact_identifier_over_substring() {
        let mk = |id: &str, ident: &str| {
            ModelConfig::new(
                id.into(),
                format!("n-{id}"),
                ProviderType::Ollama,
                ident.into(),
            )
        };
        let mut models = vec![mk("a", "qwen3:4b-fp16"), mk("b", "qwen3:4b")];
        assert_eq!(
            resolve_model_query(&models, Some("qwen3:4b")).unwrap().id,
            "b"
        );
        assert_eq!(
            resolve_model_query(&models, Some("qwen3:4b-f")).unwrap().id,
            "a"
        );
        assert!(resolve_model_query(&models, Some("")).is_none());
        assert!(resolve_model_query(&models, Some("  ")).is_none());
        models[1].is_default = true;
        assert_eq!(resolve_model_query(&models, None).unwrap().id, "b");
    }
}
