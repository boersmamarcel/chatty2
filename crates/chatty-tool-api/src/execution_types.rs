//! The execution-settings types a tool reads: how a run is approved, which
//! sites a browser run may act on, and the browser action a person approved.
//! `chatty-core` re-exports them from `settings::models::execution_settings`.

use serde::{Deserialize, Serialize};

/// Approval mode for code execution requests
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub enum ApprovalMode {
    /// Require approval for all commands (default, most secure)
    #[default]
    #[serde(alias = "always_ask")]
    AlwaysAsk,
    /// Auto-approve sandboxed commands, ask for unsandboxed
    #[serde(alias = "auto_approve_sandboxed")]
    AutoApproveSandboxed,
    /// Auto-approve all commands (dangerous, opt-in only)
    #[serde(alias = "auto_approve_all")]
    AutoApproveAll,
}

/// What a run may do on a granted site (ADR-0108).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SiteMode {
    /// Clicks and typing run, but every non-GET request to the site is
    /// refused: nothing is sent.
    Look,
    /// Risky controls and risky requests need a person's OK (the default).
    #[default]
    AskRisky,
    /// No checks inside the origin.
    Any,
}

/// One site the run may act on without asking (ADR-0105): an exact origin
/// (scheme, host, port) and the mode that holds there. A bare string in the
/// settings file is an origin with the default mode.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ActOnSite {
    pub origin: String,
    #[serde(default)]
    pub mode: SiteMode,
}

impl<'de> Deserialize<'de> for ActOnSite {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Origin(String),
            Full {
                origin: String,
                #[serde(default)]
                mode: SiteMode,
            },
        }
        Ok(match Repr::deserialize(d)? {
            Repr::Origin(origin) => ActOnSite {
                origin,
                mode: SiteMode::default(),
            },
            Repr::Full { origin, mode } => ActOnSite { origin, mode },
        })
    }
}

/// A risky browser action that was approved (AGE-2043): the same fields as
/// the `needs_approval` error the browser returned for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedBrowserAction {
    /// Origin of the page, e.g. `https://shop.example`.
    pub origin: String,
    /// Page address without query or fragment.
    pub url: String,
    /// `<role "name"> on <page title>`, as `needs_approval` reported it.
    pub action: String,
}
