use serde::{Deserialize, Serialize};

/// A saved login for one origin (ADR-0106): Playwright's `storage_state`
/// shape (`cookies[]`, `origins[].localStorage[]`). It is a secret: `Debug`
/// never shows it, and nothing returns it in a tool result, log or trace.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct SavedSession {
    pub origin: String,
    pub storage_state: serde_json::Value,
}

impl std::fmt::Debug for SavedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SavedSession")
            .field("origin", &self.origin)
            .field("storage_state", &"<redacted>")
            .finish()
    }
}
