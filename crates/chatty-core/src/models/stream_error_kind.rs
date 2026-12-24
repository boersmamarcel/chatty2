//! What ended a stream, and the note a kept failed turn leaves in the history.

/// The kind of error that ended a stream, classified once from rig's typed
/// error so frontends react on `kind` instead of sniffing message text
/// (AGE-244 / D5).
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
pub enum StreamErrorKind {
    /// The provider rejected credentials (HTTP 401/403).
    Auth,
    /// The provider rate-limited the request (HTTP 429).
    RateLimited,
    /// Any other non-2xx HTTP status the provider returned.
    ProviderStatus(u16),
    /// A connection-level failure with no HTTP status (timeout, reset, DNS, ...).
    Transport,
    /// The provider returned malformed JSON for a tool call.
    MalformedToolCall,
    /// The stall watchdog ended the turn (`STALL_TIMEOUT`).
    Stalled,
    /// The model's final completion carried no text and no tool call, even
    /// after the in-turn nudge (AGE-401). Silence is not an answer.
    EmptyCompletion,
    /// The turn was cancelled by the user.
    Cancelled,
    /// The model called a tool name that isn't registered or isn't allowed
    /// this turn — usually a one-token alias mistake (AGE-497).
    UnknownToolCall,
    /// The model endpoint refused the call because the budget is spent
    /// (`402` naming `budget_exceeded` or `cap_exceeded`, AGE-903). Never
    /// retried or nudged on any surface: another call is only refused
    /// again, or spends past the budget.
    BudgetExhausted,
    /// Anything else (max turns, memory error, ...).
    Other,
}

/// The reply a turn that `kind` ended keeps in the history in place of its
/// own (AGE-1438), or `None` when such a turn is not kept.
///
/// Only a stall and a connection-level failure keep their turn — its
/// completed tool round-trips and its user message — so a "continue" on the
/// same history has the task and the work in context: the provider went
/// quiet or unreachable mid-task, and nothing about the request was wrong.
/// Every other error (auth, rate limit, a provider status, a spent budget,
/// an empty completion, a stream that never started, `Other`) rolls the
/// turn back under the empty-turn rule as before (AGE-243). A fixed
/// sentence per kind, never the error's own text, which can carry a raw
/// provider body or a request URL; that text goes to the log only.
pub fn kept_failed_turn_note(kind: StreamErrorKind) -> Option<&'static str> {
    match kind {
        StreamErrorKind::Stalled => {
            Some("[This response ended early: the model stopped responding.]")
        }
        StreamErrorKind::Transport => {
            Some("[This response ended early: the connection to the model failed.]")
        }
        _ => None,
    }
}

/// The reply a turn keeps when its model call was cut off before it gave an
/// answer and the task goes on in a follow-up. Not a stream error kind, so
/// it is not part of [`kept_failed_turn_note`].
pub const CUT_OFF_TURN_NOTE: &str = "[This response was cut off before it gave an answer.]";

/// Whether `text` is one of the [`kept_failed_turn_note`] replies, or the
/// [`CUT_OFF_TURN_NOTE`].
pub fn is_kept_failed_turn_note(text: &str) -> bool {
    text == CUT_OFF_TURN_NOTE
        || [StreamErrorKind::Stalled, StreamErrorKind::Transport]
            .into_iter()
            .filter_map(kept_failed_turn_note)
            .any(|note| note == text)
}
