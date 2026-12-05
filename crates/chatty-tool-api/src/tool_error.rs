//! The tool error type and how a tool error reaches the model.

/// Shared error type for tools with simple failure modes.
/// Tools with genuinely distinct error categories keep their own types.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("{0}")]
    OperationFailed(String),
}

impl From<anyhow::Error> for ToolError {
    fn from(e: anyhow::Error) -> Self {
        ToolError::OperationFailed(e.to_string())
    }
}

/// Normalize a tool's typed error into rig's envelope **without redacting the
/// message**.
///
/// rig's default `Tool::map_error` is `ToolExecutionError::from_error`, which
/// treats an arbitrary source error as operator-only: it keeps the real message
/// for diagnostics and hands the model the stable kind feedback instead. For
/// `ToolErrorKind::Other` that feedback is the literal string
/// `"the tool failed"` (rig-core `src/tool/result.rs`), so a browser navigation
/// that died on `ERR_NETWORK_CHANGED` reached both the model and the transcript
/// as four content-free words (AGE-187).
///
/// Building the error explicitly keeps the message model-visible, which is what
/// rig prescribes for deliberately authored failures. The trade-off is
/// deliberate: our tool errors are strings we write ourselves, and a failure the
/// user cannot read is a dead end when debugging. Do not route provider or
/// third-party error text through here without checking it first — that is the
/// case rig's redaction exists for.
pub fn map_tool_error<E>(tool_name: &str, error: E) -> rig_agent::tool::ToolExecutionError
where
    E: std::error::Error + Send + Sync + 'static,
{
    let message = error.to_string();
    let kind = classify_tool_error(&message);
    // The `Error:` prefix is load-bearing, not decoration. The streamed
    // `ToolResult` carries no error flag (rig's `is_error()` lives on
    // `ToolExecutionResult`, which never reaches the stream), so
    // `llm_service::tool_result_looks_like_error` has to recognise a failure
    // from its text. Dropping the prefix files every typed failure as a
    // success — which is how a failed `compile_typst` once minted an artifact
    // card for a PDF that was never written.
    rig_agent::tool::ToolExecutionError::new(kind, format!("Error: {tool_name}: {message}"))
        .with_source(error)
}

/// Best-effort classification of a tool failure from its message.
///
/// Only affects rig's retryability hint and telemetry — the message reaches the
/// model either way. Kept deliberately small: a wrong guess here is cosmetic,
/// and an over-fitted matcher would be worse than `Other`.
fn classify_tool_error(message: &str) -> rig_agent::tool::ToolErrorKind {
    use rig_agent::tool::ToolErrorKind;

    let m = message.to_ascii_lowercase();
    if m.contains("timed out") || m.contains("timeout") {
        ToolErrorKind::Timeout
    } else if m.contains("permission denied")
        || m.contains("not allowed")
        || m.contains("outside the workspace")
        || m.contains("denied by user")
    {
        ToolErrorKind::PermissionDenied
    } else if m.contains("no such file") || m.contains("not found") {
        ToolErrorKind::NotFound
    } else if m.contains("err_")
        || m.contains("connection")
        || m.contains("network")
        || m.contains("dns")
        || m.contains("unreachable")
    {
        ToolErrorKind::Network
    } else {
        ToolErrorKind::Other
    }
}
