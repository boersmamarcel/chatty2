use super::*;

/// Refuse to start agents whose pinned model cannot run, naming each agent,
/// its pin, the provider it needs when that is known, and the override that
/// fixes it (AGE-808), rather than letting each worker fail on its own the
/// first time it is delegated to.
///
/// A pinned model that resolves among `models` needs its own provider
/// configured (an API key; Azure's endpoint and key or Entra ID; Ollama
/// always counts). A pin that resolves to nothing needs OpenRouter when it
/// is an OpenRouter id — `vendor/model`, the form OpenRouter's catalogue and
/// Chatty's sync of it use — and OpenRouter is not configured; otherwise it
/// names no model the user has. A spec without a model passes. The caller
/// leaves out a spec whose model came from `--model`: a mistyped flag gets
/// the "model not found" error that lists the models there are.
pub fn check_model_providers<'a>(
    specs: impl IntoIterator<Item = &'a AgentSpec>,
    models: &[ModelConfig],
    providers: &[ProviderConfig],
) -> Result<()> {
    let mut store = ProviderModel::new();
    store.replace_all(providers.to_vec());
    let configured = |kind: &ProviderType| {
        store
            .configured_providers()
            .any(|provider| &provider.provider_type == kind)
    };
    let mut no_provider: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut no_model: Vec<String> = Vec::new();
    for spec in specs {
        let Some(query) = spec.agent.model.as_deref() else {
            continue;
        };
        let pin = format!("{} (model = \"{query}\")", spec.agent.name);
        match resolve_model_query(models, Some(query)) {
            Some(model) if !configured(&model.provider_type) => no_provider
                .entry(model.provider_type.display_name().to_string())
                .or_default()
                .push(pin),
            Some(_) => {}
            None if is_openrouter_id(query) && !configured(&ProviderType::OpenRouter) => {
                no_provider
                    .entry(ProviderType::OpenRouter.display_name().to_string())
                    .or_default()
                    .push(pin)
            }
            None => no_model.push(pin),
        }
    }
    if no_provider.is_empty() && no_model.is_empty() {
        return Ok(());
    }
    let mut lines: Vec<String> = no_provider
        .into_iter()
        .map(|(provider, pins)| {
            format!(
                "{provider} is not configured, and these agents pin a model it serves: {}. \
                 Add your {provider} credentials in Settings → Providers, or run them on a model \
                 you have (below).",
                pins.join(", ")
            )
        })
        .collect();
    if !no_model.is_empty() {
        let yours = models
            .iter()
            .map(|model| model.name.as_str())
            .collect::<Vec<_>>();
        lines.push(format!(
            "No model you have matches these pins: {}. Your models: {}.",
            no_model.join(", "),
            if yours.is_empty() {
                "none".to_string()
            } else {
                yours.join(", ")
            }
        ));
    }
    lines.push(
        "To run on a model you have: `--model <model>` runs every agent of a `--team` run on \
         it; or override one agent with <workspace>/.chatty/agents/<agent>.toml, a copy of its \
         built-in spec with the `model` line set to one of your models, or removed to use your \
         default model."
            .to_string(),
    );
    bail!("{}", lines.join("\n"))
}

/// Whether `query` has the shape of an OpenRouter model id: one `vendor/`
/// prefix (no dots in it, so not a registry host like `hf.co/…`) and a model.
pub(super) fn is_openrouter_id(query: &str) -> bool {
    match query.split_once('/') {
        Some((vendor, model)) => {
            !vendor.is_empty()
                && !vendor.contains('.')
                && !model.is_empty()
                && !model.contains('/')
                && !query.contains(char::is_whitespace)
        }
        None => false,
    }
}
