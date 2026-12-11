//! Zero-config provider model discovery for `--ollama` / `--openai-compat-url`.

use anyhow::{Context, Result, bail};
use chatty_core::settings::models::models_store::ModelConfig;
use chatty_core::settings::models::providers_store::{ProviderConfig, ProviderType};

// ---------------------------------------------------------------------------
// Zero-config server discovery (--ollama / --openai-compat-url)
// ---------------------------------------------------------------------------

/// A discovered model from a running server (identifier + display name + vision flag).
pub(crate) struct DiscoveredModel {
    identifier: String,
    display_name: String,
    supports_vision: bool,
}

/// Query a running Ollama instance at `base_url` via `/api/tags` (and `/api/show`
/// for vision detection). Returns an error if Ollama is unreachable.
pub(crate) async fn discover_ollama(base_url: &str) -> Result<Vec<DiscoveredModel>> {
    use chatty_core::settings::providers::ollama::discovery::discover_ollama_models;

    let models = discover_ollama_models(base_url).await.with_context(|| {
        format!(
            "Could not connect to Ollama at {base_url} — is it running?\n\
                 Start it with: ollama serve"
        )
    })?;

    if models.is_empty() {
        bail!(
            "Ollama is running at {base_url} but has no models installed.\n\
             Pull one with: ollama pull llama3.2"
        );
    }

    Ok(models
        .into_iter()
        .map(
            |(identifier, display_name, supports_vision)| DiscoveredModel {
                identifier,
                display_name,
                supports_vision,
            },
        )
        .collect())
}

/// JSON shape returned by the OpenAI-compatible `/v1/models` endpoint
/// (used by vllm, llama.cpp, LM Studio, etc.).
#[derive(serde::Deserialize)]
struct OpenAIModelList {
    data: Vec<OpenAIModelEntry>,
}

#[derive(serde::Deserialize)]
struct OpenAIModelEntry {
    id: String,
}

/// Normalize an `--openai-compat-url` value to the canonical form the
/// OpenRouter-shaped client this injects expects as a provider `base_url`:
/// always ending in `/v1`, with no trailing slash.
///
/// Accepts either `http://host:port` (the flag's documented form) or
/// `http://host:port/v1` (how vllm/llama.cpp document their own base URL) so
/// both discover at the same `/v1/models` endpoint and store the same
/// `base_url` for chat completions (AGE-403).
pub(crate) fn normalize_openai_compat_base_url(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    let base = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    format!("{base}/v1")
}

/// Query an OpenAI-compatible server via `GET {base_url}/models`, where
/// `base_url` is already normalized to end in `/v1`
/// (see [`normalize_openai_compat_base_url`]).
pub(crate) async fn discover_openai_compat(
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<DiscoveredModel>> {
    let url = format!("{base_url}/models");
    let client = chatty_guard::http_client::default_client(15);

    let mut req = client.get(&url);
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }

    let resp = req.send().await.with_context(|| {
        format!("Could not connect to OpenAI-compatible server at {base_url} — is it running?")
    })?;

    if !resp.status().is_success() {
        bail!(
            "Server at {} returned HTTP {} when listing models",
            url,
            resp.status()
        );
    }

    let list: OpenAIModelList = resp
        .json()
        .await
        .context("Failed to parse /v1/models response (is this an OpenAI-compatible server?)")?;

    if list.data.is_empty() {
        bail!(
            "Server at {base_url} returned an empty model list.\n\
             Make sure at least one model is loaded."
        );
    }

    Ok(list
        .data
        .into_iter()
        .map(|entry| {
            let display_name = entry.id.clone();
            DiscoveredModel {
                identifier: entry.id,
                display_name,
                supports_vision: false,
            }
        })
        .collect())
}

/// Inject discovered models and a synthetic provider config into the existing
/// provider/model lists. This is ephemeral — nothing is persisted to disk.
pub(crate) fn inject_discovered(
    providers: &mut Vec<ProviderConfig>,
    models_list: &mut Vec<ModelConfig>,
    discovered: Vec<DiscoveredModel>,
    provider_type: ProviderType,
    provider_name: &str,
    base_url: Option<String>,
    api_key: Option<String>,
) {
    // Add a synthetic provider if one of this type doesn't already exist
    if !providers.iter().any(|p| p.provider_type == provider_type) {
        let mut config = ProviderConfig::new(provider_name.to_string(), provider_type.clone());
        config.base_url = base_url.clone();
        config.api_key = api_key;
        providers.push(config);
    } else if let Some(existing) = providers
        .iter_mut()
        .find(|p| p.provider_type == provider_type)
    {
        // Update base_url if the user provided one via CLI
        if let Some(ref url) = base_url {
            existing.base_url = Some(url.clone());
        }
    }

    // Add discovered models that aren't already configured
    let existing_identifiers: std::collections::HashSet<String> = models_list
        .iter()
        .filter(|m| m.provider_type == provider_type)
        .map(|m| m.model_identifier.clone())
        .collect();

    for dm in discovered {
        if existing_identifiers.contains(&dm.identifier) {
            continue;
        }
        let id = format!(
            "cli-{}-{}",
            provider_type
                .display_name()
                .to_lowercase()
                .replace(' ', "-"),
            dm.identifier.replace([':', '/'], "-")
        );
        let mut mc = ModelConfig::new(id, dm.display_name, provider_type.clone(), dm.identifier);
        mc.supports_images = dm.supports_vision;
        models_list.push(mc);
    }
}

#[cfg(test)]
mod openai_compat_url_tests {
    use super::normalize_openai_compat_base_url;

    /// AGE-403: discovery used to append `/v1/models` to whatever the flag
    /// was given, while the stored provider `base_url` (used for
    /// `/chat/completions`) kept the flag's value unchanged. `--openai-compat-url
    /// http://host:port` (the documented form) and `--openai-compat-url
    /// http://host:port/v1` (how vllm/llama.cpp document their own base URL)
    /// must normalize to the same `.../v1` base — used both as the stored
    /// provider `base_url` and to build the `/v1/models` discovery URL —
    /// or exactly one of the two shapes 404s.
    #[test]
    fn bare_host_and_trailing_v1_normalize_to_the_same_base_url() {
        let bare = normalize_openai_compat_base_url("http://172.17.0.1:11434");
        let with_v1 = normalize_openai_compat_base_url("http://172.17.0.1:11434/v1");

        assert_eq!(bare, with_v1);
        assert_eq!(bare, "http://172.17.0.1:11434/v1");
    }

    /// The same normalized base is what `discover_openai_compat` appends
    /// `/models` to, so the discovery URL must match too.
    #[test]
    fn bare_host_and_trailing_v1_produce_the_same_discovery_url() {
        let bare = normalize_openai_compat_base_url("http://localhost:8000");
        let with_v1 = normalize_openai_compat_base_url("http://localhost:8000/v1");

        let discovery_url_bare = format!("{bare}/models");
        let discovery_url_with_v1 = format!("{with_v1}/models");

        assert_eq!(discovery_url_bare, discovery_url_with_v1);
        assert_eq!(discovery_url_bare, "http://localhost:8000/v1/models");
    }

    /// A trailing slash on either shape must not produce a double slash or
    /// an extra `/v1`.
    #[test]
    fn trailing_slashes_are_tolerated() {
        assert_eq!(
            normalize_openai_compat_base_url("http://localhost:8000/"),
            "http://localhost:8000/v1"
        );
        assert_eq!(
            normalize_openai_compat_base_url("http://localhost:8000/v1/"),
            "http://localhost:8000/v1"
        );
    }
}
