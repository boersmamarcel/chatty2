//! Zero-config provider model discovery for `--ollama` / `--openai-compat-url`.

use anyhow::{Context, Result, bail};
use chatty_core::services::context_shaper::ASSUMED_CONTEXT_WINDOW;
use chatty_core::settings::models::models_store::ModelConfig;
use chatty_core::settings::models::providers_store::{ProviderConfig, ProviderType};

// ---------------------------------------------------------------------------
// Zero-config server discovery (--ollama / --openai-compat-url)
// ---------------------------------------------------------------------------

/// A discovered model from a running server (identifier + display name +
/// vision flag + the context window, when the server reports one).
pub(crate) struct DiscoveredModel {
    identifier: String,
    display_name: String,
    supports_vision: bool,
    context_window: Option<i32>,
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
                context_window: None,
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

/// The window is not part of OpenAI's own shape, so servers name it
/// differently: `max_model_len` (vLLM), `context_length` (OpenRouter),
/// `context_window` (Meridian). Read as raw JSON: an unexpected type there
/// must not fail the whole list. llama.cpp's `meta.n_ctx_train` is left out,
/// it is what the model was trained with and not what the server loaded.
#[derive(serde::Deserialize)]
struct OpenAIModelEntry {
    id: String,
    #[serde(default)]
    max_model_len: serde_json::Value,
    #[serde(default)]
    context_length: serde_json::Value,
    #[serde(default)]
    context_window: serde_json::Value,
}

impl OpenAIModelEntry {
    /// The first positive window the entry carries, in tokens.
    fn window(&self) -> Option<i32> {
        [
            &self.max_model_len,
            &self.context_length,
            &self.context_window,
        ]
        .into_iter()
        .filter_map(serde_json::Value::as_i64)
        .filter_map(|n| i32::try_from(n).ok())
        .find(|n| *n > 0)
    }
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
            let context_window = entry.window();
            DiscoveredModel {
                identifier: entry.id,
                display_name,
                supports_vision: false,
                context_window,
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
        mc.max_context_window = dm.context_window;
        models_list.push(mc);
    }
}

/// What an unattended run says up front when its model's context window is
/// not known: the history is then compacted for the assumed one, which on a
/// larger model throws away what still fits every few calls. `None` when the
/// window is known.
pub(crate) fn unknown_window_notice(model: &ModelConfig) -> Option<String> {
    let known = model.max_context_window.is_some_and(|n| n > 0);
    (!known).then(|| {
        format!(
            "warning: the context window of model '{}' is not known; assuming {} tokens and \
             summarising the conversation to stay inside it. If the model has more, set \
             `max_context_window` for it in models.json.",
            model.model_identifier, ASSUMED_CONTEXT_WINDOW
        )
    })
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

#[cfg(test)]
mod context_window_tests {
    use super::*;

    fn window(entry: serde_json::Value) -> Option<i32> {
        serde_json::from_value::<OpenAIModelEntry>(entry)
            .expect("the entry parses")
            .window()
    }

    /// Each server's own name for the window is read; without one, or with a
    /// value that is no window, it stays unknown and the entry still parses.
    #[test]
    fn the_window_is_read_under_every_name_servers_give_it() {
        use serde_json::json;
        assert_eq!(
            window(json!({"id": "m", "max_model_len": 32768})),
            Some(32_768)
        );
        assert_eq!(
            window(json!({"id": "m", "context_length": 200000})),
            Some(200_000)
        );
        assert_eq!(
            window(json!({"id": "m", "context_window": 1000000})),
            Some(1_000_000)
        );
        // vLLM's is what the server was started with: it wins.
        assert_eq!(
            window(json!({"id": "m", "context_window": 1000000, "max_model_len": 8192})),
            Some(8_192)
        );
        for none in [
            json!({"id": "m"}),
            json!({"id": "m", "max_model_len": null}),
            json!({"id": "m", "context_length": 0}),
            json!({"id": "m", "context_window": "200k"}),
            json!({"id": "m", "context_window": 99999999999_i64}),
        ] {
            assert_eq!(window(none.clone()), None, "{none}");
        }
    }

    /// From the server's list to the model the agent is built with: the
    /// reported window arrives, and a model already in the user's settings
    /// keeps the user's own.
    #[tokio::test]
    async fn the_reported_window_reaches_the_model_config() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 2048];
            let _ = socket.read(&mut request).await.unwrap();
            let body = r#"{"object":"list","data":[{"id":"big","context_window":1000000},{"id":"mine","context_window":1000000},{"id":"plain"}]}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        });

        let discovered = discover_openai_compat(&base_url, None).await.unwrap();
        let mut mine = ModelConfig::new(
            "mine".to_string(),
            "mine".to_string(),
            ProviderType::OpenRouter,
            "mine".to_string(),
        );
        mine.max_context_window = Some(64_000);
        let (mut providers, mut models) = (Vec::new(), vec![mine]);
        inject_discovered(
            &mut providers,
            &mut models,
            discovered,
            ProviderType::OpenRouter,
            "OpenAI-compat (CLI)",
            Some(base_url),
            None,
        );

        let window_of = |id: &str| {
            let mut found = models.iter().filter(|m| m.model_identifier == id);
            let model = found.next().expect("the model is listed");
            assert!(found.next().is_none(), "{id} is listed once");
            model.max_context_window
        };
        assert_eq!(window_of("big"), Some(1_000_000));
        assert_eq!(window_of("mine"), Some(64_000));
        assert_eq!(window_of("plain"), None);
    }

    #[test]
    fn only_an_unknown_window_is_warned_about() {
        let mut model = ModelConfig::new(
            "m".to_string(),
            "m".to_string(),
            ProviderType::OpenRouter,
            "some-model".to_string(),
        );
        let notice = unknown_window_notice(&model).expect("a notice");
        assert!(notice.contains("some-model"), "{notice}");
        assert!(
            notice.contains(&ASSUMED_CONTEXT_WINDOW.to_string()),
            "{notice}"
        );
        model.max_context_window = Some(200_000);
        assert_eq!(unknown_window_notice(&model), None);
    }
}
