//! A2A (Agent-to-Agent) HTTP client.
//!
//! Implements the client side of the A2A protocol:
//! - `GET /.well-known/agent.json` — discover the agent's capabilities
//! - `POST <url>` with `message/send` JSON-RPC — send a task and receive a result
//! - `POST <url>` with `message/stream` JSON-RPC — stream task updates via SSE
//! - `POST <url>` with `message/send` on an existing `taskId` — answer a task
//!   parked in `input-required` (ADR-0011 C7, AGE-306)

use anyhow::{Context, Result, bail};
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use crate::models::clarification_store::{
    CLARIFICATION_TIMEOUT, ClarificationAnswer, ClarifyingQuestion,
};
use crate::models::token_usage::{ModelRef, TokenUsage};
use crate::services::ssrf_guard::{
    AddressPolicy, GuardedResolver, HostLookup, SystemLookup, a2a_peer, a2a_peer_with_bypass,
    check_a2a_url_without_lookup,
};
use crate::settings::models::a2a_store::A2aAgentConfig;
use chatty_fabric::wire::{WireModelRef, WireUsage, WireUsageLine};

/// Discovered capabilities from a remote A2A agent card.
#[derive(Clone, Debug)]
pub struct AgentCard {
    pub name: String,
    pub description: String,
    pub skills: Vec<String>,
    /// Whether the remote agent supports the `message/stream` method.
    pub supports_streaming: bool,
}

/// An event received from an A2A `message/stream` SSE response.
#[derive(Clone, Debug)]
pub enum A2aStreamEvent {
    /// Task status changed (e.g. "working", "completed", "failed").
    StatusUpdate {
        task_id: String,
        state: String,
        is_final: bool,
        /// Optional status message (e.g. progress text or error details).
        message: Option<String>,
        /// The status's `metadata`, verbatim. Carries the request behind an
        /// `input-required` state (see [`A2aClarificationRequest`]) and the
        /// worker's usage on the terminal status.
        metadata: Option<Value>,
    },
    /// An artifact chunk (text content from the agent).
    ArtifactUpdate {
        task_id: String,
        text: String,
        last_chunk: bool,
    },
}

/// How long the delegation transport waits for the far side to connect.
///
/// Short on purpose: an agent that cannot be reached at all should fail
/// quickly, whatever the rest of the exchange is allowed to take.
pub const DELEGATION_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a delegation stream may stay **silent** before it is treated as
/// dead (ADR-0011 C7, AGE-319).
///
/// Not a budget for the delegation: a delegated turn can legitimately run for
/// as long as its work takes, and a worker's question can park it for as long
/// as a human takes to answer. What cannot be legitimate is a stream that
/// says nothing at all — this app's broker sends SSE keep-alives every 15 s,
/// so silence past this point means the socket, not the agent, has gone.
///
/// It exceeds [`CLARIFICATION_TIMEOUT`] deliberately, and the assertion below
/// keeps it that way: an unanswered question has to fail as an unanswered
/// question, on the clarification store's own deadline, rather than as a
/// transport error that says nothing about what happened.
pub const DELEGATION_READ_TIMEOUT: Duration = Duration::from_secs(360);

const _: () = assert!(
    DELEGATION_READ_TIMEOUT.as_secs() > CLARIFICATION_TIMEOUT.as_secs(),
    "the delegation transport must outlast the clarification timeout, or a \
     question nobody answers fails as a dead socket instead"
);

/// The largest single SSE event, or whole JSON response body, an A2A peer
/// may send. A terminal status can carry the worker's conversation (up to
/// the gateway's 32 MiB capture cap) plus its envelope; this matches the
/// interim 33 MiB frame cap of ADR-0021 step 0.
pub const A2A_MAX_EVENT_BYTES: usize = 33 * 1024 * 1024;

/// The most an A2A peer may send over one `message/stream` in total.
pub const A2A_MAX_STREAM_BYTES: usize = 256 * 1024 * 1024;

/// How much of an error response's body is kept for the error message.
const ERROR_BODY_BYTES: usize = 64 * 1024;

/// What an A2A peer may send back (ADR-0021 step 0, AGE-767). Exceeding any
/// bound fails the call with an error that names the bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct A2aLimits {
    /// One SSE event, or a whole non-streaming JSON body.
    pub max_event_bytes: usize,
    /// Everything one SSE stream delivers.
    pub max_stream_bytes: usize,
    /// How long an SSE stream may deliver nothing at all.
    pub idle_timeout: Duration,
}

impl Default for A2aLimits {
    fn default() -> Self {
        Self {
            max_event_bytes: A2A_MAX_EVENT_BYTES,
            max_stream_bytes: A2A_MAX_STREAM_BYTES,
            idle_timeout: DELEGATION_READ_TIMEOUT,
        }
    }
}

/// An HTTP client for remote A2A agents: the A2A edge.
///
/// Every connection it makes — agent card, `message/send`, `message/stream`
/// — goes through the SSRF guard's [`GuardedResolver`] with the
/// [`a2a_peer`] policy: a name is resolved once, the answer is checked, and
/// the connection goes to exactly the checked addresses; a lookup that
/// fails is a refusal. It never follows a redirect, never uses a proxy,
/// bounds what a peer may send ([`A2aLimits`]), and sends no credential but
/// the one configured for the agent it calls (ADR-0021 step 0, AGE-767).
///
/// Two `reqwest::Client`s share everything but their `GuardedResolver`
/// policy: `http` is [`a2a_peer`] (the default, no private ranges), and
/// `http_private_network` is [`a2a_peer_with_bypass`]`(true)`, used only for
/// a call whose [`A2aAgentConfig::allow_private_network`] is set (AGE-806).
/// Reqwest's DNS resolver is fixed per `Client`, so the per-agent opt-in
/// picks between the two rather than reconfiguring one.
#[derive(Clone)]
pub struct A2aClient {
    http: reqwest::Client,
    http_private_network: reqwest::Client,
    limits: A2aLimits,
}

mod client;
mod http;
mod metadata;
mod sse;
#[cfg(test)]
mod tests;

pub use metadata::{
    A2aClarificationRequest, CLARIFICATION_METADATA_KEY, CONVERSATION_METADATA_KEY,
    CONVERSATION_TOO_LARGE_METADATA_KEY, TRACE_METADATA_KEY, USAGE_METADATA_KEY,
    captured_from_status_metadata, conversation_from_status_metadata,
    conversation_too_large_from_status_metadata, trace_from_status_metadata,
    usage_from_status_metadata, usage_from_wire, wire_usage,
};

use http::{
    artifacts_text, authorized, delegation_timeouts, edge_http, ensure_callable, parts_text,
    read_json_capped, send_checked, task_outcome,
};
use sse::{parse_sse_error, parse_sse_event};
