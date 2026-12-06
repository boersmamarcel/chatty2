//! `chatty-browser` holds the built-in browser: the CDP session
//! (`browser`), the agent's browser tools (`browser_tools`) and the
//! browser-use cloud tool (`browser_use_tool`). `chatty-core` re-exports each
//! module at its old path (`services::browser`, `tools::browser_tools`,
//! `tools::browser_use_tool`). It never depends on `chatty-core` or
//! `chatty-secrets`.
//!
//! The session and the tools need Chrome's libraries and sit behind the
//! `browser` feature; `SavedSession` and the browser-use tool do not.
#![forbid(unsafe_code)]

#[cfg(feature = "browser")]
pub mod browser;
#[cfg(feature = "browser")]
pub mod browser_tools;
pub mod browser_use_tool;
mod saved_session;

pub use saved_session::SavedSession;
