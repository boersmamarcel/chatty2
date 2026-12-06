//! `chatty-tools-docs` holds the document and data tools. It depends on
//! `chatty-tool-api` and `chatty-guard`, never on `chatty-core`.
//! `chatty-core` re-exports each tool at its old path.

#[cfg(feature = "archive")]
pub mod archive_tool;
