use rig_agent::Agent;

use super::ToolLoader;
use crate::services::context_shaper::ContextShaper;

/// Tell the context guard what every request of `agent` carries before any
/// history: the preamble and the tool schemas, counted the way the guard
/// counts history. The schemas are read back from the built agent because
/// that is the only place their provider-facing form exists. A failure to
/// read them leaves the base at the preamble alone, which only makes the
/// guard more lenient. Under dynamic tool loading the loader learns every
/// registered schema's size and keeps the base at the ones it advertises.
pub(super) async fn calibrate_context_shaper(
    shaper: &ContextShaper,
    agent: &Agent,
    preamble: &str,
    tool_loader: Option<&ToolLoader>,
) {
    let counter = shaper.counter();
    let preamble_tokens = counter.count_preamble(preamble);
    let per_tool: std::collections::BTreeMap<String, usize> = match agent
        .tool_definitions(None)
        .await
    {
        Ok(definitions) => definitions
            .iter()
            .map(|definition| {
                (
                    definition.name.to_string(),
                    counter.count(&definition.name)
                        + counter.count(&definition.description)
                        + counter.count(&definition.parameters.to_string()),
                )
            })
            .collect(),
        Err(e) => {
            tracing::warn!(error = %e, "Context guard: could not read tool definitions; base is the preamble alone");
            Default::default()
        }
    };
    let tool_tokens: usize = per_tool.values().sum();
    match tool_loader {
        Some(loader) => loader.calibrate(shaper, preamble_tokens, per_tool),
        None => shaper.set_base_tokens(preamble_tokens + tool_tokens),
    }
    tracing::debug!(
        preamble_tokens,
        tool_tokens,
        context_window = shaper.context_window(),
        history_budget = shaper.history_budget(0),
        "Context guard calibrated"
    );
}
