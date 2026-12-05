//! `chatty-tool-api` is the contract between a tool and its host: the tool
//! error mapping, the output-path helpers, the write and execution approval
//! stores, and the execution-settings types tools read. `chatty-core`
//! re-exports each item at its old path.
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub mod execution_approval_store;
pub mod execution_types;
pub mod path_utils;
pub mod tool_error;
pub mod write_approval_store;

/// Files a tool produced during a turn, shared with the host so it can
/// attach them to the reply.
pub type PendingArtifacts = Arc<Mutex<Vec<PathBuf>>>;
